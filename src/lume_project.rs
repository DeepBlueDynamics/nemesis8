//! Project-scoped Lume index isolation, cross-process index locking,
//! `.lumeignore` wiring, and `.gitignore` consent / `.git/info/exclude` masking.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_FALLBACK_ROOT: &str = "/opt/nemesis8/lume/projects";
const LUMEIGNORE_HEADER: &str = "# nemesis8: index project session transcripts in .nemesis8/sessions";
const LUMEIGNORE_RULES: [&str; 4] = [
    "!/.nemesis8/",
    ".nemesis8/*",
    "!/.nemesis8/sessions/",
    ".lume-index/",
];
const GITIGNORE_HEADER: &str = "# nemesis8 local Lume index & session transcripts";
const LOCK_STALE_AFTER: Duration = Duration::from_secs(120);
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Resolved Lume paths for a container's project workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLumePaths {
    pub workspace: PathBuf,
    pub serve_cwd: PathBuf,
    pub index_db: PathBuf,
    pub lock_file: PathBuf,
}

/// Prepare per-project `.nemesis8` Lume directories, `.lumeignore`, and local
/// `.git/info/exclude` masking for `container_workspace`. Falls back to an
/// isolated per-workspace directory under `/opt/nemesis8/lume/projects/<slug>-<hash>`
/// if `<workspace>/.nemesis8` is not writable.
pub fn prepare_workspace_lume(container_workspace: &str) -> WorkspaceLumePaths {
    prepare_workspace_lume_with_fallback(container_workspace, Path::new(DEFAULT_FALLBACK_ROOT))
}

fn prepare_workspace_lume_with_fallback(
    container_workspace: &str,
    fallback_root: &Path,
) -> WorkspaceLumePaths {
    let ws = PathBuf::from(container_workspace);
    if ensure_writable_project_dirs(&ws) {
        let serve_cwd = crate::session_export::project_local_dir(&ws);
        let index_db = serve_cwd.join(".lume-index");
        let lock_file = crate::session_export::project_state_dir(&ws).join("lume-index.lock");
        let _ = ensure_lumeignore(&ws);
        ensure_git_info_exclude_quiet(&ws);
        return WorkspaceLumePaths {
            workspace: ws,
            serve_cwd,
            index_db,
            lock_file,
        };
    }

    let serve_cwd = isolated_fallback_dir(fallback_root, container_workspace);
    let _ = std::fs::create_dir_all(&serve_cwd);
    let index_db = serve_cwd.join(".lume-index");
    let lock_file = serve_cwd.join("lume-index.lock");
    WorkspaceLumePaths {
        workspace: ws,
        serve_cwd,
        index_db,
        lock_file,
    }
}

fn ensure_writable_project_dirs(ws: &Path) -> bool {
    let sessions = crate::session_export::project_sessions_dir(ws);
    let state = crate::session_export::project_state_dir(ws);
    if std::fs::create_dir_all(&sessions).is_err() || std::fs::create_dir_all(&state).is_err() {
        return false;
    }
    // Probe actual writeability so existing dirs on a `:ro` mount still trigger fallback.
    let probe = state.join(".writable-probe");
    match OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn isolated_fallback_dir(fallback_root: &Path, workspace: &str) -> PathBuf {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in workspace.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() { "workspace" } else { trimmed };
    let hash = fnv1a_64(workspace.as_bytes());
    fallback_root.join(format!("{base}-{hash:016x}"))
}

fn ensure_lumeignore(workspace: &Path) -> std::io::Result<()> {
    let path = workspace.join(".lumeignore");
    append_missing_lines(&path, Some(LUMEIGNORE_HEADER), &LUMEIGNORE_RULES)
}

#[derive(Debug)]
struct GitContext {
    toplevel: PathBuf,
    canon_workspace: PathBuf,
    canon_toplevel: PathBuf,
    exclude_path: PathBuf,
    rel_prefix: String,
    lumeignore_tracked: bool,
}

fn resolve_git_context(workspace: &Path) -> Option<GitContext> {
    let top_out = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !top_out.status.success() {
        return None;
    }
    let top_str = String::from_utf8_lossy(&top_out.stdout).trim().to_string();
    if top_str.is_empty() {
        return None;
    }
    let toplevel = PathBuf::from(top_str);

    let excl_out = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !excl_out.status.success() {
        return None;
    }
    let excl_str = String::from_utf8_lossy(&excl_out.stdout).trim().to_string();
    if excl_str.is_empty() {
        return None;
    }
    let excl_raw = PathBuf::from(excl_str);
    let exclude_path = if excl_raw.is_relative() {
        workspace.join(excl_raw)
    } else {
        excl_raw
    };

    let canon_workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let canon_toplevel = std::fs::canonicalize(&toplevel).unwrap_or_else(|_| toplevel.clone());
    let rel_prefix = match canon_workspace.strip_prefix(&canon_toplevel) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            let joined: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            if joined.is_empty() {
                String::new()
            } else {
                format!("{}/", joined.join("/"))
            }
        }
        Ok(_) => String::new(),
        Err(_) => return None,
    };

    let lumeignore_tracked = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["ls-files", "--error-unmatch", ".lumeignore"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    Some(GitContext {
        toplevel,
        canon_workspace,
        canon_toplevel,
        exclude_path,
        rel_prefix,
        lumeignore_tracked,
    })
}

fn gitignore_matches_entry(path: &Path, rel_prefix: &str, name: &str, check_unprefixed: bool) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut candidates = vec![
        format!("{rel_prefix}{name}"),
        format!("{rel_prefix}{name}/"),
        format!("/{rel_prefix}{name}"),
        format!("/{rel_prefix}{name}/"),
        format!("{rel_prefix}{name}/**"),
        format!("/{rel_prefix}{name}/**"),
    ];
    if check_unprefixed && !rel_prefix.is_empty() {
        candidates.push(name.to_string());
        candidates.push(format!("{name}/"));
        candidates.push(format!("{name}/**"));
    }
    content.lines().any(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && candidates.iter().any(|c| c == trimmed)
    })
}

fn gitignore_has_target(ctx: &GitContext, workspace: &Path, name: &str) -> bool {
    if gitignore_matches_entry(&workspace.join(".gitignore"), "", name, true) {
        return true;
    }
    if ctx.canon_toplevel != ctx.canon_workspace {
        return gitignore_matches_entry(
            &ctx.toplevel.join(".gitignore"),
            &ctx.rel_prefix,
            name,
            true,
        );
    }
    false
}

fn append_missing_lines(path: &Path, header: Option<&str>, rules: &[&str]) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let existing_lines: Vec<&str> = existing.lines().map(str::trim).collect();
    let missing: Vec<&str> = rules
        .iter()
        .copied()
        .filter(|rule| {
            let alt_anchored = format!("/{rule}");
            !existing_lines
                .iter()
                .any(|line| *line == *rule || (!rule.starts_with('/') && *line == alt_anchored))
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let header_to_add = header.filter(|h| !existing_lines.contains(&h.trim()));

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if let Some(h) = header_to_add {
        out.push_str(h);
        out.push('\n');
    }
    for rule in missing {
        out.push_str(rule);
        out.push('\n');
    }
    std::fs::write(path, out)
}

fn mask_in_git_exclude(ctx: &GitContext, include_nemesis8: bool, include_lumeignore: bool) {
    let mut rules = Vec::new();
    let nemesis8_rule = format!("{}.nemesis8/", ctx.rel_prefix);
    let lumeignore_rule = format!("{}.lumeignore", ctx.rel_prefix);
    if include_nemesis8 {
        rules.push(nemesis8_rule.as_str());
    }
    if include_lumeignore {
        rules.push(lumeignore_rule.as_str());
    }
    if !rules.is_empty() {
        let _ = append_missing_lines(&ctx.exclude_path, None, &rules);
    }
}

/// Quietly hide `.nemesis8/` and untracked `.lumeignore` via `.git/info/exclude`
/// (unless already covered in `.gitignore`), without editing `.gitignore` or
/// recording `gitignore-choice`. Used in non-interactive / container launches.
pub fn ensure_git_info_exclude_quiet(workspace: &Path) {
    let Some(ctx) = resolve_git_context(workspace) else {
        return;
    };
    let need_nemesis8 = !gitignore_has_target(&ctx, workspace, ".nemesis8");
    let need_lumeignore = !ctx.lumeignore_tracked && !gitignore_has_target(&ctx, workspace, ".lumeignore");
    mask_in_git_exclude(&ctx, need_nemesis8, need_lumeignore);
}

fn gitignore_choice_path(workspace: &Path) -> PathBuf {
    crate::session_export::project_state_dir(workspace).join("gitignore-choice")
}

fn write_gitignore_choice(workspace: &Path, choice: &str) {
    let state_dir = crate::session_export::project_state_dir(workspace);
    if std::fs::create_dir_all(&state_dir).is_ok() {
        let _ = std::fs::write(gitignore_choice_path(workspace), format!("{choice}\n"));
    }
}

/// Ask interactive TTY callers once before editing `<workspace>/.gitignore`,
/// falling back to `.git/info/exclude` when declined or non-interactive.
pub fn ensure_project_gitignore_consent_interactive<F>(workspace: &Path, confirm_fn: F)
where
    F: FnOnce(&Path) -> Option<bool>,
{
    let Some(ctx) = resolve_git_context(workspace) else {
        return;
    };

    let nemesis8_in_gitignore = gitignore_has_target(&ctx, workspace, ".nemesis8");
    let lumeignore_in_gitignore = gitignore_has_target(&ctx, workspace, ".lumeignore");
    let need_lumeignore = !ctx.lumeignore_tracked && !lumeignore_in_gitignore;

    if nemesis8_in_gitignore {
        if need_lumeignore {
            mask_in_git_exclude(&ctx, false, true);
        }
        return;
    }

    if let Ok(saved) = std::fs::read_to_string(gitignore_choice_path(workspace)) {
        match saved.trim() {
            "accepted" => return,
            "declined" => {
                mask_in_git_exclude(&ctx, true, need_lumeignore);
                return;
            }
            _ => {}
        }
    }

    match confirm_fn(workspace) {
        Some(true) => {
            let mut rules = vec![".nemesis8/"];
            if need_lumeignore {
                rules.push(".lumeignore");
            }
            let _ = append_missing_lines(&workspace.join(".gitignore"), Some(GITIGNORE_HEADER), &rules);
            write_gitignore_choice(workspace, "accepted");
        }
        Some(false) => {
            mask_in_git_exclude(&ctx, true, need_lumeignore);
            write_gitignore_choice(workspace, "declined");
        }
        None => {
            mask_in_git_exclude(&ctx, true, need_lumeignore);
        }
    }
}

struct IndexLockGuard {
    path: PathBuf,
}

impl Drop for IndexLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_lock_stale(lock_path: &Path, stale_after: Duration) -> bool {
    if let Ok(text) = std::fs::read_to_string(lock_path) {
        if let Some(ts_secs) = text.lines().nth(1).and_then(|l| l.trim().parse::<u64>().ok()) {
            return current_unix_secs().saturating_sub(ts_secs) >= stale_after.as_secs();
        }
    }
    std::fs::metadata(lock_path)
        .and_then(|m| m.modified())
        .and_then(|m| m.elapsed().map_err(std::io::Error::other))
        .is_ok_and(|elapsed| elapsed >= stale_after)
}

fn acquire_index_lock_with(
    lock_path: &Path,
    stale_after: Duration,
    wait_timeout: Duration,
    poll_interval: Duration,
) -> std::io::Result<IndexLockGuard> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let deadline = Instant::now() + wait_timeout;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(lock_path) {
            Ok(mut file) => {
                let payload = format!("{}\n{}\n", std::process::id(), current_unix_secs());
                let _ = file.write_all(payload.as_bytes());
                let _ = file.sync_data();
                return Ok(IndexLockGuard {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_lock_stale(lock_path, stale_after) {
                    let _ = std::fs::remove_file(lock_path);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out waiting for lume index lock {}", lock_path.display()),
                    ));
                }
                std::thread::sleep(poll_interval);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Acquire `paths.lock_file` and execute `<lume_bin> index --db <index_db> <workspace>`
/// with `current_dir = paths.serve_cwd`, null stdin/stdout, and the given stderr.
pub fn run_locked_lume_index(
    lume_bin: &str,
    paths: &WorkspaceLumePaths,
    stderr: Stdio,
) -> std::io::Result<ExitStatus> {
    std::fs::create_dir_all(&paths.serve_cwd)?;
    let _guard = acquire_index_lock_with(
        &paths.lock_file,
        LOCK_STALE_AFTER,
        LOCK_WAIT_TIMEOUT,
        LOCK_POLL_INTERVAL,
    )?;
    Command::new(lume_bin)
        .args(["index", "--db"])
        .arg(&paths.index_db)
        .arg(&paths.workspace)
        .current_dir(&paths.serve_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .status()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git invocation");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git_repo(dir: &Path) {
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
    }

    #[test]
    fn prepare_workspace_lume_sets_up_dirs_lumeignore_and_quiet_exclude() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        init_git_repo(&ws);
        std::fs::write(ws.join(".lumeignore"), "custom_ignored/\n").unwrap();

        let paths = prepare_workspace_lume_with_fallback(
            ws.to_str().unwrap(),
            &tmp.path().join("fallback"),
        );
        assert_eq!(paths.workspace, ws);
        assert_eq!(paths.serve_cwd, ws.join(".nemesis8"));
        assert_eq!(paths.index_db, ws.join(".nemesis8/.lume-index"));
        assert_eq!(paths.lock_file, ws.join(".nemesis8/state/lume-index.lock"));
        assert!(ws.join(".nemesis8/sessions").is_dir());
        assert!(ws.join(".nemesis8/state").is_dir());

        let lumeignore = std::fs::read_to_string(ws.join(".lumeignore")).unwrap();
        assert!(lumeignore.contains("custom_ignored/"));
        for rule in LUMEIGNORE_RULES {
            assert!(lumeignore.lines().any(|l| l.trim() == rule), "missing {rule} in {lumeignore}");
        }

        // Calling a second time keeps .lumeignore exact (idempotent).
        let _ = prepare_workspace_lume_with_fallback(
            ws.to_str().unwrap(),
            &tmp.path().join("fallback"),
        );
        assert_eq!(std::fs::read_to_string(ws.join(".lumeignore")).unwrap(), lumeignore);

        // .git/info/exclude hides both .nemesis8/ and untracked .lumeignore quietly; gitignore untouched.
        let excl = std::fs::read_to_string(ws.join(".git/info/exclude")).unwrap();
        assert!(excl.contains(".nemesis8/\n"));
        assert!(excl.contains(".lumeignore\n"));
        assert!(!ws.join(".gitignore").exists());
        assert!(!ws.join(".nemesis8/state/gitignore-choice").exists());
    }

    #[test]
    fn prepare_workspace_lume_falls_back_to_isolated_per_workspace_dir_when_unwritable() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_blocker = tmp.path().join("ro-file");
        let ws_blocker_2 = tmp.path().join("ro-file-2");
        std::fs::write(&ws_blocker, "not a dir").unwrap();
        std::fs::write(&ws_blocker_2, "not a dir").unwrap();

        let fallback_root = tmp.path().join("projects");
        let p1 = prepare_workspace_lume_with_fallback(ws_blocker.to_str().unwrap(), &fallback_root);
        let p2 = prepare_workspace_lume_with_fallback(ws_blocker_2.to_str().unwrap(), &fallback_root);
        assert!(p1.serve_cwd.starts_with(&fallback_root));
        assert!(p2.serve_cwd.starts_with(&fallback_root));
        assert_ne!(p1.serve_cwd, p2.serve_cwd);
        assert_eq!(p1.index_db, p1.serve_cwd.join(".lume-index"));
        assert!(p1.serve_cwd.is_dir());
    }

    #[test]
    fn gitignore_consent_accepted_declined_and_none_behavior() {
        // 1. User approves (Some(true)) -> updates .gitignore, saves "accepted", doesn't re-ask.
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo1");
        std::fs::create_dir_all(&ws).unwrap();
        init_git_repo(&ws);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        ensure_project_gitignore_consent_interactive(&ws, |_| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            Some(true)
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let gi = std::fs::read_to_string(ws.join(".gitignore")).unwrap();
        assert!(gi.contains(".nemesis8/"));
        assert!(gi.contains(".lumeignore"));
        assert_eq!(
            std::fs::read_to_string(ws.join(".nemesis8/state/gitignore-choice"))
                .unwrap()
                .trim(),
            "accepted"
        );
        ensure_project_gitignore_consent_interactive(&ws, |_| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            Some(false)
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. User declines (Some(false)) -> writes .git/info/exclude, saves "declined", doesn't re-ask.
        let ws2 = tmp.path().join("repo2");
        std::fs::create_dir_all(&ws2).unwrap();
        init_git_repo(&ws2);
        let calls2 = Arc::new(AtomicUsize::new(0));
        let calls2_c = Arc::clone(&calls2);
        ensure_project_gitignore_consent_interactive(&ws2, |_| {
            calls2_c.fetch_add(1, Ordering::SeqCst);
            Some(false)
        });
        assert_eq!(calls2.load(Ordering::SeqCst), 1);
        assert!(!ws2.join(".gitignore").exists());
        let excl2 = std::fs::read_to_string(ws2.join(".git/info/exclude")).unwrap();
        assert!(excl2.contains(".nemesis8/"));
        assert!(excl2.contains(".lumeignore"));
        assert_eq!(
            std::fs::read_to_string(ws2.join(".nemesis8/state/gitignore-choice"))
                .unwrap()
                .trim(),
            "declined"
        );
        ensure_project_gitignore_consent_interactive(&ws2, |_| {
            calls2_c.fetch_add(1, Ordering::SeqCst);
            Some(true)
        });
        assert_eq!(calls2.load(Ordering::SeqCst), 1);

        // 3. Non-interactive (None) -> masks via .git/info/exclude WITHOUT saving gitignore-choice,
        //    so a subsequent interactive launch asks once.
        let ws3 = tmp.path().join("repo3");
        std::fs::create_dir_all(&ws3).unwrap();
        init_git_repo(&ws3);
        ensure_project_gitignore_consent_interactive(&ws3, |_| None);
        assert!(!ws3.join(".gitignore").exists());
        assert!(!ws3.join(".nemesis8/state/gitignore-choice").exists());
        assert!(std::fs::read_to_string(ws3.join(".git/info/exclude"))
            .unwrap()
            .contains(".nemesis8/"));
        let calls3 = Arc::new(AtomicUsize::new(0));
        let calls3_c = Arc::clone(&calls3);
        ensure_project_gitignore_consent_interactive(&ws3, |_| {
            calls3_c.fetch_add(1, Ordering::SeqCst);
            Some(true)
        });
        assert_eq!(calls3.load(Ordering::SeqCst), 1);
        assert!(std::fs::read_to_string(ws3.join(".gitignore"))
            .unwrap()
            .contains(".nemesis8/"));
    }

    #[test]
    fn gitignore_already_present_skips_prompt_and_respects_tracked_lumeignore() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("repo_existing");
        std::fs::create_dir_all(&ws).unwrap();
        init_git_repo(&ws);
        std::fs::write(ws.join(".gitignore"), "/.nemesis8/\n").unwrap();
        std::fs::write(ws.join(".lumeignore"), "!/.nemesis8/\n").unwrap();
        git(&ws, &["add", ".lumeignore"]);

        // Ensure .git/info/exclude doesn't mask the decision (even if something were in exclude,
        // inspect .gitignore directly; also tracked .lumeignore must NOT be added to exclude).
        let prompted = Arc::new(AtomicUsize::new(0));
        let prompted_c = Arc::clone(&prompted);
        ensure_project_gitignore_consent_interactive(&ws, |_| {
            prompted_c.fetch_add(1, Ordering::SeqCst);
            Some(false)
        });
        assert_eq!(prompted.load(Ordering::SeqCst), 0);
        let excl = std::fs::read_to_string(ws.join(".git/info/exclude")).unwrap_or_default();
        assert!(!excl.contains(".lumeignore"));
    }

    #[test]
    fn monorepo_subdir_and_worktree_prefix_git_info_exclude() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("monorepo");
        let sub = root.join("packages/app");
        std::fs::create_dir_all(&sub).unwrap();
        init_git_repo(&root);
        std::fs::write(root.join("README.md"), "hi\n").unwrap();
        git(&root, &["add", "README.md"]);
        git(&root, &["commit", "-q", "-m", "init"]);

        ensure_project_gitignore_consent_interactive(&sub, |_| None);
        let excl = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert!(excl.contains("packages/app/.nemesis8/"));
        assert!(excl.contains("packages/app/.lumeignore"));

        // Linked worktree resolves its own info/exclude path.
        let wt = tmp.path().join("wt-branch");
        git(&root, &["worktree", "add", "-q", "-b", "wt1", wt.to_str().unwrap()]);
        let _ = std::fs::remove_file(root.join(".git/info/exclude"));
        ensure_git_info_exclude_quiet(&wt);
        let st = Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["status", "--short"])
            .output()
            .unwrap();
        // No untracked clutter once files are added under .nemesis8/
        std::fs::create_dir_all(wt.join(".nemesis8/sessions")).unwrap();
        std::fs::write(wt.join(".nemesis8/sessions/a.md"), "session").unwrap();
        std::fs::write(wt.join(".lumeignore"), "!/.nemesis8/\n").unwrap();
        ensure_git_info_exclude_quiet(&wt);
        let st2 = Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["status", "--short"])
            .output()
            .unwrap();
        assert!(st.status.success());
        assert_eq!(String::from_utf8_lossy(&st2.stdout).trim(), "");
    }

    #[test]
    fn index_lock_blocks_contenders_times_out_and_evicts_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("state/lume-index.lock");

        let guard = acquire_index_lock_with(
            &lock_path,
            Duration::from_secs(120),
            Duration::from_secs(2),
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(lock_path.exists());

        // Contender times out while lock is active and fresh.
        let err = acquire_index_lock_with(
            &lock_path,
            Duration::from_secs(120),
            Duration::from_millis(40),
            Duration::from_millis(10),
        )
        .err()
        .expect("fresh lock must block contender");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        drop(guard);
        assert!(!lock_path.exists());

        // Stale lock file (old unix ts) is evicted cleanly.
        std::fs::write(&lock_path, "999999\n1000\n").unwrap();
        let guard2 = acquire_index_lock_with(
            &lock_path,
            Duration::from_secs(120),
            Duration::from_millis(500),
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(lock_path.exists());
        drop(guard2);
    }

    #[cfg(unix)]
    #[test]
    fn run_locked_lume_index_sets_cwd_args_and_releases_lock() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        let paths = prepare_workspace_lume_with_fallback(
            ws.to_str().unwrap(),
            &tmp.path().join("fallback"),
        );

        let record = tmp.path().join("run.log");
        let script = tmp.path().join("fake-lume.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\npwd > \"{}\"\necho \"$*\" >> \"{}\"\n",
                record.display(),
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let status =
            run_locked_lume_index(script.to_str().unwrap(), &paths, Stdio::null()).unwrap();
        assert!(status.success());
        assert!(!paths.lock_file.exists());

        let log = std::fs::read_to_string(&record).unwrap();
        let mut lines = log.lines();
        let recorded_cwd = PathBuf::from(lines.next().unwrap());
        assert_eq!(
            std::fs::canonicalize(&recorded_cwd).unwrap(),
            std::fs::canonicalize(&paths.serve_cwd).unwrap()
        );
        let args = lines.next().unwrap();
        assert_eq!(
            args,
            format!("index --db {} {}", paths.index_db.display(), paths.workspace.display())
        );
    }

    #[test]
    fn end_to_end_two_projects_lume_serve_hot_reload_and_clean_git_status() {
        let lume_bin = "/usr/local/bin/lume";
        if !Path::new(lume_bin).is_file() {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let alpha = tmp.path().join("alpha");
        let sailfish = tmp.path().join("sailfish");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&sailfish).unwrap();
        init_git_repo(&alpha);
        init_git_repo(&sailfish);

        std::fs::write(
            alpha.join("ARCHITECTURE.md"),
            "# Alpha Core\n\nAlpha project architecture documents the hyperdrivescheduler subsystem and distributed quorum engine across cluster nodes.\n",
        )
        .unwrap();
        git(&alpha, &["add", "ARCHITECTURE.md"]);
        git(&alpha, &["commit", "-q", "-m", "init alpha"]);

        std::fs::write(
            sailfish.join("SAILFISH.md"),
            "# Sailfish Spec\n\nSailfish marine navigation protocol and NMEA transponder telemetry specification for offshore vessels.\n",
        )
        .unwrap();
        git(&sailfish, &["add", "SAILFISH.md"]);
        git(&sailfish, &["commit", "-q", "-m", "init sailfish"]);

        // Alpha accepts .gitignore edit; commit .gitignore so git status must stay clean.
        ensure_project_gitignore_consent_interactive(&alpha, |_| Some(true));
        git(&alpha, &["add", ".gitignore"]);
        git(&alpha, &["commit", "-q", "-m", "ignore .nemesis8"]);

        // Sailfish declines .gitignore edit -> uses .git/info/exclude.
        ensure_project_gitignore_consent_interactive(&sailfish, |_| Some(false));

        let alpha_paths = prepare_workspace_lume_with_fallback(
            alpha.to_str().unwrap(),
            &tmp.path().join("fallback"),
        );
        let sailfish_paths = prepare_workspace_lume_with_fallback(
            sailfish.to_str().unwrap(),
            &tmp.path().join("fallback"),
        );

        // Export a Codex session in alpha (with a secret + subsequent compaction truncation).
        let codex_jsonl = tmp.path().join("alpha-rollout.jsonl");
        let line1 = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "can you search your own history with lume pangolin_early_turn sk-1234567890abcdefghijklmnop?"}]
            }
        });
        let line2 = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "## Summary\n\npangolin_reply_token"}]
            }
        });
        std::fs::write(&codex_jsonl, format!("{line1}\n{line2}\n")).unwrap();
        assert!(
            crate::session_export::sync_active_session(
                &alpha,
                "codex",
                "019c7d80-f629-7452-b38c-ac4ab228d44d",
                Some(&codex_jsonl),
                None,
            )
            .unwrap()
        );
        // Simulate compaction rewriting the source file: earlier turns must stay preserved!
        std::fs::write(
            &codex_jsonl,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"post_compaction_capybara_turn"}]}}"#,
        )
        .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&codex_jsonl).unwrap();
            writeln!(f).unwrap();
        }
        assert!(
            crate::session_export::sync_active_session(
                &alpha,
                "codex",
                "019c7d80-f629-7452-b38c-ac4ab228d44d",
                Some(&codex_jsonl),
                None,
            )
            .unwrap()
        );

        // Export a Sailfish OpenCode 2.x session.
        let sf_jsonl = tmp.path().join("sf.jsonl");
        std::fs::write(&sf_jsonl, "{\"role\":\"user\",\"content\":\"sailfishalbatrossmariner\"}\n").unwrap();
        assert!(
            crate::session_export::sync_active_session(
                &sailfish,
                "grok",
                "sf-session-0001",
                Some(&sf_jsonl),
                None,
            )
            .unwrap()
        );

        // Index alpha FIRST, then sailfish SECOND — proving sailfish never clobbers alpha!
        assert!(run_locked_lume_index(lume_bin, &alpha_paths, Stdio::null()).unwrap().success());
        let init_index_sec = current_unix_secs();
        assert!(run_locked_lume_index(lume_bin, &sailfish_paths, Stdio::null()).unwrap().success());

        // Pick an ephemeral free localhost port and launch real `lume serve` in alpha/.nemesis8.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let server = Command::new(lume_bin)
            .args(["serve", "-p", &port.to_string()])
            .current_dir(&alpha_paths.serve_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn lume serve");

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut server_guard = KillOnDrop(server);

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let health_url = format!("http://127.0.0.1:{port}/health");
        let mut up = false;
        for _ in 0..50 {
            if client.get(&health_url).send().is_ok_and(|r| r.status().is_success()) {
                up = true;
                break;
            }
            if server_guard.0.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(up, "lume serve failed to become healthy on port {port}");

        let mcp_search = |query: &str| -> String {
            let resp = client
                .post(format!("http://127.0.0.1:{port}/mcp"))
                .header("Accept", "application/json, text/event-stream")
                .json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "lume_search",
                        "arguments": { "query": query }
                    }
                }))
                .send()
                .expect("mcp lume_search request");
            assert!(resp.status().is_success());
            resp.text().unwrap()
        };

        // 1. Alpha finds its own architecture doc AND pre/post-compaction session turns (without `db` arg!).
        let hit_doc = mcp_search("hyperdrivescheduler");
        assert!(!hit_doc.contains("No hits found"), "expected alpha doc hit: {hit_doc}");
        let hit_pre = mcp_search("pangolin_early_turn");
        assert!(!hit_pre.contains("No hits found"), "expected pre-compaction turn hit: {hit_pre}");
        assert!(!hit_pre.contains("sk-1234567890abcdefghijklmnop"), "secret leaked: {hit_pre}");
        let hit_heading = mcp_search("pangolin_reply_token");
        assert!(!hit_heading.contains("No hits found"), "embedded ## heading turn must not drop: {hit_heading}");
        let hit_post = mcp_search("post_compaction_capybara_turn");
        assert!(!hit_post.contains("No hits found"), "expected post-compaction turn hit: {hit_post}");

        // 2. Sailfish docs & sessions NEVER appear in Alpha's Lume index.
        let miss_sf_doc = mcp_search("NMEA transponder");
        assert!(miss_sf_doc.contains("No hits found"), "sailfish doc leaked into alpha: {miss_sf_doc}");
        let miss_sf_sess = mcp_search("sailfishalbatrossmariner");
        assert!(miss_sf_sess.contains("No hits found"), "sailfish session leaked into alpha: {miss_sf_sess}");

        // 3. Live append + re-index hot-reloads immediately without restarting `lume serve`.
        // Lume 0.15.3 compares file mtimes at 1-second (`unix_secs`) granularity, so step
        // into a strictly newer second before writing the appended turn.
        while current_unix_secs() <= init_index_sec {
            std::thread::sleep(Duration::from_millis(50));
        }
        {
            let mut f = OpenOptions::new().append(true).open(&codex_jsonl).unwrap();
            writeln!(
                f,
                r#"{{"type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"hot_reload_axolotl_phrase"}}]}}}}"#
            )
            .unwrap();
        }
        assert!(
            crate::session_export::sync_active_session(
                &alpha,
                "codex",
                "019c7d80-f629-7452-b38c-ac4ab228d44d",
                Some(&codex_jsonl),
                None,
            )
            .unwrap()
        );
        assert!(run_locked_lume_index(lume_bin, &alpha_paths, Stdio::null()).unwrap().success());
        let hit_live = mcp_search("hot_reload_axolotl_phrase");
        assert!(!hit_live.contains("No hits found"), "expected immediate hot-reload hit: {hit_live}");

        // 4. Zero `.n8` directory in either project, and `git status --short` is 100% empty in both!
        assert!(!alpha.join(".n8").exists());
        assert!(!sailfish.join(".n8").exists());
        for repo in [&alpha, &sailfish] {
            let st = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["status", "--short"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&st.stdout).trim(),
                "",
                "git status not clean in {}: {}",
                repo.display(),
                String::from_utf8_lossy(&st.stdout)
            );
        }
    }
}
