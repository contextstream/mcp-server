//! Per-workspace prompt state tracking.
//!
//! Tracks whether a workspace requires an initial ContextStream `context(...)`
//! call for the current user prompt before other MCP tools execute.
//!
//! State file: `~/.contextstream/prompt-state.json`

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Initialization belongs to the editor's host session, rather than its cwd.
/// Keep this state separate from the legacy prompt file: older hook binaries
/// and concurrent sessions may still update that file using folder-only keys.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SessionInitStateFile {
    sessions: HashMap<String, SessionInitStateEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionInitStateEntry {
    require_init: bool,
    /// Whether the PreToolUse "Tip: call context(...)" nudge was already shown
    /// in this editor session. It is shown at most once per session.
    #[serde(default)]
    context_tip_shown: bool,
    updated_at: String,
}

const SESSION_INIT_RETENTION_DAYS: i64 = 7;
const MAX_SESSION_INIT_ENTRIES: usize = 8192;
/// How old a session's entry may get before a read of its gate rewrites it,
/// far inside the retention.
const SESSION_INIT_TOUCH_INTERVAL: chrono::Duration = chrono::Duration::hours(1);
/// How long a read of the gate waits for the lock to touch the entry; it
/// reads the gate without the lock, so the touch can wait for another read.
const SESSION_INIT_TOUCH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

fn session_init_state_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".contextstream").join("session-init-state.json"))
}

/// Tool arguments contain an independently chosen ContextStream session id;
/// only the top-level editor session identity can isolate the hook gate.
fn session_init_key(input: &Value) -> Option<String> {
    let host_session_id = ["session_id", "sessionId"].iter().find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })?;
    Some(hex::encode(Sha256::digest(host_session_id.as_bytes())))
}

fn prune_session_init_state(state: &mut SessionInitStateFile) {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(SESSION_INIT_RETENTION_DAYS);
    state.sessions.retain(|_, entry| {
        parse_rfc3339_utc(&entry.updated_at).is_some_and(|updated_at| updated_at >= cutoff)
    });
    if state.sessions.len() > MAX_SESSION_INIT_ENTRIES {
        let mut oldest: Vec<_> = state
            .sessions
            .iter()
            .map(|(key, entry)| (entry.updated_at.clone(), key.clone()))
            .collect();
        oldest.sort_unstable();
        let remove_count = oldest.len() - MAX_SESSION_INIT_ENTRIES;
        for (_, key) in oldest.into_iter().take(remove_count) {
            state.sessions.remove(&key);
        }
    }
}

/// Replace the init gate's state whole. Not synced to the disk: an fsync
/// waits for the filesystem's journal, seconds on a busy disk, inside hooks
/// their client stops at 5 s; a power cut costs at most a gate shown again.
fn write_session_init_state(path: &Path, state: &SessionInitStateFile) -> std::io::Result<()> {
    let json = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session-init-state.json");
    let temporary_path = path.with_file_name(format!("{filename}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut temporary = options.open(&temporary_path)?;
        temporary.write_all(&json)?;
        drop(temporary);
        // The temporary file shares the destination directory, so replacement
        // is atomic and readers never observe a partially written JSON file.
        std::fs::rename(&temporary_path, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    result
}

fn with_session_init_state<T>(
    path: &Path,
    update: impl FnOnce(&mut SessionInitStateFile) -> T,
) -> std::io::Result<T> {
    with_session_init_state_within(path, None, update)
}

/// [`with_session_init_state`] for a hook with a time limit: with `wait`, an
/// error (`TimedOut`) and nothing changed when another process holds the
/// state's lock for longer than that.
fn with_session_init_state_within<T>(
    path: &Path,
    wait: Option<std::time::Duration>,
    update: impl FnOnce(&mut SessionInitStateFile) -> T,
) -> std::io::Result<T> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Lock a stable sibling, not the state inode that atomic replacement
    // changes. File drop releases the advisory lock on every return path.
    let lock_path = path.with_extension("lock");
    let lock: File = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match wait {
        None => fs2::FileExt::lock_exclusive(&lock)?,
        Some(wait) => {
            let deadline = std::time::Instant::now() + wait;
            while fs2::FileExt::try_lock_exclusive(&lock).is_err() {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    let mut state = match std::fs::read(path) {
        // A state a power cut left empty or cut short (it is replaced
        // without an fsync) is no state: written over, not kept for ever.
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            SessionInitStateFile::default()
        }
        Err(error) => return Err(error),
    };
    prune_session_init_state(&mut state);
    let result = update(&mut state);
    prune_session_init_state(&mut state);
    write_session_init_state(path, &state)?;
    Ok(result)
}

#[cfg(test)]
fn mark_session_init_required_at(path: &Path, key: &str) -> std::io::Result<()> {
    mark_session_init_required_within(path, key, None)
}

/// [`mark_session_init_required_at`], waiting at most `wait` for the lock.
fn mark_session_init_required_within(
    path: &Path,
    key: &str,
    wait: Option<std::time::Duration>,
) -> std::io::Result<()> {
    with_session_init_state_within(path, wait, |state| {
        let now = chrono::Utc::now().to_rfc3339();
        // Repeated startup/resume/compact events must not re-arm a session
        // that has already completed its initialization call.
        let entry = state
            .sessions
            .entry(key.to_owned())
            .or_insert(SessionInitStateEntry {
                require_init: true,
                context_tip_shown: false,
                updated_at: now.clone(),
            });
        entry.updated_at = now;
    })
}

#[cfg(test)]
fn clear_session_init_required_at(path: &Path, key: &str) -> std::io::Result<()> {
    clear_session_init_required_within(path, key, None)
}

/// [`clear_session_init_required_at`] waiting at most `wait` for another
/// process's lock (`None`: as long as it takes).
fn clear_session_init_required_within(
    path: &Path,
    key: &str,
    wait: Option<std::time::Duration>,
) -> std::io::Result<()> {
    with_session_init_state_within(path, wait, |state| {
        // Also record success when an editor omitted SessionStart. A later
        // replayed SessionStart then recognizes this session as initialized.
        let now = chrono::Utc::now().to_rfc3339();
        let entry = state
            .sessions
            .entry(key.to_owned())
            .or_insert(SessionInitStateEntry {
                require_init: false,
                context_tip_shown: false,
                updated_at: now.clone(),
            });
        entry.require_init = false;
        entry.updated_at = now;
    })
}

/// Claim the once-per-session context tip. Returns `true` the first time it is
/// called for a session and `false` afterwards. A session the state file does
/// not know yet is recorded as already initialized, which is what a caller
/// past the init gate has observed.
fn claim_session_context_tip_at(path: &Path, key: &str) -> std::io::Result<bool> {
    with_session_init_state(path, |state| {
        let now = chrono::Utc::now().to_rfc3339();
        let entry = state
            .sessions
            .entry(key.to_owned())
            .or_insert(SessionInitStateEntry {
                require_init: false,
                context_tip_shown: false,
                updated_at: now.clone(),
            });
        entry.updated_at = now;
        if entry.context_tip_shown {
            false
        } else {
            entry.context_tip_shown = true;
            true
        }
    })
}

/// Whether the session's init gate is up. Every tool call of every session
/// asks, and the state is one file for all of a home's sessions, so the
/// answer is read without the lock (writers replace the file whole) and the
/// file is left as it is. Only an entry older than
/// [`SESSION_INIT_TOUCH_INTERVAL`] is rewritten, under the lock, so that
/// retention keeps a session that is still at work.
fn is_session_init_required_at(path: &Path, key: &str) -> std::io::Result<bool> {
    let read = read_session_init_entry(path, key)?;
    if !read.touch_due {
        return Ok(read.required);
    }
    // The touch only keeps the entry from retention: when another process
    // holds the lock, or the write fails (a full or read-only disk), the
    // answer read above stands and a later read touches.
    Ok(touch_session_init_at(path, key)
        .ok()
        .flatten()
        .unwrap_or(read.required))
}

/// What the init gate's state says about one session, read without the lock
/// and without writing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionInitRead {
    /// Whether the session's gate is up.
    pub required: bool,
    /// Whether its entry is older than [`SESSION_INIT_TOUCH_INTERVAL`] and
    /// due the touch that keeps it from retention.
    pub touch_due: bool,
}

fn read_session_init_entry(path: &Path, key: &str) -> std::io::Result<SessionInitRead> {
    let state: SessionInitStateFile = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SessionInitRead::default())
        }
        Err(error) => return Err(error),
    };
    let Some(entry) = state.sessions.get(key) else {
        return Ok(SessionInitRead::default());
    };
    let touched_lately = parse_rfc3339_utc(&entry.updated_at)
        .is_some_and(|updated_at| chrono::Utc::now() - updated_at < SESSION_INIT_TOUCH_INTERVAL);
    Ok(SessionInitRead {
        required: entry.require_init,
        touch_due: !touched_lately,
    })
}

/// Touch the session's entry under the lock (waiting at most
/// [`SESSION_INIT_TOUCH_LOCK_WAIT`] for it): whether its gate is up, as the
/// locked state says, or `None` when it has no entry.
fn touch_session_init_at(path: &Path, key: &str) -> std::io::Result<Option<bool>> {
    with_session_init_state_within(path, Some(SESSION_INIT_TOUCH_LOCK_WAIT), |state| {
        state.sessions.get_mut(key).map(|entry| {
            entry.updated_at = chrono::Utc::now().to_rfc3339();
            entry.require_init
        })
    })
}

/// Arm the init gate for the host session of `input`. With `wait`, the hook
/// waits at most that long for another process's lock on the gate's state
/// and otherwise leaves the gate as it was (`None`: as long as it takes).
pub fn mark_session_init_required(cwd: &str, input: &Value, wait: Option<std::time::Duration>) {
    let Some(key) = session_init_key(input) else {
        mark_init_required(cwd);
        return;
    };
    if let Some(path) = session_init_state_path() {
        let _ = mark_session_init_required_within(&path, &key, wait);
    }
}

pub fn clear_session_init_required(cwd: &str, input: &Value) {
    clear_session_init_required_waiting(cwd, input, None);
}

/// [`clear_session_init_required`] waiting at most `wait` for another
/// process's lock on the gate's state (`None`: as long as it takes); past
/// it the gate stays up.
pub fn clear_session_init_required_waiting(
    cwd: &str,
    input: &Value,
    wait: Option<std::time::Duration>,
) {
    let Some(key) = session_init_key(input) else {
        clear_init_required(cwd);
        return;
    };
    if let Some(path) = session_init_state_path() {
        let _ = clear_session_init_required_within(&path, &key, wait);
    }
}

/// [`is_session_init_required`] read only: nothing is written, and the
/// entry's touch, when due, is left to [`touch_session_init`] (the tool hook
/// makes it once its answer is printed). A failed or slow write can then
/// neither hold nor change the gate's answer.
pub fn read_session_init_required(cwd: &str, input: &Value) -> SessionInitRead {
    let Some(key) = session_init_key(input) else {
        return SessionInitRead {
            required: is_init_required(cwd),
            touch_due: false,
        };
    };
    session_init_state_path()
        .and_then(|path| read_session_init_entry(&path, &key).ok())
        .unwrap_or_default()
}

/// The touch [`read_session_init_required`] found due for `input`'s session.
pub fn touch_session_init(input: &Value) {
    let Some(key) = session_init_key(input) else {
        return;
    };
    if let Some(path) = session_init_state_path() {
        let _ = touch_session_init_at(&path, &key);
    }
}

pub fn is_session_init_required(cwd: &str, input: &Value) -> bool {
    let Some(key) = session_init_key(input) else {
        return is_init_required(cwd);
    };
    // Identified sessions never inherit another session's legacy cwd gate.
    session_init_state_path()
        .and_then(|path| is_session_init_required_at(&path, &key).ok())
        .unwrap_or(false)
}

/// Whether to show the PreToolUse "Tip: call context(...)" nudge now: `true`
/// at most once per editor session. Without an editor session id, or when the
/// state file cannot be written, the tip is shown (the previous behaviour).
pub fn claim_session_context_tip(_cwd: &str, input: &Value) -> bool {
    let Some(key) = session_init_key(input) else {
        return true;
    };
    session_init_state_path()
        .and_then(|path| claim_session_context_tip_at(&path, &key).ok())
        .unwrap_or(true)
}

/// Whether the PreToolUse "Tip: call context(...)" nudge is still to be
/// shown in this editor session, read without claiming it: the hook claims
/// it ([`claim_session_context_tip`]) once the answer that carries it is
/// printed. As [`claim_session_context_tip`] does, a session the state
/// cannot be read for is shown the tip.
pub fn session_context_tip_unshown(input: &Value) -> bool {
    let Some(key) = session_init_key(input) else {
        return true;
    };
    let Some(path) = session_init_state_path() else {
        return true;
    };
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SessionInitStateFile>(&bytes).ok())
        .and_then(|state| {
            state
                .sessions
                .get(&key)
                .map(|entry| entry.context_tip_shown)
        })
        != Some(true)
}

/// One local caller and checkout. Only the latest edit can claim or finish a tree.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct SpeculativeEdit {
    pub last_edit_ns: u64,
    pub repo_key: String,
    pub target_tree: String,
    pub last_checked_tree: String,
    #[serde(default)]
    pub last_checked_command: String,
    pub claimed: bool,
}

pub(super) fn record_edit(path: &Path, edit_ns: u64) -> std::io::Result<()> {
    mcp_client::command_hints::update_speculative_state(path, |state: &mut SpeculativeEdit| {
        if edit_ns > state.last_edit_ns {
            state.last_edit_ns = edit_ns;
            state.claimed = false;
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PromptStateFile {
    workspaces: HashMap<String, PromptStateEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PromptStateEntry {
    require_context: bool,
    #[serde(default)]
    require_init: bool,
    #[serde(default)]
    last_context_at: Option<String>,
    #[serde(default)]
    last_state_change_at: Option<String>,
    #[serde(default)]
    index_wait_started_at: Option<String>,
    #[serde(default)]
    index_wait_until: Option<String>,
    /// When the "no index recorded for this checkout" shell-search nudge last
    /// fired, so it repeats at most once per cooldown instead of on every `rg`.
    #[serde(default)]
    shell_search_nudged_at: Option<String>,
    updated_at: String,
}

fn state_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".contextstream").join("prompt-state.json"))
}

/// The prompt state as [`cleanup_stale`] would leave it, after
/// [`read_as_swept`]: every folder's entry older than this many minutes is
/// left out of what this process reads (0: none is).
static READ_SWEPT_MINUTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// From now on, this process reads the prompt state as
/// [`cleanup_stale`]`(max_age_minutes)` would leave it, without writing:
/// a hook that must answer first sweeps after its answer is printed, and
/// decides as if it had swept before. What it writes in the meantime leaves
/// the swept entries out, as the sweep would.
pub fn read_as_swept(max_age_minutes: u64) {
    READ_SWEPT_MINUTES.store(max_age_minutes, std::sync::atomic::Ordering::Relaxed);
}

fn read_state() -> PromptStateFile {
    let mut state = read_state_as_written();
    let minutes = READ_SWEPT_MINUTES.load(std::sync::atomic::Ordering::Relaxed);
    if minutes > 0 {
        let now = chrono::Utc::now();
        state
            .workspaces
            .retain(|_, entry| is_fresh(entry, now, minutes));
    }
    state
}

fn read_state_as_written() -> PromptStateFile {
    let Some(path) = state_path() else {
        return PromptStateFile::default();
    };
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default()
}

/// Whether [`cleanup_stale`]`(max_age_minutes)` keeps `entry` at `now`.
fn is_fresh(
    entry: &PromptStateEntry,
    now: chrono::DateTime<chrono::Utc>,
    max_age_minutes: u64,
) -> bool {
    chrono::DateTime::parse_from_rfc3339(&entry.updated_at).is_ok_and(|updated| {
        now.signed_duration_since(updated).num_minutes() < max_age_minutes as i64
    })
}

/// Replace the state whole: written beside it, then renamed over it. Every
/// session's context gate is in this one file, so a hook ended mid-write
/// (its deadline's exit, a client's kill, a full disk) must leave the old
/// state, not a cut one that reads as no gate at all. Not synced to the
/// disk, as before: a power cut costs a gate shown again or not.
fn write_state(state: &PromptStateFile) -> bool {
    let Some(path) = state_path() else {
        return false;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string_pretty(state) else {
        return false;
    };
    let temporary = path.with_file_name(format!("prompt-state.json.{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(json.as_bytes())?;
        drop(file);
        std::fs::rename(&temporary, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.is_ok()
}

fn workspace_paths_match(tracked_cwd: &str, cwd: &str) -> bool {
    cwd.starts_with(tracked_cwd) || tracked_cwd.starts_with(cwd)
}

fn parse_rfc3339_utc(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|ts| ts.with_timezone(&chrono::Utc))
}

fn entry_mut_for_cwd<'a>(
    workspaces: &'a mut HashMap<String, PromptStateEntry>,
    cwd: &str,
) -> Option<&'a mut PromptStateEntry> {
    if workspaces.contains_key(cwd) {
        return workspaces.get_mut(cwd);
    }
    let key = workspaces
        .keys()
        .find(|tracked_cwd| workspace_paths_match(tracked_cwd, cwd))
        .cloned()?;
    workspaces.get_mut(&key)
}

pub fn mark_context_required(cwd: &str) {
    if cwd.trim().is_empty() {
        return;
    }
    let mut state = read_state();
    let now = chrono::Utc::now().to_rfc3339();
    let entry = state
        .workspaces
        .entry(cwd.to_string())
        .or_insert(PromptStateEntry {
            require_context: false,
            require_init: false,
            last_context_at: None,
            last_state_change_at: None,
            index_wait_started_at: None,
            index_wait_until: None,
            shell_search_nudged_at: None,
            updated_at: now.clone(),
        });
    entry.require_context = true;
    entry.updated_at = now;
    write_state(&state);
}

pub fn clear_context_required(cwd: &str) {
    if cwd.trim().is_empty() {
        return;
    }
    let mut state = read_state();
    if let Some(entry) = entry_mut_for_cwd(&mut state.workspaces, cwd) {
        entry.require_context = false;
        entry.last_context_at = Some(chrono::Utc::now().to_rfc3339());
        entry.index_wait_started_at = None;
        entry.index_wait_until = None;
        entry.updated_at = chrono::Utc::now().to_rfc3339();
        write_state(&state);
    }
}

pub fn mark_init_required(cwd: &str) {
    if cwd.trim().is_empty() {
        return;
    }
    let mut state = read_state();
    let now = chrono::Utc::now().to_rfc3339();
    let entry = state
        .workspaces
        .entry(cwd.to_string())
        .or_insert(PromptStateEntry {
            require_context: false,
            require_init: false,
            last_context_at: None,
            last_state_change_at: None,
            index_wait_started_at: None,
            index_wait_until: None,
            shell_search_nudged_at: None,
            updated_at: now.clone(),
        });
    entry.require_init = true;
    entry.updated_at = now;
    write_state(&state);
}

pub fn clear_init_required(cwd: &str) {
    if cwd.trim().is_empty() {
        return;
    }
    let mut state = read_state();
    if let Some(entry) = entry_mut_for_cwd(&mut state.workspaces, cwd) {
        entry.require_init = false;
        entry.updated_at = chrono::Utc::now().to_rfc3339();
        write_state(&state);
    }
}

pub fn is_init_required(cwd: &str) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    let state = read_state();

    if let Some(entry) = state.workspaces.get(cwd) {
        return entry.require_init;
    }

    for (tracked_cwd, entry) in &state.workspaces {
        if workspace_paths_match(tracked_cwd, cwd) {
            return entry.require_init;
        }
    }

    false
}

pub fn mark_state_changed(cwd: &str) {
    if cwd.trim().is_empty() {
        return;
    }
    let mut state = read_state();
    let now = chrono::Utc::now().to_rfc3339();
    let entry = state
        .workspaces
        .entry(cwd.to_string())
        .or_insert(PromptStateEntry {
            require_context: false,
            require_init: false,
            last_context_at: None,
            last_state_change_at: None,
            index_wait_started_at: None,
            index_wait_until: None,
            shell_search_nudged_at: None,
            updated_at: now.clone(),
        });
    entry.last_state_change_at = Some(now.clone());
    entry.updated_at = now;
    write_state(&state);
}

#[allow(dead_code)]
pub fn is_context_fresh_and_clean(cwd: &str, max_age_seconds: u64) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    let state = read_state();

    let entry = state.workspaces.get(cwd).or_else(|| {
        state.workspaces.iter().find_map(|(tracked_cwd, entry)| {
            workspace_paths_match(tracked_cwd, cwd).then_some(entry)
        })
    });

    let Some(entry) = entry else {
        return false;
    };

    let Some(last_context_at) = entry.last_context_at.as_deref() else {
        return false;
    };
    let Ok(last_context) = chrono::DateTime::parse_from_rfc3339(last_context_at) else {
        return false;
    };
    let age = chrono::Utc::now().signed_duration_since(last_context.with_timezone(&chrono::Utc));
    if age.num_seconds() < 0 || age.num_seconds() as u64 > max_age_seconds {
        return false;
    }

    if let Some(last_state_change_at) = entry.last_state_change_at.as_deref() {
        if let Ok(last_change) = chrono::DateTime::parse_from_rfc3339(last_state_change_at) {
            if last_change.with_timezone(&chrono::Utc) > last_context.with_timezone(&chrono::Utc) {
                return false;
            }
        }
    }

    true
}

pub fn is_context_required(cwd: &str) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    let state = read_state();

    if let Some(entry) = state.workspaces.get(cwd) {
        return entry.require_context;
    }

    for (tracked_cwd, entry) in &state.workspaces {
        if workspace_paths_match(tracked_cwd, cwd) {
            return entry.require_context;
        }
    }

    false
}

pub fn start_index_wait_window(cwd: &str, wait_seconds: u64) {
    if cwd.trim().is_empty() || wait_seconds == 0 {
        return;
    }
    let mut state = read_state();
    let now = chrono::Utc::now();
    let now_iso = now.to_rfc3339();
    let wait_until_iso = (now + chrono::Duration::seconds(wait_seconds as i64)).to_rfc3339();
    let entry = state
        .workspaces
        .entry(cwd.to_string())
        .or_insert(PromptStateEntry {
            require_context: false,
            require_init: false,
            last_context_at: None,
            last_state_change_at: None,
            index_wait_started_at: None,
            index_wait_until: None,
            shell_search_nudged_at: None,
            updated_at: now_iso.clone(),
        });

    if let Some(existing_until) = entry
        .index_wait_until
        .as_deref()
        .and_then(parse_rfc3339_utc)
    {
        if existing_until > now {
            entry.updated_at = now_iso;
            write_state(&state);
            return;
        }
    }

    entry.index_wait_started_at = Some(now_iso.clone());
    entry.index_wait_until = Some(wait_until_iso);
    entry.updated_at = now_iso;
    write_state(&state);
}

pub fn clear_index_wait_window(cwd: &str) {
    if cwd.trim().is_empty() {
        return;
    }
    let mut state = read_state();
    if let Some(entry) = entry_mut_for_cwd(&mut state.workspaces, cwd) {
        entry.index_wait_started_at = None;
        entry.index_wait_until = None;
        entry.updated_at = chrono::Utc::now().to_rfc3339();
        write_state(&state);
    }
}

pub fn index_wait_remaining_seconds(cwd: &str) -> Option<u64> {
    if cwd.trim().is_empty() {
        return None;
    }
    let state = read_state();
    let entry = state.workspaces.get(cwd).or_else(|| {
        state.workspaces.iter().find_map(|(tracked_cwd, entry)| {
            workspace_paths_match(tracked_cwd, cwd).then_some(entry)
        })
    })?;
    let until = parse_rfc3339_utc(entry.index_wait_until.as_deref()?)?;
    let now = chrono::Utc::now();
    let remaining = until.signed_duration_since(now).num_seconds();
    (remaining > 0).then_some(remaining as u64)
}

/// The index warm-up window as [`start_index_wait_window`] would leave it
/// for `cwd`, read without writing: whether a window was already running,
/// and the seconds left in it (a new one of `wait_seconds` when none was).
/// The window is started once the answer that tells it is printed.
pub fn index_wait_plan(cwd: &str, wait_seconds: u64) -> (bool, Option<u64>) {
    let running = index_wait_remaining_seconds(cwd);
    if running.is_some() || cwd.trim().is_empty() || wait_seconds == 0 {
        return (running.is_some(), running);
    }
    // Counted as the hook counted it when it started the window first: a
    // window started now, read back an instant later.
    let until = chrono::Utc::now() + chrono::Duration::seconds(wait_seconds as i64);
    let remaining = until
        .signed_duration_since(chrono::Utc::now())
        .num_seconds();
    (false, (remaining > 0).then_some(remaining as u64))
}

/// Whether the shell-search "no index recorded" nudge may be shown for
/// `cwd` now, read without claiming it: the hook claims it
/// ([`claim_shell_search_nudge`]) once the answer that shows it is printed.
pub fn shell_search_nudge_due(cwd: &str, cooldown_seconds: u64) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    let state = read_state();
    let last = state
        .workspaces
        .get(cwd)
        .and_then(|entry| entry.shell_search_nudged_at.as_deref());
    nudge_cooldown_elapsed(last, chrono::Utc::now(), cooldown_seconds)
}

/// Whether a nudge last shown at `last` may be shown again at `now`.
fn nudge_cooldown_elapsed(
    last: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
    cooldown_seconds: u64,
) -> bool {
    match last.and_then(parse_rfc3339_utc) {
        Some(last) => now.signed_duration_since(last).num_seconds() >= cooldown_seconds as i64,
        None => true,
    }
}

/// Claim the right to show the shell-search "no index recorded" nudge for
/// `cwd`. Returns `true` at most once per `cooldown_seconds`; the caller emits
/// the nudge only when it does.
pub fn claim_shell_search_nudge(cwd: &str, cooldown_seconds: u64) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    let mut state = read_state();
    let now = chrono::Utc::now();
    let now_iso = now.to_rfc3339();
    let entry = state
        .workspaces
        .entry(cwd.to_string())
        .or_insert(PromptStateEntry {
            require_context: false,
            require_init: false,
            last_context_at: None,
            last_state_change_at: None,
            index_wait_started_at: None,
            index_wait_until: None,
            shell_search_nudged_at: None,
            updated_at: now_iso.clone(),
        });

    if !nudge_cooldown_elapsed(
        entry.shell_search_nudged_at.as_deref(),
        now,
        cooldown_seconds,
    ) {
        return false;
    }
    entry.shell_search_nudged_at = Some(now_iso.clone());
    entry.updated_at = now_iso;
    write_state(&state);
    true
}

pub fn cleanup_stale(max_age_minutes: u64) {
    // The copies a writer ended between its copy and its rename left
    // ([`write_state`]); no writer takes an hour between the two.
    if let Some(path) = state_path() {
        super::durable_capture::remove_leftover_copies(
            &path,
            super::durable_capture::LEFTOVER_COPY_AGE,
        );
    }
    let mut state = read_state_as_written();
    let now = chrono::Utc::now();
    let original_count = state.workspaces.len();

    state
        .workspaces
        .retain(|_, entry| is_fresh(entry, now, max_age_minutes));

    if state.workspaces.len() != original_count {
        let _ = write_state(&state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_init_isolated_for_parallel_sessions_in_same_directory() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let a = session_init_key(&serde_json::json!({
            "session_id": "host-a", "cwd": "/same/project"
        }))
        .expect("host A identity");
        let b = session_init_key(&serde_json::json!({
            "session_id": "host-b", "cwd": "/same/project"
        }))
        .expect("host B identity");

        mark_session_init_required_at(&path, &a).expect("start A");
        assert!(is_session_init_required_at(&path, &a).expect("read fresh A"));
        clear_session_init_required_at(&path, &a).expect("initialize A");
        mark_session_init_required_at(&path, &b).expect("start B");
        assert!(!is_session_init_required_at(&path, &a).expect("A stays initialized"));
        assert!(is_session_init_required_at(&path, &b).expect("B still requires init"));
    }

    #[test]
    fn context_tip_is_claimed_once_per_session_and_survives_init() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let a = session_init_key(&serde_json::json!({ "session_id": "tip-a" }))
            .expect("host A identity");
        let b = session_init_key(&serde_json::json!({ "session_id": "tip-b" }))
            .expect("host B identity");

        mark_session_init_required_at(&path, &a).expect("start A");
        assert!(claim_session_context_tip_at(&path, &a).expect("first claim A"));
        assert!(!claim_session_context_tip_at(&path, &a).expect("second claim A"));
        // Re-initializing or replaying SessionStart must not re-arm the tip.
        clear_session_init_required_at(&path, &a).expect("initialize A");
        mark_session_init_required_at(&path, &a).expect("replayed start A");
        assert!(!claim_session_context_tip_at(&path, &a).expect("claim after init"));
        assert!(!is_session_init_required_at(&path, &a).expect("A stays initialized"));
        // Another session gets its own tip.
        assert!(claim_session_context_tip_at(&path, &b).expect("first claim B"));
    }

    #[test]
    fn context_tip_state_reads_entries_written_before_the_field_existed() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let now = chrono::Utc::now().to_rfc3339();
        std::fs::write(
            &path,
            format!(r#"{{"sessions":{{"old":{{"require_init":false,"updated_at":"{now}"}}}}}}"#),
        )
        .expect("write legacy state");
        assert!(claim_session_context_tip_at(&path, "old").expect("legacy claim"));
        assert!(!claim_session_context_tip_at(&path, "old").expect("legacy second claim"));
    }

    #[test]
    fn session_init_replayed_start_preserves_initialization_across_directories() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let original = session_init_key(&serde_json::json!({
            "session_id": "same-host", "cwd": "/original/project"
        }))
        .expect("original identity");
        let resumed = session_init_key(&serde_json::json!({
            "session_id": "same-host", "cwd": "/other/project", "source": "resume"
        }))
        .expect("resumed identity");
        assert_eq!(original, resumed);
        mark_session_init_required_at(&path, &original).expect("first start");
        clear_session_init_required_at(&path, &original).expect("initialize");
        mark_session_init_required_at(&path, &resumed).expect("replayed start");
        assert!(!is_session_init_required_at(&path, &resumed).expect("read resumed session"));
    }

    /// An entry an hour old is read as it is, and its touch left for later;
    /// a touch that cannot be written (here its lock is a folder) never
    /// turns the gate's answer into "no gate".
    #[test]
    fn session_init_is_read_without_writing_and_a_failed_touch_keeps_the_answer() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let key =
            session_init_key(&serde_json::json!({ "session_id": "old" })).expect("host identity");
        let mut state = SessionInitStateFile::default();
        state.sessions.insert(
            key.clone(),
            serde_json::from_value(serde_json::json!({
                "require_init": true,
                "context_tip_shown": false,
                "updated_at": (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339(),
            }))
            .expect("entry"),
        );
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            read_session_init_entry(&path, &key).expect("read"),
            SessionInitRead {
                required: true,
                touch_due: true
            }
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "read wrote");
        assert!(!path.with_extension("lock").exists(), "read took the lock");

        std::fs::create_dir(path.with_extension("lock")).unwrap();
        assert!(touch_session_init_at(&path, &key).is_err());
        assert!(is_session_init_required_at(&path, &key).expect("read stands"));
        std::fs::remove_dir(path.with_extension("lock")).unwrap();

        assert_eq!(
            touch_session_init_at(&path, &key).expect("touch"),
            Some(true)
        );
        assert_eq!(
            read_session_init_entry(&path, &key).expect("read touched"),
            SessionInitRead {
                required: true,
                touch_due: false
            }
        );
    }

    #[test]
    fn session_init_success_before_start_is_preserved_and_unknown_session_is_open() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let key = session_init_key(&serde_json::json!({ "session_id": "quick-start" }))
            .expect("host identity");
        assert!(!is_session_init_required_at(&path, &key).expect("unknown session"));
        clear_session_init_required_at(&path, &key).expect("context success without start");
        mark_session_init_required_at(&path, &key).expect("late session start");
        assert!(!is_session_init_required_at(&path, &key).expect("success remains recorded"));
    }

    #[test]
    fn session_init_identity_uses_trimmed_host_aliases_and_ignores_tool_arguments() {
        let snake = serde_json::json!({ "session_id": " host-session " });
        let camel = serde_json::json!({ "sessionId": "host-session" });
        assert_eq!(session_init_key(&snake), session_init_key(&camel));
        assert_eq!(
            session_init_key(&snake),
            session_init_key(&serde_json::json!({
                "session_id": "  ", "sessionId": "host-session"
            }))
        );
        let key = session_init_key(&snake).expect("hashed host identity");
        assert_eq!(key.len(), 64);
        assert!(!key.contains("host-session"));
        assert!(session_init_key(&serde_json::json!({
            "session_id": " ", "sessionId": "",
            "tool_input": { "session_id": "tool-session" }
        }))
        .is_none());
        assert_eq!(
            session_init_key(&snake),
            session_init_key(&serde_json::json!({
                "session_id": "host-session",
                "tool_input": { "session_id": "different-contextstream-session" }
            }))
        );
    }

    #[test]
    fn session_init_concurrent_writers_preserve_every_session() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let workers: Vec<_> = (0..24)
            .map(|index| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let key = session_init_key(&serde_json::json!({
                        "session_id": format!("host-{index}")
                    }))
                    .expect("worker identity");
                    mark_session_init_required_at(&path, &key).expect("start worker");
                    assert!(is_session_init_required_at(&path, &key).expect("fresh worker"));
                    clear_session_init_required_at(&path, &key).expect("initialize worker");
                    mark_session_init_required_at(&path, &key).expect("replay worker start");
                    key
                })
            })
            .collect();
        let keys: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("worker finished"))
            .collect();
        let state: SessionInitStateFile =
            serde_json::from_slice(&std::fs::read(&path).expect("read complete state"))
                .expect("atomic state remains valid JSON");
        assert_eq!(state.sessions.len(), keys.len());
        for key in keys {
            assert!(!state.sessions[&key].require_init);
        }
        assert!(path.with_extension("lock").exists());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("read isolated state directory")
                .count(),
            2,
            "atomic replacement should leave only state and the stable lock"
        );
    }

    /// Every tool call of every session reads the init gate. The state is one
    /// file for all of a home's sessions: a read that rewrote it took the
    /// file's lock and waited for the disk on each call, and on a busy disk
    /// the sessions' tool-call hooks queued behind each other for seconds.
    /// A read leaves the file as it is, unless the session's entry is old
    /// enough that retention would soon forget a session still at work.
    #[test]
    fn reading_the_init_gate_leaves_the_shared_state_alone() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let key = session_init_key(&serde_json::json!({ "session_id": "reader" }))
            .expect("host identity");
        mark_session_init_required_at(&path, &key).expect("start");
        let written = std::fs::read(&path).expect("state written");
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert!(is_session_init_required_at(&path, &key).expect("read the gate"));
        }
        let unknown = session_init_key(&serde_json::json!({ "session_id": "stranger" }))
            .expect("other identity");
        assert!(!is_session_init_required_at(&path, &unknown).expect("unknown session"));
        assert_eq!(
            String::from_utf8(std::fs::read(&path).expect("state still there")).unwrap(),
            String::from_utf8(written).unwrap(),
            "a read of the gate rewrote the shared state file"
        );

        // An entry retention would forget within days is kept alive by a read.
        let mut state: SessionInitStateFile =
            serde_json::from_slice(&std::fs::read(&path).expect("read state"))
                .expect("valid state");
        let old = (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339();
        state.sessions.get_mut(&key).expect("entry").updated_at = old.clone();
        write_session_init_state(&path, &state).expect("age the entry");
        assert!(is_session_init_required_at(&path, &key).expect("read the aged gate"));
        let saved: SessionInitStateFile =
            serde_json::from_slice(&std::fs::read(&path).expect("read refreshed state"))
                .expect("valid refreshed state");
        assert!(saved.sessions[&key].require_init);
        assert!(
            saved.sessions[&key].updated_at > old,
            "the read kept the session"
        );
    }

    /// The state is replaced by a rename and no longer synced: a power cut
    /// can leave it empty or cut short (XFS, the default on RHEL, keeps a
    /// renamed file at the size that had reached the disk). A read takes that
    /// as no gate. The next write must start the state over, or no session
    /// start arms the gate again, no init clears it, and the once-per-session
    /// tip, which counts as unshown while the file cannot be written, shows
    /// with every tool call of every session in the home, until the person
    /// deletes the file.
    #[test]
    fn an_init_gate_state_a_crash_left_empty_or_cut_short_is_started_over() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let key = session_init_key(&serde_json::json!({ "session_id": "after-a-crash" }))
            .expect("host identity");
        for torn in [&b""[..], &b"{\"sessions\":{\"4f2a"[..]] {
            std::fs::write(&path, torn).expect("leave the state as a crash would");
            assert!(!is_session_init_required_at(&path, &key).unwrap_or(false));
            mark_session_init_required_at(&path, &key).expect("a session start arms the gate");
            assert!(is_session_init_required_at(&path, &key).expect("read the armed gate"));
            clear_session_init_required_at(&path, &key).expect("init clears the gate");
            assert!(!is_session_init_required_at(&path, &key).expect("read the cleared gate"));
            assert!(claim_session_context_tip_at(&path, &key).expect("the tip, once"));
            assert!(!claim_session_context_tip_at(&path, &key).expect("and not again"));
        }
    }

    #[test]
    fn session_init_retention_discards_only_expired_sessions() {
        let directory = tempfile::tempdir().expect("create isolated hook state");
        let path = directory.path().join("session-init-state.json");
        let mut state = SessionInitStateFile::default();
        state.sessions.insert(
            "expired".to_string(),
            SessionInitStateEntry {
                require_init: true,
                context_tip_shown: false,
                updated_at: (chrono::Utc::now() - chrono::Duration::days(8)).to_rfc3339(),
            },
        );
        state.sessions.insert(
            "recent".to_string(),
            SessionInitStateEntry {
                require_init: false,
                context_tip_shown: false,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        );
        write_session_init_state(&path, &state).expect("write retention fixture");
        mark_session_init_required_at(&path, "fresh").expect("start fresh session");
        let saved: SessionInitStateFile =
            serde_json::from_slice(&std::fs::read(path).expect("read pruned state"))
                .expect("valid pruned state");
        assert!(!saved.sessions.contains_key("expired"));
        assert!(!saved.sessions["recent"].require_init);
        assert!(saved.sessions["fresh"].require_init);
    }

    #[test]
    fn prompt_state_roundtrip_shape_is_stable() {
        let mut state = PromptStateFile::default();
        state.workspaces.insert(
            "/tmp/project".to_string(),
            PromptStateEntry {
                require_context: true,
                require_init: false,
                last_context_at: Some(chrono::Utc::now().to_rfc3339()),
                last_state_change_at: None,
                index_wait_started_at: None,
                index_wait_until: None,
                shell_search_nudged_at: None,
                updated_at: chrono::Utc::now().to_rfc3339(),
            },
        );
        let json = serde_json::to_string_pretty(&state).expect("serialize prompt state");
        let parsed: PromptStateFile = serde_json::from_str(&json).expect("parse prompt state");
        assert_eq!(parsed.workspaces.len(), 1);
        assert!(parsed.workspaces["/tmp/project"].require_context);
        assert!(!parsed.workspaces["/tmp/project"].require_init);
        assert!(parsed.workspaces["/tmp/project"].last_context_at.is_some());
        assert!(parsed.workspaces["/tmp/project"]
            .last_state_change_at
            .is_none());
        assert!(parsed.workspaces["/tmp/project"]
            .index_wait_started_at
            .is_none());
        assert!(parsed.workspaces["/tmp/project"].index_wait_until.is_none());
    }

    #[test]
    fn shell_search_nudge_cooldown_only_repeats_after_it_elapses() {
        let now = chrono::Utc::now();
        // Never nudged, or an unreadable timestamp: allowed.
        assert!(nudge_cooldown_elapsed(None, now, 600));
        assert!(nudge_cooldown_elapsed(Some("not a timestamp"), now, 600));
        // Nudged a minute ago with a ten minute cooldown: suppressed.
        let recent = (now - chrono::Duration::seconds(60)).to_rfc3339();
        assert!(!nudge_cooldown_elapsed(Some(&recent), now, 600));
        // Nudged eleven minutes ago: allowed again.
        let old = (now - chrono::Duration::seconds(660)).to_rfc3339();
        assert!(nudge_cooldown_elapsed(Some(&old), now, 600));
    }

    #[test]
    fn legacy_prompt_state_defaults_shell_search_nudge_to_never() {
        let legacy = serde_json::json!({
            "workspaces": {
                "/tmp/project": {
                    "require_context": false,
                    "updated_at": chrono::Utc::now().to_rfc3339()
                }
            }
        });
        let parsed: PromptStateFile =
            serde_json::from_value(legacy).expect("parse legacy prompt state");
        assert!(parsed.workspaces["/tmp/project"]
            .shell_search_nudged_at
            .is_none());
    }

    #[test]
    fn legacy_prompt_state_defaults_require_init_false() {
        let legacy = serde_json::json!({
            "workspaces": {
                "/tmp/project": {
                    "require_context": true,
                    "updated_at": chrono::Utc::now().to_rfc3339()
                }
            }
        });

        let parsed: PromptStateFile =
            serde_json::from_value(legacy).expect("parse legacy prompt state");
        assert!(parsed.workspaces["/tmp/project"].require_context);
        assert!(!parsed.workspaces["/tmp/project"].require_init);
        assert!(parsed.workspaces["/tmp/project"].last_context_at.is_none());
        assert!(parsed.workspaces["/tmp/project"]
            .last_state_change_at
            .is_none());
        assert!(parsed.workspaces["/tmp/project"]
            .index_wait_started_at
            .is_none());
        assert!(parsed.workspaces["/tmp/project"].index_wait_until.is_none());
    }

    #[test]
    fn workspace_paths_match_handles_parent_and_child_paths() {
        assert!(workspace_paths_match("/tmp/project", "/tmp/project"));
        assert!(workspace_paths_match(
            "/tmp/project",
            "/tmp/project/subdir/module"
        ));
        assert!(workspace_paths_match("/tmp/project/subdir", "/tmp/project"));
        assert!(!workspace_paths_match("/tmp/project-a", "/tmp/project-b"));
    }
}
