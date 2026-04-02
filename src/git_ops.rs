//! Git operations built on the `gix` crate (gitoxide).
//!
//! These are the building blocks used by Phases 0-3 of the algorithm.

use gix::ObjectId;
use std::path::Path;

/// A thread-safe handle to a git repository.
pub type ThreadSafeRepo = gix::ThreadSafeRepository;

/// Errors that can occur during git operations.
#[derive(Debug)]
pub enum GitOpsError {
    /// Underlying gix error (open / object access / reference manipulation).
    Gix(String),
    /// A branch that was expected to exist was not found.
    BranchNotFound(String),
    /// The history between two branches is not linear (merge commits present).
    NonLinearHistory,
    /// The from-branch is not an ancestor of the to-branch.
    NotAncestor {
        from: String,
        to: String,
    },
    /// An I/O error occurred while writing a file.
    Io(std::io::Error),
    /// A commit that was expected to be a fast-forward is not.
    NotFastForward,
}

impl std::fmt::Display for GitOpsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitOpsError::Gix(s) => write!(f, "git error: {s}"),
            GitOpsError::BranchNotFound(b) => write!(f, "branch not found: {b}"),
            GitOpsError::NonLinearHistory => write!(
                f,
                "Non-linear history between cursor and latest. Use --direct or rebase."
            ),
            GitOpsError::NotAncestor { from, to } => write!(
                f,
                "branch '{from}' is not an ancestor of '{to}'"
            ),
            GitOpsError::Io(e) => write!(f, "I/O error: {e}"),
            GitOpsError::NotFastForward => write!(f, "update would not be a fast-forward"),
        }
    }
}

impl std::error::Error for GitOpsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GitOpsError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for GitOpsError {
    fn from(e: std::io::Error) -> Self {
        GitOpsError::Io(e)
    }
}

// Helper: resolve `refs/heads/<name>` to a commit OID from a thread-local repo.
fn resolve_branch_oid(
    repo: &gix::Repository,
    branch_name: &str,
) -> Result<ObjectId, GitOpsError> {
    let refname = format!("refs/heads/{branch_name}");
    let reference = repo
        .find_reference(refname.as_str())
        .map_err(|e| GitOpsError::Gix(format!("find reference '{branch_name}': {e}")))?;
    let id = reference
        .into_fully_peeled_id()
        .map_err(|e| GitOpsError::Gix(format!("peel reference '{branch_name}': {e}")))?;
    Ok(id.detach())
}

// ---------------------------------------------------------------------------
// 1. open_repo
// ---------------------------------------------------------------------------

/// Open a git repository at `path` and return a thread-safe handle.
pub fn open_repo(path: &Path) -> Result<ThreadSafeRepo, GitOpsError> {
    let repo = gix::open(path)
        .map_err(|e| GitOpsError::Gix(format!("open repo at '{}': {e}", path.display())))?;
    // into_sync() returns ThreadSafeRepository (not a Result).
    Ok(repo.into_sync())
}

// ---------------------------------------------------------------------------
// 2. validate_branch_exists
// ---------------------------------------------------------------------------

/// Check that a local branch named `branch_name` exists in `repo`.
pub fn validate_branch_exists(
    repo: &ThreadSafeRepo,
    branch_name: &str,
) -> Result<(), GitOpsError> {
    let local = repo.to_thread_local();
    let refname = format!("refs/heads/{branch_name}");
    local
        .find_reference(refname.as_str())
        .map_err(|_| GitOpsError::BranchNotFound(branch_name.to_string()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. ensure_cursor_branch
// ---------------------------------------------------------------------------

/// If the cursor branch already exists, do nothing.
/// Otherwise create it pointing at the same commit as `source_branch`.
pub fn ensure_cursor_branch(
    repo: &ThreadSafeRepo,
    cursor_name: &str,
    source_branch: &str,
) -> Result<(), GitOpsError> {
    let local = repo.to_thread_local();
    let cursor_ref = format!("refs/heads/{cursor_name}");

    // Already exists — nothing to do.
    if local.find_reference(cursor_ref.as_str()).is_ok() {
        return Ok(());
    }

    // Resolve source branch and create cursor branch pointing to the same commit.
    let source_oid = resolve_branch_oid(&local, source_branch)?;

    local
        .reference(
            cursor_ref.as_str(),
            source_oid,
            gix::refs::transaction::PreviousValue::MustNotExist,
            format!("branch: Created from {source_branch}"),
        )
        .map_err(|e| {
            GitOpsError::Gix(format!("create cursor branch '{cursor_name}': {e}"))
        })?;

    Ok(())
}

// ---------------------------------------------------------------------------
// 4. validate_linear_history
// ---------------------------------------------------------------------------

/// Walk commits from `to_branch` backwards until `from_branch`.
///
/// * `from_branch` must be an ancestor of `to_branch`.
/// * No merge commits (> 1 parent) are allowed.
/// * Returns commit OIDs in chronological order (oldest-first, *excluding* `from_branch` tip).
/// * If `from_branch == to_branch` (same OID), returns an empty vec.
pub fn validate_linear_history(
    repo: &ThreadSafeRepo,
    from_branch: &str,
    to_branch: &str,
) -> Result<Vec<ObjectId>, GitOpsError> {
    let local = repo.to_thread_local();
    let from_oid = resolve_branch_oid(&local, from_branch)?;
    let to_oid = resolve_branch_oid(&local, to_branch)?;

    if from_oid == to_oid {
        return Ok(Vec::new());
    }

    // Walk from `to_oid` backwards, stopping when we reach `from_oid`.
    // We collect commits newest-first, then reverse.
    let mut commits: Vec<ObjectId> = Vec::new();
    let mut found_from = false;

    let walk = local
        .rev_walk([to_oid])
        .all()
        .map_err(|e| GitOpsError::Gix(format!("rev_walk: {e}")))?;

    for info in walk {
        let info = info.map_err(|e| GitOpsError::Gix(format!("walk step: {e}")))?;

        if info.id == from_oid {
            found_from = true;
            break;
        }

        // Check for merge commits (> 1 parent).
        if info.parent_ids.len() > 1 {
            return Err(GitOpsError::NonLinearHistory);
        }

        commits.push(info.id);
    }

    if !found_from {
        return Err(GitOpsError::NotAncestor {
            from: from_branch.to_string(),
            to: to_branch.to_string(),
        });
    }

    // Reverse to get chronological (oldest-first) order.
    commits.reverse();
    Ok(commits)
}

// ---------------------------------------------------------------------------
// 5. list_cfg_files_at_branch
// ---------------------------------------------------------------------------

/// List all `.cfg` files at the root of the tree at `branch_name`.
/// Returns filenames (e.g. `["FCW123.cfg", "FOC456.cfg"]`).
pub fn list_cfg_files_at_branch(
    repo: &ThreadSafeRepo,
    branch_name: &str,
) -> Result<Vec<String>, GitOpsError> {
    let local = repo.to_thread_local();
    let commit_oid = resolve_branch_oid(&local, branch_name)?;
    let commit = local
        .find_commit(commit_oid)
        .map_err(|e| GitOpsError::Gix(format!("find commit at '{branch_name}': {e}")))?;
    let tree = commit
        .tree()
        .map_err(|e| GitOpsError::Gix(format!("get tree at '{branch_name}': {e}")))?;
    let tree_ref = tree
        .decode()
        .map_err(|e| GitOpsError::Gix(format!("decode tree at '{branch_name}': {e}")))?;

    let mut result = Vec::new();
    for entry in tree_ref.entries {
        if let Ok(name) = std::str::from_utf8(entry.filename) {
            if name.ends_with(".cfg") {
                result.push(name.to_string());
            }
        }
    }
    result.sort();
    Ok(result)
}

// ---------------------------------------------------------------------------
// 6. read_file_at_branch
// ---------------------------------------------------------------------------

/// Read the content of `filename` at the root tree of `branch_name`.
/// Returns `None` if the file does not exist at that branch.
pub fn read_file_at_branch(
    repo: &ThreadSafeRepo,
    branch_name: &str,
    filename: &str,
) -> Result<Option<String>, GitOpsError> {
    let local = repo.to_thread_local();
    let commit_oid = resolve_branch_oid(&local, branch_name)?;
    let commit = local
        .find_commit(commit_oid)
        .map_err(|e| GitOpsError::Gix(format!("find commit: {e}")))?;
    let tree = commit
        .tree()
        .map_err(|e| GitOpsError::Gix(format!("get tree: {e}")))?;

    let entry = tree
        .find_entry(filename);

    match entry {
        None => Ok(None),
        Some(entry) => {
            let blob = local
                .find_blob(entry.inner.oid)
                .map_err(|e| GitOpsError::Gix(format!("find blob '{filename}': {e}")))?;
            let content = String::from_utf8_lossy(&blob.data).into_owned();
            Ok(Some(content))
        }
    }
}

// ---------------------------------------------------------------------------
// 7. diff_cfg_files
// ---------------------------------------------------------------------------

/// Compare `.cfg` files between two branches using blob OID comparison.
///
/// `repo_target` / `target_branch` is the "desired" state.
/// `repo_current` / `current_branch` is the "current" state.
///
/// Returns filenames that need to be applied — i.e. files that:
/// * exist in target-configs but not in current-configs (new device), **or**
/// * exist in both but have different blob OIDs (changed content).
///
/// Files present in current-configs but absent from target-configs are **ignored**:
/// the spec mandates no deletion and no warning for such files.
pub fn diff_cfg_files(
    repo_target: &ThreadSafeRepo,
    target_branch: &str,
    repo_current: &ThreadSafeRepo,
    current_branch: &str,
) -> Result<Vec<String>, GitOpsError> {
    let local_target = repo_target.to_thread_local();
    let local_current = repo_current.to_thread_local();

    // Build maps: filename -> blob OID for each side.
    let target_map = cfg_file_oid_map(&local_target, target_branch)?;
    let current_map = cfg_file_oid_map(&local_current, current_branch)?;

    let mut changed = Vec::new();

    // Only consider files that exist in target. Per spec, files present in
    // current-configs but absent from target-configs are ignored entirely.
    for (name, target_oid) in &target_map {
        match current_map.get(name) {
            Some(current_oid) if current_oid == target_oid => {} // identical — skip
            _ => changed.push(name.clone()),
        }
    }

    changed.sort();
    Ok(changed)
}

/// Internal helper: build filename -> blob OID map for `.cfg` files at a branch root.
fn cfg_file_oid_map(
    repo: &gix::Repository,
    branch_name: &str,
) -> Result<std::collections::HashMap<String, ObjectId>, GitOpsError> {
    let commit_oid = resolve_branch_oid(repo, branch_name)?;
    let commit = repo
        .find_commit(commit_oid)
        .map_err(|e| GitOpsError::Gix(format!("find commit: {e}")))?;
    let tree = commit
        .tree()
        .map_err(|e| GitOpsError::Gix(format!("get tree: {e}")))?;
    let tree_ref = tree
        .decode()
        .map_err(|e| GitOpsError::Gix(format!("decode tree: {e}")))?;

    let mut map = std::collections::HashMap::new();
    for entry in tree_ref.entries {
        if let Ok(name) = std::str::from_utf8(entry.filename) {
            if name.ends_with(".cfg") {
                map.insert(name.to_string(), entry.oid.to_owned());
            }
        }
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// 8. commit_files
// ---------------------------------------------------------------------------

/// Write `files` to the working directory, stage them, and create a commit on `branch_name`.
///
/// `files` is a slice of `(relative_path, content)` pairs.
/// Returns the new commit OID.
///
/// Author/committer fall back to "aycfgapply"/"aycfgapply@localhost" if not configured.
pub fn commit_files(
    repo: &ThreadSafeRepo,
    branch_name: &str,
    files: &[(std::path::PathBuf, String)],
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<ObjectId, GitOpsError> {
    let local = repo.to_thread_local();

    // Resolve the current HEAD of the branch (parent commit).
    let parent_oid = resolve_branch_oid(&local, branch_name)?;
    let parent_commit = local
        .find_commit(parent_oid)
        .map_err(|e| GitOpsError::Gix(format!("find parent commit: {e}")))?;

    // Build the new tree by cloning the parent tree and upserting blobs.
    let parent_tree = parent_commit
        .tree()
        .map_err(|e| GitOpsError::Gix(format!("get parent tree: {e}")))?;

    let mut editor = parent_tree
        .edit()
        .map_err(|e| GitOpsError::Gix(format!("tree editor: {e}")))?;

    for (rel_path, content) in files {
        // Write blob to object database.
        let blob_id = local
            .write_blob(content.as_bytes())
            .map_err(|e| GitOpsError::Gix(format!("write blob: {e}")))?;

        // Upsert the blob into the tree.
        // We convert the path to a forward-slash string for the tree editor.
        // cfg files live at the repo root, but we support nested paths too.
        let path_str = rel_path.to_string_lossy();
        editor
            .upsert(path_str.as_ref(), gix::object::tree::EntryKind::Blob, blob_id.detach())
            .map_err(|e| GitOpsError::Gix(format!("upsert into tree: {e}")))?;

        // Also write the file to the working directory (if one exists).
        if let Some(workdir) = local.workdir() {
            let abs_path = workdir.join(rel_path);
            if let Some(parent_dir) = abs_path.parent() {
                std::fs::create_dir_all(parent_dir)?;
            }
            std::fs::write(&abs_path, content.as_bytes())?;
        }
    }

    let new_tree_id = editor
        .write()
        .map_err(|e| GitOpsError::Gix(format!("write tree: {e}")))?;

    // Build actor signature.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let gix_time = gix::date::Time {
        seconds: now_secs,
        offset: 0,
    };
    // Serialise the time to a stack-allocated string understood by gix.
    let mut time_buf = gix::date::parse::TimeBuf::default();
    let time_str = gix_time.to_str(&mut time_buf);

    let name_bytes = author_name.as_bytes();
    let email_bytes = author_email.as_bytes();
    let signature = gix::actor::SignatureRef {
        name: gix::bstr::BStr::new(name_bytes),
        email: gix::bstr::BStr::new(email_bytes),
        time: time_str,
    };

    let refname = format!("refs/heads/{branch_name}");
    let new_commit_id = local
        .commit_as(
            signature,
            signature,
            refname.as_str(),
            message,
            new_tree_id.detach(),
            [parent_oid],
        )
        .map_err(|e| GitOpsError::Gix(format!("create commit: {e}")))?;

    Ok(new_commit_id.detach())
}

// ---------------------------------------------------------------------------
// 9. advance_cursor
// ---------------------------------------------------------------------------

/// Update the cursor branch to point to `next_commit_oid`.
pub fn advance_cursor(
    repo: &ThreadSafeRepo,
    cursor_branch: &str,
    next_commit_oid: ObjectId,
) -> Result<(), GitOpsError> {
    let local = repo.to_thread_local();
    let refname = format!("refs/heads/{cursor_branch}");

    local
        .reference(
            refname.as_str(),
            next_commit_oid,
            gix::refs::transaction::PreviousValue::Any,
            "cursor: advance",
        )
        .map_err(|e| GitOpsError::Gix(format!("advance cursor '{cursor_branch}': {e}")))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// 10. get_branch_commit_oid
// ---------------------------------------------------------------------------

/// Get the commit OID that a branch currently points to.
pub fn get_branch_commit_oid(
    repo: &ThreadSafeRepo,
    branch_name: &str,
) -> Result<ObjectId, GitOpsError> {
    let local = repo.to_thread_local();
    resolve_branch_oid(&local, branch_name)
}

// ---------------------------------------------------------------------------
// 11. check_fast_forward
// ---------------------------------------------------------------------------

/// Return `true` if updating `branch_name` to `new_commit_oid` would be a fast-forward,
/// i.e. the current tip of the branch is an ancestor of `new_commit_oid`.
pub fn check_fast_forward(
    repo: &ThreadSafeRepo,
    branch_name: &str,
    new_commit_oid: ObjectId,
) -> Result<bool, GitOpsError> {
    let local = repo.to_thread_local();
    let current_oid = resolve_branch_oid(&local, branch_name)?;

    if current_oid == new_commit_oid {
        return Ok(true);
    }

    // Walk ancestors of new_commit_oid; if we encounter current_oid, it is an ancestor.
    let walk = local
        .rev_walk([new_commit_oid])
        .all()
        .map_err(|e| GitOpsError::Gix(format!("rev_walk for ff check: {e}")))?;

    for info in walk {
        let info = info.map_err(|e| GitOpsError::Gix(format!("walk step: {e}")))?;
        if info.id == current_oid {
            return Ok(true);
        }
    }

    Ok(false)
}

// ---------------------------------------------------------------------------
// 12. get_commit_message
// ---------------------------------------------------------------------------

/// Get the commit message for a given OID.
pub fn get_commit_message(
    repo: &ThreadSafeRepo,
    oid: ObjectId,
) -> Result<String, GitOpsError> {
    let local = repo.to_thread_local();
    let commit = local
        .find_commit(oid)
        .map_err(|e| GitOpsError::Gix(format!("find commit {oid}: {e}")))?;
    let msg = commit
        .message_raw()
        .map_err(|e| GitOpsError::Gix(format!("commit message: {e}")))?;
    Ok(String::from_utf8_lossy(msg).into_owned())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    /// Initialise a bare-ish but non-bare git repo with a configured identity and
    /// an initial commit on `main` containing the given files.
    ///
    /// Uses `git` CLI so we do not have to fight gix's initialisation complexity
    /// for test setup. The repo is then opened with `gix` for the actual tests.
    fn init_repo_with_files(files: &[(&str, &str)]) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();

        run_git(&path, &["init", "-b", "main"]);
        run_git(&path, &["config", "user.name", "Test User"]);
        run_git(&path, &["config", "user.email", "test@example.com"]);

        for (name, content) in files {
            let file_path = path.join(name);
            std::fs::write(&file_path, content).unwrap();
            run_git(&path, &["add", name]);
        }
        run_git(&path, &["commit", "-m", "Initial commit"]);

        (dir, path)
    }

    /// Add files to an existing repo and commit them on the current branch.
    fn add_commit(path: &Path, files: &[(&str, &str)], message: &str) {
        for (name, content) in files {
            let file_path = path.join(name);
            std::fs::write(&file_path, content).unwrap();
            run_git(path, &["add", name]);
        }
        run_git(path, &["commit", "-m", message]);
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git command failed");
        assert!(
            status.success(),
            "git {} failed in {}",
            args.join(" "),
            dir.display()
        );
    }

    fn open(path: &Path) -> ThreadSafeRepo {
        open_repo(path).expect("open_repo should succeed")
    }

    // -----------------------------------------------------------------------
    // 1. open_repo
    // -----------------------------------------------------------------------

    #[test]
    fn test_open_repo_success() {
        let (_dir, path) = init_repo_with_files(&[("README", "hello")]);
        let repo = open_repo(&path);
        assert!(repo.is_ok(), "expected Ok, got {:?}", repo.err());
    }

    #[test]
    fn test_open_repo_nonexistent_path() {
        let result = open_repo(Path::new("/nonexistent/path/does/not/exist"));
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // 2. validate_branch_exists
    // -----------------------------------------------------------------------

    #[test]
    fn test_validate_branch_exists_main() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);
        assert!(validate_branch_exists(&repo, "main").is_ok());
    }

    #[test]
    fn test_validate_branch_exists_missing() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);
        let err = validate_branch_exists(&repo, "no-such-branch").unwrap_err();
        assert!(matches!(err, GitOpsError::BranchNotFound(ref b) if b == "no-such-branch"));
    }

    #[test]
    fn test_validate_branch_exists_after_create() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        run_git(&path, &["branch", "feature"]);
        let repo = open(&path);
        assert!(validate_branch_exists(&repo, "feature").is_ok());
    }

    // -----------------------------------------------------------------------
    // 3. ensure_cursor_branch
    // -----------------------------------------------------------------------

    #[test]
    fn test_ensure_cursor_branch_creates_when_missing() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);

        // Cursor branch does not exist yet.
        assert!(validate_branch_exists(&repo, "main-cursor").is_err());

        ensure_cursor_branch(&repo, "main-cursor", "main").unwrap();

        assert!(validate_branch_exists(&repo, "main-cursor").is_ok());
    }

    #[test]
    fn test_ensure_cursor_branch_idempotent() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);

        ensure_cursor_branch(&repo, "main-cursor", "main").unwrap();
        // Second call should also succeed (no-op).
        ensure_cursor_branch(&repo, "main-cursor", "main").unwrap();
    }

    #[test]
    fn test_ensure_cursor_branch_same_oid_as_source() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);

        ensure_cursor_branch(&repo, "main-cursor", "main").unwrap();

        let main_oid = get_branch_commit_oid(&repo, "main").unwrap();
        let cursor_oid = get_branch_commit_oid(&repo, "main-cursor").unwrap();
        assert_eq!(main_oid, cursor_oid);
    }

    // -----------------------------------------------------------------------
    // 4. validate_linear_history
    // -----------------------------------------------------------------------

    #[test]
    fn test_validate_linear_history_same_branch_empty() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        let repo = open(&path);
        let oids = validate_linear_history(&repo, "main", "main").unwrap();
        assert!(oids.is_empty());
    }

    #[test]
    fn test_validate_linear_history_one_commit_ahead() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        run_git(&path, &["branch", "cursor"]);
        add_commit(&path, &[("f.txt", "v2")], "step 1");
        let repo = open(&path);

        let oids = validate_linear_history(&repo, "cursor", "main").unwrap();
        assert_eq!(oids.len(), 1);
    }

    #[test]
    fn test_validate_linear_history_multiple_commits() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        run_git(&path, &["branch", "cursor"]);
        add_commit(&path, &[("f.txt", "v2")], "step 1");
        add_commit(&path, &[("f.txt", "v3")], "step 2");
        add_commit(&path, &[("f.txt", "v4")], "step 3");
        let repo = open(&path);

        let oids = validate_linear_history(&repo, "cursor", "main").unwrap();
        assert_eq!(oids.len(), 3);

        // Verify chronological (oldest-first) ordering by checking commit messages.
        // oids[0] should be "step 1", oids[1] "step 2", oids[2] "step 3".
        let messages: Vec<String> = oids
            .iter()
            .map(|oid| get_commit_message(&repo, *oid).unwrap())
            .collect();
        assert!(
            messages[0].contains("step 1"),
            "first OID should be oldest commit (step 1), got: {:?}",
            messages[0]
        );
        assert!(
            messages[1].contains("step 2"),
            "second OID should be (step 2), got: {:?}",
            messages[1]
        );
        assert!(
            messages[2].contains("step 3"),
            "third OID should be newest commit (step 3), got: {:?}",
            messages[2]
        );
    }

    #[test]
    fn test_validate_linear_history_not_ancestor_error() {
        // Create two diverging branches from the same root.
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        run_git(&path, &["branch", "other"]);
        // Advance main by one commit.
        add_commit(&path, &[("f.txt", "v2")], "main advance");
        // Switch to other and advance it too.
        run_git(&path, &["checkout", "other"]);
        add_commit(&path, &[("g.txt", "diverge")], "other advance");

        let repo = open(&path);
        // from=main (not an ancestor of other) should error.
        let err = validate_linear_history(&repo, "main", "other").unwrap_err();
        assert!(matches!(err, GitOpsError::NotAncestor { .. }));
    }

    #[test]
    fn test_validate_linear_history_merge_commit_error() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        // Create feature branch.
        run_git(&path, &["branch", "feature"]);
        // Advance main.
        add_commit(&path, &[("f.txt", "v2")], "main advance");
        // Advance feature.
        run_git(&path, &["checkout", "feature"]);
        add_commit(&path, &[("g.txt", "feature work")], "feature advance");
        // Merge feature into main → merge commit.
        run_git(&path, &["checkout", "main"]);
        run_git(&path, &["merge", "--no-ff", "feature", "-m", "merge feature"]);
        // cursor points to pre-merge main.
        // We need a cursor that is an ancestor of the current main but before the merge.
        // Let's use feature as 'from' since it *is* an ancestor of the merge commit.
        // Actually we want the initial commit as from.
        // Easier: use 'feature' as cursor (it is an ancestor after the merge).
        // Just verify that the merge commit triggers an error when walking main from initial.
        run_git(&path, &["branch", "cursor-at-init"]);
        // Move cursor-at-init back to initial commit.
        let initial = std::process::Command::new("git")
            .args(["rev-list", "--max-parents=0", "HEAD"])
            .current_dir(&path)
            .output()
            .unwrap();
        let initial_sha = String::from_utf8(initial.stdout).unwrap().trim().to_string();
        run_git(
            &path,
            &["branch", "-f", "cursor-at-init", initial_sha.as_str()],
        );

        let repo = open(&path);
        let err = validate_linear_history(&repo, "cursor-at-init", "main").unwrap_err();
        assert!(matches!(err, GitOpsError::NonLinearHistory));
    }

    // -----------------------------------------------------------------------
    // 5. list_cfg_files_at_branch
    // -----------------------------------------------------------------------

    #[test]
    fn test_list_cfg_files_only_cfg() {
        let (_dir, path) = init_repo_with_files(&[
            ("FCW123.cfg", "content"),
            ("FOC456.cfg", "content"),
            ("README.md", "docs"),
        ]);
        let repo = open(&path);
        let files = list_cfg_files_at_branch(&repo, "main").unwrap();
        assert_eq!(files, vec!["FCW123.cfg", "FOC456.cfg"]);
    }

    #[test]
    fn test_list_cfg_files_empty() {
        let (_dir, path) = init_repo_with_files(&[("README.md", "docs")]);
        let repo = open(&path);
        let files = list_cfg_files_at_branch(&repo, "main").unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_list_cfg_files_sorted() {
        let (_dir, path) = init_repo_with_files(&[
            ("ZZZ.cfg", "z"),
            ("AAA.cfg", "a"),
            ("MMM.cfg", "m"),
        ]);
        let repo = open(&path);
        let files = list_cfg_files_at_branch(&repo, "main").unwrap();
        assert_eq!(files, vec!["AAA.cfg", "MMM.cfg", "ZZZ.cfg"]);
    }

    // -----------------------------------------------------------------------
    // 6. read_file_at_branch
    // -----------------------------------------------------------------------

    #[test]
    fn test_read_file_at_branch_exists() {
        let (_dir, path) = init_repo_with_files(&[("FCW123.cfg", "hostname router1\n")]);
        let repo = open(&path);
        let content = read_file_at_branch(&repo, "main", "FCW123.cfg").unwrap();
        assert_eq!(content, Some("hostname router1\n".to_string()));
    }

    #[test]
    fn test_read_file_at_branch_missing() {
        let (_dir, path) = init_repo_with_files(&[("FCW123.cfg", "content")]);
        let repo = open(&path);
        let content = read_file_at_branch(&repo, "main", "NOEXIST.cfg").unwrap();
        assert_eq!(content, None);
    }

    #[test]
    fn test_read_file_at_branch_specific_branch() {
        let (_dir, path) = init_repo_with_files(&[("dev.cfg", "v1")]);
        run_git(&path, &["branch", "feature"]);
        run_git(&path, &["checkout", "feature"]);
        std::fs::write(path.join("dev.cfg"), "v2").unwrap();
        run_git(&path, &["add", "dev.cfg"]);
        run_git(&path, &["commit", "-m", "update"]);

        let repo = open(&path);
        let main_content = read_file_at_branch(&repo, "main", "dev.cfg").unwrap();
        let feat_content = read_file_at_branch(&repo, "feature", "dev.cfg").unwrap();
        assert_eq!(main_content, Some("v1".to_string()));
        assert_eq!(feat_content, Some("v2".to_string()));
    }

    // -----------------------------------------------------------------------
    // 7. diff_cfg_files
    // -----------------------------------------------------------------------

    #[test]
    fn test_diff_cfg_files_no_difference() {
        let (_dir1, path1) = init_repo_with_files(&[("FCW.cfg", "same content")]);
        let (_dir2, path2) = init_repo_with_files(&[("FCW.cfg", "same content")]);
        let repo1 = open(&path1);
        let repo2 = open(&path2);
        let diff = diff_cfg_files(&repo1, "main", &repo2, "main").unwrap();
        assert!(diff.is_empty());
    }

    #[test]
    fn test_diff_cfg_files_different_content() {
        let (_dir1, path1) = init_repo_with_files(&[("FCW.cfg", "version A")]);
        let (_dir2, path2) = init_repo_with_files(&[("FCW.cfg", "version B")]);
        let repo1 = open(&path1);
        let repo2 = open(&path2);
        let diff = diff_cfg_files(&repo1, "main", &repo2, "main").unwrap();
        assert_eq!(diff, vec!["FCW.cfg"]);
    }

    #[test]
    fn test_diff_cfg_files_only_in_target() {
        let (_dir1, path1) =
            init_repo_with_files(&[("FCW.cfg", "x"), ("NEW.cfg", "new device")]);
        let (_dir2, path2) = init_repo_with_files(&[("FCW.cfg", "x")]);
        let repo1 = open(&path1);
        let repo2 = open(&path2);
        let diff = diff_cfg_files(&repo1, "main", &repo2, "main").unwrap();
        assert_eq!(diff, vec!["NEW.cfg"]);
    }

    #[test]
    fn test_diff_cfg_files_only_in_current() {
        // Files present in current but absent from target must be ignored per spec.
        let (_dir1, path1) = init_repo_with_files(&[("FCW.cfg", "x")]);
        let (_dir2, path2) =
            init_repo_with_files(&[("FCW.cfg", "x"), ("OLD.cfg", "old device")]);
        let repo1 = open(&path1);
        let repo2 = open(&path2);
        let diff = diff_cfg_files(&repo1, "main", &repo2, "main").unwrap();
        assert!(
            diff.is_empty(),
            "current-only files must be ignored, got: {diff:?}"
        );
    }

    #[test]
    fn test_diff_cfg_files_ignores_non_cfg() {
        let (_dir1, path1) =
            init_repo_with_files(&[("FCW.cfg", "x"), ("README.md", "different docs")]);
        let (_dir2, path2) =
            init_repo_with_files(&[("FCW.cfg", "x"), ("README.md", "original docs")]);
        let repo1 = open(&path1);
        let repo2 = open(&path2);
        let diff = diff_cfg_files(&repo1, "main", &repo2, "main").unwrap();
        assert!(diff.is_empty(), "non-cfg differences should be ignored: {diff:?}");
    }

    // -----------------------------------------------------------------------
    // 8. commit_files
    // -----------------------------------------------------------------------

    #[test]
    fn test_commit_files_creates_new_commit() {
        let (_dir, path) = init_repo_with_files(&[("existing.cfg", "v1")]);
        let repo = open(&path);

        let initial_oid = get_branch_commit_oid(&repo, "main").unwrap();

        commit_files(
            &repo,
            "main",
            &[(PathBuf::from("existing.cfg"), "v2".to_string())],
            "update cfg",
            "aycfgapply",
            "aycfgapply@localhost",
        )
        .unwrap();

        let new_oid = get_branch_commit_oid(&repo, "main").unwrap();
        assert_ne!(new_oid, initial_oid, "a new commit should have been created");
    }

    #[test]
    fn test_commit_files_content_is_updated() {
        let (_dir, path) = init_repo_with_files(&[("dev.cfg", "old content")]);
        let repo = open(&path);

        commit_files(
            &repo,
            "main",
            &[(PathBuf::from("dev.cfg"), "new content".to_string())],
            "update",
            "aycfgapply",
            "aycfgapply@localhost",
        )
        .unwrap();

        let content = read_file_at_branch(&repo, "main", "dev.cfg").unwrap();
        assert_eq!(content, Some("new content".to_string()));
    }

    #[test]
    fn test_commit_files_adds_new_file() {
        let (_dir, path) = init_repo_with_files(&[("a.cfg", "a")]);
        let repo = open(&path);

        commit_files(
            &repo,
            "main",
            &[(PathBuf::from("b.cfg"), "b content".to_string())],
            "add b.cfg",
            "aycfgapply",
            "aycfgapply@localhost",
        )
        .unwrap();

        let files = list_cfg_files_at_branch(&repo, "main").unwrap();
        assert!(files.contains(&"b.cfg".to_string()));
    }

    #[test]
    fn test_commit_files_commit_message() {
        let (_dir, path) = init_repo_with_files(&[("f.cfg", "v1")]);
        let repo = open(&path);

        let new_oid = commit_files(
            &repo,
            "main",
            &[(PathBuf::from("f.cfg"), "v2".to_string())],
            "my commit message",
            "aycfgapply",
            "aycfgapply@localhost",
        )
        .unwrap();

        let msg = get_commit_message(&repo, new_oid).unwrap();
        assert!(msg.contains("my commit message"));
    }

    /// Calling `commit_files` with an empty file list creates an empty commit
    /// (the tree is identical to the parent but a new commit object is produced).
    #[test]
    fn test_commit_files_empty_file_list() {
        let (_dir, path) = init_repo_with_files(&[("f.cfg", "v1")]);
        let repo = open(&path);

        let initial_oid = get_branch_commit_oid(&repo, "main").unwrap();

        // An empty slice is valid — it produces a new commit with the same tree.
        let new_oid = commit_files(
            &repo,
            "main",
            &[],
            "empty commit",
            "aycfgapply",
            "aycfgapply@localhost",
        )
        .unwrap();

        // A new commit OID must be produced even though no files changed.
        assert_ne!(new_oid, initial_oid, "empty commit should still advance the branch");
        let msg = get_commit_message(&repo, new_oid).unwrap();
        assert!(msg.contains("empty commit"));
    }

    // -----------------------------------------------------------------------
    // 9. advance_cursor
    // -----------------------------------------------------------------------

    #[test]
    fn test_advance_cursor_updates_branch() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        run_git(&path, &["branch", "cursor"]);
        add_commit(&path, &[("f.txt", "v2")], "step");
        let repo = open(&path);

        let main_oid = get_branch_commit_oid(&repo, "main").unwrap();
        advance_cursor(&repo, "cursor", main_oid).unwrap();

        let cursor_oid = get_branch_commit_oid(&repo, "cursor").unwrap();
        assert_eq!(cursor_oid, main_oid);
    }

    // -----------------------------------------------------------------------
    // 10. get_branch_commit_oid
    // -----------------------------------------------------------------------

    #[test]
    fn test_get_branch_commit_oid_main() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);
        let oid = get_branch_commit_oid(&repo, "main");
        assert!(oid.is_ok());
    }

    #[test]
    fn test_get_branch_commit_oid_missing_branch() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);
        let err = get_branch_commit_oid(&repo, "nonexistent").unwrap_err();
        assert!(matches!(err, GitOpsError::Gix(_)));
    }

    // -----------------------------------------------------------------------
    // 11. check_fast_forward
    // -----------------------------------------------------------------------

    #[test]
    fn test_check_fast_forward_same_commit() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        let repo = open(&path);
        let oid = get_branch_commit_oid(&repo, "main").unwrap();
        assert!(check_fast_forward(&repo, "main", oid).unwrap());
    }

    #[test]
    fn test_check_fast_forward_child_commit() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        run_git(&path, &["branch", "old"]);
        add_commit(&path, &[("f.txt", "v2")], "advance");
        let repo = open(&path);

        let new_oid = get_branch_commit_oid(&repo, "main").unwrap();
        // old points to an ancestor of main → updating old to main is a FF.
        assert!(check_fast_forward(&repo, "old", new_oid).unwrap());
    }

    #[test]
    fn test_check_fast_forward_diverged_is_not_ff() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        run_git(&path, &["branch", "other"]);
        add_commit(&path, &[("f.txt", "v2")], "main advance");
        run_git(&path, &["checkout", "other"]);
        add_commit(&path, &[("g.txt", "other")], "other advance");

        let repo = open(&path);
        let other_oid = get_branch_commit_oid(&repo, "other").unwrap();
        // Updating main (which has diverged) to other's tip is not FF.
        let is_ff = check_fast_forward(&repo, "main", other_oid).unwrap();
        assert!(!is_ff);
    }

    // -----------------------------------------------------------------------
    // 12. get_commit_message
    // -----------------------------------------------------------------------

    #[test]
    fn test_get_commit_message_initial() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);
        let oid = get_branch_commit_oid(&repo, "main").unwrap();
        let msg = get_commit_message(&repo, oid).unwrap();
        assert!(msg.contains("Initial commit"));
    }

    #[test]
    fn test_get_commit_message_custom() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "v1")]);
        add_commit(&path, &[("f.txt", "v2")], "My custom message");
        let repo = open(&path);
        let oid = get_branch_commit_oid(&repo, "main").unwrap();
        let msg = get_commit_message(&repo, oid).unwrap();
        assert!(msg.contains("My custom message"));
    }

    #[test]
    fn test_get_commit_message_nonexistent_oid() {
        let (_dir, path) = init_repo_with_files(&[("f.txt", "x")]);
        let repo = open(&path);
        let fake_oid = ObjectId::null(gix::hash::Kind::Sha1);
        let err = get_commit_message(&repo, fake_oid).unwrap_err();
        assert!(matches!(err, GitOpsError::Gix(_)));
    }
}
