//! Shared helpers for the local git-capture hook handlers.
//!
//! The managed git hooks (`post-commit`, `pre-push`, `post-checkout`,
//! `post-merge`) all dispatch into this module. Every helper is **fail-open**:
//! any error, timeout, missing scope, or absent credential results in a quiet
//! no-op rather than a propagated error. Git must never be blocked or slowed by
//! capture, so all git subprocesses run with `GIT_OPTIONAL_LOCKS=0`, a
//! sub-second timeout, and discarded stderr (mirroring
//! `domains/session.rs::git_commits_after_index`). The hook scripts background
//! the whole invocation, so wall-clock here only bounds a detached process.

use mcp_client::CaptureVcsLocalEventParams;
use mcp_session::checkout_identity::{validate_checkout_binding, RepositoryRemoteIdentity};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

/// Per-call git timeout. Sub-second so a slow/locked repo can never keep the
/// detached capture process alive for long.
const GIT_TIMEOUT: Duration = Duration::from_millis(800);

/// Session-hint freshness window. A hint deposited by the Claude Bash
/// PostToolUse handler is only applied to a capture if it was written within
/// this many seconds, so stale tags from old sessions never attach.
const SESSION_HINT_TTL_SECS: i64 = 120;

/// Canonical event-type strings sent to the backend.
pub const EVENT_COMMIT: &str = "commit.local";
pub const EVENT_PUSH: &str = "push.local";
pub const EVENT_CHECKOUT: &str = "branch.checkout";
pub const EVENT_MERGE: &str = "merge.local";

/// Run a git subcommand under `root`, returning raw stdout on success.
///
/// Fail-open: timeout, spawn failure, or non-zero exit all yield `None`.
pub async fn run_git(root: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let output = tokio::time::timeout(
        timeout,
        Command::from(mcp_types::git::command())
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;

    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Run a git subcommand and return the trimmed single-line stdout.
async fn run_git_line(root: &str, args: &[&str]) -> Option<String> {
    run_git(root, args, GIT_TIMEOUT)
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve the repository root (worktree top level) for the process cwd.
pub async fn repo_root() -> Option<String> {
    let cwd = std::env::current_dir().ok()?.to_string_lossy().to_string();
    repo_root_from(&cwd).await
}

/// Resolve the repository root for an explicit working directory.
pub async fn repo_root_from(cwd: &str) -> Option<String> {
    run_git_line(cwd, &["rev-parse", "--show-toplevel"]).await
}

/// The current branch, or `None` for a detached HEAD.
pub async fn current_branch(root: &str) -> Option<String> {
    run_git_line(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .filter(|b| b != "HEAD")
}

/// The most of a `HEAD` file or a worktree's `.git` pointer that is read.
/// Git writes either in well under a hundred bytes; a larger one is no
/// git's, and is not read at all.
const GIT_POINTER_MAX_BYTES: u64 = 4096;

/// The longest branch name a hook sends.
const BRANCH_NAME_MAX_BYTES: usize = 200;

/// The branch checked out at `cwd` or the nearest folder above it, read from
/// its `HEAD` file without running git: the hooks that send it run on every
/// turn and before tool calls. A worktree's `.git` file is followed. `None`
/// outside a repository, for a detached HEAD, and for a name that is not one
/// clean name of at most 200 bytes. Only a `HEAD` and a `.git` pointer are
/// read, each only when it is a regular file of at most 4 KiB (never a FIFO,
/// a device or a large file), never a file of the work.
pub fn branch_at(cwd: &str) -> Option<String> {
    if cwd.trim().is_empty() {
        return None;
    }
    let mut dir = Some(std::path::Path::new(cwd));
    for _ in 0..64 {
        let here = dir?;
        let dot_git = here.join(".git");
        let head = if dot_git.is_dir() {
            dot_git.join("HEAD")
        } else if dot_git.is_file() {
            let pointer = read_git_pointer(&dot_git)?;
            let git_dir = std::path::Path::new(pointer.trim().strip_prefix("gitdir:")?.trim());
            if git_dir.is_absolute() {
                git_dir.join("HEAD")
            } else {
                here.join(git_dir).join("HEAD")
            }
        } else {
            dir = here.parent();
            continue;
        };
        let head = read_git_pointer(&head)?;
        let name = head.trim().strip_prefix("ref:")?.trim();
        let name = name.strip_prefix("refs/heads/").unwrap_or(name);
        return super::common::one_name(name, BRANCH_NAME_MAX_BYTES).map(str::to_string);
    }
    None
}

/// The branch a hook names for the Agent Hub: [`branch_at`], unless Git
/// capture is off for `cwd` (`CONTEXTSTREAM_GIT_CAPTURE=off`,
/// `git_capture.enabled: false` in the nearest `.contextstream/config.json`,
/// or `CONTEXTSTREAM_GIT_CAPTURE_DEFAULT=false`), the switch for branch names
/// leaving the machine.
pub fn branch_to_send(cwd: &str) -> Option<String> {
    let branch = branch_at(cwd)?;
    (!capture_disabled(cwd)).then_some(branch)
}

/// A `HEAD` or `.git` pointer's text, when it is a regular file of at most
/// [`GIT_POINTER_MAX_BYTES`] in UTF-8. A FIFO, a device or a larger file is
/// never read; on Unix it is opened without waiting, and checked again once
/// open, so one swapped in meanwhile is not read either.
fn read_git_pointer(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let bounded = |meta: &std::fs::Metadata| meta.is_file() && meta.len() <= GIT_POINTER_MAX_BYTES;
    if !bounded(&std::fs::metadata(path).ok()?) {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    if !bounded(&file.metadata().ok()?) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(GIT_POINTER_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > GIT_POINTER_MAX_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Resolve git hook positional arguments forwarded by the managed hook script.
///
/// `main.rs` joins the trailing CLI args of `contextstream-mcp hook <name>` into
/// `CONTEXTSTREAM_HOOK_ARGS` (Unit-Separator delimited) before dispatch. Git
/// argv values (shas, refs, flags, remote URLs) never contain the separator.
pub fn hook_args() -> Vec<String> {
    std::env::var("CONTEXTSTREAM_HOOK_ARGS")
        .ok()
        .filter(|raw| !raw.is_empty())
        .map(|raw| raw.split('\u{1f}').map(str::to_string).collect())
        .unwrap_or_default()
}

/// Read raw (non-JSON) stdin, used by the pre-push handler for the ref list.
pub fn read_stdin_raw() -> String {
    use std::io::Read;
    let mut buf = String::new();
    let _ = std::io::stdin().lock().read_to_string(&mut buf);
    buf
}

// ============================================================================
// Disable / per-repo policy (step 6)
// ============================================================================

fn env_truthy(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "no" | "disabled" => Some(false),
        "on" | "1" | "true" | "yes" | "enabled" => Some(true),
        _ => None,
    }
}

/// Read the nearest `git_capture` config object by walking up from `root`.
fn nearest_git_capture(root: &str) -> Option<serde_json::Value> {
    let mut dir = PathBuf::from(root);
    loop {
        let cfg = dir.join(".contextstream").join("config.json");
        if let Ok(content) = std::fs::read_to_string(&cfg) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(git_capture) = json.get("git_capture") {
                    return Some(git_capture.clone());
                }
            }
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Whether git capture is disabled for `root`.
///
/// Resolution order (first match wins):
///   1. `CONTEXTSTREAM_GIT_CAPTURE` env kill-switch (`off` disables, `on` forces on)
///   2. nearest `.contextstream/config.json` -> `git_capture.enabled`
///   3. global default ([`crate::config::git_capture_default_enabled`])
///
/// Handlers call this at runtime so toggling capture off stops new events even
/// when the hook scripts remain on disk.
pub fn capture_disabled(root: &str) -> bool {
    if let Ok(raw) = std::env::var("CONTEXTSTREAM_GIT_CAPTURE") {
        if let Some(enabled) = env_truthy(&raw) {
            return !enabled;
        }
    }
    if let Some(enabled) = nearest_git_capture(root)
        .as_ref()
        .and_then(|gc| gc.get("enabled"))
        .and_then(|v| v.as_bool())
    {
        return !enabled;
    }
    !crate::config::git_capture_default_enabled()
}

/// Whether a specific operation (`commit`/`push`/`checkout`/`merge`) is allowed
/// by the per-repo events allow-list. Absent list => all operations allowed.
pub fn event_enabled(root: &str, event: &str) -> bool {
    match nearest_git_capture(root)
        .as_ref()
        .and_then(|gc| gc.get("events"))
        .and_then(|v| v.as_array())
    {
        Some(events) => events
            .iter()
            .filter_map(|e| e.as_str())
            .any(|e| e.eq_ignore_ascii_case(event)),
        None => true,
    }
}

/// Combined gate: capture is on for this repo AND this operation is allowed.
pub fn should_capture(root: &str, event: &str) -> bool {
    !capture_disabled(root) && event_enabled(root, event)
}

// ============================================================================
// Scope resolution (step 3)
// ============================================================================

/// Resolved checkout-bound workspace/project scope.
#[derive(Debug, Clone, Default)]
pub struct RepoScope {
    pub workspace_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
}

fn constrain_event_scope(
    params: &mut CaptureVcsLocalEventParams,
    workspace_id: Uuid,
    project_id: Option<Uuid>,
) {
    params.workspace_id = Some(workspace_id);
    params.project_id = project_id;
}

/// Resolve capture scope only from the checkout-bound local config. Environment
/// IDs may confirm that binding (enforced by `find_project_config`) but never
/// override it. `capture` performs the uncached API ownership check immediately
/// before dispatch and drops project attribution on mismatch.
pub fn resolve_scope(root: &str) -> RepoScope {
    let Some(config) = super::post_tool_use::find_project_config(root, root) else {
        return RepoScope::default();
    };

    RepoScope {
        workspace_id: Some(config.workspace_id),
        project_id: Some(config.project_id),
    }
}

// ============================================================================
// Session hints (step 5)
// ============================================================================

/// A short-TTL session tag deposited by the Claude Bash PostToolUse handler.
#[derive(Debug, Clone, Default)]
pub struct SessionHint {
    pub session_id: Option<String>,
    pub agent: Option<String>,
}

/// Stable per-repo filename for the session-hint sidecar.
fn repo_hash(root: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Path of the session-hint file for `root`, under
/// `~/.contextstream/git-session-hints/<repo_hash>.json`.
pub fn session_hint_path(root: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(
        home.join(".contextstream")
            .join("git-session-hints")
            .join(format!("{}.json", repo_hash(root))),
    )
}

/// Deposit a session hint for `root` (called from the Claude Bash handler).
pub fn write_session_hint(root: &str, session_id: Option<&str>, agent: Option<&str>) {
    let Some(path) = session_hint_path(root) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = serde_json::json!({
        "session_id": session_id,
        "agent": agent,
        "ts": chrono::Utc::now().to_rfc3339(),
    });
    let _ = std::fs::write(&path, payload.to_string());
}

/// Read a *fresh* session hint for `root`, or `None` when absent/stale.
pub fn recent_session_hint(root: &str) -> Option<SessionHint> {
    let path = session_hint_path(root)?;
    let content = std::fs::read_to_string(&path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;

    let ts = json
        .get("ts")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())?;
    let age = chrono::Utc::now()
        .signed_duration_since(ts.with_timezone(&chrono::Utc))
        .num_seconds();
    if !(0..=SESSION_HINT_TTL_SECS).contains(&age) {
        return None;
    }

    Some(SessionHint {
        session_id: json
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(String::from),
        agent: json.get("agent").and_then(|v| v.as_str()).map(String::from),
    })
}

// ============================================================================
// Commit collection (step 3) + dispatch
// ============================================================================

/// Parsed metadata for a single commit.
#[derive(Debug, Clone, Default)]
pub struct CommitInfo {
    pub sha: String,
    pub committed_at: Option<String>,
    pub message: Option<String>,
    pub branch: Option<String>,
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
    pub files_changed: Option<i64>,
}

/// Parse `git log -1` output (sha, ISO time, subject) joined by the Unit
/// Separator (`%x1f`). Author identity and full commit bodies are deliberately
/// never collected.
pub fn parse_commit_log(raw: &str) -> Option<CommitInfo> {
    let mut parts = raw.splitn(3, '\u{1f}');
    let sha = parts.next()?.trim().to_string();
    if sha.is_empty() {
        return None;
    }
    let mut next_field = || {
        parts
            .next()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    Some(CommitInfo {
        sha,
        committed_at: next_field(),
        message: next_field().map(|subject| super::common::scrub_credential_tokens(&subject)),
        ..Default::default()
    })
}

/// Sum additions/deletions/files for HEAD via `diff-tree --numstat`.
/// Binary files report `-` for adds/dels and are counted in `files` only.
fn parse_numstat(raw: &str) -> (i64, i64, i64) {
    let mut additions = 0i64;
    let mut deletions = 0i64;
    let mut files = 0i64;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut cols = line.split('\t');
        let adds = cols.next().unwrap_or("");
        let dels = cols.next().unwrap_or("");
        files += 1;
        if let Ok(n) = adds.parse::<i64>() {
            additions += n;
        }
        if let Ok(n) = dels.parse::<i64>() {
            deletions += n;
        }
    }
    (additions, deletions, files)
}

/// Collect privacy-bounded metadata for HEAD: sha, commit time, subject,
/// branch, and aggregate numstat totals.
pub async fn collect_commit_info(root: &str) -> Option<CommitInfo> {
    let raw = run_git(
        root,
        &["log", "-1", "--format=%H%x1f%cI%x1f%s"],
        GIT_TIMEOUT,
    )
    .await?;
    let mut info = parse_commit_log(&raw)?;
    info.branch = current_branch(root).await;
    if let Some(numstat) = run_git(
        root,
        &["diff-tree", "--no-commit-id", "--numstat", "-r", "HEAD"],
        GIT_TIMEOUT,
    )
    .await
    {
        let (additions, deletions, files) = parse_numstat(&numstat);
        info.additions = Some(additions);
        info.deletions = Some(deletions);
        info.files_changed = Some(files);
    }
    Some(info)
}

/// Resolve scope, fill in repo metadata + session hint, and POST the event.
///
/// Fail-open: a missing workspace, missing credentials, or a network error all
/// result in a quiet return. The managed git hook is the single source of truth
/// that creates events; the backend dedupes by commit sha so a later
/// Claude-Bash annotation collapses onto the same row.
pub async fn capture(root: &str, mut params: CaptureVcsLocalEventParams) {
    let scope = resolve_scope(root);
    let Some(workspace_id) = scope.workspace_id else {
        // No resolvable workspace — cannot attribute the event. Skip quietly.
        return;
    };

    // Incoming hook/environment scope may never override the checkout.
    constrain_event_scope(&mut params, workspace_id, scope.project_id);

    // Convert every machine-local and configured value into a validated,
    // portable identity before it can reach the HTTP client. The legacy
    // `repo_path` wire field intentionally carries an opaque checkout ID.
    let Some(config) = super::post_tool_use::find_project_config(root, root) else {
        return;
    };
    if config.workspace_id != workspace_id {
        return;
    }
    let Ok(binding) = validate_checkout_binding(root, Some(workspace_id), config.project_id) else {
        return;
    };
    params.repo_path = Some(binding.checkout_id.as_str().to_string());
    let pushed_remote = params
        .remote_url
        .as_deref()
        .and_then(|value| RepositoryRemoteIdentity::from_remote_url(value).ok());
    params.remote_url = pushed_remote
        .or(binding.repository_remote_identity)
        .map(|identity| identity.canonical_https_url());
    if let Some(hint) = recent_session_hint(root) {
        if params.session_id.is_none() {
            params.session_id = hint.session_id;
        }
        if params.agent.is_none() {
            params.agent = hint.agent;
        }
    }

    // Re-resolve immediately before sending. Managed git hooks are observers:
    // they never persist/rebind checkout scope. If ownership changed since the
    // initial resolution, drop project scope rather than misattribute metadata.
    let Some(config) = super::post_tool_use::find_project_config(root, root) else {
        return;
    };
    if config.workspace_id != workspace_id {
        return;
    }
    let client = super::post_tool_use::build_hook_client(&config);
    params.project_id = match client.get_project_fresh(config.project_id).await {
        Ok(project) if project.workspace_id == Some(workspace_id) => Some(config.project_id),
        _ => None,
    };
    let _ = client.capture_vcs_local_event(params).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_branch_is_read_from_head_in_a_checkout_a_worktree_and_a_subfolder() {
        let root = tempfile::tempdir().expect("a folder");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("web/src")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/fix/agent-hub\n").unwrap();
        assert_eq!(
            branch_at(repo.to_str().unwrap()).as_deref(),
            Some("fix/agent-hub")
        );
        assert_eq!(
            branch_at(repo.join("web/src").to_str().unwrap()).as_deref(),
            Some("fix/agent-hub")
        );

        let worktree = root.path().join("tree");
        let git_dir = repo.join(".git/worktrees/tree");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/agents/orchestrator/hub\n").unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        assert_eq!(
            branch_at(worktree.to_str().unwrap()).as_deref(),
            Some("refs/agents/orchestrator/hub")
        );

        std::fs::write(
            repo.join(".git/HEAD"),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
        )
        .unwrap();
        assert_eq!(
            branch_at(repo.to_str().unwrap()),
            None,
            "a detached HEAD has no branch"
        );
        assert_eq!(branch_at(""), None);
    }

    /// A checkout with `HEAD` reading `head` in its `.git` folder.
    fn repo_with_head(head: &[u8]) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("a folder");
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/HEAD"), head).unwrap();
        root
    }

    fn branch_in(root: &std::path::Path) -> Option<String> {
        branch_at(root.to_str().unwrap())
    }

    /// Cold look at 2457ccfb: `branch_at` runs on every prompt (and in the
    /// background poll of every tool call). A `HEAD` that is a FIFO kept
    /// `read_to_string` waiting for a writer for ever: Codex's and the named
    /// clients' prompt hooks have no deadline of their own, and the poll
    /// process never ended. A `HEAD` that is no regular file is not read.
    #[cfg(unix)]
    #[test]
    fn a_head_that_is_no_regular_file_is_not_read() {
        let root = tempfile::tempdir().expect("a folder");
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        let fifo = root.path().join(".git/HEAD");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let cwd = root.path().to_str().unwrap().to_string();
        let (sent, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(branch_at(&cwd));
        });
        match answer.recv_timeout(Duration::from_secs(2)) {
            Ok(branch) => assert_eq!(branch, None),
            Err(_) => {
                // Let the reader go: a writer opens the FIFO and closes it.
                drop(std::fs::OpenOptions::new().write(true).open(&fifo));
                panic!("branch_at waited on a HEAD that is a FIFO");
            }
        }
    }

    /// Git writes a `HEAD` or a worktree's `.git` pointer in under a hundred
    /// bytes. One of megabytes is no git's: it is not read, let alone whole
    /// (`read_to_string` had no bound, and a symlink to `/dev/zero` never
    /// ends).
    #[test]
    fn a_head_or_a_pointer_larger_than_git_writes_is_not_read() {
        let mut big = b"ref: refs/heads/main".to_vec();
        big.resize(8 << 20, b' ');
        let root = repo_with_head(&big);
        assert_eq!(branch_in(root.path()), None, "an 8 MiB HEAD");

        let root = tempfile::tempdir().expect("a folder");
        let git_dir = root.path().join("main/.git/worktrees/tree");
        let tree = root.path().join("tree");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/tree\n").unwrap();
        let mut pointer = format!("gitdir: {}", git_dir.display()).into_bytes();
        pointer.resize(8 << 20, b'\n');
        std::fs::write(tree.join(".git"), pointer).unwrap();
        assert_eq!(branch_in(&tree), None, "an 8 MiB .git pointer");
    }

    /// What leaves the machine is a branch's name: one line, no control
    /// characters, no white space (git's own rules for a ref name), at most
    /// 200 bytes. A `HEAD` with anything else in it names no branch.
    #[test]
    fn a_branch_is_named_only_by_a_clean_name() {
        for head in [
            "ref: refs/heads/fix\nwhat else the file holds\n",
            "ref: refs/heads/fix\r\nref: refs/heads/other\n",
            "ref: refs/heads/a\u{1b}[31mred\n",
            "ref: refs/heads/a\u{7}b\n",
            "ref: refs/heads/two words\n",
            "ref: refs/heads/tab\there\n",
        ] {
            let root = repo_with_head(head.as_bytes());
            assert_eq!(branch_in(root.path()), None, "{head:?}");
        }
        let longest = "a".repeat(200);
        let root = repo_with_head(format!("ref: refs/heads/{longest}\n").as_bytes());
        assert_eq!(branch_in(root.path()).as_deref(), Some(longest.as_str()));
        let root = repo_with_head(format!("ref: refs/heads/{longest}b\n").as_bytes());
        assert_eq!(branch_in(root.path()), None, "201 bytes");
        let root = repo_with_head(b"ref: refs/heads/\xff\xfe\n");
        assert_eq!(branch_in(root.path()), None, "not UTF-8");
        let root = repo_with_head(b"ref: refs/heads/\n");
        assert_eq!(branch_in(root.path()), None, "an empty name");
        let root = repo_with_head("ref: refs/heads/caf\u{e9}/\u{1f680}\r\n".as_bytes());
        assert_eq!(
            branch_in(root.path()).as_deref(),
            Some("caf\u{e9}/\u{1f680}"),
            "a CRLF line end is no part of the name"
        );
        let root = repo_with_head(b"ref: refs/remotes/origin/main\n");
        assert_eq!(
            branch_in(root.path()).as_deref(),
            Some("refs/remotes/origin/main"),
            "a ref outside refs/heads is named in full"
        );
    }

    /// The pointers git itself writes and the places a hook can run from.
    #[test]
    fn the_branch_is_found_the_way_git_finds_it() {
        let root = tempfile::tempdir().expect("a folder");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".git/worktrees/side")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        // A worktree whose pointer is relative, with CRLF and trailing blanks.
        std::fs::write(
            repo.join(".git/worktrees/side/HEAD"),
            "ref: refs/heads/side\n",
        )
        .unwrap();
        let side = root.path().join("side");
        std::fs::create_dir_all(side.join("src")).unwrap();
        std::fs::write(
            side.join(".git"),
            "gitdir: ../repo/.git/worktrees/side  \r\n",
        )
        .unwrap();
        assert_eq!(branch_in(&side.join("src")).as_deref(), Some("side"));

        // A pointer to a folder that is not there names nothing, and does not
        // fall back to a repository further up.
        let gone = repo.join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(gone.join(".git"), "gitdir: /no/such/folder/.git\n").unwrap();
        assert_eq!(branch_in(&gone), None);
        // A `.git` file that is no pointer names nothing either.
        std::fs::write(gone.join(".git"), "not a pointer\n").unwrap();
        assert_eq!(branch_in(&gone), None);

        // A submodule: its `.git` file points into the parent's modules, and
        // the submodule's own HEAD decides (detached, as git leaves it after
        // an update, or on a branch).
        let modules = repo.join(".git/modules/sub");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        std::fs::write(
            modules.join("HEAD"),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
        )
        .unwrap();
        assert_eq!(branch_in(&repo.join("sub")), None);
        std::fs::write(modules.join("HEAD"), "ref: refs/heads/sub-work\n").unwrap();
        assert_eq!(branch_in(&repo.join("sub")).as_deref(), Some("sub-work"));

        // A working folder that does not exist (any more) inside a checkout.
        assert_eq!(
            branch_in(&repo.join("deleted/deeper")).as_deref(),
            Some("main")
        );

        // A symlinked `.git` folder is followed.
        #[cfg(unix)]
        {
            let linked = root.path().join("linked");
            std::fs::create_dir_all(&linked).unwrap();
            std::os::unix::fs::symlink(repo.join(".git"), linked.join(".git")).unwrap();
            assert_eq!(branch_in(&linked).as_deref(), Some("main"));
        }

        // A `.git` that is a FIFO is no repository: the walk goes on past it.
        #[cfg(unix)]
        {
            let odd = repo.join("odd");
            std::fs::create_dir_all(&odd).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(odd.join(".git"))
                .status()
                .expect("mkfifo");
            assert!(made.success());
            assert_eq!(branch_in(&odd).as_deref(), Some("main"));
        }

        // A bare repository has no `.git` inside it: no branch is named.
        let bare = root.path().join("bare.git");
        std::fs::create_dir_all(bare.join("refs/heads")).unwrap();
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(branch_in(&bare), None);

        assert_eq!(branch_at("/"), None);
        assert_eq!(branch_at("   "), None);
    }

    /// A folder 60 levels below `root`, made.
    fn sixty_below(root: &std::path::Path) -> String {
        let mut deep = root.to_path_buf();
        for level in 0..60 {
            deep.push(format!("d{level}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        deep.to_str().unwrap().to_string()
    }

    /// How long `call` takes, timed `runs` times: the fastest, and the mean.
    /// The fastest is what a call costs when nothing else had the processor
    /// meanwhile: a busy machine stretches the mean (as much as its load),
    /// and leaves the fastest of many all but alone. A slower way of finding
    /// the branch (a git process, a walk with no bound) is in every call, the
    /// fastest too.
    fn fastest_and_mean(runs: u32, mut call: impl FnMut()) -> (Duration, Duration) {
        assert!(runs > 0);
        let mut fastest = Duration::MAX;
        let mut total = Duration::ZERO;
        for _ in 0..runs {
            let started = std::time::Instant::now();
            call();
            let took = started.elapsed();
            fastest = fastest.min(took);
            total += took;
        }
        (fastest, total / runs)
    }

    /// Less than a process costs to start. At the top of a checkout a call
    /// makes a few file system calls and reads one small file: 2.5 to 5 µs
    /// on a 32-core Linux test machine, quiet or with 64 busy loops beside
    /// it (the fastest of 200 calls). One that ran `git rev-parse` for the
    /// branch took 0.4 ms at the least there, and 0.7 ms or more 60 folders
    /// down, which the 5 ms bounds below let pass. Not checked on Windows,
    /// whose file calls cost more and whose tests CI does not run.
    const LESS_THAN_A_PROCESS: Duration = Duration::from_micros(100);

    /// Cost: the prompt hook calls `branch_at` on every prompt, on its own
    /// thread inside its 3 s deadline (the tool-call poll calls it in its
    /// detached process, off the hook's path). It stats at most two paths a
    /// folder and reads one or two small files: no git process, no state
    /// file, no write, no fsync. Each figure is the fastest of several calls
    /// ([`fastest_and_mean`]): a mean of 200 once went past its bound on a
    /// busy machine, with nothing slower in the code.
    #[test]
    fn finding_the_branch_costs_well_under_a_millisecond() {
        // The first call in a checkout: the fastest of five, each in a
        // checkout of its own.
        let checkouts: Vec<_> = (0..5)
            .map(|_| {
                let root = repo_with_head(b"ref: refs/heads/main\n");
                let deep = sixty_below(root.path());
                (root, deep)
            })
            .collect();
        let cold = checkouts
            .iter()
            .map(|(_, deep)| {
                let started = std::time::Instant::now();
                let branch = branch_at(deep);
                let took = started.elapsed();
                assert_eq!(branch.as_deref(), Some("main"));
                took
            })
            .min()
            .unwrap();
        let (root, deep) = &checkouts[0];
        let runs = 200;
        let (warm, warm_mean) = fastest_and_mean(runs, || {
            assert_eq!(branch_at(deep).as_deref(), Some("main"));
        });

        // At the top of the checkout: no walk, what every call costs.
        let top = root.path().to_str().unwrap();
        let (at_top, at_top_mean) = fastest_and_mean(runs, || {
            assert_eq!(branch_at(top).as_deref(), Some("main"));
        });

        // Outside any repository: the walk goes to the root.
        let outside = tempfile::tempdir().expect("a folder");
        let nowhere = sixty_below(outside.path());
        let (outside, outside_mean) = fastest_and_mean(runs, || {
            assert_eq!(branch_at(&nowhere), None);
        });
        eprintln!(
            "branch_at, 60 folders below the checkout: first call {cold:?} (fastest of 5), \
             then {warm:?} a call (fastest of {runs}; mean {warm_mean:?}); \
             at the top of the checkout: {at_top:?} a call (mean {at_top_mean:?}); \
             outside any repository, {} folders deep: {outside:?} a call (mean {outside_mean:?})",
            nowhere.matches('/').count()
        );
        assert!(cold < Duration::from_millis(100), "first call {cold:?}");
        assert!(warm < Duration::from_millis(5), "{warm:?} a call");
        assert!(outside < Duration::from_millis(5), "{outside:?} a call");
        if cfg!(unix) {
            assert!(
                at_top < LESS_THAN_A_PROCESS,
                "{at_top:?} a call at the top of the checkout: as much as a process costs"
            );
        }
    }

    /// What the hooks call: [`branch_to_send`] adds the Git capture switch,
    /// read from the environment and from each `.contextstream/config.json`
    /// up the tree, and only when there is a branch to send. The fastest of
    /// 200 calls, as above.
    #[test]
    fn the_branch_with_its_switch_costs_well_under_a_millisecond() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var("CONTEXTSTREAM_GIT_CAPTURE").ok();
        std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE");
        let root = repo_with_head(b"ref: refs/heads/main\n");
        let deep = sixty_below(root.path());
        let top = root.path().to_str().unwrap();
        let runs = 200;
        let (mut sent, mut sent_at_top) = (None, None);
        let (per_call, mean) = fastest_and_mean(runs, || {
            sent = branch_to_send(&deep);
        });
        let (at_top, at_top_mean) = fastest_and_mean(runs, || {
            sent_at_top = branch_to_send(top);
        });
        match previous {
            Some(value) => std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", value),
            None => std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE"),
        }
        eprintln!(
            "branch_to_send, 60 folders below the checkout: {per_call:?} a call \
             (fastest of {runs}; mean {mean:?}); at its top: {at_top:?} a call \
             (mean {at_top_mean:?})"
        );
        if crate::config::git_capture_default_enabled() {
            assert_eq!(sent.as_deref(), Some("main"));
            assert_eq!(sent_at_top.as_deref(), Some("main"));
        }
        assert!(per_call < Duration::from_millis(5), "{per_call:?} a call");
        if cfg!(unix) {
            assert!(
                at_top < LESS_THAN_A_PROCESS,
                "{at_top:?} a call at the top of the checkout: as much as a process costs"
            );
        }
    }

    #[test]
    fn parse_commit_log_extracts_all_fields() {
        let raw = "abc123\u{1f}2026-06-19T10:00:00+00:00\u{1f}Add analytical engine\n";
        let info = parse_commit_log(raw).expect("parsed");
        assert_eq!(info.sha, "abc123");
        assert_eq!(
            info.committed_at.as_deref(),
            Some("2026-06-19T10:00:00+00:00")
        );
        assert_eq!(info.message.as_deref(), Some("Add analytical engine"));
    }

    #[test]
    fn a_commit_subject_holds_no_access_token() {
        let token = format!("{}{}", "ghp_", "a7Kq2Zr9".repeat(5));
        let raw = format!("abc1234\u{1f}2026-12-01T00:00:00Z\u{1f}Drop {token} from CI");
        assert_eq!(
            parse_commit_log(&raw).unwrap().message.as_deref(),
            Some("Drop [redacted-credential] from CI")
        );
    }

    #[test]
    fn parse_commit_log_rejects_empty_sha() {
        assert!(parse_commit_log("").is_none());
        assert!(parse_commit_log("\u{1f}name").is_none());
    }

    #[test]
    fn parse_numstat_sums_and_skips_binaries() {
        let raw = "10\t2\tsrc/a.rs\n5\t0\tsrc/b.rs\n-\t-\tassets/logo.png\n";
        let (adds, dels, files) = parse_numstat(raw);
        assert_eq!(adds, 15);
        assert_eq!(dels, 2);
        assert_eq!(files, 3);
    }

    #[test]
    fn checkout_scope_overrides_env_or_handler_scope_and_drops_mismatch() {
        let local_workspace = Uuid::new_v4();
        let local_project = Uuid::new_v4();
        let mut params = CaptureVcsLocalEventParams {
            workspace_id: Some(Uuid::new_v4()),
            project_id: Some(Uuid::new_v4()),
            ..Default::default()
        };

        constrain_event_scope(&mut params, local_workspace, Some(local_project));
        assert_eq!(params.workspace_id, Some(local_workspace));
        assert_eq!(params.project_id, Some(local_project));

        constrain_event_scope(&mut params, local_workspace, None);
        assert_eq!(params.workspace_id, Some(local_workspace));
        assert_eq!(params.project_id, None);
    }

    #[test]
    fn env_truthy_parses_common_forms() {
        assert_eq!(env_truthy("off"), Some(false));
        assert_eq!(env_truthy("ON"), Some(true));
        assert_eq!(env_truthy("1"), Some(true));
        assert_eq!(env_truthy("maybe"), None);
    }

    #[test]
    fn capture_disabled_honors_env_kill_switch() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_GIT_CAPTURE").ok();

        std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", "off");
        assert!(capture_disabled("/nonexistent/repo"));

        std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", "on");
        assert!(!capture_disabled("/nonexistent/repo"));

        match prev {
            Some(v) => std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", v),
            None => std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE"),
        }
    }

    #[test]
    fn per_repo_config_overrides_default_and_filters_events() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_GIT_CAPTURE").ok();
        std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE");

        let temp = tempfile::tempdir().unwrap();
        let cfg_dir = temp.path().join(".contextstream");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.json"),
            serde_json::json!({
                "git_capture": { "enabled": true, "events": ["commit", "push"] }
            })
            .to_string(),
        )
        .unwrap();

        let root = temp.path().to_str().unwrap();
        assert!(!capture_disabled(root));
        assert!(event_enabled(root, "commit"));
        assert!(event_enabled(root, "push"));
        assert!(!event_enabled(root, "checkout"));
        assert!(should_capture(root, "commit"));
        assert!(!should_capture(root, "merge"));

        // Disabling via config stops capture even with an events list present.
        std::fs::write(
            cfg_dir.join("config.json"),
            serde_json::json!({ "git_capture": { "enabled": false } }).to_string(),
        )
        .unwrap();
        assert!(capture_disabled(root));

        match prev {
            Some(v) => std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", v),
            None => std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE"),
        }
    }

    #[test]
    fn session_hint_round_trips_and_expires() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", temp.path());

        let root = "/some/repo/path";
        write_session_hint(root, Some("sess-123"), Some("claude_code"));
        let hint = recent_session_hint(root).expect("fresh hint");
        assert_eq!(hint.session_id.as_deref(), Some("sess-123"));
        assert_eq!(hint.agent.as_deref(), Some("claude_code"));

        // A hint timestamped outside the TTL window must be ignored.
        let path = session_hint_path(root).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({
                "session_id": "old",
                "agent": "claude_code",
                "ts": (chrono::Utc::now() - chrono::Duration::seconds(SESSION_HINT_TTL_SECS + 60)).to_rfc3339(),
            })
            .to_string(),
        )
        .unwrap();
        assert!(recent_session_hint(root).is_none());

        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    #[tokio::test]
    async fn collect_commit_info_reads_a_real_commit() {
        use std::process::Command as StdCommand;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let ok = StdCommand::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()
                .expect("git runs")
                .status
                .success();
            assert!(ok, "git {:?} failed", args);
        };

        git(&["init", "-q"]);
        git(&["config", "user.email", "ada@example.com"]);
        git(&["config", "user.name", "Ada Lovelace"]);
        std::fs::write(temp.path().join("a.txt"), "one\ntwo\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "Initial commit"]);
        git(&["branch", "-M", "main"]);
        // Second commit so HEAD has a parent and numstat is meaningful.
        std::fs::write(temp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        git(&["commit", "-qam", "Add third line"]);

        let info = collect_commit_info(root).await.expect("commit info");
        assert_eq!(info.sha.len(), 40, "full sha expected");
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert!(info.message.as_deref().unwrap().contains("Add third line"));
        assert!(info.committed_at.is_some());
        assert_eq!(info.additions, Some(1));
        assert_eq!(info.deletions, Some(0));
        assert_eq!(info.files_changed, Some(1));
    }
}
