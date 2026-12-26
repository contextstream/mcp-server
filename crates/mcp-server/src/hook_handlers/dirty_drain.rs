//! `dirty-files.json` drain — reconcile-on-session content freshness.
//!
//! The PostToolUse hook records every edited path to
//! `~/.contextstream/dirty-files.json` (see [`super::post_tool_use`]). In
//! **remote-gateway** mode nothing on the server consumes that ledger — the
//! only readers (the search drift check and the local stdio keep-warm daemon)
//! don't run on the hosted gateway, so the file just accumulates. See ticket
//! P6.
//!
//! This module gives the ledger a consumer that runs on the session lifecycle
//! hooks (`SessionStart` / `UserPromptSubmit`, and `Stop` / `SessionEnd` through
//! [`flush_best_effort`]), on the PostToolUse tail, and —
//! via [`drain_now_sync`] — synchronously right before each ContextStream
//! search/context call. Every durable edit receipt is authoritative until its
//! exact opaque version is proven committed; folder-wide `indexed_at` is never
//! allowed to suppress a targeted obligation. The drain pushes content through
//! [`mcp_client::ContextStreamClient::ingest_files_from_hook`], dropping a
//! drained entry only once the server commits it (a 202 enqueue is retained for
//! a later drain).
//!
//! Boundary (P6): the bytes are pushed from the client. This is a reconcile
//! pass for edits made between explicit ingests, and a backstop for editors
//! that fire prompt hooks but not a per-write `PostToolUse` hook.
//!
//! Safety properties:
//! - **Best-effort.** Never returns an error and never blocks the hook beyond
//!   the caller-supplied deadline (callers wrap it in a timeout).
//! - **Bounded.** At most [`MAX_DRAIN_FILES_PER_TURN`] files per turn, one
//!   batched POST per project, size-capped per file.
//! - **Cooldown.** A per-machine timestamp file rate-limits drains to at most
//!   one per [`MIN_DRAIN_INTERVAL_SECS`], so calling it on every prompt is
//!   cheap.
//! - **Non-billed.** POSTs carry `x-contextstream-background: true` +
//!   `x-contextstream-ingest-origin: dirty_drain`, landing in the system lane
//!   (consistent with the watcher's `watch` origin and keep-warm's
//!   `keep_warm_daemon`).
//! - **Commit-searchable.** Small / in-turn batches additionally send
//!   `x-contextstream-ingest-wait: committed`, so the non-billed push runs the
//!   server's synchronous lane and a 2xx means the edit is searchable now.
//!   Large idle batches stay on the 202 fast path and are reconciled later.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use mcp_client::{ContextStreamClient, TargetedFileDecision};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Hard cap on files re-ingested in a single drain so a large dirty set never
/// stalls a turn.
const MAX_DRAIN_FILES_PER_TURN: usize = 40;
const MAX_HOOK_RETRIES: usize = 256;
const MAX_HOOK_RETRY_BYTES: u64 = 64 * 1024;

/// Minimum spacing between drains (seconds). Lets every hook call the drain
/// while almost all calls return immediately.
const MIN_DRAIN_INTERVAL_SECS: i64 = 15;

/// Slack applied to the mtime-vs-indexed comparison, matching the search-side
/// `dirty_hints_indicating_drift` rule so the two stay consistent.
const DRIFT_SLACK_SECS: i64 = 2;

/// At or below this many files per root, drains take the synchronous commit
/// lane (the `x-contextstream-ingest-wait: committed` header) so the edits are
/// searchable the instant the drain returns. Larger sets stay on the 202 fast
/// path so a big sync index never blocks the turn.
const SYNC_COMMIT_MAX_FILES: usize = 8;

/// Origin tag forwarded as `x-contextstream-ingest-origin` so the backend
/// classifies these ingests into the system/drain lane (non-billed).
pub(crate) const DRAIN_ORIGIN: &str = "dirty_drain";

/// Watcher submissions share the durable dirty ledger but retain their origin
/// so the long-lived watcher can restore full-scan retry semantics after a
/// restart. Hook/drain submissions continue to use [`DRAIN_ORIGIN`].
pub(crate) const WATCH_ORIGIN: &str = "watch";

/// Retain exact local dirty-file receipts for this many hours. Any eviction
/// first persists a covering full-scan obligation; pending paths are protected
/// until their jobs are reconciled.
const DIRTY_FILE_RETENTION_HOURS: i64 = 12;

/// Bound ordinary dirty hints per root. Pending submission paths are preserved
/// above this limit because dropping them would sever a durable job receipt.
const MAX_DIRTY_FILES_PER_WORKSPACE: usize = 256;

/// Crossing the watcher's exact-delta budget requires a repository-wide scan.
/// Keep this aligned with `watch::WATCH_TARGETED_MAX`; the durable flag makes
/// that decision survive a crash before the debounce window fires.
const WATCH_FULL_SCAN_THRESHOLD: usize = MAX_DIRTY_FILES_PER_WORKSPACE;

/// A receipt that never reaches a terminal job state cannot pin a checkout
/// forever. Expiry removes only the job reference: the exact dirty versions
/// stay present and a full repair is required before they can be cleared.
const PENDING_SUBMISSION_RETENTION_HOURS: i64 = 24;
const PENDING_RESERVATION_RETENTION_MINUTES: i64 = 5;
/// A queued job that failed for credits longer ago than this does not start a
/// credit hold when its receipt is read: credits may have been added since.
const CREDIT_FAILURE_RECENT_MINUTES: i64 = 30;

/// Paths of one checkout whose state on disk the live index remembers
/// (`workspaces[root].observed`), so a later change made outside the agent is
/// noticed (ticket 72415ca7). Past this many, the oldest are forgotten and the
/// checkout is marked for a full scan, as an evicted dirty path is.
const MAX_OBSERVED_PATHS_PER_WORKSPACE: usize = 2048;

/// Changed paths one look at `git status` queues (ticket 0176c376). The rest
/// are queued by the next look: they are still changed and not yet observed.
const MAX_SHELL_CHANGES_PER_CALL: usize = 128;

/// How long `git status` may run before the look gives up and records nothing.
const SHELL_STATUS_TIMEOUT: Duration = Duration::from_millis(1500);

/// The most `git status` output read. Past it the entries read are used and
/// the look says the list was cut.
const MAX_SHELL_STATUS_BYTES: usize = 1024 * 1024;

/// After `git status` ran past its limit in a checkout, it is not run there
/// again for this long: every shell command would otherwise wait for it.
const SHELL_STATUS_PAUSE_MINUTES: i64 = 5;

/// The fingerprint of a path that is not on disk.
const OBSERVED_GONE: &str = "gone";

fn dirty_file_version(value: &Value) -> Option<&str> {
    value
        .get("version")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
}

fn dirty_file_modified_at(value: &Value) -> Option<DateTime<Utc>> {
    value
        .get("modified_at")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

fn new_dirty_file_value(now: DateTime<Utc>) -> Value {
    serde_json::json!({
        "version": Uuid::new_v4().to_string(),
        "modified_at": now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
    })
}

/// Whether a drained batch should take the synchronous commit lane (searchable
/// on return) rather than the 202 fast path. In-turn drains force it; otherwise
/// only small batches commit synchronously so a big set never blocks the turn.
fn use_sync_commit(force_sync: bool, file_count: usize) -> bool {
    force_sync || file_count <= SYNC_COMMIT_MAX_FILES
}

/// Run the drain, bounded by `deadline`. Best-effort: swallows all errors and
/// never blocks the hook longer than `deadline`. Safe to call concurrently
/// with the hook's context fetch (e.g. inside `tokio::join!`).
pub async fn drain_best_effort(deadline: Duration) {
    off_runtime(deadline, run_drain).await;
}

/// Run `drain` off the caller's runtime, and wait for it until `budget` from
/// now has passed. What it came to, or `None` when it did not end in time
/// (or could not be started).
///
/// A hook's runtime has one thread, which what the hook does beside the drain
/// shares: a prompt's context, the tool call the hook runs ahead of. A drain
/// waits for locks other processes hold and for git, and such a wait blocks
/// the thread it runs on, where a timeout cannot cut it. So the drain runs on
/// a thread of its own, every such wait in it ends by the deadline
/// ([`mcp_client::wait_deadline`]), and the caller goes on at the deadline
/// whatever the drain is doing. A drain cut at its deadline ends as one always
/// did: what it reserved is released, and what it did not send waits for the
/// next drain. The same holds for an upload the edit hook makes itself.
pub(crate) async fn off_runtime<F, D, T>(budget: Duration, drain: F) -> Option<T>
where
    F: FnOnce() -> D + Send + 'static,
    D: std::future::Future<Output = T>,
    T: Send + 'static,
{
    let deadline = Instant::now() + budget;
    let (finished, done) = tokio::sync::oneshot::channel::<T>();
    std::thread::Builder::new()
        .name("contextstream-drain".to_string())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let outcome = mcp_client::wait_deadline::within(Some(deadline), || {
                runtime.block_on(async move {
                    tokio::time::timeout_at(deadline.into(), drain()).await.ok()
                })
            });
            if let Some(outcome) = outcome {
                let _ = finished.send(outcome);
            }
        })
        .ok()?;
    tokio::time::timeout_at(deadline.into(), done)
        .await
        .ok()?
        .ok()
}

fn contextstream_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".contextstream"))
}

fn dirty_ledger_path() -> Option<PathBuf> {
    contextstream_dir().map(|dir| dir.join("dirty-files.json"))
}

fn cooldown_path() -> Option<PathBuf> {
    contextstream_dir().map(|d| d.join("dirty-drain.last"))
}

fn persist_dirty_ledger(path: &Path, ledger: &Value) -> bool {
    let Ok(serialized) = serde_json::to_string_pretty(ledger) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let temporary = parent.join(format!(
        ".dirty-files.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    ));
    write_dirty_state(path, &temporary, serialized.as_bytes()).is_ok()
}

fn write_dirty_state(path: &Path, temporary: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temporary)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| std::fs::rename(temporary, path));
    if result.is_ok() {
        if let Some(parent) = path.parent().and_then(|path| File::open(path).ok()) {
            let _ = parent.sync_all();
        }
    } else {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn lock_conflict(error: &io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn lock_dirty_ledger(state_path: &Path, wait: Duration) -> io::Result<File> {
    let deadline = Instant::now() + wait;
    let parent = state_path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    let file = lock_file(&parent.join("dirty-files.lock"))?;
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if lock_conflict(&error) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Serialize each read/modify/write across processes. The operation runs on
/// the current ledger, and a successful mutation reached a synced rename.
fn with_locked_dirty_ledger_at_path<T>(
    state_path: &Path,
    operation: impl FnOnce(&mut Value) -> (T, bool),
) -> Option<T> {
    let lock = lock_dirty_ledger(state_path, Duration::from_millis(40)).ok()?;
    access_dirty_ledger(state_path, lock, operation)
}

fn access_dirty_ledger<T>(
    state_path: &Path,
    lock: File,
    operation: impl FnOnce(&mut Value) -> (T, bool),
) -> Option<T> {
    let mut ledger = std::fs::read_to_string(state_path)
        .ok()
        .and_then(|raw| {
            serde_json::from_str::<Value>(&raw)
                .inspect_err(|error| {
                    tracing::warn!(
                        line = error.line(),
                        column = error.column(),
                        "Invalid dirty-ledger JSON"
                    )
                })
                .ok()
        })
        .unwrap_or_else(|| serde_json::json!({ "workspaces": {} }));
    if ledger
        .get("workspaces")
        .and_then(Value::as_object)
        .is_none()
    {
        ledger["workspaces"] = serde_json::json!({});
    }

    let mut pruned = false;
    if let Some(roots) = ledger["workspaces"].as_object_mut() {
        for entry in roots.values_mut() {
            if let Some(pending) = entry
                .get_mut("pending_submissions")
                .and_then(Value::as_object_mut)
            {
                let before = pending.len();
                pending.retain(|_, item| {
                    item["mode"].as_str() != Some("targeted")
                        || !item["path_versions"]
                            .as_object()
                            .is_some_and(serde_json::Map::is_empty)
                });
                pruned |= pending.len() != before;
            }
        }
    }
    // Releases another process could not write are applied before anything
    // reads the ledger, and their records go once the ledger is saved.
    let (releases, released) = apply_reservation_releases(state_path, &mut ledger);
    let (output, mutated) = operation(&mut ledger);
    let persisted = (!mutated && !pruned && !released) || persist_dirty_ledger(state_path, &ledger);
    if persisted {
        for record in releases {
            let _ = std::fs::remove_file(record);
        }
    }
    let _ = fs2::FileExt::unlock(&lock);
    persisted.then_some(output)
}

/// How long releasing a reservation waits for a ledger another process holds,
/// before it leaves the release for the next process that holds the ledger
/// ([`leave_reservation_release`]). The same wait as recording a hook's edits.
const RELEASE_LEDGER_WAIT: Duration = Duration::from_millis(300);

/// Reservation releases that could not be written to the ledger, one file per
/// reservation, applied by the next process that holds the ledger.
fn reservation_release_dir(ledger: &Path) -> PathBuf {
    ledger.with_file_name("dirty-reservation-releases")
}

#[derive(Serialize, Deserialize)]
struct ReservationRelease {
    root: String,
    key: String,
}

/// Leave the release of reservation `key` of `root` for the next process that
/// holds the ledger: every access applies it before anything reads the ledger.
fn leave_reservation_release(ledger: &Path, root: &str, key: &str) -> io::Result<()> {
    // The key names the record's file: only the reservation ids this module makes.
    if Uuid::parse_str(key).is_err() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = reservation_release_dir(ledger);
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(&ReservationRelease {
        root: root.to_owned(),
        key: key.to_owned(),
    })?;
    write_dirty_state(&dir.join(key), &dir.join(format!(".{key}.tmp")), &bytes)
}

/// Apply the releases left in [`reservation_release_dir`] to `ledger`.
/// Returns the records read, to remove once the ledger is saved, and whether
/// a reservation was released.
fn apply_reservation_releases(state_path: &Path, ledger: &mut Value) -> (Vec<PathBuf>, bool) {
    let Ok(entries) = std::fs::read_dir(reservation_release_dir(state_path)) else {
        return (Vec::new(), false);
    };
    let mut records = Vec::new();
    let mut released = false;
    for entry in entries.flatten() {
        // A name that starts with a dot is a record still being written.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let record = entry.path();
        let release = std::fs::read(&record)
            .ok()
            .filter(|bytes| bytes.len() as u64 <= MAX_HOOK_RETRY_BYTES)
            .and_then(|bytes| serde_json::from_slice::<ReservationRelease>(&bytes).ok());
        if let Some(release) = release {
            released |= release_reservation_in_ledger(ledger, &release.root, &release.key);
        }
        // One that cannot be read releases nothing, and goes too.
        records.push(record);
    }
    (records, released)
}

fn with_locked_dirty_ledger<T>(operation: impl FnOnce(&mut Value) -> (T, bool)) -> Option<T> {
    let state_path = dirty_ledger_path()?;
    with_locked_dirty_ledger_at_path(&state_path, operation)
}

#[derive(Serialize, Deserialize)]
struct HookRetry {
    root: String,
    paths: Vec<String>,
    version: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredHookRetry {
    Batch(HookRetry),
    Single {
        root: String,
        path: String,
        version: String,
    },
}

fn hook_retry_dir(ledger: &Path) -> PathBuf {
    ledger.with_file_name("dirty-hook-retries")
}

fn read_hook_retry(path: &Path) -> Option<HookRetry> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_HOOK_RETRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_HOOK_RETRY_BYTES {
        return None;
    }
    match serde_json::from_slice(&bytes).ok()? {
        StoredHookRetry::Batch(retry) => Some(retry),
        StoredHookRetry::Single {
            root,
            path,
            version,
        } => Some(HookRetry {
            root,
            paths: vec![path],
            version,
        }),
    }
}

fn write_hook_retry(
    dir: &Path,
    slots: &mut impl Iterator<Item = usize>,
    retry: &HookRetry,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(retry)?;
    if bytes.len() as u64 > MAX_HOOK_RETRY_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for slot in slots {
        let record = dir.join(slot.to_string());
        let lock = lock_file(&record.with_extension("lock"))?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => {}
            Err(error) if lock_conflict(&error) => continue,
            Err(error) => return Err(error),
        }
        if record.try_exists()? {
            let _ = fs2::FileExt::unlock(&lock);
            continue;
        }
        // A fixed staging name keeps publication atomic and bounded even if
        // the previous writer stopped before renaming it.
        let staging = record.with_extension("tmp");
        match std::fs::remove_file(&staging) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let written = write_dirty_state(&record, &staging, &bytes);
        let _ = fs2::FileExt::unlock(&lock);
        return written;
    }
    Err(io::Error::other("hook retry spool is full or busy"))
}

fn spool_hook_retries(
    ledger: &Path,
    checkouts: &BTreeMap<String, Vec<String>>,
    bound_roots: &HashSet<String>,
    remaining: &mut usize,
) -> io::Result<()> {
    let dir = hook_retry_dir(ledger);
    std::fs::create_dir_all(&dir)?;
    let mut slots = 0..MAX_HOOK_RETRIES;
    // Protect drain-eligible paths across all checkouts before using any
    // slots for other dirty hints.
    for eligible in [true, false] {
        for (root, paths) in checkouts {
            let bound = bound_roots.contains(root);
            let mut retry = HookRetry {
                root: root.clone(),
                paths: Vec::new(),
                version: Uuid::new_v4().to_string(),
            };
            let empty_size = serde_json::to_vec(&retry)?.len() as u64;
            let mut size = empty_size;
            for path in paths.iter().filter(|path| {
                (bound && super::post_tool_use::path_may_be_indexed(Some(root.as_str()), path))
                    == eligible
            }) {
                let path_size = serde_json::to_vec(path)?.len() as u64;
                if empty_size + path_size > MAX_HOOK_RETRY_BYTES {
                    continue;
                }
                // The empty record already includes both array brackets.
                let separator = u64::from(!retry.paths.is_empty());
                if size + separator + path_size > MAX_HOOK_RETRY_BYTES {
                    write_hook_retry(&dir, &mut slots, &retry)?;
                    *remaining -= retry.paths.len();
                    retry.paths.clear();
                    size = empty_size;
                }
                size += u64::from(!retry.paths.is_empty()) + path_size;
                retry.paths.push(path.clone());
            }
            if !retry.paths.is_empty() {
                write_hook_retry(&dir, &mut slots, &retry)?;
                *remaining -= retry.paths.len();
            }
        }
    }
    Ok(())
}

fn read_dirty_ledger() -> Option<Value> {
    read_dirty_ledger_at_path(&dirty_ledger_path()?)
}

fn read_dirty_ledger_at_path(state_path: &Path) -> Option<Value> {
    let dir = hook_retry_dir(state_path);
    let mut folded = Vec::new();
    let ledger = with_locked_dirty_ledger_at_path(state_path, |ledger| {
        let mut changed = false;
        if dir.is_dir() {
            for slot in 0..MAX_HOOK_RETRIES {
                let record = dir.join(slot.to_string());
                if !record.is_file() {
                    continue;
                }
                let Ok(lock) = lock_file(&record.with_extension("lock")) else {
                    continue;
                };
                if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
                    continue;
                }
                let Some(retry) = read_hook_retry(&record) else {
                    let _ = fs2::FileExt::unlock(&lock);
                    continue;
                };
                let now = Utc::now();
                let modified_at = now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                let files = &ledger["workspaces"][&retry.root]["files"];
                let edits: Vec<_> = retry
                    .paths
                    .iter()
                    .filter(|path| {
                        files.get(path.as_str()).and_then(dirty_file_version)
                            != Some(retry.version.as_str())
                    })
                    .map(|path| {
                        (
                            path.as_str(),
                            serde_json::json!({
                                "version": retry.version,
                                "modified_at": modified_at,
                            }),
                        )
                    })
                    .collect();
                if !edits.is_empty() {
                    record_dirty_versions_in_ledger(ledger, &retry.root, edits, now);
                    changed = true;
                }
                folded.push((record, lock));
            }
        }
        (ledger.clone(), changed)
    })?;
    // Keep these slots locked until persistence is confirmed, so a newer
    // hook cannot replace a file that this drain is about to unlink.
    for (record, lock) in folded {
        let _ = std::fs::remove_file(record);
        let _ = fs2::FileExt::unlock(&lock);
    }
    Some(ledger)
}

fn record_dirty_paths_in_ledger(
    ledger: &mut Value,
    root: &str,
    paths: &[String],
    now: DateTime<Utc>,
) -> BTreeMap<String, String> {
    if paths.is_empty() {
        return BTreeMap::new();
    }
    let edits = paths
        .iter()
        .map(|path| (path.as_str(), new_dirty_file_value(now)));
    record_dirty_versions_in_ledger(ledger, root, edits, now)
}

fn record_dirty_versions_in_ledger<'a>(
    ledger: &mut Value,
    root: &str,
    edits: impl IntoIterator<Item = (&'a str, Value)>,
    now: DateTime<Utc>,
) -> BTreeMap<String, String> {
    if root.trim().is_empty() {
        return BTreeMap::new();
    }
    let now_str = now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let Some(workspaces) = ledger.get_mut("workspaces").and_then(Value::as_object_mut) else {
        return BTreeMap::new();
    };
    let entry = workspaces
        .entry(root.to_string())
        .or_insert_with(|| serde_json::json!({ "updated_at": now_str, "files": {} }));
    if !entry.is_object() {
        *entry = serde_json::json!({ "updated_at": now_str, "files": {} });
    }
    let Some(entry) = entry.as_object_mut() else {
        return BTreeMap::new();
    };
    entry.insert("updated_at".to_string(), Value::String(now_str.clone()));
    entry.insert(
        "generation".to_string(),
        Value::String(Uuid::new_v4().to_string()),
    );
    if entry.get("files").and_then(Value::as_object).is_none() {
        entry.insert("files".to_string(), serde_json::json!({}));
    }

    let full_submission_pending = entry
        .get("pending_submissions")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|submissions| submissions.values())
        .any(|submission| submission.get("mode").and_then(Value::as_str) == Some("full"));
    let protected_paths = entry
        .get("pending_submissions")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|submissions| submissions.values())
        .filter_map(|submission| submission.get("path_versions"))
        .filter_map(Value::as_object)
        .flat_map(|versions| versions.keys().cloned())
        .collect::<HashSet<_>>();
    let (versions, requires_full_scan) = {
        let Some(files) = entry.get_mut("files").and_then(Value::as_object_mut) else {
            return BTreeMap::new();
        };
        let mut recorded_paths = Vec::new();
        for (path, value) in edits
            .into_iter()
            .filter(|(path, _)| !path.trim().is_empty())
        {
            // Version identity is deliberately independent from wall time. A
            // completion for write N must never clear write N+1 merely because
            // the filesystem clock has coarse resolution.
            files.insert(path.to_owned(), value);
            recorded_paths.push(path);
        }

        let cutoff = now - ChronoDuration::hours(DIRTY_FILE_RETENTION_HOURS);
        let before_retention = files.len();
        files.retain(|path, version| {
            protected_paths.contains(path)
                || dirty_file_modified_at(version)
                    .map(|timestamp| timestamp >= cutoff)
                    .unwrap_or(false)
        });
        let retention_evicted = files.len() != before_retention;

        let mut ordinary = files
            .iter()
            .filter(|(path, _)| !protected_paths.contains(*path))
            .filter_map(|(path, version)| {
                dirty_file_modified_at(version).map(|timestamp| (path.clone(), timestamp))
            })
            .collect::<Vec<_>>();
        let capacity_evicted = ordinary.len() > MAX_DIRTY_FILES_PER_WORKSPACE;
        let requires_full_scan = full_submission_pending
            || ordinary.len() > WATCH_FULL_SCAN_THRESHOLD
            || retention_evicted
            || capacity_evicted;
        if ordinary.len() > MAX_DIRTY_FILES_PER_WORKSPACE {
            ordinary.sort_by_key(|(path, timestamp)| {
                (
                    !super::post_tool_use::path_may_be_indexed(Some(root), path),
                    std::cmp::Reverse(*timestamp),
                )
            });
            let keep = ordinary
                .into_iter()
                .take(MAX_DIRTY_FILES_PER_WORKSPACE)
                .map(|(path, _)| path)
                .collect::<HashSet<_>>();
            files.retain(|path, _| protected_paths.contains(path) || keep.contains(path));
        }

        let versions = recorded_paths
            .into_iter()
            .filter_map(|path| {
                files
                    .get(path)
                    .and_then(dirty_file_version)
                    .map(|version| (path.to_owned(), version.to_string()))
            })
            .collect();
        (versions, requires_full_scan)
    };
    if requires_full_scan {
        entry.insert("force_full".to_string(), Value::Bool(true));
    }
    versions
}

/// Persist watcher/hook paths before any async submission can outlive the
/// process. The returned versions are immutable receipts for exactly these
/// edits and must be used when clearing or attaching job IDs.
pub(crate) fn record_dirty_paths(root: &str, paths: &[String]) -> BTreeMap<String, String> {
    with_locked_dirty_ledger(|ledger| record_dirty_edit(ledger, root, paths)).unwrap_or_default()
}

pub(super) fn record_hook_dirty_paths(
    checkouts: &BTreeMap<String, Vec<String>>,
    bound_roots: &HashSet<String>,
) -> BTreeMap<String, String> {
    let Some(path) = dirty_ledger_path() else {
        tracing::warn!(
            "Could not record hook edits because the ContextStream state directory is unavailable"
        );
        return BTreeMap::new();
    };
    record_hook_dirty_paths_at_path(&path, checkouts, bound_roots)
}

fn record_hook_dirty_paths_at_path(
    path: &Path,
    checkouts: &BTreeMap<String, Vec<String>>,
    bound_roots: &HashSet<String>,
) -> BTreeMap<String, String> {
    // What each edited file of a linked checkout looks like now, read before
    // the ledger is locked: a later change to it, made outside the agent, is
    // then noticed by the re-check (ticket 72415ca7).
    let observations: BTreeMap<&String, BTreeMap<String, String>> = checkouts
        .iter()
        .filter(|(root, _)| bound_roots.contains(*root))
        .map(|(root, paths)| (root, observable_fingerprints(root, paths)))
        .collect();
    let recorded = match lock_dirty_ledger(path, Duration::from_millis(300)) {
        Ok(lock) => access_dirty_ledger(path, lock, |ledger| {
            let mut recorded = BTreeMap::new();
            let mut changed = false;
            let now = Utc::now();
            for (root, paths) in checkouts {
                let (versions, updated) = record_dirty_edit(ledger, root, paths);
                recorded.extend(versions);
                changed |= updated;
                if let Some(fingerprints) = observations.get(root) {
                    observe_in_ledger(ledger, root, fingerprints, now);
                }
            }
            (recorded, changed)
        }),
        Err(error) if lock_conflict(&error) => {
            let mut remaining = checkouts.values().map(Vec::len).sum();
            let _ = spool_hook_retries(path, checkouts, bound_roots, &mut remaining);
            if remaining > 0 {
                tracing::warn!(remaining_paths = remaining, "Could not persist all hook retries; the local retry spool is full or unavailable");
            }
            // Retry records have no ledger version until the next drain.
            return BTreeMap::new();
        }
        Err(_) => None,
    };
    recorded.unwrap_or_else(|| {
        tracing::warn!("Could not persist hook edits. Check the ContextStream state directory and re-index the checkout after restoring access.");
        BTreeMap::new()
    })
}

fn record_dirty_edit(
    ledger: &mut Value,
    root: &str,
    paths: &[String],
) -> (BTreeMap<String, String>, bool) {
    let versions = record_dirty_paths_in_ledger(ledger, root, paths, Utc::now());
    prune_all_empty_roots(ledger);
    // An evicted edit may still change the root's covering scan obligation.
    (versions, !root.trim().is_empty() && !paths.is_empty())
}

/// The state of a path on disk, from its metadata alone (no content is read):
/// modification and change times, size and inode, or [`OBSERVED_GONE`]. Also
/// returns the modification time, used to queue the newest changes first.
///
/// `git restore` and `git checkout` write a new file, so its times change even
/// when the size does not.
fn disk_fingerprint(path: &Path) -> (String, Option<u128>) {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (OBSERVED_GONE.to_string(), None)
        }
        // Unreadable now: anything readable later differs from this.
        Err(_) => return ("unreadable".to_string(), None),
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos());
    #[cfg(unix)]
    let fingerprint = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}.{}:{}:{}",
            modified.unwrap_or(0),
            metadata.ctime(),
            metadata.ctime_nsec(),
            metadata.len(),
            metadata.ino()
        )
    };
    #[cfg(not(unix))]
    let fingerprint = format!("{}:{}", modified.unwrap_or(0), metadata.len());
    (fingerprint, modified)
}

/// Whether the live index remembers `path` for `root`: inside the checkout and
/// a kind of file it indexes. Anything else is never recorded or re-checked.
fn observable(root: &str, path: &str) -> bool {
    !root.trim().is_empty()
        && Path::new(path).starts_with(root)
        && super::post_tool_use::path_may_be_indexed(Some(root), path)
}

/// Whether `path` belongs to the checkout `root` itself and not to another
/// checkout linked below it. The nearest `.contextstream/config.json` above a
/// file decides its project (`find_project_config`): `git status` in `root`
/// also lists the files of a folder linked to another project, and queued
/// under `root` they would be sent to the wrong project's index. `seen` keeps
/// the answer per directory for one look.
fn nearest_checkout_is(
    root: &Path,
    path: &Path,
    seen: &mut std::collections::HashMap<PathBuf, bool>,
) -> bool {
    let mut walked = Vec::new();
    let mut belongs = true;
    let mut dir = path.parent();
    while let Some(current) = dir {
        if current == root || !current.starts_with(root) {
            break;
        }
        if let Some(known) = seen.get(current) {
            belongs = *known;
            break;
        }
        walked.push(current.to_path_buf());
        if current.join(".contextstream").join("config.json").exists() {
            belongs = false;
            break;
        }
        dir = current.parent();
    }
    for directory in walked {
        seen.insert(directory, belongs);
    }
    belongs
}

/// Fingerprints of the observable `paths` of `root`, read from disk. Called
/// before the ledger is locked.
fn observable_fingerprints(root: &str, paths: &[String]) -> BTreeMap<String, String> {
    paths
        .iter()
        .filter_map(|path| {
            if observable(root, path) {
                return Some(path.clone());
            }
            // An editor may name the file through a symlinked directory (the
            // root is canonical): its canonical path is the one remembered.
            let path = Path::new(path);
            let canonical = std::fs::canonicalize(path.parent()?)
                .ok()?
                .join(path.file_name()?)
                .to_string_lossy()
                .into_owned();
            observable(root, &canonical).then_some(canonical)
        })
        .map(|path| {
            let fingerprint = disk_fingerprint(Path::new(&path)).0;
            (path, fingerprint)
        })
        .collect()
}

/// The fingerprints the live index remembers for `root`, by path.
fn observed_for_root(ledger: &Value, root: &str) -> BTreeMap<String, String> {
    ledger
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .and_then(|entry| entry.get("observed"))
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|observed| observed.iter())
        .filter_map(|(path, seen)| {
            seen.get("fp")
                .and_then(Value::as_str)
                .map(|fingerprint| (path.clone(), fingerprint.to_string()))
        })
        .collect()
}

/// Remember `fingerprints` for the paths of `root` (an existing entry). Past
/// [`MAX_OBSERVED_PATHS_PER_WORKSPACE`] the oldest are forgotten: a change to
/// a forgotten path would no longer be noticed, so, as for an evicted dirty
/// path, the checkout is marked for a full scan. Returns how many were
/// forgotten.
fn observe_in_ledger(
    ledger: &mut Value,
    root: &str,
    fingerprints: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> usize {
    let Some(entry) = ledger
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
    else {
        return 0;
    };
    let fingerprints = fingerprints
        .iter()
        .filter(|(path, _)| observable(root, path))
        .collect::<Vec<_>>();
    if fingerprints.is_empty() {
        return 0;
    }
    if entry.get("observed").and_then(Value::as_object).is_none() {
        entry.insert("observed".to_string(), serde_json::json!({}));
    }
    let Some(observed) = entry.get_mut("observed").and_then(Value::as_object_mut) else {
        return 0;
    };
    let at = now.timestamp();
    for (path, fingerprint) in &fingerprints {
        observed.insert(
            (*path).clone(),
            serde_json::json!({ "fp": fingerprint, "at": at }),
        );
    }
    let excess = observed
        .len()
        .saturating_sub(MAX_OBSERVED_PATHS_PER_WORKSPACE);
    if excess == 0 {
        return 0;
    }
    let just_seen = fingerprints
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<HashSet<_>>();
    let mut oldest = observed
        .iter()
        .filter(|(path, _)| !just_seen.contains(path.as_str()))
        .map(|(path, seen)| (seen["at"].as_i64().unwrap_or(0), path.clone()))
        .collect::<Vec<_>>();
    oldest.sort_unstable();
    let forgotten = oldest.len().min(excess);
    for (_, path) in oldest.into_iter().take(forgotten) {
        observed.remove(&path);
    }
    if forgotten > 0 {
        entry.insert("force_full".to_string(), Value::Bool(true));
        tracing::warn!(
            forgotten,
            limit = MAX_OBSERVED_PATHS_PER_WORKSPACE,
            "The live index forgot the oldest files it watched in this checkout; a full scan is due"
        );
    }
    forgotten
}

/// Whether `git status` is paused for `root` because it ran past its limit.
fn shell_status_paused(ledger: &Value, root: &str, now: DateTime<Utc>) -> bool {
    ledger
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .and_then(|entry| entry.get("shell_status_paused_until"))
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some_and(|until| until.with_timezone(&Utc) > now)
}

fn pause_shell_status_in_ledger(ledger: &mut Value, root: &str, now: DateTime<Utc>) {
    let Some(workspaces) = ledger.get_mut("workspaces").and_then(Value::as_object_mut) else {
        return;
    };
    let entry = workspaces
        .entry(root.to_string())
        .or_insert_with(|| serde_json::json!({ "files": {} }));
    if let Some(entry) = entry.as_object_mut() {
        let until = now + ChronoDuration::minutes(SHELL_STATUS_PAUSE_MINUTES);
        entry.insert(
            "shell_status_paused_until".to_string(),
            Value::String(until.to_rfc3339()),
        );
    }
}

/// Re-check every path the live index remembers for `root` (ticket 72415ca7):
/// a path whose state on disk changed since (edited, restored with git,
/// deleted) is recorded dirty again with its new fingerprint, so the next
/// drain sends its content, or its deletion. A path that did not change costs
/// one `stat`, done outside the ledger lock. Returns the paths recorded.
///
/// Sending a path again is cheap when its content is what the server already
/// holds: the drain compares it with the checkout's hash manifest and clears
/// it without a request.
pub(crate) fn recheck_observed(root: &str) -> Vec<String> {
    dirty_ledger_path()
        .map(|path| recheck_observed_at_path(&path, root))
        .unwrap_or_default()
}

fn recheck_observed_at_path(state_path: &Path, root: &str) -> Vec<String> {
    let Some(observed) = with_locked_dirty_ledger_at_path(state_path, |ledger| {
        (observed_for_root(ledger, root), false)
    }) else {
        return Vec::new();
    };
    let changed = observed
        .into_iter()
        .filter_map(|(path, seen)| {
            let (now, _) = disk_fingerprint(Path::new(&path));
            (now != seen).then_some((path, now))
        })
        .collect::<BTreeMap<_, _>>();
    if changed.is_empty() {
        return Vec::new();
    }
    let paths = changed.keys().cloned().collect::<Vec<_>>();
    with_locked_dirty_ledger_at_path(state_path, |ledger| {
        let _ = record_dirty_edit(ledger, root, &paths);
        observe_in_ledger(ledger, root, &changed, Utc::now());
        (paths, true)
    })
    .unwrap_or_default()
}

/// What one look at a linked checkout found (tickets 0176c376 and 72415ca7).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CheckoutObservation {
    /// Paths `git status` reports changed since the live index last saw them,
    /// now recorded dirty.
    pub(crate) recorded: Vec<String>,
    /// Changed paths over the bound of one look, left for the next one.
    pub(crate) deferred: usize,
    /// `git status` printed more than was read: more paths may have changed.
    pub(crate) truncated: bool,
    /// `git status` did not answer in time, or could not run.
    pub(crate) status_unavailable: bool,
    /// Paths the live index saw before whose state on disk changed since.
    pub(crate) rechecked: Vec<String>,
}

impl CheckoutObservation {
    fn queued(&self) -> usize {
        self.recorded.len() + self.rechecked.len()
    }
}

/// Record the changed paths `git status` reported for `root` (ticket
/// 0176c376): every observable path the live index has not seen in its
/// current state. At most [`MAX_SHELL_CHANGES_PER_CALL`] per look, and never
/// more than the dirty ledger holds for one checkout, newest first; the rest
/// are counted in `deferred`. Metadata is read before the ledger is locked.
fn record_shell_changes_at_path(
    state_path: &Path,
    root: &str,
    changed_paths: &[String],
) -> CheckoutObservation {
    let mut seen = HashSet::new();
    let mut checkouts = std::collections::HashMap::new();
    let stats = changed_paths
        .iter()
        .filter(|path| {
            observable(root, path)
                && nearest_checkout_is(Path::new(root), Path::new(path), &mut checkouts)
                && seen.insert(path.as_str())
        })
        .map(|path| {
            let (fingerprint, modified) = disk_fingerprint(Path::new(path));
            (path.clone(), fingerprint, modified)
        })
        .collect::<Vec<_>>();
    let mut observation = CheckoutObservation::default();
    if stats.is_empty() {
        return observation;
    }
    with_locked_dirty_ledger_at_path(state_path, |ledger| {
        let observed = observed_for_root(ledger, root);
        let mut changed = stats
            .into_iter()
            .filter(|(path, fingerprint, _)| observed.get(path) != Some(fingerprint))
            .collect::<Vec<_>>();
        if changed.is_empty() {
            return (observation, false);
        }
        // The files this command just wrote are the newest; a deletion has no
        // time and goes first.
        changed.sort_by(|left, right| {
            right
                .2
                .unwrap_or(u128::MAX)
                .cmp(&left.2.unwrap_or(u128::MAX))
                .then_with(|| left.0.cmp(&right.0))
        });
        let changing = changed
            .iter()
            .map(|(path, _, _)| path.as_str())
            .collect::<HashSet<_>>();
        let other_dirty = ledger
            .get("workspaces")
            .and_then(|workspaces| workspaces.get(root))
            .and_then(|entry| entry.get("files"))
            .and_then(Value::as_object)
            .map_or(0, |files| {
                files
                    .keys()
                    .filter(|path| !changing.contains(path.as_str()))
                    .count()
            });
        // Recording past the ledger's bound would evict queued edits and force
        // a full scan; what does not fit waits for the next look.
        let room = MAX_SHELL_CHANGES_PER_CALL
            .min(MAX_DIRTY_FILES_PER_WORKSPACE.saturating_sub(other_dirty));
        // A look never pushes the remembered paths past their bound either.
        // Forgetting the oldest marks the checkout for a full scan, the scan
        // clears what is remembered, and with thousands of changed files the
        // next looks would fill it and force another scan, for as long as the
        // files stay changed. A path not yet remembered that does not fit is
        // left to the full ingest; one already remembered is always queued.
        let mut unseen_room = MAX_OBSERVED_PATHS_PER_WORKSPACE.saturating_sub(observed.len());
        let total = changed.len();
        let mut kept = Vec::new();
        for item in changed {
            if kept.len() >= room {
                break;
            }
            if !observed.contains_key(&item.0) {
                if unseen_room == 0 {
                    continue;
                }
                unseen_room -= 1;
            }
            kept.push(item);
        }
        let changed = kept;
        observation.deferred = total - changed.len();
        if changed.is_empty() {
            return (observation, false);
        }
        let paths = changed
            .iter()
            .map(|(path, _, _)| path.clone())
            .collect::<Vec<_>>();
        let fingerprints = changed
            .into_iter()
            .map(|(path, fingerprint, _)| (path, fingerprint))
            .collect::<BTreeMap<_, _>>();
        let _ = record_dirty_edit(ledger, root, &paths);
        observe_in_ledger(ledger, root, &fingerprints, Utc::now());
        observation.recorded = paths;
        (observation, true)
    })
    .unwrap_or_default()
}

/// Paths named by `git status --porcelain=v1 -z` output, relative to the
/// repository's top level. The second value is true when the output ended in
/// the middle of an entry (it was cut), whose last entry is then dropped.
fn parse_porcelain_z(output: &[u8]) -> (Vec<String>, bool) {
    let mut fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
    // A complete output ends with NUL, leaving one empty field after it.
    let cut = fields.pop().is_some_and(|last| !last.is_empty());
    let mut paths = Vec::new();
    let mut fields = fields.into_iter();
    while let Some(field) = fields.next() {
        if field.len() < 4 || field[2] != b' ' {
            continue;
        }
        let (index, worktree) = (field[0], field[1]);
        let mut named = vec![&field[3..]];
        // A rename or copy names its source in the next field.
        if matches!(index, b'R' | b'C') {
            named.extend(fields.next());
        }
        if index == b'!' && worktree == b'!' {
            continue;
        }
        paths.extend(
            named
                .into_iter()
                .filter_map(|path| std::str::from_utf8(path).ok())
                .filter(|path| !path.is_empty() && !path.ends_with('/'))
                .map(ToString::to_string),
        );
    }
    (paths, cut)
}

enum GitChanges {
    Paths { paths: Vec<String>, truncated: bool },
    TimedOut,
    Unavailable,
}

/// The paths under `root` that `git status` reports as changed (tracked and
/// modified, deleted, staged, or untracked and not ignored), absolute. Bounded
/// by `timeout` and [`MAX_SHELL_STATUS_BYTES`]; a git that runs past its limit
/// is killed, which is safe because optional locks are off: git never takes
/// the checkout's index lock here (ticket 1c22b5c1).
async fn git_changed_paths(root: &str, timeout: Duration) -> GitChanges {
    use tokio::io::AsyncReadExt;

    let started = Instant::now();
    let Some(toplevel) =
        super::git_common::run_git(root, &["rev-parse", "--show-toplevel"], timeout).await
    else {
        return GitChanges::Unavailable;
    };
    let toplevel = PathBuf::from(toplevel.trim());
    let Ok(mut child) = tokio::process::Command::from(mcp_types::git::command())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(root)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=all",
            "--no-renames",
            "--",
            ".",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return GitChanges::Unavailable;
    };
    let Some(stdout) = child.stdout.take() else {
        return GitChanges::Unavailable;
    };
    let finished = tokio::time::timeout(timeout.saturating_sub(started.elapsed()), async {
        let mut output = Vec::new();
        stdout
            .take(MAX_SHELL_STATUS_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .await
            .ok()?;
        if output.len() > MAX_SHELL_STATUS_BYTES {
            let _ = child.kill().await;
            output.truncate(MAX_SHELL_STATUS_BYTES);
            return Some((output, true));
        }
        child
            .wait()
            .await
            .ok()
            .filter(std::process::ExitStatus::success)
            .map(|_| (output, false))
    })
    .await;
    let (output, over) = match finished {
        Ok(Some(read)) => read,
        Ok(None) => return GitChanges::Unavailable,
        Err(_) => return GitChanges::TimedOut,
    };
    let (relative, cut) = parse_porcelain_z(&output);
    GitChanges::Paths {
        paths: relative
            .into_iter()
            .map(|path| toplevel.join(path).to_string_lossy().into_owned())
            .collect(),
        truncated: over || cut,
    }
}

/// One look at the linked checkout `root` (its canonical path, the ledger's
/// key): queue what `git status` shows changed, then re-check what the live
/// index saw before. Bounded by `status_timeout` for git and by the ledger
/// lock for the rest. Never fails: what it could not do is in the result.
async fn observe_checkout_at_path(
    state_path: PathBuf,
    root: String,
    status_timeout: Duration,
) -> CheckoutObservation {
    let paused = {
        let (state_path, root) = (state_path.clone(), root.clone());
        tokio::task::spawn_blocking(move || {
            with_locked_dirty_ledger_at_path(&state_path, |ledger| {
                (shell_status_paused(ledger, &root, Utc::now()), false)
            })
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    };
    let changes = if paused {
        GitChanges::Unavailable
    } else {
        git_changed_paths(&root, status_timeout).await
    };
    tokio::task::spawn_blocking(move || {
        let mut observation = match changes {
            GitChanges::Paths { paths, truncated } => {
                let mut observation = record_shell_changes_at_path(&state_path, &root, &paths);
                observation.truncated = truncated;
                observation
            }
            GitChanges::TimedOut => {
                let _ = with_locked_dirty_ledger_at_path(&state_path, |ledger| {
                    pause_shell_status_in_ledger(ledger, &root, Utc::now());
                    ((), true)
                });
                CheckoutObservation {
                    status_unavailable: true,
                    ..CheckoutObservation::default()
                }
            }
            GitChanges::Unavailable => CheckoutObservation {
                status_unavailable: true,
                ..CheckoutObservation::default()
            },
        };
        observation.rechecked = recheck_observed_at_path(&state_path, &root);
        observation
    })
    .await
    .unwrap_or_default()
}

pub(crate) fn snapshot_dirty_path_versions(
    root: &str,
    paths: &[String],
) -> BTreeMap<String, String> {
    with_locked_dirty_ledger(|ledger| (path_versions_for_root(ledger, root, paths), false))
        .unwrap_or_default()
}

/// Snapshot every durable dirty version for one checkout. Full watcher scans
/// cover the complete repository, so their crash-safe receipt must include
/// paths that were recorded before an overflow, debounce restart, or process
/// crash—not only the bounded in-memory event set that happened to survive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WatchDirtySnapshot {
    pub(crate) path_versions: BTreeMap<String, String>,
    pub(crate) root_version: Option<String>,
    pub(crate) force_full: bool,
}

pub(crate) fn snapshot_watch_dirty(root: &str) -> WatchDirtySnapshot {
    with_locked_dirty_ledger(|ledger| {
        let mutated = ensure_watch_root_generation(ledger, root);
        (watch_dirty_snapshot_for_root(ledger, root), mutated)
    })
    .unwrap_or_default()
}

/// Start (or resume after restart) one repository-wide cursor epoch. The
/// generation is captured exactly once and reused across every capped page.
/// A concurrent edit changes `generation`, but cannot replace this epoch, so
/// the final page detects the mismatch and schedules a new pass from page 1.
pub(crate) fn begin_watch_full_scan(root: &str) -> WatchDirtySnapshot {
    with_locked_dirty_ledger(|ledger| {
        let _ = ensure_watch_root_entry(ledger, root);
        let _ = ensure_watch_root_generation(ledger, root);
        let current_generation = ledger
            .get("workspaces")
            .and_then(|workspaces| workspaces.get(root))
            .and_then(watch_root_version)
            .map(ToString::to_string);
        if let Some(entry) = ledger
            .get_mut("workspaces")
            .and_then(Value::as_object_mut)
            .and_then(|workspaces| workspaces.get_mut(root))
            .and_then(Value::as_object_mut)
        {
            if entry
                .get("full_scan_epoch_version")
                .and_then(Value::as_str)
                .is_none()
            {
                if let Some(generation) = current_generation.as_deref() {
                    entry.insert(
                        "full_scan_epoch_version".to_string(),
                        Value::String(generation.to_string()),
                    );
                }
            }
            entry.insert("force_full".to_string(), Value::Bool(true));
        }
        let mut snapshot = watch_dirty_snapshot_for_root(ledger, root);
        snapshot.root_version = ledger
            .get("workspaces")
            .and_then(|workspaces| workspaces.get(root))
            .and_then(|entry| entry.get("full_scan_epoch_version"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        (snapshot, true)
    })
    .unwrap_or_default()
}

/// Persist a root-only covering obligation. This is used when an exact path
/// cannot be retained (notify overflow, retention/cap eviction, or repair).
pub(crate) fn mark_watch_force_full(root: &str) -> bool {
    mark_watch_roots_force_full(&[root]) == 1
}

/// [`mark_watch_force_full`] for many roots, in one access of the ledger.
/// Returns how many carry the obligation now.
///
/// The watcher asks this for every root it has each time file events are lost,
/// many times a second on a busy machine. The ledger holds the changes of all
/// checkouts and is synced to disk, so it is written once for all of them, and
/// not at all when each root is marked already.
pub(crate) fn mark_watch_roots_force_full<R: AsRef<str>>(roots: &[R]) -> usize {
    dirty_ledger_path().map_or(0, |path| mark_watch_roots_force_full_at_path(&path, roots))
}

fn mark_watch_roots_force_full_at_path<R: AsRef<str>>(state_path: &Path, roots: &[R]) -> usize {
    let roots: Vec<&str> = roots
        .iter()
        .map(AsRef::as_ref)
        .filter(|root| !root.trim().is_empty())
        .collect();
    if roots.is_empty() {
        return 0;
    }
    with_locked_dirty_ledger_at_path(state_path, |ledger| {
        let mut changed = false;
        for root in &roots {
            changed |= ensure_watch_root_entry(ledger, root);
            changed |= ensure_watch_root_generation(ledger, root);
            changed |= outdate_running_full_scan(ledger, root);
            changed |= set_watch_force_full(ledger, root, true);
        }
        (roots.len(), changed)
    })
    .unwrap_or(0)
}

/// Collapse legacy cwd-keyed fragments into the canonical checkout root. Any
/// ambiguity is repaired by a covering full scan; exact receipts and job IDs
/// are preserved so accepted work remains reconcilable.
fn migrate_dirty_root(from: &str, to: &str) -> bool {
    if from.trim().is_empty() || to.trim().is_empty() || from == to {
        return false;
    }
    with_locked_dirty_ledger(|ledger| {
        let Some(source) = ledger
            .get_mut("workspaces")
            .and_then(Value::as_object_mut)
            .and_then(|workspaces| workspaces.remove(from))
        else {
            return (false, false);
        };
        let _ = ensure_watch_root_entry(ledger, to);
        let Some(target) = ledger
            .get_mut("workspaces")
            .and_then(Value::as_object_mut)
            .and_then(|workspaces| workspaces.get_mut(to))
            .and_then(Value::as_object_mut)
        else {
            return (false, false);
        };

        if let Some(source_files) = source.get("files").and_then(Value::as_object) {
            if target.get("files").and_then(Value::as_object).is_none() {
                target.insert("files".to_string(), serde_json::json!({}));
            }
            if let Some(target_files) = target.get_mut("files").and_then(Value::as_object_mut) {
                for (path, receipt) in source_files {
                    target_files
                        .entry(path.clone())
                        .or_insert_with(|| receipt.clone());
                }
            }
        }
        if let Some(source_observed) = source.get("observed").and_then(Value::as_object) {
            if target.get("observed").and_then(Value::as_object).is_none() {
                target.insert("observed".to_string(), serde_json::json!({}));
            }
            if let Some(target_observed) = target.get_mut("observed").and_then(Value::as_object_mut)
            {
                for (path, seen) in source_observed {
                    target_observed
                        .entry(path.clone())
                        .or_insert_with(|| seen.clone());
                }
            }
        }
        if let Some(source_pending) = source.get("pending_submissions").and_then(Value::as_object) {
            if target
                .get("pending_submissions")
                .and_then(Value::as_object)
                .is_none()
            {
                target.insert("pending_submissions".to_string(), serde_json::json!({}));
            }
            if let Some(target_pending) = target
                .get_mut("pending_submissions")
                .and_then(Value::as_object_mut)
            {
                for (key, receipt) in source_pending {
                    let key = if target_pending.contains_key(key) {
                        Uuid::new_v4().to_string()
                    } else {
                        key.clone()
                    };
                    target_pending.insert(key, receipt.clone());
                }
            }
        }
        target.insert("force_full".to_string(), Value::Bool(true));
        target.insert(
            "generation".to_string(),
            Value::String(Uuid::new_v4().to_string()),
        );
        target.insert(
            "updated_at".to_string(),
            Value::String(Utc::now().to_rfc3339()),
        );
        target.remove("full_scan_epoch_version");
        (true, true)
    })
    .unwrap_or(false)
}

/// Whether a drain is due given the last-run timestamp. Pure for testing.
fn due_for_drain(last_run: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    match last_run {
        Some(last) => now.signed_duration_since(last).num_seconds() >= MIN_DRAIN_INTERVAL_SECS,
        None => true,
    }
}

/// Stamp the cooldown: a drain runs now.
fn stamp_drain_slot() {
    let Some(path) = cooldown_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, Utc::now().to_rfc3339());
}

/// Read + check the cooldown, stamping it when due. Returns true if the caller
/// should proceed with a drain.
fn claim_drain_slot() -> bool {
    let Some(path) = cooldown_path() else {
        return false;
    };
    let last_run = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|dt| dt.with_timezone(&Utc));
    if !due_for_drain(last_run, Utc::now()) {
        return false;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, Utc::now().to_rfc3339());
    true
}

/// One dirty entry under consideration: an absolute path plus the time the
/// edit was recorded in `dirty-files.json` (effectively its mtime).
#[derive(Debug, Clone)]
struct DirtyEntry {
    abs_path: String,
    modified_at: Option<DateTime<Utc>>,
}

/// One durable async submission. Paths are paired with the exact dirty-ledger
/// timestamp that was submitted so a later completion can never clear a newer
/// edit of the same file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingSubmission {
    key: String,
    project_id: Uuid,
    workspace_id: Uuid,
    job_ids: Vec<Uuid>,
    path_versions: BTreeMap<String, String>,
    origin: String,
    mode: PendingSubmissionMode,
    root_version: Option<String>,
    checkout_guard: Option<String>,
    scan_complete: bool,
    jobs_completed: bool,
    reserved: bool,
    /// A reservation whose process is gone: nothing will finish or cancel it
    /// ([`reservation_abandoned`]).
    abandoned: bool,
    submitted_at: Option<DateTime<Utc>>,
    /// SHA-256 of each file this submission sent, by relative path. Recorded
    /// in the checkout's hash manifest once its jobs complete, so a later full
    /// scan does not send the same bytes again.
    content_hashes: BTreeMap<String, String>,
    /// Relative paths this submission deleted, for the same manifest update.
    deleted_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingSubmissionMode {
    Targeted,
    Full,
}

impl PendingSubmissionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Targeted => "targeted",
            Self::Full => "full",
        }
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("full") => Self::Full,
            _ => Self::Targeted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchSubmissionRetry {
    pub(crate) paths: Vec<String>,
    pub(crate) mode: PendingSubmissionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobTerminalState {
    Completed,
    Failed,
    Pending,
    Unknown,
}

/// Whether the process that made this reservation is gone. A reservation is
/// finished or cancelled by the call that made it; a hook process the editor
/// killed at its timeout does neither, and the receipt then protected its
/// paths from every later upload until it expired
/// ([`PENDING_RESERVATION_RETENTION_MINUTES`]). A receipt that names no owner
/// (an older client wrote it) is not known to be abandoned and expires as
/// before.
fn reservation_abandoned(receipt: &Value) -> bool {
    let Some(pid) = receipt
        .get("owner_pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
    else {
        return false;
    };
    let start = receipt.get("owner_start").and_then(Value::as_u64);
    !super::run_progress::process_alive(pid, start)
}

/// Release every reservation of `root` whose process is gone, as an expired
/// one is released: only the receipt goes, and the exact dirty versions stay
/// for the next upload. True when one was released.
fn release_abandoned_reservations(data: &mut Value, root: &str) -> bool {
    let mut released = false;
    for submission in pending_submissions_for_root(data, root) {
        if submission.abandoned {
            released |=
                apply_pending_resolution(data, root, &submission, PendingResolution::Retry).0;
        }
    }
    released
}

fn pending_submissions_for_root(data: &Value, root: &str) -> Vec<PendingSubmission> {
    let Some(submissions) = data
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .and_then(|entry| entry.get("pending_submissions"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };

    submissions
        .iter()
        .filter_map(|(key, value)| {
            let project_id = value
                .get("project_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok())?;
            let workspace_id = value
                .get("workspace_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok())?;
            let job_ids = value
                .get("job_ids")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|raw| Uuid::parse_str(raw).ok())
                .collect::<Vec<_>>();
            let jobs_completed = value
                .get("jobs_completed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reserved = value
                .get("reserved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if job_ids.is_empty() && !jobs_completed && !reserved {
                return None;
            }
            let mode = PendingSubmissionMode::parse(value.get("mode").and_then(Value::as_str));
            let path_versions = value
                .get("path_versions")
                .and_then(Value::as_object)?
                .iter()
                .filter_map(|(path, version)| {
                    version
                        .as_str()
                        .map(|version| (path.clone(), version.to_string()))
                })
                .collect::<BTreeMap<_, _>>();
            if path_versions.is_empty() && mode != PendingSubmissionMode::Full {
                return None;
            }
            Some(PendingSubmission {
                key: key.clone(),
                project_id,
                workspace_id,
                job_ids,
                path_versions,
                origin: value
                    .get("origin")
                    .and_then(Value::as_str)
                    .unwrap_or(DRAIN_ORIGIN)
                    .to_string(),
                mode,
                root_version: value
                    .get("root_version")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                checkout_guard: value
                    .get("checkout_guard")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                scan_complete: value
                    .get("scan_complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(mode == PendingSubmissionMode::Targeted),
                jobs_completed,
                reserved,
                abandoned: reserved && reservation_abandoned(value),
                submitted_at: value
                    .get("submitted_at")
                    .and_then(Value::as_str)
                    .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                    .map(|timestamp| timestamp.with_timezone(&Utc)),
                content_hashes: value
                    .get("content_hashes")
                    .and_then(Value::as_object)
                    .map(|hashes| {
                        hashes
                            .iter()
                            .filter_map(|(path, hash)| {
                                hash.as_str().map(|hash| (path.clone(), hash.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                deleted_paths: value
                    .get("deleted_paths")
                    .and_then(Value::as_array)
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

fn path_versions_for_root(data: &Value, root: &str, paths: &[String]) -> BTreeMap<String, String> {
    let Some(files) = data
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .and_then(|entry| entry.get("files"))
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
    paths
        .iter()
        .filter_map(|path| {
            files
                .get(path)
                .and_then(dirty_file_version)
                .map(|version| (path.clone(), version.to_string()))
        })
        .collect()
}

fn all_path_versions_for_root(data: &Value, root: &str) -> BTreeMap<String, String> {
    data.get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .and_then(|entry| entry.get("files"))
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|files| files.iter())
        .filter_map(|(path, version)| {
            dirty_file_version(version).map(|version| (path.clone(), version.to_string()))
        })
        .collect()
}

fn watch_dirty_snapshot_for_root(data: &Value, root: &str) -> WatchDirtySnapshot {
    let entry = data
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root));
    WatchDirtySnapshot {
        path_versions: all_path_versions_for_root(data, root),
        root_version: entry.and_then(watch_root_version).map(ToString::to_string),
        force_full: entry
            .and_then(|entry| entry.get("force_full"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn watch_root_version(entry: &Value) -> Option<&str> {
    entry
        .get("generation")
        .and_then(Value::as_str)
        .or_else(|| entry.get("updated_at").and_then(Value::as_str))
}

fn ensure_watch_root_entry(data: &mut Value, root: &str) -> bool {
    if root.trim().is_empty() {
        return false;
    }
    if data.get("workspaces").and_then(Value::as_object).is_none() {
        data["workspaces"] = serde_json::json!({});
    }
    let Some(workspaces) = data.get_mut("workspaces").and_then(Value::as_object_mut) else {
        return false;
    };
    if workspaces.get(root).and_then(Value::as_object).is_some() {
        return false;
    }
    workspaces.insert(
        root.to_string(),
        serde_json::json!({
            "updated_at": Utc::now().to_rfc3339(),
            "generation": Uuid::new_v4().to_string(),
            "force_full": true,
            "files": {},
            "pending_submissions": {},
        }),
    );
    true
}

/// Upgrade legacy dirty-ledger roots to an opaque generation before a watcher
/// snapshots them. Wall-clock timestamps remain useful for drift selection,
/// but an opaque generation cannot collide or move backwards when two edits
/// happen within the same clock tick.
fn ensure_watch_root_generation(data: &mut Value, root: &str) -> bool {
    let Some(entry) = data
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    if entry.get("generation").and_then(Value::as_str).is_some() {
        return false;
    }
    entry.insert(
        "generation".to_string(),
        Value::String(Uuid::new_v4().to_string()),
    );
    true
}

#[cfg(test)]
fn add_pending_submission(
    data: &mut Value,
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
    job_ids: &[Uuid],
    paths: &[String],
) -> bool {
    let path_versions = path_versions_for_root(data, root, paths);
    add_pending_submission_with_versions(
        data,
        root,
        project_id,
        workspace_id,
        job_ids,
        &path_versions,
        DRAIN_ORIGIN,
        PendingSubmissionMode::Targeted,
        None,
        None,
        true,
        false,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn add_pending_submission_with_versions(
    data: &mut Value,
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
    job_ids: &[Uuid],
    path_versions: &BTreeMap<String, String>,
    origin: &str,
    mode: PendingSubmissionMode,
    root_version: Option<&str>,
    checkout_guard: Option<&str>,
    scan_complete: bool,
    jobs_completed: bool,
) -> bool {
    if job_ids.is_empty() && !jobs_completed {
        return false;
    }
    if path_versions.is_empty() && mode != PendingSubmissionMode::Full {
        return false;
    }
    if pending_submissions_for_root(data, root)
        .into_iter()
        .any(|submission| {
            submission.project_id == project_id && submission.workspace_id == workspace_id
        })
    {
        return false;
    }
    let Some(entry) = data
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    if entry
        .get("pending_submissions")
        .and_then(Value::as_object)
        .is_none()
    {
        entry.insert("pending_submissions".to_string(), serde_json::json!({}));
    }
    if mode == PendingSubmissionMode::Full {
        entry.insert("force_full".to_string(), Value::Bool(true));
    }
    let Some(submissions) = entry
        .get_mut("pending_submissions")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let key = Uuid::new_v4().to_string();
    submissions.insert(
        key,
        serde_json::json!({
            "project_id": project_id,
            "workspace_id": workspace_id,
            "job_ids": job_ids,
            "path_versions": path_versions,
            "origin": origin,
            "mode": mode.as_str(),
            "root_version": root_version,
            "checkout_guard": checkout_guard,
            "scan_complete": scan_complete,
            "jobs_completed": jobs_completed,
            "reserved": false,
            "submitted_at": Utc::now().to_rfc3339(),
        }),
    );
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingSubmissionReservation {
    key: String,
    pub(crate) path_versions: BTreeMap<String, String>,
}

/// Atomically reserve the single in-flight slot for one checkout scope before
/// local bytes are read or a request is sent. A process crash leaves a bounded
/// reservation that protects its exact paths; expiry converts it into retry
/// work without clearing evidence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reserve_pending_submission(
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
    path_versions: &BTreeMap<String, String>,
    origin: &str,
    mode: PendingSubmissionMode,
    root_version: Option<&str>,
    checkout_guard: Option<&str>,
    scan_complete: bool,
) -> Option<PendingSubmissionReservation> {
    with_locked_dirty_ledger(|ledger| {
        reserve_pending_submission_in_ledger(
            ledger,
            root,
            project_id,
            workspace_id,
            path_versions,
            origin,
            mode,
            root_version,
            checkout_guard,
            scan_complete,
        )
    })
    .flatten()
}

#[allow(clippy::too_many_arguments)]
fn reserve_pending_submission_in_ledger(
    ledger: &mut Value,
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
    path_versions: &BTreeMap<String, String>,
    origin: &str,
    mode: PendingSubmissionMode,
    root_version: Option<&str>,
    checkout_guard: Option<&str>,
    scan_complete: bool,
) -> (Option<PendingSubmissionReservation>, bool) {
    if root.trim().is_empty() || (path_versions.is_empty() && mode != PendingSubmissionMode::Full) {
        return (None, false);
    }
    // A reservation nobody will finish must not refuse this one (ticket
    // f5d0441c). Whatever follows, the release is written.
    let released = release_abandoned_reservations(ledger, root);
    let _ = ensure_watch_root_entry(ledger, root);
    let mut versions = path_versions.clone();
    for submission in pending_submissions_for_root(ledger, root)
        .into_iter()
        .filter(|submission| {
            submission.project_id == project_id && submission.workspace_id == workspace_id
        })
    {
        if submission.reserved
            && (mode == PendingSubmissionMode::Full
                || submission.mode == PendingSubmissionMode::Full)
        {
            return (None, released);
        }
        if mode == PendingSubmissionMode::Targeted
            && submission.mode == PendingSubmissionMode::Targeted
        {
            if origin == WATCH_ORIGIN {
                versions.retain(|path, _| !submission.path_versions.contains_key(path));
            } else if versions
                .keys()
                .any(|path| submission.path_versions.contains_key(path))
            {
                return (None, released);
            }
        }
    }
    if mode == PendingSubmissionMode::Targeted && versions.is_empty() {
        return (None, released);
    }
    let Some(entry) = ledger
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
    else {
        return (None, released);
    };
    if entry
        .get("pending_submissions")
        .and_then(Value::as_object)
        .is_none()
    {
        entry.insert("pending_submissions".to_string(), serde_json::json!({}));
    }
    if mode == PendingSubmissionMode::Full {
        entry.insert("force_full".to_string(), Value::Bool(true));
    }
    let Some(submissions) = entry
        .get_mut("pending_submissions")
        .and_then(Value::as_object_mut)
    else {
        return (None, released);
    };
    let key = Uuid::new_v4().to_string();
    let owner_pid = std::process::id();
    submissions.insert(
        key.clone(),
        serde_json::json!({
            "project_id": project_id,
            "workspace_id": workspace_id,
            "job_ids": [],
            "path_versions": versions,
            "origin": origin,
            "mode": mode.as_str(),
            "root_version": root_version,
            "checkout_guard": checkout_guard,
            "scan_complete": scan_complete,
            "jobs_completed": false,
            "reserved": true,
            // Who holds it: once that process is gone, the reservation is
            // released (`reservation_abandoned`).
            "owner_pid": owner_pid,
            "owner_start": super::run_progress::process_start(owner_pid),
            "submitted_at": Utc::now().to_rfc3339(),
        }),
    );
    (
        Some(PendingSubmissionReservation {
            key,
            path_versions: versions,
        }),
        true,
    )
}

pub(crate) fn finalize_pending_submission(
    root: &str,
    reservation: &PendingSubmissionReservation,
    job_ids: &[Uuid],
    jobs_completed: bool,
    scan_complete: Option<bool>,
) -> bool {
    if job_ids.is_empty() && !jobs_completed {
        return false;
    }
    with_locked_dirty_ledger(|ledger| {
        let Some(receipt) = ledger
            .get_mut("workspaces")
            .and_then(Value::as_object_mut)
            .and_then(|workspaces| workspaces.get_mut(root))
            .and_then(|entry| entry.get_mut("pending_submissions"))
            .and_then(Value::as_object_mut)
            .and_then(|submissions| submissions.get_mut(&reservation.key))
            .and_then(Value::as_object_mut)
        else {
            return (false, false);
        };
        if !receipt
            .get("reserved")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return (false, false);
        }
        receipt.insert("job_ids".to_string(), serde_json::json!(job_ids));
        receipt.insert("jobs_completed".to_string(), Value::Bool(jobs_completed));
        if let Some(scan_complete) = scan_complete {
            receipt.insert("scan_complete".to_string(), Value::Bool(scan_complete));
        }
        receipt.insert("reserved".to_string(), Value::Bool(false));
        receipt.insert(
            "submitted_at".to_string(),
            Value::String(Utc::now().to_rfc3339()),
        );
        (true, true)
    })
    .unwrap_or(false)
}

/// Complete a reservation whose client call committed or settled locally.
/// Returns whether another full pass is required, or None if the reservation
/// disappeared or could not be persisted.
pub(crate) fn complete_reserved_submission(
    root: &str,
    reservation: &PendingSubmissionReservation,
    scan_complete: bool,
) -> Option<bool> {
    with_locked_dirty_ledger(|ledger| {
        let submission = pending_submissions_for_root(ledger, root)
            .into_iter()
            .find(|submission| submission.key == reservation.key && submission.reserved);
        let Some(submission) = submission else {
            return (None, false);
        };
        let retry = apply_committed_watch_versions(
            ledger,
            root,
            &submission.path_versions,
            submission.mode,
            submission.root_version.as_deref(),
            scan_complete,
        );
        let applied = remove_pending_submission(ledger, root, &submission.key);
        if applied {
            prune_empty_root(ledger, root);
        }
        (applied.then_some(retry), applied)
    })
    .flatten()
}

/// Finish only the paths the client settled or has a durable job for.
pub(crate) fn finish_exact_ingest(
    root: &str,
    checkout: &str,
    reservation: &PendingSubmissionReservation,
    outcome: &mcp_client::client::HookIngestOutcome,
) -> bool {
    if !outcome.deferred_paths.is_empty() {
        let deferred: HashSet<&str> = outcome.deferred_paths.iter().map(String::as_str).collect();
        let trimmed = with_locked_dirty_ledger(|ledger| {
            let Some(versions) = ledger
                .get_mut("workspaces")
                .and_then(|roots| roots.get_mut(root))
                .and_then(|entry| entry.get_mut("pending_submissions"))
                .and_then(|pending| pending.get_mut(&reservation.key))
                .and_then(|receipt| receipt.get_mut("path_versions"))
                .and_then(Value::as_object_mut)
            else {
                return (None, false);
            };
            versions.retain(|path, _| {
                ContextStreamClient::safe_project_relative_path(checkout, path, false)
                    .is_some_and(|relative| !deferred.contains(relative.as_str()))
            });
            let empty = versions.is_empty();
            if empty {
                remove_pending_submission(ledger, root, &reservation.key);
                prune_empty_root(ledger, root);
            }
            (Some(empty), true)
        })
        .flatten();
        match trimmed {
            Some(true) => return true,
            Some(false) => {}
            None => return false,
        }
    }
    if outcome.committed {
        complete_reserved_submission(root, reservation, true).is_some()
    } else {
        finalize_pending_submission(root, reservation, &outcome.job_ids, false, Some(true))
    }
}

#[cfg(test)]
fn set_submission_content(
    data: &mut Value,
    root: &str,
    key: &str,
    content_hashes: &BTreeMap<String, String>,
    deleted_paths: &[String],
) -> bool {
    let Some(receipt) = data
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(|entry| entry.get_mut("pending_submissions"))
        .and_then(Value::as_object_mut)
        .and_then(|submissions| submissions.get_mut(key))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    receipt.insert(
        "content_hashes".to_string(),
        serde_json::json!(content_hashes),
    );
    receipt.insert(
        "deleted_paths".to_string(),
        serde_json::json!(deleted_paths),
    );
    true
}

/// A reservation, held for as long as the upload it protects is running.
///
/// The drain is cut at its caller's deadline (1.2 s after an edit, 2 s on a
/// prompt): the future is dropped wherever it stands. Dropped between the
/// reservation and its outcome, it left a receipt that said `reserved` with no
/// job, which kept its paths out of every later upload until it expired, five
/// minutes later and only if a drain ran by then. Dropped before
/// [`ReservationHold::settle`], the hold releases the reservation at once: the
/// receipt goes and the exact dirty versions stay, so the next drain sends
/// them. Sending the same bytes twice is safe; a job the server did accept is
/// simply not waited for.
pub(crate) struct ReservationHold {
    state_path: Option<PathBuf>,
    root: String,
    reservation: Option<PendingSubmissionReservation>,
}

impl ReservationHold {
    pub(crate) fn new(root: &str, reservation: PendingSubmissionReservation) -> Self {
        Self::at_path(dirty_ledger_path(), root, reservation)
    }

    fn at_path(
        state_path: Option<PathBuf>,
        root: &str,
        reservation: PendingSubmissionReservation,
    ) -> Self {
        Self {
            state_path,
            root: root.to_owned(),
            reservation: Some(reservation),
        }
    }

    /// The upload ended, and its outcome is about to be written by the caller
    /// (finished or cancelled): nothing is left for the hold to release.
    pub(crate) fn settle(mut self) -> PendingSubmissionReservation {
        self.reservation
            .take()
            .expect("a hold keeps its reservation until it is settled")
    }
}

impl Drop for ReservationHold {
    fn drop(&mut self) {
        let (Some(reservation), Some(state_path)) = (self.reservation.take(), &self.state_path)
        else {
            return;
        };
        let _ = cancel_pending_submission_at_path(state_path, &self.root, &reservation);
    }
}

pub(crate) fn cancel_pending_submission(
    root: &str,
    reservation: &PendingSubmissionReservation,
) -> bool {
    dirty_ledger_path()
        .is_some_and(|path| cancel_pending_submission_at_path(&path, root, reservation))
}

/// Release a reservation. When another process holds the ledger for longer
/// than [`RELEASE_LEDGER_WAIT`], the release is left for the next process
/// that holds it, which applies it before anything reads the ledger: a
/// release that gave up kept the reservation, protecting its paths and
/// holding searches, until it expired. True once the release is written or
/// left.
fn cancel_pending_submission_at_path(
    state_path: &Path,
    root: &str,
    reservation: &PendingSubmissionReservation,
) -> bool {
    match lock_dirty_ledger(state_path, RELEASE_LEDGER_WAIT) {
        Ok(lock) => access_dirty_ledger(state_path, lock, |ledger| {
            let released = release_reservation_in_ledger(ledger, root, &reservation.key);
            (released, released)
        })
        .unwrap_or(false),
        Err(error) if lock_conflict(&error) => {
            match leave_reservation_release(state_path, root, &reservation.key) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Could not leave a reservation release for the next drain; the reservation lapses when it expires"
                    );
                    false
                }
            }
        }
        Err(_) => false,
    }
}

/// Remove reservation `key` of `root`: only its receipt goes, and the exact
/// dirty versions stay for the next upload. True when it was there.
fn release_reservation_in_ledger(ledger: &mut Value, root: &str, key: &str) -> bool {
    let submission = pending_submissions_for_root(ledger, root)
        .into_iter()
        .find(|submission| submission.key == key);
    let Some(submission) = submission else {
        return false;
    };
    let removed = remove_pending_submission(ledger, root, key);
    if submission.mode == PendingSubmissionMode::Full {
        set_watch_force_full(ledger, root, true);
        reset_full_scan_epoch(ledger, root);
    }
    if removed {
        prune_empty_root(ledger, root);
    }
    removed
}

fn remove_pending_submission(data: &mut Value, root: &str, key: &str) -> bool {
    data.get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(|entry| entry.get_mut("pending_submissions"))
        .and_then(Value::as_object_mut)
        .and_then(|submissions| submissions.remove(key))
        .is_some()
}

fn prune_empty_root(data: &mut Value, root: &str) {
    let should_prune = data
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .is_some_and(|entry| {
            entry
                .get("files")
                .and_then(Value::as_object)
                .is_none_or(serde_json::Map::is_empty)
                && entry
                    .get("pending_submissions")
                    .and_then(Value::as_object)
                    .is_none_or(serde_json::Map::is_empty)
                && !entry
                    .get("force_full")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                && entry.get("full_scan_epoch_version").is_none()
                // What the live index saw is kept with no edit queued: it is
                // what notices a later restore (ticket 72415ca7).
                && entry
                    .get("observed")
                    .and_then(Value::as_object)
                    .is_none_or(serde_json::Map::is_empty)
                && !shell_status_paused(data, root, Utc::now())
        });
    if should_prune {
        if let Some(workspaces) = data.get_mut("workspaces").and_then(Value::as_object_mut) {
            workspaces.remove(root);
        }
    }
}

fn prune_all_empty_roots(data: &mut Value) {
    let roots = data
        .get("workspaces")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|workspaces| workspaces.keys().cloned())
        .collect::<Vec<_>>();
    for root in roots {
        prune_empty_root(data, &root);
    }
}

fn remove_drained_path_versions(
    data: &mut Value,
    root: &str,
    submitted: &BTreeMap<String, String>,
) {
    let Some(files) = data
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(|entry| entry.get_mut("files"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    files.retain(|path, current_version| {
        submitted.get(path).is_none_or(|submitted_version| {
            dirty_file_version(current_version) != Some(submitted_version)
        })
    });
}

/// Returns whether that changed the ledger.
fn set_watch_force_full(data: &mut Value, root: &str, force_full: bool) -> bool {
    data.get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
        .is_some_and(|entry| {
            entry.insert("force_full".to_string(), Value::Bool(force_full))
                != Some(Value::Bool(force_full))
        })
}

/// A full scan under way may have read a file before the change that was lost,
/// so its end must not take away the obligation set for that loss. The root
/// gets a new generation, as an edit gives it, and the end of the scan asks for
/// another pass. Once per scan: from the second loss on the two differ already.
/// Returns whether that changed the ledger.
fn outdate_running_full_scan(data: &mut Value, root: &str) -> bool {
    let Some(entry) = data
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let scanned = entry.get("full_scan_epoch_version").and_then(Value::as_str);
    if scanned.is_none() || scanned != entry.get("generation").and_then(Value::as_str) {
        return false;
    }
    entry.insert(
        "generation".to_string(),
        Value::String(Uuid::new_v4().to_string()),
    );
    true
}

fn reset_full_scan_epoch(data: &mut Value, root: &str) {
    if let Some(entry) = data
        .get_mut("workspaces")
        .and_then(Value::as_object_mut)
        .and_then(|workspaces| workspaces.get_mut(root))
        .and_then(Value::as_object_mut)
    {
        entry.remove("full_scan_epoch_version");
    }
}

/// Apply the dirty-version side of a proven watcher commit. Returns whether a
/// further full scan is required. A complete full scan may clear the whole
/// bounded ledger only when no edit changed the opaque root generation while
/// the scan/request/attestation was in flight. Partial cursor pages and
/// generation mismatches retain a durable full-scan obligation.
fn apply_committed_watch_versions(
    data: &mut Value,
    root: &str,
    submitted: &BTreeMap<String, String>,
    mode: PendingSubmissionMode,
    root_version: Option<&str>,
    scan_complete: bool,
) -> bool {
    if mode == PendingSubmissionMode::Targeted {
        remove_drained_path_versions(data, root, submitted);
        return false;
    }

    if !scan_complete {
        set_watch_force_full(data, root, true);
        return true;
    }

    let current_root_version = data
        .get("workspaces")
        .and_then(|workspaces| workspaces.get(root))
        .and_then(watch_root_version);
    if root_version.is_some() && current_root_version == root_version {
        if let Some(entry) = data
            .get_mut("workspaces")
            .and_then(Value::as_object_mut)
            .and_then(|workspaces| workspaces.get_mut(root))
            .and_then(Value::as_object_mut)
        {
            entry.insert("files".to_string(), serde_json::json!({}));
            entry.insert("force_full".to_string(), Value::Bool(false));
            entry.remove("full_scan_epoch_version");
            // The index now matches the whole checkout; nothing the live
            // index sent before needs re-checking (ticket 72415ca7).
            entry.remove("observed");
        }
        false
    } else {
        remove_drained_path_versions(data, root, submitted);
        set_watch_force_full(data, root, true);
        reset_full_scan_epoch(data, root);
        true
    }
}

fn pending_submission_is_current(data: &Value, root: &str, expected: &PendingSubmission) -> bool {
    pending_submissions_for_root(data, root)
        .into_iter()
        .any(|current| current == *expected)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingResolution {
    Completed,
    Retry,
}

/// Apply a terminal resolution only when the durable receipt still exactly
/// matches the snapshot that was polled. This makes concurrent watcher/drain
/// reconcilers idempotent and prevents a stale completion from clearing a
/// replacement submission or a newer path version.
fn apply_pending_resolution(
    data: &mut Value,
    root: &str,
    submission: &PendingSubmission,
    resolution: PendingResolution,
) -> (bool, bool) {
    if !pending_submission_is_current(data, root, submission) {
        return (false, false);
    }
    let retry_required = match resolution {
        PendingResolution::Completed => apply_committed_watch_versions(
            data,
            root,
            &submission.path_versions,
            submission.mode,
            submission.root_version.as_deref(),
            submission.scan_complete,
        ),
        PendingResolution::Retry => {
            if submission.mode == PendingSubmissionMode::Full {
                set_watch_force_full(data, root, true);
                reset_full_scan_epoch(data, root);
            }
            true
        }
    };
    let applied = remove_pending_submission(data, root, &submission.key);
    if applied {
        prune_empty_root(data, root);
    }
    (applied, applied && retry_required)
}

pub(crate) fn watch_retry_snapshot(
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
) -> WatchDirtySnapshot {
    with_locked_dirty_ledger(|ledger| {
        let changed = ensure_watch_root_generation(ledger, root);
        (
            watch_retry_snapshot_in_ledger(ledger, root, project_id, workspace_id),
            changed,
        )
    })
    .unwrap_or_default()
}

fn watch_retry_snapshot_in_ledger(
    ledger: &Value,
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
) -> WatchDirtySnapshot {
    let mut snapshot = watch_dirty_snapshot_for_root(ledger, root);
    for submission in pending_submissions_for_root(ledger, root)
        .into_iter()
        .filter(|submission| {
            submission.project_id == project_id && submission.workspace_id == workspace_id
        })
    {
        if submission.reserved && submission.mode == PendingSubmissionMode::Full {
            return WatchDirtySnapshot::default();
        }
        if submission.mode == PendingSubmissionMode::Targeted {
            snapshot
                .path_versions
                .retain(|path, _| !submission.path_versions.contains_key(path));
        }
    }
    snapshot
}

fn ingest_job_terminal_state(progress: &Value) -> JobTerminalState {
    let status = progress
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .trim()
        .to_ascii_lowercase();
    let has_failure_count = progress
        .get("files_failed")
        .and_then(Value::as_i64)
        .is_some_and(|count| count > 0);
    let has_error = [
        "error",
        "errors",
        "error_message",
        "failed_paths",
        "file_errors",
    ]
    .into_iter()
    .any(|key| {
        progress.get(key).is_some_and(|value| match value {
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Number(value) => value.as_i64().unwrap_or(1) > 0,
            Value::String(value) => !value.trim().is_empty(),
            Value::Array(value) => !value.is_empty(),
            Value::Object(value) => !value.is_empty(),
        })
    });
    if has_failure_count || has_error {
        return JobTerminalState::Failed;
    }
    match status.as_str() {
        "completed" => JobTerminalState::Completed,
        "failed" | "canceled" | "cancelled" | "rejected" | "dead_letter" => {
            JobTerminalState::Failed
        }
        "pending" | "queued" | "claimed" | "processing" | "running" | "committing" => {
            JobTerminalState::Pending
        }
        _ => JobTerminalState::Unknown,
    }
}

/// Drift rule mirroring search-side `dirty_hints_indicating_drift`: an edit
/// drifts when its recorded time is newer than `indexed_at` (with slack), or
/// when the index time is unknown. Pure for testing.
fn file_drifted(modified_at: Option<DateTime<Utc>>, indexed_at: Option<DateTime<Utc>>) -> bool {
    match (modified_at, indexed_at) {
        (Some(m), Some(indexed)) => m > indexed + ChronoDuration::seconds(DRIFT_SLACK_SECS),
        // No known index time -> treat any tracked edit as drift.
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Select which dirty entries to re-ingest: drifted + indexable, capped at
/// `budget`. Pure (existence/size are validated later at read time).
fn select_files_to_ingest(
    entries: &[DirtyEntry],
    indexed_at: Option<DateTime<Utc>>,
    indexable: impl Fn(&str) -> bool,
    budget: usize,
) -> Vec<String> {
    let mut selected = Vec::new();
    for entry in entries {
        if selected.len() >= budget {
            break;
        }
        if !indexable(&entry.abs_path) {
            continue;
        }
        if file_drifted(entry.modified_at, indexed_at) {
            selected.push(entry.abs_path.clone());
        }
    }
    selected
}

/// Parse the `{ workspaces: { root: { files: { abs_path: receipt } } } }` ledger
/// into per-root dirty entries. Pure for testing.
fn parse_dirty_ledger(data: &Value) -> Vec<(String, Vec<DirtyEntry>)> {
    let Some(workspaces) = data.get("workspaces").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (root, entry) in workspaces {
        let Some(files) = entry.get("files").and_then(|v| v.as_object()) else {
            continue;
        };
        let entries: Vec<DirtyEntry> = files
            .iter()
            .map(|(abs_path, receipt)| DirtyEntry {
                abs_path: abs_path.clone(),
                modified_at: dirty_file_modified_at(receipt),
            })
            .collect();
        out.push((root.clone(), entries));
    }
    out
}

/// Exact delta prepared from dirty paths. `completed` contains only ledger
/// entries represented by an upload or safe deletion; rejected paths remain
/// dirty for a later attempt.
#[derive(Debug, Default)]
struct BuiltIngestBatch {
    files: Vec<Value>,
    deleted_paths: Vec<String>,
    completed: Vec<String>,
    eligible: usize,
}

/// Build an exact delta using the shared canonical containment, ignore,
/// secret-name, size, UTF-8, and TOCTOU policy.
fn build_ingest_batch(
    selected: &[String],
    project_root: &str,
    filter: Option<&mcp_client::client::CheckoutIngestFilter>,
    budget: usize,
) -> BuiltIngestBatch {
    let mut batch = BuiltIngestBatch::default();
    let mut deletions = Vec::new();
    for abs in selected {
        if batch.eligible >= budget {
            break;
        }
        let deletion = match ContextStreamClient::targeted_text_file_decision(project_root, abs) {
            TargetedFileDecision::Upload(payload) => {
                if filter.is_some_and(|filter| filter.file_is_acknowledged(&payload)) {
                    batch
                        .files
                        .push(ContextStreamClient::exact_file_observation(&payload));
                } else {
                    batch.files.push(payload);
                    batch.eligible += 1;
                }
                batch.completed.push(abs.clone());
                continue;
            }
            TargetedFileDecision::Delete(relative) => Some(relative),
            TargetedFileDecision::Reject if !Path::new(abs).exists() => {
                ContextStreamClient::safe_project_relative_path(project_root, abs, false)
            }
            TargetedFileDecision::Reject => None,
        };
        if let Some(relative) = deletion {
            if filter.is_some_and(|filter| filter.deletion_is_acknowledged(&relative)) {
                batch.deleted_paths.push(relative);
                batch.completed.push(abs.clone());
            } else if deletions.len() < budget
                && filter.is_none_or(|filter| !filter.deletion_is_held(&relative))
            {
                deletions.push((relative, abs));
            }
        }
    }
    // Apparent no-ops must cross the project lease too. Only the provisional
    // work spends the budget here; the client applies it again under the lease.
    for (relative, absolute) in deletions.into_iter().take(budget - batch.eligible) {
        batch.deleted_paths.push(relative);
        batch.completed.push(absolute.clone());
        batch.eligible += 1;
    }
    batch
}

#[derive(Debug, Default)]
struct ReconcileSummary {
    protected_paths: HashSet<String>,
    watch_retries: Vec<WatchSubmissionRetry>,
}

fn poll_error_is_terminal_unknown(error: &mcp_types::Error) -> bool {
    matches!(
        error,
        mcp_types::Error::Http {
            status: 404 | 410,
            ..
        }
    )
}

/// Poll durable accepted jobs for one checkout scope. Pending jobs and
/// transient poll failures protect their paths from resubmission. Failed,
/// canceled, missing, or unknown jobs remove only the durable receipt and leave
/// the exact dirty versions available for retry. Completed jobs clear those
/// versions once the shared ingest receipt is settled and scope is confirmed.
async fn reconcile_pending_submissions(
    client: &ContextStreamClient,
    project_id: Uuid,
    workspace_id: Uuid,
    ledger_root: &str,
    tracked_root: &str,
) -> ReconcileSummary {
    let ledger_root_owned = ledger_root.to_owned();
    let tracked_root_owned = tracked_root.to_owned();
    let Ok((submissions, checkout_guard)) = mcp_client::wait_deadline::spawn_blocking(move || {
        let submissions = read_dirty_ledger()
            .map(|ledger| pending_submissions_for_root(&ledger, &ledger_root_owned))
            .unwrap_or_default();
        let checkout_guard = ContextStreamClient::checkout_guard_for_scope(
            &tracked_root_owned,
            project_id,
            workspace_id,
        );
        (submissions, checkout_guard)
    })
    .await
    else {
        return ReconcileSummary::default();
    };
    let mut summary = ReconcileSummary::default();

    for submission in submissions {
        let receipt_expired = submission.submitted_at.is_none_or(|submitted_at| {
            let age = Utc::now().signed_duration_since(submitted_at);
            if submission.reserved {
                age > ChronoDuration::minutes(PENDING_RESERVATION_RETENTION_MINUTES)
            } else {
                age > ChronoDuration::hours(PENDING_SUBMISSION_RETENTION_HOURS)
            }
        });
        let resolution =
            if submission.project_id != project_id || submission.workspace_id != workspace_id {
                // A checkout was rebound. Never poll a job from the old scope with
                // the new credentials; discard only the stale job reference and
                // leave all dirty paths available for a scoped retry.
                Some(PendingResolution::Retry)
            } else if receipt_expired
                || submission.abandoned
                || checkout_guard
                    .as_ref()
                    .is_ok_and(|guard| *guard != submission.checkout_guard)
            {
                // A receipt belongs to one physical checkout identity. Legacy
                // receipts without a guard are deliberately retried rather
                // than trusted after an upgrade.
                Some(PendingResolution::Retry)
            } else if submission.reserved || checkout_guard.is_err() {
                None
            } else if submission.job_ids.is_empty() {
                Some(PendingResolution::Retry)
            } else {
                let mut all_completed = true;
                let mut terminal_failure = false;
                for job_id in &submission.job_ids {
                    match client.ingest_job_progress(project_id, *job_id).await {
                        Ok(progress) => match ingest_job_terminal_state(&progress) {
                            JobTerminalState::Completed => {}
                            JobTerminalState::Failed | JobTerminalState::Unknown => {
                                terminal_failure = true;
                                note_credit_failed_job(&progress, project_id, workspace_id);
                            }
                            JobTerminalState::Pending => all_completed = false,
                        },
                        Err(error) if poll_error_is_terminal_unknown(&error) => {
                            terminal_failure = true;
                        }
                        Err(_) => all_completed = false,
                    }
                }

                if terminal_failure {
                    Some(PendingResolution::Retry)
                } else if all_completed
                    && client
                        .confirm_ingest_jobs(
                            tracked_root,
                            project_id,
                            workspace_id,
                            &submission.job_ids,
                        )
                        .await
                        .unwrap_or(false)
                {
                    Some(PendingResolution::Completed)
                } else {
                    None
                }
            };

        let Some(resolution) = resolution else {
            summary
                .protected_paths
                .extend(submission.path_versions.keys().cloned());
            continue;
        };
        let ledger_root = ledger_root.to_owned();
        let tracked_root = tracked_root.to_owned();
        let paths = submission.path_versions.keys().cloned().collect();
        let mode = submission.mode;
        let (applied, retry_required) = mcp_client::wait_deadline::spawn_blocking(move || {
            settle_submission(
                &ledger_root,
                &tracked_root,
                project_id,
                workspace_id,
                &submission,
                resolution,
            )
        })
        .await
        .unwrap_or((false, false));
        if applied && retry_required {
            summary
                .watch_retries
                .push(WatchSubmissionRetry { paths, mode });
        }
    }

    summary
}

/// Write a polled submission's `resolution` to the ledger: whether it was
/// applied, and whether another pass is required.
///
/// A completed upload is recorded in the checkout's hash manifest first, and
/// the ledger is taken only after, to write the resolution. Recording reads
/// the checkout's binding with git and waits for the manifest's lock; with
/// the ledger held through that, a search's look for uploads in flight and an
/// edit's record waited for git too. Recording is idempotent, so one the
/// ledger then turns out not to need does no harm. Older clients stored the
/// content delta in the ledger: it is recorded before the ledger drops that
/// last durable copy, and new clients settle the shared manifest receipt
/// before clearing versions.
fn settle_submission(
    ledger_root: &str,
    tracked_root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
    submission: &PendingSubmission,
    resolution: PendingResolution,
) -> (bool, bool) {
    let completed = matches!(resolution, PendingResolution::Completed);
    let recorded = completed
        && read_dirty_ledger()
            .is_some_and(|ledger| pending_submission_is_current(&ledger, ledger_root, submission))
        && ContextStreamClient::checkout_guard_for_scope(tracked_root, project_id, workspace_id)
            .ok()
            == Some(submission.checkout_guard.clone())
        && ContextStreamClient::record_committed_exact_upload(
            tracked_root,
            project_id,
            workspace_id,
            &submission.content_hashes,
            &submission.deleted_paths,
        );
    with_locked_dirty_ledger(|ledger| {
        if completed && pending_submission_is_current(ledger, ledger_root, submission) && !recorded
        {
            return ((false, false), false);
        }
        let outcome = apply_pending_resolution(ledger, ledger_root, submission, resolution);
        (outcome, outcome.0)
    })
    .unwrap_or((false, false))
}

/// A job that failed because the payer could not pay is the same refusal as a
/// 402 at admission: record it so every automatic sender holds this project
/// instead of re-queuing the same files. A failure older than
/// `CREDIT_FAILURE_RECENT` is not recorded: credits may have been added since,
/// and the retry that follows will find out.
fn note_credit_failed_job(progress: &Value, project_id: Uuid, workspace_id: Uuid) {
    if !mcp_client::credit_hold::job_failed_for_credits(progress) {
        return;
    }
    let recent = progress
        .get("completed_at")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_none_or(|at| {
            Utc::now().signed_duration_since(at.with_timezone(&Utc))
                < ChronoDuration::minutes(CREDIT_FAILURE_RECENT_MINUTES)
        });
    if !recent {
        return;
    }
    let message = progress
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (required, available) = mcp_client::credit_hold::parse_credit_amounts(message);
    mcp_client::credit_hold::record_refusal(project_id, Some(workspace_id), required, available);
}

pub(crate) async fn reconcile_watch_submissions(
    client: &ContextStreamClient,
    root: &str,
    project_id: Uuid,
    workspace_id: Uuid,
) -> Vec<WatchSubmissionRetry> {
    reconcile_pending_submissions(client, project_id, workspace_id, root, root)
        .await
        .watch_retries
}

async fn run_drain() {
    if !claim_drain_slot() {
        return;
    }
    drain_tracked_roots(None, false).await;
}

/// The session-start drain: every linked checkout, without the cooldown.
///
/// A session starts rarely, and this is where what the live index sent in an
/// earlier session is re-checked against the disk (ticket 72415ca7: the tree
/// was restored with `git restore .` from a terminal between sessions, and
/// the index kept the session's edits). Skipped for the cooldown, a session
/// started soon after another drain did not re-check anything. Stamps the
/// cooldown so the next prompt does not drain again at once.
pub async fn drain_at_session_start(deadline: Duration) {
    off_runtime(deadline, || async {
        stamp_drain_slot();
        drain_tracked_roots(None, false).await;
    })
    .await;
}

/// Resolve the linked checkout of `cwd`: its canonical root (the ledger's key)
/// when a `.contextstream/config.json` above it binds it and the root may be
/// indexed. Only such checkouts are ever looked at.
fn bound_checkout_root(cwd: &str) -> Option<String> {
    if cwd.trim().is_empty() || mcp_client::local_files_denied() {
        return None;
    }
    let config = super::post_tool_use::find_project_config(cwd, cwd)?;
    let root = config.project_root?;
    mcp_client::validate_ingest_root(Path::new(&root), &mcp_client::IngestRootOptions::from_env())
        .ok()?;
    Some(
        std::fs::canonicalize(&root)
            .unwrap_or_else(|_| PathBuf::from(&root))
            .to_string_lossy()
            .into_owned(),
    )
}

/// After a shell command, and at the end of a turn: queue what changed in the
/// linked checkout of `cwd`, then send it, all within `budget`.
///
/// Ticket 0176c376: a session changed 18 files, 15 of them through the shell
/// (`sed -i`, heredocs, `gofmt -w`), and only the 3 also touched with the
/// edit tool reached the index: only the edit tool recorded what it changed.
/// Now a bounded `git status` (optional locks off) finds the changed files,
/// and every one the live index has not seen in its current state is queued.
/// What the live index saw before is re-checked too, which catches a file the
/// command restored (`git restore`, `git checkout --`, `git stash`, `git
/// reset`), since it no longer appears in `git status` (ticket 72415ca7).
///
/// The drain runs only when something was queued, unless `always_flush`
/// (the end of a turn sends what earlier drains left). Over budget, what is
/// queued waits for the next drain. Fails open: never errors, never blocks
/// past `budget`.
pub async fn observe_shell_changes(cwd: &str, budget: Duration, always_flush: bool) {
    let started = Instant::now();
    let cwd_owned = cwd.to_owned();
    let root = tokio::task::spawn_blocking(move || bound_checkout_root(&cwd_owned))
        .await
        .ok()
        .flatten();
    let (Some(root), Some(state_path)) = (root, dirty_ledger_path()) else {
        if always_flush {
            flush_best_effort(cwd, budget.saturating_sub(started.elapsed())).await;
        }
        return;
    };
    let status_timeout = SHELL_STATUS_TIMEOUT.min(budget / 2);
    let observation = tokio::time::timeout(
        budget,
        observe_checkout_at_path(state_path, root.clone(), status_timeout),
    )
    .await
    .unwrap_or_default();
    if observation.deferred > 0 || observation.truncated {
        tracing::info!(
            queued = observation.recorded.len(),
            deferred = observation.deferred,
            status_cut = observation.truncated,
            "The live index queued part of this checkout's changed files; the rest are queued by the next look"
        );
    }
    // The end of a turn flushes every checkout under `cwd`, as it did before.
    let flush_root = if always_flush { cwd } else { root.as_str() };
    if observation.queued() > 0 || always_flush {
        // Upload in the background so a shell edit or turn end can return promptly.
        // The next search waits for pending edits in `drain_now_sync`.
        if !super::post_tool_use::spawn_queued_flush(flush_root) {
            flush_best_effort(flush_root, budget.saturating_sub(started.elapsed())).await;
        }
    }
}

/// Cooldown-bypassed, root-scoped synchronous drain for the pre-search hook.
///
/// Flushes pending edits for tracked roots under `root` on the synchronous
/// commit lane so a search issued immediately afterwards sees them. The drain
/// is bounded by `budget`, and the wait for uploads in flight and the drain
/// together by `SEARCH_DRAIN_LIMIT`; it fails open (just returns) at its
/// deadline, so it never blocks the tool it runs ahead of.
pub async fn drain_now_sync(root: &str, budget: Duration) {
    let root = root.trim();
    if root.is_empty() {
        return;
    }
    drain_before_a_search(PathBuf::from(root), budget, SEARCH_DRAIN_LIMIT).await;
}

/// [`drain_now_sync`] of the checkouts under `filter`, all within `limit`.
async fn drain_before_a_search(filter: PathBuf, budget: Duration, limit: Duration) {
    // One deadline for the wait and the drain: each with a budget of its own,
    // they ran 5.5 s, past the 5 s a client gives the hook this runs in.
    let deadline = Instant::now() + limit;
    let left = || deadline.saturating_duration_since(Instant::now());
    // An edit's upload runs beside the session (`post_tool_use`'s detached
    // sender). A search that follows the edit waits here for it, so it still
    // finds what was just written. That sender needs a moment to start: one
    // that started during the drain is waited for as well, and the drain,
    // which sent nothing beside it, runs once more.
    for _ in 0..2 {
        wait_for_uploads_in_flight(&filter, left()).await;
        if left().is_zero() {
            return;
        }
        let scope = filter.clone();
        let found = off_runtime(budget.min(left()), move || async move {
            drain_tracked_roots(Some(&scope), true).await
        })
        .await;
        if found != Some(true) || !an_upload_is_in_flight(&filter).await {
            return;
        }
    }
}

/// How often a wait for an upload in flight looks at the ledger again.
const IN_FLIGHT_POLL: Duration = Duration::from_millis(25);

/// The most the hook ahead of a search spends in [`drain_now_sync`]: waiting
/// for an upload in flight, then sending what waits. Under the 5 s a client
/// gives a `PreToolUse` hook, with room for the hook's start and the rest of
/// its work. What is not sent by then waits for the next drain.
const SEARCH_DRAIN_LIMIT: Duration = Duration::from_secs(3);

/// How long one look at the ledger for uploads in flight waits for another
/// process that holds it. A search looks again until its budget runs out.
const IN_FLIGHT_LEDGER_WAIT: Duration = Duration::from_millis(40);

/// Whether a search must wait for edits of a checkout under `filter` (or above
/// it): a process is sending them right now, under a reservation it made and
/// has not finished or cancelled, or another process holds the ledger past
/// [`IN_FLIGHT_LEDGER_WAIT`], so whether one is cannot be read now (taking an
/// unread ledger to say that nothing is on its way ended the wait at once). A
/// reservation whose process is gone does not count; the next drain releases
/// it.
fn uploads_in_flight_at_path(state_path: &Path, filter: &Path) -> bool {
    match lock_dirty_ledger(state_path, IN_FLIGHT_LEDGER_WAIT) {
        // Read, but what the read applied could not be saved: not known either.
        Ok(lock) => access_dirty_ledger(state_path, lock, |ledger| {
            (uploads_in_flight(ledger, filter), false)
        })
        .unwrap_or(true),
        Err(error) if lock_conflict(&error) => true,
        // A ledger that no process can lock holds no reservation either.
        Err(_) => false,
    }
}

fn uploads_in_flight(ledger: &Value, filter: &Path) -> bool {
    let Some(workspaces) = ledger.get("workspaces").and_then(Value::as_object) else {
        return false;
    };
    workspaces.keys().any(|root| {
        overlaps(root, filter)
            && pending_submissions_for_root(ledger, root)
                .iter()
                .any(|submission| submission.reserved && !submission.abandoned)
    })
}

/// Whether the checkout `root` lies under `filter` or above it.
fn overlaps(root: &str, filter: &Path) -> bool {
    let root = Path::new(root);
    root.starts_with(filter) || filter.starts_with(root)
}

/// Wait, at most `budget`, until no process is sending edits of a checkout
/// under `filter`. Returns how long it waited: nothing when none was.
async fn wait_for_uploads_in_flight_at_path(
    state_path: PathBuf,
    filter: PathBuf,
    budget: Duration,
) -> Duration {
    let started = Instant::now();
    loop {
        let (state, scope) = (state_path.clone(), filter.clone());
        // A look that did not finish read nothing: the wait goes on.
        let in_flight =
            tokio::task::spawn_blocking(move || uploads_in_flight_at_path(&state, &scope))
                .await
                .unwrap_or(true);
        let waited = started.elapsed();
        if !in_flight || waited >= budget {
            return waited;
        }
        tokio::time::sleep(IN_FLIGHT_POLL.min(budget - waited)).await;
    }
}

async fn an_upload_is_in_flight(filter: &Path) -> bool {
    let (state_path, scope) = (dirty_ledger_path(), filter.to_path_buf());
    tokio::task::spawn_blocking(move || {
        state_path.is_some_and(|path| uploads_in_flight_at_path(&path, &scope))
    })
    .await
    .unwrap_or(false)
}

async fn wait_for_uploads_in_flight(filter: &Path, budget: Duration) -> Duration {
    match dirty_ledger_path() {
        Some(state_path) => {
            wait_for_uploads_in_flight_at_path(state_path, filter.to_path_buf(), budget).await
        }
        None => Duration::ZERO,
    }
}

/// For the detached sender of an edit that found its checkout's one upload
/// slot taken: wait for the upload in flight, then send what is waiting for
/// the checkouts under `root`, all within `budget`.
pub async fn flush_after_uploads_in_flight(root: &str, budget: Duration) {
    let root = root.trim();
    if root.is_empty() {
        return;
    }
    let waited = wait_for_uploads_in_flight(Path::new(root), budget).await;
    flush_best_effort(root, budget.saturating_sub(waited)).await;
}

/// Cooldown-bypassed, root-scoped drain for the end of a turn and of a session
/// (`Stop`, `SessionEnd`).
///
/// The other drains run when something starts: an edit, a prompt, a session.
/// A turn's last edits, and whatever an earlier drain was cut on, had nothing
/// after them to send them, so they waited for the next prompt or the next
/// session (ticket f5d0441c). Bounded by `budget`, and fails open like every
/// drain: cut at its deadline, it releases what it reserved.
pub async fn flush_best_effort(root: &str, budget: Duration) {
    let root = root.trim();
    if root.is_empty() {
        return;
    }
    let filter = PathBuf::from(root);
    off_runtime(budget, move || async move {
        drain_tracked_roots(Some(&filter), false).await;
    })
    .await;
}

/// Whether a drain of `root` has more to do than to send the edits in the
/// ledger: a submission to follow up, or a file that the live index saw and
/// that changed on disk since (one `stat` for each).
fn more_to_do(ledger: &Value, root: &str) -> bool {
    !pending_submissions_for_root(ledger, root).is_empty()
        || observed_for_root(ledger, root)
            .iter()
            .any(|(path, seen)| disk_fingerprint(Path::new(path)).0 != *seen)
}

/// Drain pending edits for tracked roots, optionally limited to roots related
/// to `root_filter` (ancestor-or-descendant of it). `force_sync` forces the
/// synchronous commit lane for every batch regardless of size (used by the
/// in-turn pre-search drain); otherwise only small batches commit synchronously
/// and larger sets ride the 202 fast path.
///
/// Best-effort: per-root failures are skipped, and the ledger is only rewritten
/// when entries were actually committed. Returns whether it found anything to
/// do.
async fn drain_tracked_roots(root_filter: Option<&Path>, force_sync: bool) -> bool {
    let Ok(Some(ledger)) = mcp_client::wait_deadline::spawn_blocking(read_dirty_ledger).await
    else {
        return false;
    };

    let roots = parse_dirty_ledger(&ledger);
    if roots.is_empty() {
        return false;
    }
    let ledger = Arc::new(ledger);

    let mut budget = MAX_DRAIN_FILES_PER_TURN;
    let mut found = false;

    for (root, entries) in roots {
        if budget == 0 {
            break;
        }

        // Scope filter: only roots that overlap the requested filter (the edit
        // root may be the project root, or a subdirectory of it).
        if root_filter.is_some_and(|filter| !overlaps(&root, filter)) {
            continue;
        }

        // Most looks find nothing to send. The folder's settings, a client and
        // three more reads of the whole ledger are for those that do.
        if entries.is_empty() {
            let (ledger, root) = (Arc::clone(&ledger), root.clone());
            let more_to_do =
                mcp_client::wait_deadline::spawn_blocking(move || more_to_do(&ledger, &root)).await;
            if matches!(more_to_do, Ok(false)) {
                continue;
            }
        }
        found = true;

        // Resolve credentials + project for this tracked root (env -> config
        // files), exactly as the PostToolUse ingest path does.
        let Some(cfg) = super::post_tool_use::find_project_config(&root, &root) else {
            continue;
        };
        if cfg.api_key.trim().is_empty() {
            continue;
        }
        // Require a checkout-bound project root. The shared exact-file decision
        // accepts only canonical project-relative paths and never falls back to
        // an absolute index key.
        let Some(tracked_root) = cfg.project_root.clone() else {
            continue;
        };
        let canonical_tracked_root = std::fs::canonicalize(&tracked_root)
            .unwrap_or_else(|_| PathBuf::from(&tracked_root))
            .to_string_lossy()
            .to_string();
        if root != canonical_tracked_root {
            let _ = migrate_dirty_root(&root, &canonical_tracked_root);
            continue;
        }

        if mcp_client::validate_ingest_root(
            Path::new(&tracked_root),
            &mcp_client::IngestRootOptions::from_env(),
        )
        .is_err()
        {
            continue;
        }

        // Re-resolve the binding before polling persisted jobs. A stale job
        // reference from an old checkout/project scope is discarded without
        // ever being queried under the new scope.
        let Some(fresh_cfg) = super::post_tool_use::find_project_config(&tracked_root, &root)
            .filter(|fresh| {
                fresh.project_id == cfg.project_id
                    && fresh.workspace_id == cfg.workspace_id
                    && fresh.project_root.as_deref() == Some(tracked_root.as_str())
            })
        else {
            continue;
        };
        // A file the live index sent may have changed since outside the agent
        // (`git restore` in a terminal, a shell edit, a deletion): queue it
        // again, so this drain sends what is on disk (ticket 72415ca7).
        let root_for_recheck = root.clone();
        let _ =
            mcp_client::wait_deadline::spawn_blocking(move || recheck_observed(&root_for_recheck))
                .await;
        let client = super::post_tool_use::build_hook_client(&fresh_cfg);
        let _ = reconcile_pending_submissions(
            &client,
            fresh_cfg.project_id,
            fresh_cfg.workspace_id,
            &root,
            &tracked_root,
        )
        .await;
        // Out of credits: the edits stay in the ledger and are sent when the
        // hold's recheck comes (the client would refuse the request anyway).
        if mcp_client::credit_hold::active_hold(fresh_cfg.project_id).is_some() {
            continue;
        }

        // Reload after reconciliation so concurrent watcher/hook writes and
        // terminal job resolutions are reflected in selection. Every later
        // mutation is an exact locked delta against the latest disk state.
        let Ok(Some(latest_ledger)) =
            mcp_client::wait_deadline::spawn_blocking(read_dirty_ledger).await
        else {
            continue;
        };
        let entries = parse_dirty_ledger(&latest_ledger)
            .into_iter()
            .find_map(|(candidate, entries)| (candidate == root).then_some(entries))
            .unwrap_or_default();
        let protected_paths = pending_submissions_for_root(&latest_ledger, &root)
            .into_iter()
            .filter(|submission| {
                submission.project_id == fresh_cfg.project_id
                    && submission.workspace_id == fresh_cfg.workspace_id
                    && (submission.reserved || submission.mode == PendingSubmissionMode::Targeted)
            })
            .flat_map(|submission| submission.path_versions.into_keys())
            .collect::<HashSet<_>>();

        let selected = select_files_to_ingest(
            &entries,
            None,
            |path| !protected_paths.contains(path),
            usize::MAX,
        );
        if selected.is_empty() {
            continue;
        }

        // Capture immutable edit identities before reading a single byte. If a
        // newer edit lands during payload construction or upload, exact-version
        // clearing leaves that newer obligation intact.
        let root_for_scan = root.clone();
        let checkout_for_scan = tracked_root.clone();
        let project_id = fresh_cfg.project_id;
        let workspace_id = fresh_cfg.workspace_id;
        let Ok(Some((captured_versions, checkout_guard, batch))) =
            mcp_client::wait_deadline::spawn_blocking(move || {
                let captured_versions = snapshot_dirty_path_versions(&root_for_scan, &selected);
                let captured_paths = selected
                    .into_iter()
                    .filter(|path| captured_versions.contains_key(path))
                    .collect::<Vec<_>>();
                if captured_paths.is_empty() {
                    return None;
                }
                let checkout_guard = ContextStreamClient::checkout_guard_for_scope(
                    &checkout_for_scan,
                    project_id,
                    workspace_id,
                )
                .ok()?;
                let filter = ContextStreamClient::checkout_ingest_filter(
                    &checkout_for_scan,
                    project_id,
                    workspace_id,
                )
                .inspect_err(|_| tracing::warn!("Automatic ingest eligibility unavailable; checking paths under the project lease"))
                .ok();
                let batch =
                    build_ingest_batch(&captured_paths, &checkout_for_scan, filter.as_ref(), budget);
                Some((captured_versions, checkout_guard, batch))
            })
            .await
        else {
            continue;
        };
        if batch.completed.is_empty() {
            continue;
        }

        // Re-resolve local binding after reading bytes. The client performs an
        // uncached API ownership check immediately before sending the prepared
        // payload.
        let Some(fresh_cfg) = super::post_tool_use::find_project_config(&tracked_root, &root)
            .filter(|fresh| {
                fresh.project_id == cfg.project_id
                    && fresh.workspace_id == cfg.workspace_id
                    && fresh.project_root.as_deref() == Some(tracked_root.as_str())
            })
        else {
            continue;
        };
        let reroot = super::post_tool_use::should_reroot_push(&tracked_root);
        let wait_committed = use_sync_commit(force_sync, batch.eligible);
        let submitted_versions = batch
            .completed
            .iter()
            .filter_map(|path| {
                captured_versions
                    .get(path)
                    .map(|version| (path.clone(), version.clone()))
            })
            .collect::<BTreeMap<_, _>>();
        let root_for_reservation = root.clone();
        let Ok(Some(reservation)) = mcp_client::wait_deadline::spawn_blocking(move || {
            reserve_pending_submission(
                &root_for_reservation,
                project_id,
                workspace_id,
                &submitted_versions,
                DRAIN_ORIGIN,
                PendingSubmissionMode::Targeted,
                None,
                checkout_guard.as_deref(),
                true,
            )
        })
        .await
        else {
            continue;
        };
        // Cut at the caller's deadline while the request is out, the hold
        // releases the reservation.
        let hold = ReservationHold::new(&root, reservation);
        let result = post_ingest_batch(
            &fresh_cfg,
            batch.files,
            batch.deleted_paths,
            reroot,
            wait_committed,
            budget,
        )
        .await;
        if let Ok(outcome) = &result {
            budget = budget.saturating_sub(outcome.submitted_paths);
        }
        let reservation = hold.settle();
        let _ = mcp_client::wait_deadline::spawn_blocking(move || {
            if let Ok(outcome) = result {
                if finish_exact_ingest(&root, &tracked_root, &reservation, &outcome) {
                    return;
                }
            }
            let _ = cancel_pending_submission(&root, &reservation);
        })
        .await;
    }
    found
}

async fn post_ingest_batch(
    cfg: &super::post_tool_use::ProjectConfig,
    files: Vec<Value>,
    deleted_paths: Vec<String>,
    reroot: bool,
    wait_committed: bool,
    budget: usize,
) -> mcp_types::Result<mcp_client::client::HookIngestOutcome> {
    let Some(root) = cfg.project_root.as_deref() else {
        return Err(mcp_types::Error::Validation(
            "Dirty drain checkout binding is unavailable".into(),
        ));
    };
    if mcp_client::validate_ingest_root(Path::new(root), &mcp_client::IngestRootOptions::from_env())
        .is_err()
    {
        return Err(mcp_types::Error::Validation(
            "Dirty drain checkout binding is unavailable".into(),
        ));
    }
    let Some(fresh_cfg) = super::post_tool_use::find_project_config(root, root) else {
        return Err(mcp_types::Error::Validation(
            "Dirty drain checkout binding is unavailable".into(),
        ));
    };
    if fresh_cfg.project_id != cfg.project_id
        || fresh_cfg.workspace_id != cfg.workspace_id
        || fresh_cfg.project_root != cfg.project_root
    {
        return Err(mcp_types::Error::Validation(
            "Dirty drain checkout binding is unavailable".into(),
        ));
    }
    let client = super::post_tool_use::build_hook_client(&fresh_cfg);
    client
        .ingest_files_from_hook_with_budget(
            cfg.project_id,
            cfg.workspace_id,
            files,
            deleted_paths,
            true,
            Some(DRAIN_ORIGIN),
            cfg.project_root.as_deref(),
            reroot,
            wait_committed,
            budget,
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicBool, Ordering};

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn drift_requires_mtime_after_indexed_plus_slack() {
        let indexed = Some(ts("2026-06-09T00:00:00Z"));
        // 1s after index — within slack, not drift.
        assert!(!file_drifted(Some(ts("2026-06-09T00:00:01Z")), indexed));
        // 5s after index — drift.
        assert!(file_drifted(Some(ts("2026-06-09T00:00:05Z")), indexed));
        // Before index — not drift.
        assert!(!file_drifted(Some(ts("2026-06-08T23:00:00Z")), indexed));
        // Unknown index time — any tracked edit drifts.
        assert!(file_drifted(Some(ts("2026-06-09T00:00:00Z")), None));
        // Unknown mtime — never drift.
        assert!(!file_drifted(None, indexed));
        assert!(!file_drifted(None, None));
    }

    #[test]
    fn select_caps_at_budget_and_filters_non_indexable() {
        let indexed = Some(ts("2026-06-09T00:00:00Z"));
        let entries = vec![
            DirtyEntry {
                abs_path: "/p/a.rs".into(),
                modified_at: Some(ts("2026-06-09T01:00:00Z")),
            },
            DirtyEntry {
                abs_path: "/p/b.bin".into(), // not indexable
                modified_at: Some(ts("2026-06-09T01:00:00Z")),
            },
            DirtyEntry {
                abs_path: "/p/c.ts".into(),
                modified_at: Some(ts("2026-06-09T01:00:00Z")),
            },
            DirtyEntry {
                abs_path: "/p/d.py".into(),
                modified_at: Some(ts("2026-06-09T01:00:00Z")),
            },
        ];
        let indexable = |p: &str| p.ends_with(".rs") || p.ends_with(".ts") || p.ends_with(".py");

        // Budget caps the result.
        let two = select_files_to_ingest(&entries, indexed, indexable, 2);
        assert_eq!(two, vec!["/p/a.rs".to_string(), "/p/c.ts".to_string()]);

        // Non-indexable .bin is always filtered out.
        let all = select_files_to_ingest(&entries, indexed, indexable, 10);
        assert_eq!(
            all,
            vec![
                "/p/a.rs".to_string(),
                "/p/c.ts".to_string(),
                "/p/d.py".to_string()
            ]
        );
    }

    #[test]
    fn select_drops_unchanged_files() {
        let indexed = Some(ts("2026-06-09T02:00:00Z"));
        let entries = vec![
            DirtyEntry {
                abs_path: "/p/old.rs".into(),
                modified_at: Some(ts("2026-06-09T01:00:00Z")), // before index
            },
            DirtyEntry {
                abs_path: "/p/new.rs".into(),
                modified_at: Some(ts("2026-06-09T03:00:00Z")), // after index
            },
        ];
        let selected = select_files_to_ingest(&entries, indexed, |_| true, 10);
        assert_eq!(selected, vec!["/p/new.rs".to_string()]);
    }

    #[test]
    fn sync_commit_policy_forces_small_and_in_turn_batches() {
        // In-turn (pre-search) drains always commit synchronously.
        assert!(use_sync_commit(true, 1));
        assert!(use_sync_commit(true, SYNC_COMMIT_MAX_FILES + 50));
        // Idle drains commit synchronously only for small batches; large sets
        // ride the 202 fast path so they never block the turn.
        assert!(use_sync_commit(false, 1));
        assert!(use_sync_commit(false, SYNC_COMMIT_MAX_FILES));
        assert!(!use_sync_commit(false, SYNC_COMMIT_MAX_FILES + 1));
    }

    #[test]
    fn cooldown_blocks_recent_runs() {
        let now = ts("2026-06-09T00:00:30Z");
        // 10s ago — too soon.
        assert!(!due_for_drain(Some(ts("2026-06-09T00:00:20Z")), now));
        // 20s ago — due.
        assert!(due_for_drain(Some(ts("2026-06-09T00:00:10Z")), now));
        // Never run — due.
        assert!(due_for_drain(None, now));
    }

    #[test]
    fn parse_ledger_extracts_entries_per_root() {
        let data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "updated_at": "2026-06-09T00:00:00Z",
                    "files": {
                        "/home/u/proj/a.rs": "2026-06-09T00:00:01Z",
                        "/home/u/proj/b.rs": "2026-06-09T00:00:02Z"
                    }
                }
            }
        });
        let roots = parse_dirty_ledger(&data);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].0, "/home/u/proj");
        assert_eq!(roots[0].1.len(), 2);
    }

    #[test]
    fn remove_drained_versions_clears_only_the_submitted_edit() {
        let mut data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "files": {
                        "/home/u/proj/a.rs": "2026-06-09T00:00:01Z",
                        "/home/u/proj/b.rs": "2026-06-09T00:00:02Z"
                    }
                }
            }
        });
        remove_drained_path_versions(
            &mut data,
            "/home/u/proj",
            &BTreeMap::from([(
                "/home/u/proj/a.rs".to_string(),
                "2026-06-09T00:00:01Z".to_string(),
            )]),
        );
        let files = data["workspaces"]["/home/u/proj"]["files"]
            .as_object()
            .unwrap();
        assert!(!files.contains_key("/home/u/proj/a.rs"));
        assert!(files.contains_key("/home/u/proj/b.rs"));
    }

    #[test]
    fn completed_old_submission_never_clears_a_newer_edit() {
        let mut data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "files": {
                        "/home/u/proj/a.rs": "2026-06-09T00:00:05Z"
                    }
                }
            }
        });
        remove_drained_path_versions(
            &mut data,
            "/home/u/proj",
            &BTreeMap::from([(
                "/home/u/proj/a.rs".to_string(),
                "2026-06-09T00:00:01Z".to_string(),
            )]),
        );
        assert_eq!(
            data["workspaces"]["/home/u/proj"]["files"]["/home/u/proj/a.rs"],
            "2026-06-09T00:00:05Z"
        );
    }

    #[test]
    fn pending_submission_round_trips_across_restart() {
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let mut data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "files": {
                        "/home/u/proj/a.rs": "2026-06-09T00:00:01Z"
                    }
                }
            }
        });
        assert!(add_pending_submission(
            &mut data,
            "/home/u/proj",
            project_id,
            workspace_id,
            &[job_id],
            &["/home/u/proj/a.rs".to_string()],
        ));

        let serialized = serde_json::to_string(&data).unwrap();
        let restored: Value = serde_json::from_str(&serialized).unwrap();
        let pending = pending_submissions_for_root(&restored, "/home/u/proj");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].project_id, project_id);
        assert_eq!(pending[0].workspace_id, workspace_id);
        assert_eq!(pending[0].job_ids, vec![job_id]);
        assert_eq!(pending[0].origin, DRAIN_ORIGIN);
        assert_eq!(pending[0].mode, PendingSubmissionMode::Targeted);
        assert!(!pending[0].jobs_completed);
        assert_eq!(
            pending[0].path_versions.get("/home/u/proj/a.rs"),
            Some(&"2026-06-09T00:00:01Z".to_string())
        );
    }

    #[test]
    fn submission_content_round_trips_for_the_manifest_update_on_completion() {
        let root = "/home/u/proj";
        let mut data = json!({
            "workspaces": { root: { "files": { "/home/u/proj/a.rs": "v1" } } }
        });
        assert!(add_pending_submission(
            &mut data,
            root,
            Uuid::new_v4(),
            Uuid::new_v4(),
            &[Uuid::new_v4()],
            &["/home/u/proj/a.rs".to_string()],
        ));
        let before = pending_submissions_for_root(&data, root).remove(0);
        assert!(before.content_hashes.is_empty() && before.deleted_paths.is_empty());
        let hashes = BTreeMap::from([("a.rs".to_string(), "ab".repeat(32))]);
        let deleted = vec!["b.rs".to_string()];
        assert!(set_submission_content(
            &mut data,
            root,
            &before.key,
            &hashes,
            &deleted
        ));
        assert!(!set_submission_content(
            &mut data, root, "missing", &hashes, &deleted
        ));

        let restored: Value = serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
        let after = pending_submissions_for_root(&restored, root).remove(0);
        assert_eq!(after.content_hashes, hashes);
        assert_eq!(after.deleted_paths, deleted);
        // The completion check compares the receipt it polled with the stored
        // one, so the recorded content must survive that comparison.
        assert!(pending_submission_is_current(&restored, root, &after));
    }

    #[test]
    fn full_watch_receipt_survives_disk_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("dirty-files.json");
        let root = "/home/u/proj";
        let path = "/home/u/proj/a.rs".to_string();
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();

        let versions = with_locked_dirty_ledger_at_path(&state_path, |ledger| {
            let versions = record_dirty_paths_in_ledger(
                ledger,
                root,
                std::slice::from_ref(&path),
                ts("2026-06-09T00:00:01Z"),
            );
            (versions, true)
        })
        .unwrap();
        assert!(versions
            .get(&path)
            .is_some_and(|version| Uuid::parse_str(version).is_ok()));

        assert!(with_locked_dirty_ledger_at_path(&state_path, |ledger| {
            let root_version = watch_dirty_snapshot_for_root(ledger, root).root_version;
            let added = add_pending_submission_with_versions(
                ledger,
                root,
                project_id,
                workspace_id,
                &[job_id],
                &versions,
                WATCH_ORIGIN,
                PendingSubmissionMode::Full,
                root_version.as_deref(),
                None,
                true,
                false,
            );
            (added, added)
        })
        .unwrap());

        // A new process sees the durable origin, retry mode, exact versions,
        // and job IDs without needing any in-memory watcher state.
        let restored: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        let pending = pending_submissions_for_root(&restored, root);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].project_id, project_id);
        assert_eq!(pending[0].workspace_id, workspace_id);
        assert_eq!(pending[0].job_ids, vec![job_id]);
        assert_eq!(pending[0].path_versions, versions);
        assert_eq!(pending[0].origin, WATCH_ORIGIN);
        assert_eq!(pending[0].mode, PendingSubmissionMode::Full);
        assert!(pending[0].root_version.is_some());
        assert!(pending[0].scan_complete);
        assert!(!pending[0].jobs_completed);
    }

    #[test]
    fn dirty_root_generation_and_full_obligation_survive_pre_debounce_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("dirty-files.json");
        let root = "/home/u/large";
        let paths = (0..=WATCH_FULL_SCAN_THRESHOLD)
            .map(|index| format!("{root}/src/file-{index}.rs"))
            .collect::<Vec<_>>();

        let first = with_locked_dirty_ledger_at_path(&state_path, |ledger| {
            let versions =
                record_dirty_paths_in_ledger(ledger, root, &paths, ts("2026-06-09T00:00:01Z"));
            let snapshot = watch_dirty_snapshot_for_root(ledger, root);
            ((versions, snapshot), true)
        })
        .unwrap();
        assert_eq!(first.0.len(), MAX_DIRTY_FILES_PER_WORKSPACE);
        assert!(first.1.force_full);
        assert!(first.1.root_version.is_some());

        let restored: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        let restored = watch_dirty_snapshot_for_root(&restored, root);
        assert_eq!(restored, first.1);
    }

    #[test]
    fn same_timestamp_edits_receive_distinct_opaque_versions() {
        let root = "/home/u/proj";
        let path = format!("{root}/a.rs");
        let now = ts("2026-06-09T00:00:01Z");
        let mut data = json!({"workspaces": {}});
        let first = record_dirty_paths_in_ledger(&mut data, root, std::slice::from_ref(&path), now);
        let second =
            record_dirty_paths_in_ledger(&mut data, root, std::slice::from_ref(&path), now);
        assert_ne!(first.get(&path), second.get(&path));
        assert!(second
            .get(&path)
            .is_some_and(|version| Uuid::parse_str(version).is_ok()));
    }

    #[test]
    fn retention_eviction_persists_covering_full_scan_obligation() {
        let root = "/home/u/proj";
        let old_path = format!("{root}/old.rs");
        let new_path = format!("{root}/new.rs");
        let mut data = json!({
            "workspaces": {
                root: {
                    "files": {
                        (old_path.clone()): "2026-06-08T00:00:00Z"
                    }
                }
            }
        });
        let versions = record_dirty_paths_in_ledger(
            &mut data,
            root,
            std::slice::from_ref(&new_path),
            ts("2026-06-09T00:00:01Z"),
        );
        assert!(versions.contains_key(&new_path));
        assert!(data["workspaces"][root]["files"].get(&old_path).is_none());
        assert_eq!(data["workspaces"][root]["force_full"], true);
    }

    #[test]
    fn full_scan_epoch_is_reused_across_pages_and_reset_on_generation_mismatch() {
        let root = "/home/u/proj";
        let first_path = format!("{root}/a.rs");
        let second_path = format!("{root}/z.rs");
        let mut data = json!({"workspaces": {}});
        let submitted = record_dirty_paths_in_ledger(
            &mut data,
            root,
            std::slice::from_ref(&first_path),
            ts("2026-06-09T00:00:01Z"),
        );
        let _ = ensure_watch_root_generation(&mut data, root);
        let current = watch_dirty_snapshot_for_root(&data, root)
            .root_version
            .unwrap();
        data["workspaces"][root]["full_scan_epoch_version"] = json!(current);
        let epoch = data["workspaces"][root]["full_scan_epoch_version"]
            .as_str()
            .unwrap()
            .to_string();

        let _ = record_dirty_paths_in_ledger(
            &mut data,
            root,
            std::slice::from_ref(&second_path),
            ts("2026-06-09T00:00:02Z"),
        );
        assert_eq!(
            data["workspaces"][root]["full_scan_epoch_version"],
            json!(epoch.clone())
        );
        assert!(apply_committed_watch_versions(
            &mut data,
            root,
            &submitted,
            PendingSubmissionMode::Full,
            Some(&epoch),
            true,
        ));
        assert!(data["workspaces"][root]
            .get("full_scan_epoch_version")
            .is_none());
        assert_eq!(data["workspaces"][root]["force_full"], true);
        assert!(data["workspaces"][root]["files"]
            .get(&second_path)
            .is_some());
    }

    #[test]
    fn root_only_full_receipt_and_single_scope_reservation_survive_restart() {
        let root = "/home/u/proj";
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let mut data = json!({"workspaces": {}});
        assert!(ensure_watch_root_entry(&mut data, root));
        let root_version = watch_dirty_snapshot_for_root(&data, root).root_version;
        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[Uuid::new_v4()],
            &BTreeMap::new(),
            WATCH_ORIGIN,
            PendingSubmissionMode::Full,
            root_version.as_deref(),
            None,
            true,
            false,
        ));
        assert_eq!(pending_submissions_for_root(&data, root).len(), 1);
        assert!(!add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[Uuid::new_v4()],
            &BTreeMap::new(),
            WATCH_ORIGIN,
            PendingSubmissionMode::Full,
            root_version.as_deref(),
            None,
            true,
            false,
        ));
        let restored: Value = serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
        assert!(pending_submissions_for_root(&restored, root)[0]
            .path_versions
            .is_empty());
    }

    #[test]
    fn full_completion_clears_every_dirty_path_only_for_unchanged_root_generation() {
        let root = "/home/u/proj";
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let submitted =
            BTreeMap::from([(format!("{root}/a.rs"), "2026-06-09T00:00:01Z".to_string())]);
        let mut data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "generation": "generation-1",
                    "force_full": true,
                    "files": {
                        "/home/u/proj/a.rs": "2026-06-09T00:00:01Z",
                        "/home/u/proj/b.rs": "2026-06-09T00:00:01Z"
                    }
                }
            }
        });
        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[job_id],
            &submitted,
            WATCH_ORIGIN,
            PendingSubmissionMode::Full,
            Some("generation-1"),
            None,
            true,
            false,
        ));
        let receipt = pending_submissions_for_root(&data, root)
            .into_iter()
            .next()
            .unwrap();

        assert_eq!(
            apply_pending_resolution(&mut data, root, &receipt, PendingResolution::Completed,),
            (true, false)
        );
        assert!(data["workspaces"].get(root).is_none());
    }

    #[test]
    fn full_completion_preserves_new_edit_and_retries_when_generation_changed() {
        let root = "/home/u/proj";
        let old_path = format!("{root}/a.rs");
        let new_path = format!("{root}/new.rs");
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let submitted = BTreeMap::from([(old_path.clone(), "2026-06-09T00:00:01Z".to_string())]);
        let mut data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "generation": "generation-1",
                    "files": { "/home/u/proj/a.rs": "2026-06-09T00:00:01Z" }
                }
            }
        });
        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[job_id],
            &submitted,
            WATCH_ORIGIN,
            PendingSubmissionMode::Full,
            Some("generation-1"),
            None,
            true,
            false,
        ));
        let receipt = pending_submissions_for_root(&data, root)
            .into_iter()
            .next()
            .unwrap();
        data["workspaces"][root]["generation"] = json!("generation-2");
        data["workspaces"][root]["files"][new_path.clone()] = json!("2026-06-09T00:00:02Z");

        assert_eq!(
            apply_pending_resolution(&mut data, root, &receipt, PendingResolution::Completed,),
            (true, true)
        );
        let files = data["workspaces"][root]["files"].as_object().unwrap();
        assert!(!files.contains_key(&old_path));
        assert!(files.contains_key(&new_path));
        assert_eq!(data["workspaces"][root]["force_full"], true);
    }

    #[test]
    fn partial_full_completion_keeps_evidence_and_requires_next_cursor_page() {
        let root = "/home/u/proj";
        let path = format!("{root}/a.rs");
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let submitted = BTreeMap::from([(path.clone(), "2026-06-09T00:00:01Z".to_string())]);
        let mut data = json!({
            "workspaces": {
                "/home/u/proj": {
                    "generation": "generation-1",
                    "files": { "/home/u/proj/a.rs": "2026-06-09T00:00:01Z" }
                }
            }
        });
        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[job_id],
            &submitted,
            WATCH_ORIGIN,
            PendingSubmissionMode::Full,
            Some("generation-1"),
            None,
            false,
            false,
        ));
        let receipt = pending_submissions_for_root(&data, root)
            .into_iter()
            .next()
            .unwrap();

        assert_eq!(
            apply_pending_resolution(&mut data, root, &receipt, PendingResolution::Completed,),
            (true, true)
        );
        assert_eq!(
            data["workspaces"][root]["files"][path],
            "2026-06-09T00:00:01Z"
        );
        assert_eq!(data["workspaces"][root]["force_full"], true);
    }

    #[test]
    fn completed_watch_receipt_preserves_newer_interleaved_edit() {
        let root = "/home/u/proj";
        let path = "/home/u/proj/a.rs";
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let submitted_version = "2026-06-09T00:00:01Z";
        let newer_version = "2026-06-09T00:00:05Z";
        let submitted = BTreeMap::from([(path.to_string(), submitted_version.to_string())]);
        let mut data = json!({
            "workspaces": {
                root: {
                    "files": { path: submitted_version }
                }
            }
        });
        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[job_id],
            &submitted,
            WATCH_ORIGIN,
            PendingSubmissionMode::Targeted,
            None,
            None,
            true,
            false,
        ));
        let receipt = pending_submissions_for_root(&data, root)
            .into_iter()
            .next()
            .unwrap();

        // The same path changes again while the original job is in flight.
        data["workspaces"][root]["files"][path] = Value::String(newer_version.to_string());
        assert_eq!(
            apply_pending_resolution(&mut data, root, &receipt, PendingResolution::Completed,),
            (true, false)
        );

        assert_eq!(data["workspaces"][root]["files"][path], newer_version);
        assert!(pending_submissions_for_root(&data, root).is_empty());
    }

    #[test]
    fn failed_watch_receipt_is_removed_but_exact_dirty_version_remains_for_retry() {
        let root = "/home/u/proj";
        let path = "/home/u/proj/a.rs";
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let version = "2026-06-09T00:00:01Z";
        let submitted = BTreeMap::from([(path.to_string(), version.to_string())]);
        let mut data = json!({
            "workspaces": {
                root: {
                    "files": { path: version }
                }
            }
        });
        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[job_id],
            &submitted,
            WATCH_ORIGIN,
            PendingSubmissionMode::Full,
            None,
            None,
            true,
            false,
        ));
        let receipt = pending_submissions_for_root(&data, root)
            .into_iter()
            .next()
            .unwrap();

        assert_eq!(
            apply_pending_resolution(&mut data, root, &receipt, PendingResolution::Retry,),
            (true, true)
        );

        assert_eq!(data["workspaces"][root]["files"][path], version);
        assert!(pending_submissions_for_root(&data, root).is_empty());
        assert_eq!(receipt.mode, PendingSubmissionMode::Full);
    }

    #[test]
    fn attestation_only_watch_receipt_round_trips_without_job_ids() {
        let root = "/home/u/proj";
        let path = "/home/u/proj/a.rs";
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let submitted = BTreeMap::from([(path.to_string(), "2026-06-09T00:00:01Z".to_string())]);
        let mut data = json!({
            "workspaces": {
                root: {
                    "files": { path: "2026-06-09T00:00:01Z" }
                }
            }
        });

        assert!(add_pending_submission_with_versions(
            &mut data,
            root,
            project_id,
            workspace_id,
            &[],
            &submitted,
            WATCH_ORIGIN,
            PendingSubmissionMode::Targeted,
            None,
            None,
            true,
            true,
        ));
        let restored: Value = serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
        let receipt = pending_submissions_for_root(&restored, root)
            .into_iter()
            .next()
            .unwrap();

        assert!(receipt.job_ids.is_empty());
        assert!(receipt.jobs_completed);
        assert_eq!(receipt.path_versions, submitted);
        assert_eq!(receipt.origin, WATCH_ORIGIN);
    }

    #[test]
    fn terminal_job_status_is_fail_closed() {
        assert_eq!(
            ingest_job_terminal_state(&json!({"status": "completed", "files_failed": 0})),
            JobTerminalState::Completed
        );
        assert_eq!(
            ingest_job_terminal_state(&json!({"status": "completed", "files_failed": 1})),
            JobTerminalState::Failed
        );
        assert_eq!(
            ingest_job_terminal_state(&json!({"status": "canceled"})),
            JobTerminalState::Failed
        );
        assert_eq!(
            ingest_job_terminal_state(&json!({"status": "cancelled"})),
            JobTerminalState::Failed
        );
        assert_eq!(
            ingest_job_terminal_state(&json!({"status": "running"})),
            JobTerminalState::Pending
        );
        assert_eq!(
            ingest_job_terminal_state(&json!({"status": "new_backend_state"})),
            JobTerminalState::Unknown
        );
        assert_eq!(
            ingest_job_terminal_state(&json!({})),
            JobTerminalState::Unknown
        );
    }

    #[test]
    fn batch_uses_shared_ignore_and_read_failure_policy() {
        let dir = tempfile::tempdir().unwrap();
        let keep = dir.path().join("keep.rs");
        let ignored = dir.path().join("ignored.rs");
        let secret = dir.path().join("opencode.json");
        let invalid = dir.path().join("invalid.rs");
        std::fs::write(&keep, "fn keep() {}\n").unwrap();
        std::fs::write(&ignored, "fn secret() {}\n").unwrap();
        std::fs::write(&secret, r#"{"env":{"API_KEY":"secret"}}"#).unwrap();
        // Binary (a NUL): not text in any encoding, so it is rejected.
        std::fs::write(&invalid, [0x00, 0xff, 0xfe]).unwrap();
        std::fs::write(dir.path().join(".contextignore"), "ignored.rs\n").unwrap();
        let selected = vec![
            keep.to_string_lossy().into_owned(),
            ignored.to_string_lossy().into_owned(),
            secret.to_string_lossy().into_owned(),
            invalid.to_string_lossy().into_owned(),
        ];

        let batch = build_ingest_batch(&selected, dir.path().to_str().unwrap(), None, usize::MAX);

        assert_eq!(batch.files.len(), 1);
        assert_eq!(batch.files[0]["path"], "keep.rs");
        let mut deleted = batch.deleted_paths.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            vec![
                "ignored.rs".to_string(),
                "invalid.rs".to_string(),
                "opencode.json".to_string(),
            ]
        );
        assert_eq!(batch.completed.len(), 4);
        assert!(batch
            .completed
            .contains(&invalid.to_string_lossy().into_owned()));
    }

    #[tokio::test]
    async fn review3_recording_keeps_an_edit_across_ledger_contention() {
        // The recording waits 300 ms for the held ledger and then spools the
        // edit instead. The holder lets go 100 ms after the recording started,
        // well inside that wait, but a busy host can stall the holder past it:
        // the edit is then kept by the spool, not by the wait, and the receipt
        // comes back empty. Such an attempt is checked for the kept edit and
        // tried again on a ledger of its own. A host does not stall past the
        // wait on every attempt, while a recording that never waited for the
        // ledger would spool on all of them.
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let ledger = dir.path().join("dirty-files.json");
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.path().join("dirty-files.lock"))
                .unwrap();
            fs2::FileExt::lock_exclusive(&lock).unwrap();
            let path = ledger.clone();
            let (started, ready) = tokio::sync::oneshot::channel();
            let recording = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                record_hook_dirty_paths_at_path(
                    &path,
                    &BTreeMap::from([("/checkout".into(), vec!["/checkout/edit.rs".into()])]),
                    &HashSet::new(),
                )
            });
            ready.await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            fs2::FileExt::unlock(&lock).unwrap();
            let recorded = recording.await.unwrap();
            if recorded.is_empty() {
                let saved = read_dirty_ledger_at_path(&ledger).unwrap();
                assert!(
                    watch_dirty_snapshot_for_root(&saved, "/checkout")
                        .path_versions
                        .contains_key("/checkout/edit.rs"),
                    "an edit recorded after the wait ran out is kept by the spool"
                );
                continue;
            }
            assert!(recorded.contains_key("/checkout/edit.rs"));
            let saved = with_locked_dirty_ledger_at_path(&ledger, |data| {
                (
                    watch_dirty_snapshot_for_root(data, "/checkout").path_versions,
                    false,
                )
            })
            .unwrap();
            assert_eq!(recorded, saved);
            return;
        }
        panic!("the recording never waited out a ledger held for 100 ms");
    }

    /// Lost file events mark every root, again and again while a build runs.
    /// Each mark wrote and synced the whole ledger, also of a marked root.
    #[test]
    fn marking_roots_for_a_full_scan_writes_only_what_is_not_marked_yet() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        let marked = |root: &str| {
            let saved: Value =
                serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap();
            let entry = &saved["workspaces"][root];
            assert!(entry["generation"].is_string());
            entry["force_full"] == true
        };
        let roots = ["/repo/a", "", "/repo/b"];
        assert_eq!(mark_watch_roots_force_full_at_path(&ledger, &roots), 2);
        assert!(marked("/repo/a") && marked("/repo/b"));

        // A write would put the ledger back in the form it is saved in.
        let mut saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap();
        let compact = serde_json::to_string(&saved).unwrap();
        std::fs::write(&ledger, &compact).unwrap();
        assert_eq!(mark_watch_roots_force_full_at_path(&ledger, &roots), 2);
        assert_eq!(std::fs::read_to_string(&ledger).unwrap(), compact);

        // A scan that is through takes the mark away: the next loss sets it.
        assert!(set_watch_force_full(&mut saved, "/repo/a", false));
        std::fs::write(&ledger, saved.to_string()).unwrap();
        assert_eq!(mark_watch_roots_force_full_at_path(&ledger, &roots), 2);
        assert!(marked("/repo/a") && marked("/repo/b"));
    }

    /// A full scan has set the mark itself. Events lost while it ran found the
    /// root marked, and the end of the scan took the mark away with them.
    #[test]
    fn events_lost_during_a_full_scan_are_covered_by_another_one() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        let root = "/repo/a";
        let read = || -> Value {
            serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap()
        };
        let finish = |data: &mut Value, scanned: &str| {
            apply_committed_watch_versions(
                data,
                root,
                &BTreeMap::new(),
                PendingSubmissionMode::Full,
                Some(scanned),
                true,
            )
        };
        assert_eq!(mark_watch_roots_force_full_at_path(&ledger, &[root]), 1);
        let mut saved = read();
        let scanned = saved["workspaces"][root]["generation"]
            .as_str()
            .unwrap()
            .to_string();
        saved["workspaces"][root]["full_scan_epoch_version"] = json!(scanned);
        std::fs::write(&ledger, saved.to_string()).unwrap();

        // Nothing lost: the scan covers the root.
        let mut quiet = saved.clone();
        assert!(!finish(&mut quiet, &scanned));
        assert_eq!(quiet["workspaces"][root]["force_full"], false);

        // The first loss is written, the many after it are not.
        assert_eq!(mark_watch_roots_force_full_at_path(&ledger, &[root]), 1);
        let mut lost = read();
        assert_ne!(lost["workspaces"][root]["generation"], json!(scanned));
        let compact = lost.to_string();
        std::fs::write(&ledger, &compact).unwrap();
        assert_eq!(mark_watch_roots_force_full_at_path(&ledger, &[root]), 1);
        assert_eq!(std::fs::read_to_string(&ledger).unwrap(), compact);

        // The scan's end asks for another one, which starts from here.
        assert!(finish(&mut lost, &scanned));
        assert_eq!(lost["workspaces"][root]["force_full"], true);
        assert!(lost["workspaces"][root]
            .get("full_scan_epoch_version")
            .is_none());
        let next = lost["workspaces"][root]["generation"]
            .as_str()
            .unwrap()
            .to_string();
        lost["workspaces"][root]["full_scan_epoch_version"] = json!(next);
        assert!(!finish(&mut lost, &next));
        assert_eq!(lost["workspaces"][root]["force_full"], false);
    }

    #[tokio::test]
    async fn followup_hook_edit_is_durable_before_the_ledger_owner_releases() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.path().join("dirty-files.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let path = ledger.clone();
        // The ledger stays held until the recording has returned, so that it
        // returns at all shows it did not wait for the release: one that did
        // would wait for ever. On its way it waits 300 ms for the lock, then
        // writes its retry record with two fsyncs, from a thread the blocking
        // pool may first have to start; a busy host stretches that past a
        // couple of seconds. The bound only catches the hang.
        let recorded = tokio::time::timeout(
            Duration::from_secs(60),
            tokio::task::spawn_blocking(move || {
                record_hook_dirty_paths_at_path(
                    &path,
                    &BTreeMap::from([("/checkout".into(), vec!["/checkout/hook.rs".into()])]),
                    &HashSet::new(),
                )
            }),
        )
        .await;
        assert!(
            recorded.is_ok(),
            "hook recording must return while the ledger is held"
        );
        assert!(recorded.unwrap().unwrap().is_empty());
        assert!(!ledger.exists());
        fs2::FileExt::unlock(&lock).unwrap();
        let saved = read_dirty_ledger_at_path(&ledger).unwrap();
        let first = watch_dirty_snapshot_for_root(&saved, "/checkout").path_versions;
        assert!(first.contains_key("/checkout/hook.rs"));
        let saved = read_dirty_ledger_at_path(&ledger).unwrap();
        assert_eq!(
            first,
            watch_dirty_snapshot_for_root(&saved, "/checkout").path_versions
        );
    }

    #[cfg(unix)]
    #[test]
    fn review541_publishes_private_ledger_and_retry_files() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "REVIEW541_UMASK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("sh")
                .args(["-c", "umask 022; exec \"$@\"", "sh"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "hook_handlers::dirty_drain::tests::review541_publishes_private_ledger_and_retry_files"])
                .env(CHILD, "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        assert!(persist_dirty_ledger(&ledger, &json!({"workspaces": {}})));
        let mut remaining = 1;
        spool_hook_retries(
            &ledger,
            &BTreeMap::from([("/checkout".into(), vec!["/checkout/edit.rs".into()])]),
            &HashSet::new(),
            &mut remaining,
        )
        .unwrap();
        assert_eq!(remaining, 0);
        for path in [hook_retry_dir(&ledger).join("0"), ledger] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn review541_saturated_spool_fits_drain_paths_before_other_hints() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        let spool = hook_retry_dir(&ledger);
        std::fs::create_dir(&spool).unwrap();
        for slot in 0..MAX_HOOK_RETRIES - 1 {
            std::fs::write(
                spool.join(slot.to_string()),
                json!({
                    "root": "/history",
                    "path": format!("/history/old-{slot}.rs"),
                    "version": Uuid::new_v4().to_string(),
                })
                .to_string(),
            )
            .unwrap();
        }
        let lock = lock_dirty_ledger(&ledger, Duration::ZERO).unwrap();
        let eligible: Vec<_> = (0..34).map(|i| format!("/checkout/edit-{i}.rs")).collect();
        let checkouts = BTreeMap::from([
            ("/before".to_string(), vec!["/before/hint.rs".to_string()]),
            ("/checkout".to_string(), eligible.clone()),
        ]);
        let log = dir.path().join("diagnostics");
        let diagnostic = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(std::sync::Mutex::new(File::create(&log).unwrap()))
            .finish();
        // tracing remembers, per call site, whether any subscriber wants its
        // events. While only one dispatcher is registered it asks the default
        // of the thread that first reaches the site, so a parallel test
        // reaching the full spool's warning first, on a thread with no
        // subscriber, has it remembered as wanted by none, and this thread's
        // warning is dropped. With a second one registered, tracing asks
        // every registered dispatcher, this test's subscriber among them.
        let _second_dispatcher =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        tracing::subscriber::with_default(diagnostic, || {
            assert!(record_hook_dirty_paths_at_path(
                &ledger,
                &checkouts,
                &HashSet::from(["/checkout".into()])
            )
            .is_empty());
        });
        fs2::FileExt::unlock(&lock).unwrap();
        let saved = read_dirty_ledger_at_path(&ledger).unwrap();
        let versions = watch_dirty_snapshot_for_root(&saved, "/checkout").path_versions;
        assert!(eligible.iter().all(|path| versions.contains_key(path)));
        let warning = std::fs::read_to_string(log).unwrap();
        assert!(warning.contains("remaining_paths=1"));
        assert!(!warning.contains("/before") && !warning.contains("/checkout"));
    }

    #[test]
    fn review541_packed_retry_records_respect_the_serialized_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        let paths: Vec<_> = (0..100)
            .map(|i| format!("/checkout/{i}-{}.rs", "\"".repeat(600)))
            .collect();
        let mut remaining = paths.len();
        spool_hook_retries(
            &ledger,
            &BTreeMap::from([("/checkout".into(), paths.clone())]),
            &HashSet::new(),
            &mut remaining,
        )
        .unwrap();
        assert_eq!(remaining, 0);
        let spool = hook_retry_dir(&ledger);
        let mut recovered = Vec::new();
        for slot in 0..2 {
            let record = spool.join(slot.to_string());
            assert!(std::fs::metadata(&record).unwrap().len() <= MAX_HOOK_RETRY_BYTES);
            recovered.extend(read_hook_retry(&record).unwrap().paths);
        }
        assert!(!spool.join("2").exists());
        assert_eq!(recovered, paths);
    }

    fn review3_stalled_watch_fixture() -> (Value, Uuid, Uuid, BTreeMap<String, String>) {
        let mut ledger = json!({"workspaces":{}});
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let root = "/checkout";
        let paths = ["/checkout/a.rs".to_owned(), "/checkout/b.rs".to_owned()];
        let versions = record_dirty_paths_in_ledger(&mut ledger, root, &paths, Utc::now());
        assert!(add_pending_submission_with_versions(
            &mut ledger,
            root,
            project,
            workspace,
            &[Uuid::new_v4()],
            &BTreeMap::from([(paths[0].clone(), versions[&paths[0]].clone())]),
            "watch",
            PendingSubmissionMode::Targeted,
            None,
            None,
            true,
            false,
        ));
        // The pending job has the old a.rs version while both files are dirty.
        let edits = record_dirty_paths_in_ledger(&mut ledger, root, &paths, Utc::now());
        (ledger, project, workspace, edits)
    }

    #[test]
    fn review3_stalled_watch_job_reserves_the_unprotected_subset() {
        let (mut ledger, project, workspace, versions) = review3_stalled_watch_fixture();
        let (reservation, persisted) = reserve_pending_submission_in_ledger(
            &mut ledger,
            "/checkout",
            project,
            workspace,
            &versions,
            "watch",
            PendingSubmissionMode::Targeted,
            None,
            None,
            true,
        );
        assert!(persisted);
        let key = reservation.unwrap().key;
        let reservations = pending_submissions_for_root(&ledger, "/checkout");
        let sent = reservations.iter().find(|item| item.key == key).unwrap();
        assert_eq!(
            sent.path_versions,
            BTreeMap::from([(
                "/checkout/b.rs".to_owned(),
                versions["/checkout/b.rs"].clone()
            ),])
        );
    }

    #[test]
    fn review3_watch_restart_restores_disjoint_durable_edits() {
        let (ledger, project, workspace, versions) = review3_stalled_watch_fixture();
        let restart = watch_retry_snapshot_in_ledger(&ledger, "/checkout", project, workspace);
        assert_eq!(
            restart.path_versions,
            BTreeMap::from([(
                "/checkout/b.rs".to_owned(),
                versions["/checkout/b.rs"].clone()
            ),])
        );
    }

    #[test]
    fn review2_load_prunes_empty_targeted_reservations_but_keeps_dirty_versions() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("dirty-files.json");
        let mut ledger = json!({"workspaces":{"root":{
            "files":{"root/file.rs":{"version":"new"}},
            "pending_submissions":{
                "empty":{"mode":"targeted","path_versions":{},"reserved":true},
                "full":{"mode":"full","path_versions":{},"reserved":true}
            }
        }}});
        assert!(persist_dirty_ledger(&path, &ledger));
        let loaded =
            with_locked_dirty_ledger_at_path(&path, |ledger| (ledger.clone(), false)).unwrap();
        assert_eq!(
            loaded["workspaces"]["root"]["files"]["root/file.rs"]["version"],
            "new"
        );
        ledger["workspaces"]["root"]["pending_submissions"]
            .as_object_mut()
            .unwrap()
            .remove("empty");
        assert_eq!(loaded, ledger);
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
            ledger
        );
    }

    #[test]
    fn drain_budget_prioritizes_a_file_over_earlier_tombstones() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let mut paths: Vec<_> = (0..40)
            .map(|index| {
                directory
                    .path()
                    .join(format!("earlier_{index}.rs"))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let edit = directory.path().join("new.rs");
        std::fs::write(&edit, "fn edit() {}").unwrap();
        paths.push(edit.to_string_lossy().into_owned());
        let batch = build_ingest_batch(&paths, root, None, 40);
        assert_eq!(batch.files[0]["path"], "new.rs");
        assert_eq!(batch.deleted_paths.len(), 39);
        assert_eq!(batch.completed.len(), 40);
    }

    #[cfg(unix)]
    #[test]
    fn batch_rejects_symlink_escape_without_clearing_ledger() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.rs");
        std::fs::write(&outside_file, "fn outside() {}\n").unwrap();
        let escaped = dir.path().join("escaped.rs");
        symlink(&outside_file, &escaped).unwrap();

        let batch = build_ingest_batch(
            &[escaped.to_string_lossy().into_owned()],
            dir.path().to_str().unwrap(),
            None,
            usize::MAX,
        );

        assert!(batch.files.is_empty());
        assert!(batch.deleted_paths.is_empty());
        assert!(batch.completed.is_empty());
    }

    /// A checkout with two recorded edits, in a ledger of the test's own.
    fn ticket_f5d0441c_ledger() -> (tempfile::TempDir, PathBuf, BTreeMap<String, String>) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("dirty-files.json");
        let versions = record_hook_dirty_paths_at_path(
            &ledger,
            &BTreeMap::from([(
                "/checkout".into(),
                vec!["/checkout/a.rs".into(), "/checkout/b.rs".into()],
            )]),
            &HashSet::from(["/checkout".to_owned()]),
        );
        assert_eq!(versions.len(), 2, "{versions:?}");
        (dir, ledger, versions)
    }

    fn ticket_f5d0441c_reserve(
        ledger: &Path,
        project: Uuid,
        workspace: Uuid,
        versions: &BTreeMap<String, String>,
    ) -> Option<PendingSubmissionReservation> {
        with_locked_dirty_ledger_at_path(ledger, |data| {
            reserve_pending_submission_in_ledger(
                data,
                "/checkout",
                project,
                workspace,
                versions,
                DRAIN_ORIGIN,
                PendingSubmissionMode::Targeted,
                None,
                None,
                true,
            )
        })
        .flatten()
    }

    fn ticket_f5d0441c_state(ledger: &Path) -> (Vec<PendingSubmission>, BTreeMap<String, String>) {
        with_locked_dirty_ledger_at_path(ledger, |data| {
            (
                (
                    pending_submissions_for_root(data, "/checkout"),
                    watch_dirty_snapshot_for_root(data, "/checkout").path_versions,
                ),
                false,
            )
        })
        .unwrap()
    }

    /// Ticket f5d0441c: the drain is cut at its caller's deadline while its
    /// request is out. Its reservation went on protecting its paths for five
    /// minutes; now it is released with the drain, and the next one reserves
    /// and sends the same edits.
    #[tokio::test]
    async fn ticket_f5d0441c_a_drain_cut_at_its_deadline_releases_what_it_reserved() {
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());

        let reservation =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");
        let (pending, _) = ticket_f5d0441c_state(&ledger);
        assert_eq!(pending.len(), 1);
        assert!(pending[0].reserved && !pending[0].abandoned);
        // While it is held by a running drain, its paths are not reserved twice.
        assert!(ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).is_none());

        // The drain's request never answers, and the caller's deadline cuts it.
        let hold = ReservationHold::at_path(Some(ledger.clone()), "/checkout", reservation);
        let cut = tokio::time::timeout(Duration::from_millis(20), async move {
            let _hold = hold;
            std::future::pending::<()>().await
        })
        .await;
        assert!(cut.is_err(), "the drain was cut at its deadline");

        // The reservation is gone and both edits are still owed, at the versions recorded.
        let (pending, dirty) = ticket_f5d0441c_state(&ledger);
        assert!(pending.is_empty(), "the cut drain left {pending:?}");
        assert_eq!(dirty, versions);

        // So the next drain reserves them and sends them.
        let again = ticket_f5d0441c_reserve(&ledger, project, workspace, &versions)
            .expect("reserved again");
        assert_eq!(again.path_versions, versions);

        // A hold that was settled leaves the receipt to its caller, who writes the outcome.
        let settled = ReservationHold::at_path(Some(ledger.clone()), "/checkout", again).settle();
        let (pending, _) = ticket_f5d0441c_state(&ledger);
        assert_eq!(pending.len(), 1, "a settled hold releases nothing");
        assert_eq!(pending[0].key, settled.key);
    }

    /// An edit's upload runs in a process of its own, so the edit does not
    /// wait for it. A search that follows the edit does: it finds what was
    /// just written, as it did when the edit itself waited.
    #[tokio::test]
    async fn a_search_waits_for_an_edits_upload_that_is_still_on_its_way() {
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let checkout = PathBuf::from("/checkout");

        // Each wait below is given a minute, and a wait that ran to its budget
        // would take that minute; the bounds sit far below it and far above
        // what a busy host adds to a few reads of the ledger.
        let budget = Duration::from_secs(60);

        // Nothing is being sent: a search waits for nothing.
        assert!(!uploads_in_flight_at_path(&ledger, &checkout));
        let waited =
            wait_for_uploads_in_flight_at_path(ledger.clone(), checkout.clone(), budget).await;
        assert!(
            waited < Duration::from_secs(30),
            "waited {waited:?} for nothing"
        );

        // The sender reserved the edit and its request is out.
        let reservation =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");
        assert!(uploads_in_flight_at_path(&ledger, &checkout));
        // The session may sit in a folder of the checkout, or above it.
        assert!(uploads_in_flight_at_path(
            &ledger,
            Path::new("/checkout/src")
        ));
        assert!(uploads_in_flight_at_path(&ledger, Path::new("/")));
        assert!(!uploads_in_flight_at_path(&ledger, Path::new("/elsewhere")));

        // It finishes 150 ms later; the search's wait ends with it.
        let sender = {
            let ledger = ledger.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                cancel_pending_submission_at_path(&ledger, "/checkout", &reservation)
            })
        };
        let waited =
            wait_for_uploads_in_flight_at_path(ledger.clone(), checkout.clone(), budget).await;
        assert!(sender.await.unwrap(), "the sender released its reservation");
        assert!(
            waited >= Duration::from_millis(100) && waited < Duration::from_secs(30),
            "waited {waited:?} for an upload that took 150 ms"
        );
        assert!(!uploads_in_flight_at_path(&ledger, &checkout));
    }

    /// An upload that does not finish holds a search only as long as its
    /// budget, and one whose process is gone holds it not at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_search_does_not_wait_past_its_budget_or_for_a_sender_that_is_gone() {
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let checkout = PathBuf::from("/checkout");
        let stuck =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");

        // The stuck upload never finishes, so a wait its budget did not end
        // would last for ever: the upper bound only catches that, and leaves
        // a busy host room for the last reads of the ledger.
        let budget = Duration::from_millis(200);
        let waited =
            wait_for_uploads_in_flight_at_path(ledger.clone(), checkout.clone(), budget).await;
        assert!(
            waited >= budget && waited < Duration::from_secs(30),
            "waited {waited:?} with a budget of {budget:?}"
        );

        // The sender's process ended without finishing or cancelling.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        with_locked_dirty_ledger_at_path(&ledger, |data| {
            let receipt = data["workspaces"]["/checkout"]["pending_submissions"][&stuck.key]
                .as_object_mut()
                .unwrap();
            receipt.remove("owner_start");
            receipt.insert("owner_pid".into(), json!(gone));
            ((), true)
        })
        .unwrap();
        assert!(!uploads_in_flight_at_path(&ledger, &checkout));
        // A wait that held for the gone sender would run its whole minute.
        let waited =
            wait_for_uploads_in_flight_at_path(ledger, checkout, Duration::from_secs(60)).await;
        assert!(
            waited < Duration::from_secs(30),
            "waited {waited:?} for a sender that is gone"
        );
    }

    /// Ticket f5d0441c: a hook the editor kills at its timeout runs no cleanup.
    /// The reservation of a process that is gone is released by the next
    /// reservation, instead of refusing it until the receipt expires. One that
    /// names no owner (written by an older client) is kept until it expires,
    /// as before.
    #[cfg(unix)]
    #[test]
    fn ticket_f5d0441c_a_reservation_whose_process_is_gone_is_released() {
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let killed =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");

        // A process that has ended: its id names nothing that runs.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        let set_owner = |owner: Option<u32>| {
            with_locked_dirty_ledger_at_path(&ledger, |data| {
                let receipt = data["workspaces"]["/checkout"]["pending_submissions"][&killed.key]
                    .as_object_mut()
                    .unwrap();
                receipt.remove("owner_start");
                match owner {
                    Some(pid) => receipt.insert("owner_pid".into(), json!(pid)),
                    None => receipt.remove("owner_pid"),
                };
                ((), true)
            })
            .unwrap()
        };

        // No owner named: not known to be abandoned, so its paths stay protected.
        set_owner(None);
        let (pending, _) = ticket_f5d0441c_state(&ledger);
        assert!(pending[0].reserved && !pending[0].abandoned);
        assert!(ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).is_none());

        // Its owner is gone: the next reservation releases it and takes the paths.
        set_owner(Some(gone));
        let (pending, _) = ticket_f5d0441c_state(&ledger);
        assert!(pending[0].abandoned, "{pending:?}");
        let next = ticket_f5d0441c_reserve(&ledger, project, workspace, &versions)
            .expect("a dead process's reservation does not refuse the next one");
        assert_eq!(next.path_versions, versions);
        let (pending, dirty) = ticket_f5d0441c_state(&ledger);
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].key, next.key);
        assert_eq!(dirty, versions, "releasing a reservation clears no edit");
    }

    /// Another process takes the ledger's lock, as a drain, a hook or the
    /// sync bridge does, and holds it until the returned file is dropped.
    fn hold_dirty_ledger(ledger: &Path) -> File {
        let lock = lock_file(&ledger.with_file_name("dirty-files.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).expect("the other process takes the ledger");
        lock
    }

    /// An upload is on its way while another process holds the ledger for
    /// longer than a look at it waits. Whether the upload is still on its way
    /// cannot be read then, and the search keeps waiting, within its budget,
    /// instead of taking the unread ledger to say that nothing is.
    #[tokio::test]
    async fn a_search_keeps_waiting_while_another_process_holds_the_ledger() {
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let checkout = PathBuf::from("/checkout");
        let reservation =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");

        let held = hold_dirty_ledger(&ledger);
        assert!(
            uploads_in_flight_at_path(&ledger, &checkout),
            "a ledger that could not be read was taken to say no upload is on its way"
        );
        // Held for the whole budget, the ledger is never read: the search waits it out.
        let budget = Duration::from_millis(300);
        let waited =
            wait_for_uploads_in_flight_at_path(ledger.clone(), checkout.clone(), budget).await;
        assert!(
            waited >= budget,
            "waited {waited:?} with a budget of {budget:?}"
        );
        drop(held);

        assert!(uploads_in_flight_at_path(&ledger, &checkout));
        assert!(cancel_pending_submission_at_path(
            &ledger,
            "/checkout",
            &reservation
        ));
        assert!(!uploads_in_flight_at_path(&ledger, &checkout));
    }

    /// Ticket f5d0441c's cut drain, while another process holds the ledger
    /// for longer than the release waits. The release is not lost: the next
    /// process to hold the ledger applies it, so the reservation does not
    /// protect its paths, or hold searches, until it expires five minutes
    /// later.
    #[test]
    fn a_release_made_while_another_process_holds_the_ledger_is_not_lost() {
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let reservation =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");

        let held = hold_dirty_ledger(&ledger);
        drop(ReservationHold::at_path(
            Some(ledger.clone()),
            "/checkout",
            reservation,
        ));
        drop(held);

        let (pending, dirty) = ticket_f5d0441c_state(&ledger);
        assert!(pending.is_empty(), "the release was lost: {pending:?}");
        assert_eq!(dirty, versions, "both edits are still owed");
        assert!(!uploads_in_flight_at_path(&ledger, Path::new("/checkout")));
        // So the next drain reserves them and sends them.
        let again =
            ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");
        assert_eq!(again.path_versions, versions);
    }

    #[cfg(unix)]
    /// Where a test run by [`in_a_process_with_a_stand_in_git`] keeps its files.
    const STAND_IN_TEST_DIR: &str = "CONTEXTSTREAM_LOCK_WAITS_TEST_DIR";

    #[cfg(unix)]
    /// The git on this machine's `PATH`.
    fn machine_git() -> PathBuf {
        std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .expect("git is installed")
    }

    /// Run test `name` of this module again in a process of its own, with a
    /// home of its own and, first on its `PATH`, a stand-in for git: `sh` runs
    /// `script` (where `$1` is git's first argument), then the machine's git
    /// answers. True in that process, where the test then runs; false here,
    /// once it passed there.
    #[cfg(unix)]
    fn in_a_process_with_a_stand_in_git(name: &str, script: &str) -> bool {
        use std::os::unix::fs::PermissionsExt;
        if let Some(dir) = std::env::var_os(STAND_IN_TEST_DIR) {
            // Written before the test starts a thread or a process, so no
            // descriptor writing it is open when git is run.
            let stand_in = Path::new(&dir).join("bin").join("git");
            std::fs::write(
                &stand_in,
                format!("#!/bin/sh\n{script}\nexec \"$REAL_GIT\" \"$@\"\n"),
            )
            .unwrap();
            std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
            return true;
        }
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin).chain(
                std::env::var_os("PATH")
                    .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                    .unwrap_or_default(),
            ),
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("hook_handlers::dirty_drain::tests::{name}"),
                "--nocapture",
            ])
            .env(STAND_IN_TEST_DIR, dir.path())
            .env("HOME", dir.path().join("home"))
            .env("PATH", path)
            .env("REAL_GIT", machine_git())
            .env("CONTEXTSTREAM_API_KEY", "test-key")
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env_remove("CONTEXTSTREAM_PROJECT_ID")
            .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name}:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    #[cfg(unix)]
    /// A committed checkout at `repo` bound to a project, as `connect` leaves
    /// one, made with the machine's git. Its canonical root, project and
    /// workspace.
    fn bound_checkout_at(repo: &Path, remote: Option<&str>) -> (String, Uuid, Uuid) {
        let git = |args: &[&str]| {
            let status = std::process::Command::new(std::env::var_os("REAL_GIT").unwrap())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
        git(&["init", "-q"]);
        std::fs::write(repo.join("lib.rs"), "pub fn ready() {}\n").unwrap();
        git(&["add", "lib.rs"]);
        git(&["commit", "-qm", "init"]);
        let marker = repo.join(".git").join("contextstream");
        std::fs::create_dir_all(&marker).unwrap();
        let fingerprint = format!("git-common-dir-v1:{}", Uuid::new_v4());
        std::fs::write(marker.join("repository-id"), &fingerprint).unwrap();
        let root = std::fs::canonicalize(repo).unwrap();
        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let mut config = json!({
            "workspace_id": workspace,
            "project_id": project,
            "checkout_root": root,
            "repository_fingerprint": fingerprint,
        });
        // With a remote, the binding records the repository's remote identity,
        // which every read of the checkout's binding checks with git again.
        if let Some(remote) = remote {
            git(&["remote", "add", "origin", remote]);
            config["repository_remote_identity"] = json!(
                ContextStreamClient::local_repository_identity(&root.to_string_lossy())
                    .expect("a remote identity")
            );
        }
        std::fs::write(
            repo.join(".contextstream").join("config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        (root.to_string_lossy().into_owned(), project, workspace)
    }

    /// The prompt hook drains beside fetching the prompt's context, on the
    /// hook's one thread (`user_prompt_submit`). Git never says what the
    /// checkout's HEAD is, which the drain reads before it sends an edit: the
    /// drain keeps to its budget (2 s), and the context arrives meanwhile.
    #[cfg(unix)]
    #[test]
    fn a_prompt_drain_whose_git_does_not_answer_keeps_its_budget_and_the_context_arrives() {
        if !in_a_process_with_a_stand_in_git(
            "a_prompt_drain_whose_git_does_not_answer_keeps_its_budget_and_the_context_arrives",
            r#"case "$1" in rev-parse) exec sleep 600 ;; esac"#,
        ) {
            return;
        }
        let dir = PathBuf::from(std::env::var_os(STAND_IN_TEST_DIR).unwrap());
        let (root, _, _) = bound_checkout_at(&dir.join("repo"), None);
        let edited = live_path(&root, "lib.rs");
        std::fs::write(&edited, "pub fn edited() {}\n").unwrap();
        let ledger = dirty_ledger_path().unwrap();
        let queued = record_hook_dirty_paths_at_path(
            &ledger,
            &BTreeMap::from([(root.clone(), vec![edited])]),
            &HashSet::from([root.clone()]),
        );
        assert_eq!(queued.len(), 1, "the edit is queued");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = Instant::now();
        let context = runtime.block_on(async {
            let context = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                started.elapsed()
            };
            let (context, ()) = tokio::join!(context, drain_best_effort(Duration::from_secs(2)));
            context
        });
        let took = started.elapsed();
        // A drain that blocked the hook's thread while it waited for git (5 s)
        // would hold the hook, and the context with it, that long. The bounds
        // sit far below that, and above what a busy host adds.
        assert!(
            took < Duration::from_secs(4),
            "the prompt hook waited {took:?} for a drain with a budget of 2 s"
        );
        assert!(
            context < Duration::from_secs(1),
            "the context waited {context:?} for the drain"
        );
    }

    /// A drain settles an upload whose job completed: it records the upload
    /// in the checkout's hash manifest, which reads the checkout's binding
    /// with git first, and writes the outcome to the change ledger. Git is
    /// slow to answer (the test holds it at a gate). A search's look at the
    /// ledger for uploads in flight answers within its budget all the same:
    /// the ledger is not held while git, or the manifest, is waited for.
    #[cfg(unix)]
    #[test]
    fn a_search_is_not_held_by_a_drain_that_waits_for_git_while_it_settles_an_upload() {
        if !in_a_process_with_a_stand_in_git(
            "a_search_is_not_held_by_a_drain_that_waits_for_git_while_it_settles_an_upload",
            r#"case "$1" in config)
  if [ -e "$CONTEXTSTREAM_LOCK_WAITS_TEST_DIR/armed" ]; then
    : > "$CONTEXTSTREAM_LOCK_WAITS_TEST_DIR/reached"
    while [ ! -e "$CONTEXTSTREAM_LOCK_WAITS_TEST_DIR/open" ]; do sleep 0.01; done
  fi ;;
esac"#,
        ) {
            return;
        }
        let dir = PathBuf::from(std::env::var_os(STAND_IN_TEST_DIR).unwrap());
        let (root, project, workspace) = bound_checkout_at(
            &dir.join("repo"),
            Some("https://example.com/acme/widgets.git"),
        );
        let guard =
            ContextStreamClient::checkout_guard_for_scope(&root, project, workspace).unwrap();
        let edited = live_path(&root, "lib.rs");
        let content = "pub fn edited() {}\n";
        std::fs::write(&edited, content).unwrap();
        let ledger = dirty_ledger_path().unwrap();
        let versions = record_hook_dirty_paths_at_path(
            &ledger,
            &BTreeMap::from([(root.clone(), vec![edited])]),
            &HashSet::from([root.clone()]),
        );
        // The upload was accepted as a job, which has completed since.
        let reservation = with_locked_dirty_ledger_at_path(&ledger, |data| {
            reserve_pending_submission_in_ledger(
                data,
                &root,
                project,
                workspace,
                &versions,
                DRAIN_ORIGIN,
                PendingSubmissionMode::Targeted,
                None,
                guard.as_deref(),
                true,
            )
        })
        .flatten()
        .expect("reserved");
        assert!(finalize_pending_submission(
            &root,
            &reservation,
            &[Uuid::new_v4()],
            false,
            Some(true),
        ));
        let hashes = ContextStreamClient::exact_upload_content_hashes(&[
            json!({"path": "lib.rs", "content": content}),
        ]);
        with_locked_dirty_ledger_at_path(&ledger, |data| {
            (
                set_submission_content(data, &root, &reservation.key, &hashes, &[]),
                true,
            )
        })
        .unwrap();
        let submission = read_dirty_ledger_at_path(&ledger)
            .map(|data| pending_submissions_for_root(&data, &root))
            .unwrap_or_default()
            .into_iter()
            .find(|submission| submission.key == reservation.key)
            .expect("the receipt of the upload");

        std::fs::write(dir.join("armed"), "").unwrap();
        let settling = {
            let root = root.clone();
            std::thread::spawn(move || {
                settle_submission(
                    &root,
                    &root,
                    project,
                    workspace,
                    &submission,
                    PendingResolution::Completed,
                )
            })
        };
        let gate_deadline = Instant::now() + Duration::from_secs(60);
        while !dir.join("reached").exists() && Instant::now() < gate_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Git is held at the gate now, inside the drain's read of the binding.
        let checkout = PathBuf::from(&root);
        let in_flight = uploads_in_flight_at_path(&ledger, &checkout);
        let budget = Duration::from_millis(500);
        let waited = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(wait_for_uploads_in_flight_at_path(
                ledger.clone(),
                checkout.clone(),
                budget,
            ));
        std::fs::write(dir.join("open"), "").unwrap();
        let (applied, _) = settling.join().unwrap();

        assert!(
            !in_flight,
            "a look at the ledger found it held by a drain waiting for git"
        );
        assert!(
            waited < budget,
            "a search waited out its budget ({waited:?}) for a drain waiting for git"
        );
        assert!(
            applied,
            "the completed upload was settled once git answered"
        );
    }

    /// The sender of an edit takes a moment to start. A search right behind
    /// the edit may look for uploads in flight before that, and find when it
    /// comes to send the edit that it cannot: the edit is taken, or a full
    /// upload lets no other in. It waits for that upload as for one that it
    /// saw at once.
    #[cfg(unix)]
    #[test]
    fn a_search_waits_for_an_upload_that_starts_while_it_drains() {
        if !in_a_process_with_a_stand_in_git(
            "a_search_waits_for_an_upload_that_starts_while_it_drains",
            r#"dir="$CONTEXTSTREAM_LOCK_WAITS_TEST_DIR"
if [ -e "$dir/armed" ]; then
  : > "$dir/reached"
  while [ ! -e "$dir/open" ]; do sleep 0.01; done
fi"#,
        ) {
            return;
        }
        let dir = PathBuf::from(std::env::var_os(STAND_IN_TEST_DIR).unwrap());
        let (root, project, workspace) = bound_checkout_at(
            &dir.join("repo"),
            Some("https://example.com/acme/widgets.git"),
        );
        let edited = live_path(&root, "lib.rs");
        std::fs::write(&edited, "pub fn edited() {}\n").unwrap();
        let edit = record_hook_dirty_paths_at_path(
            &dirty_ledger_path().unwrap(),
            &BTreeMap::from([(root.clone(), vec![edited])]),
            &HashSet::from([root.clone()]),
        );
        let long = Duration::from_secs(60);
        for (mode, versions) in [
            (PendingSubmissionMode::Targeted, edit),
            (PendingSubmissionMode::Full, BTreeMap::new()),
        ] {
            let upload = mode.as_str();
            for file in ["reached", "open"] {
                let _ = std::fs::remove_file(dir.join(file));
            }
            std::fs::write(dir.join("armed"), "").unwrap();
            let ended = Arc::new(AtomicBool::new(false));
            let search = {
                let (root, ended) = (PathBuf::from(&root), Arc::clone(&ended));
                std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(drain_before_a_search(root, long, long));
                    ended.load(Ordering::SeqCst)
                })
            };
            let give_up = Instant::now() + long;
            while !dir.join("reached").exists() {
                assert!(
                    !search.is_finished() && Instant::now() < give_up,
                    "{upload}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // The search has looked, and its drain waits for git to read the
            // checkout's binding.
            let reservation = reserve_pending_submission(
                &root, project, workspace, &versions, "hook", mode, None, None, true,
            )
            .expect("the edit's own upload starts");
            std::fs::write(dir.join("open"), "").unwrap();
            // Time for a search that would not wait to go ahead.
            let look = Instant::now() + Duration::from_millis(500);
            while !search.is_finished() && Instant::now() < look {
                std::thread::sleep(Duration::from_millis(10));
            }
            ended.store(true, Ordering::SeqCst);
            assert!(cancel_pending_submission(&root, &reservation));
            assert!(search.join().unwrap(), "ahead of the {upload} upload");
        }
    }

    // Tickets 0176c376 and 72415ca7: a real git repository in a temporary
    // directory, and a ledger of the test's own beside it.

    fn live_git(repo: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// A shell command run in the checkout, as the agent's Bash tool runs it.
    fn live_shell(repo: &Path, script: &str) {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "{script} failed");
    }

    /// A committed checkout with `files`, its canonical root, and a ledger.
    fn live_checkout(files: &[(&str, &str)]) -> (tempfile::TempDir, String, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        live_git(&repo, &["init", "-q"]);
        live_git(&repo, &["config", "user.email", "live@example.invalid"]);
        live_git(&repo, &["config", "user.name", "Live"]);
        for (name, content) in files {
            std::fs::write(repo.join(name), content).unwrap();
        }
        live_git(&repo, &["add", "-A"]);
        live_git(&repo, &["commit", "-qm", "init"]);
        let root = std::fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let ledger = dir.path().join("state").join("dirty-files.json");
        (dir, root, ledger)
    }

    fn live_path(root: &str, name: &str) -> String {
        Path::new(root).join(name).to_string_lossy().into_owned()
    }

    /// A look at `root`. Every look of these tests is meant to see `git
    /// status` answer, so its limit only catches a hang. The production
    /// limit, 1.5 s for two git commands, can run out on a busy host, and a
    /// look that runs out also pauses `git status` in the checkout for five
    /// minutes, so every later look of the test would find it unavailable.
    async fn live_look(ledger: &Path, root: &str) -> CheckoutObservation {
        observe_checkout_at_path(
            ledger.to_path_buf(),
            root.to_owned(),
            Duration::from_secs(60),
        )
        .await
    }

    /// The paths queued for `root`, with their versions.
    fn live_dirty(ledger: &Path, root: &str) -> BTreeMap<String, String> {
        with_locked_dirty_ledger_at_path(ledger, |data| {
            (
                watch_dirty_snapshot_for_root(data, root).path_versions,
                false,
            )
        })
        .unwrap_or_default()
    }

    fn live_entry(ledger: &Path, root: &str) -> Value {
        with_locked_dirty_ledger_at_path(ledger, |data| (data["workspaces"][root].clone(), false))
            .unwrap()
    }

    /// A drain sent every queued path of `root` and the server committed it:
    /// what `complete_reserved_submission` writes.
    fn live_drain_sent(ledger: &Path, root: &str) {
        let versions = live_dirty(ledger, root);
        assert!(!versions.is_empty(), "nothing was queued to send");
        with_locked_dirty_ledger_at_path(ledger, |data| {
            let (reservation, _) = reserve_pending_submission_in_ledger(
                data,
                root,
                Uuid::new_v4(),
                Uuid::new_v4(),
                &versions,
                DRAIN_ORIGIN,
                PendingSubmissionMode::Targeted,
                None,
                None,
                true,
            );
            let reservation = reservation.expect("reserved");
            apply_committed_watch_versions(
                data,
                root,
                &reservation.path_versions,
                PendingSubmissionMode::Targeted,
                None,
                true,
            );
            assert!(remove_pending_submission(data, root, &reservation.key));
            prune_empty_root(data, root);
            ((), true)
        })
        .unwrap();
        assert!(live_dirty(ledger, root).is_empty());
    }

    /// Ticket 0176c376: a `sed -i` on a tracked file in a linked checkout is
    /// queued like an edit made with the edit tool, and only that file; the
    /// next drain uploads its new content.
    #[tokio::test]
    async fn ticket_0176c376_sed_on_a_tracked_file_queues_exactly_that_file() {
        let (_dir, root, ledger) =
            live_checkout(&[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);

        let clean = live_look(&ledger, &root).await;
        assert!(!clean.status_unavailable, "{clean:?}");
        assert!(clean.recorded.is_empty(), "{clean:?}");

        live_shell(Path::new(&root), "sed -i 's/fn a()/fn renamed()/' a.rs");
        let look = live_look(&ledger, &root).await;
        assert_eq!(look.recorded, vec![live_path(&root, "a.rs")], "{look:?}");
        assert_eq!(look.deferred, 0);
        let queued = live_dirty(&ledger, &root);
        assert_eq!(
            queued.keys().cloned().collect::<Vec<_>>(),
            vec![live_path(&root, "a.rs")]
        );

        // The next drain builds its upload from what is on disk now.
        let paths = queued.into_keys().collect::<Vec<_>>();
        let batch = build_ingest_batch(&paths, &root, None, MAX_DRAIN_FILES_PER_TURN);
        assert_eq!(batch.files.len(), 1, "{batch:?}");
        assert_eq!(batch.files[0]["path"], "a.rs");
        assert_eq!(batch.files[0]["content"], "fn renamed() {}\n");
        assert_eq!(batch.completed, paths);
    }

    /// Ticket 0176c376: a shell command that changes nothing queues nothing.
    /// Changes that were already there are queued once, by the first look,
    /// since the index may not hold them; after that only a new change is.
    #[tokio::test]
    async fn ticket_0176c376_a_command_that_changes_nothing_queues_nothing() {
        let (_dir, root, ledger) = live_checkout(&[("a.rs", "fn a() {}\n")]);
        std::fs::write(live_path(&root, "a.rs"), "fn a() { 1 }\n").unwrap();
        std::fs::write(live_path(&root, "notes.md"), "draft\n").unwrap();

        let first = live_look(&ledger, &root).await;
        assert_eq!(first.recorded.len(), 2, "{first:?}");
        live_drain_sent(&ledger, &root);

        live_shell(
            Path::new(&root),
            "ls -la > /dev/null && cat a.rs > /dev/null",
        );
        let look = live_look(&ledger, &root).await;
        assert!(look.recorded.is_empty(), "{look:?}");
        assert!(look.rechecked.is_empty(), "{look:?}");
        assert!(live_dirty(&ledger, &root).is_empty());
    }

    /// Ticket 0176c376: a command that changes 500 files queues no more than
    /// the bound of one look, says how many it left, and the next looks queue
    /// the rest without pushing the ledger past its bound (which would drop
    /// queued edits and force a full scan).
    #[tokio::test]
    async fn ticket_0176c376_500_changed_files_queue_within_the_bound_and_say_so() {
        let names = (0..500)
            .map(|index| format!("f{index:03}.rs"))
            .collect::<Vec<_>>();
        let files = names
            .iter()
            .map(|name| (name.as_str(), "fn x() {}\n"))
            .collect::<Vec<_>>();
        let (_dir, root, ledger) = live_checkout(&files);

        live_shell(Path::new(&root), "sed -i 's/fn x()/fn y()/' *.rs");
        let look = live_look(&ledger, &root).await;
        assert_eq!(look.recorded.len(), MAX_SHELL_CHANGES_PER_CALL, "{look:?}");
        assert_eq!(look.deferred, 500 - MAX_SHELL_CHANGES_PER_CALL);
        assert!(!look.truncated);
        assert_eq!(live_dirty(&ledger, &root).len(), MAX_SHELL_CHANGES_PER_CALL);

        // No drain ran: the next look fills the ledger to its bound and no further.
        let second = live_look(&ledger, &root).await;
        assert_eq!(
            second.recorded.len(),
            MAX_DIRTY_FILES_PER_WORKSPACE - MAX_SHELL_CHANGES_PER_CALL
        );
        let third = live_look(&ledger, &root).await;
        assert!(third.recorded.is_empty(), "{third:?}");
        assert_eq!(third.deferred, 500 - MAX_DIRTY_FILES_PER_WORKSPACE);
        assert_eq!(
            live_dirty(&ledger, &root).len(),
            MAX_DIRTY_FILES_PER_WORKSPACE
        );
        assert_ne!(
            live_entry(&ledger, &root)["force_full"],
            json!(true),
            "no queued edit was dropped"
        );

        // A drain sends them; the next look queues more of the rest.
        live_drain_sent(&ledger, &root);
        let after = live_look(&ledger, &root).await;
        assert_eq!(after.recorded.len(), MAX_SHELL_CHANGES_PER_CALL);
        assert_eq!(
            after.deferred,
            500 - MAX_DIRTY_FILES_PER_WORKSPACE - MAX_SHELL_CHANGES_PER_CALL
        );
    }

    /// Ticket 72415ca7: the live index sent a session's edit, then the file
    /// was restored with git outside the session. The re-check every drain
    /// makes first (the session-start one among them) queues it again, and
    /// the upload it builds is what is on disk.
    #[tokio::test]
    async fn ticket_72415ca7_an_uploaded_then_restored_file_is_queued_again() {
        let (_dir, root, ledger) =
            live_checkout(&[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
        let edited = live_path(&root, "a.rs");
        std::fs::write(&edited, "fn session_edit() {}\n").unwrap();
        let versions = record_hook_dirty_paths_at_path(
            &ledger,
            &BTreeMap::from([(root.clone(), vec![edited.clone()])]),
            &HashSet::from([root.clone()]),
        );
        assert_eq!(versions.len(), 1);
        live_drain_sent(&ledger, &root);

        // Nothing changed: nothing is queued.
        assert!(recheck_observed_at_path(&ledger, &root).is_empty());

        // From a terminal, outside the session.
        live_git(Path::new(&root), &["restore", "."]);
        assert_eq!(
            recheck_observed_at_path(&ledger, &root),
            vec![edited.clone()]
        );
        let queued = live_dirty(&ledger, &root).into_keys().collect::<Vec<_>>();
        assert_eq!(queued, vec![edited.clone()]);
        let batch = build_ingest_batch(&queued, &root, None, MAX_DRAIN_FILES_PER_TURN);
        assert_eq!(batch.files.len(), 1, "{batch:?}");
        assert_eq!(batch.files[0]["content"], "fn a() {}\n");

        // Sent again, it is not queued a third time.
        live_drain_sent(&ledger, &root);
        assert!(recheck_observed_at_path(&ledger, &root).is_empty());
    }

    /// Where nothing waits and nothing changed, a drain ends after its first
    /// read of the ledger. What it does beyond the edits recorded there is
    /// still due.
    #[tokio::test]
    async fn a_drain_goes_on_only_where_something_changed_or_is_under_way() {
        let more = |ledger: &Path, root: &str| {
            more_to_do(&read_dirty_ledger_at_path(ledger).unwrap(), root)
        };
        let (_dir, root, ledger) = live_checkout(&[("a.rs", "fn a() {}\n")]);
        assert!(!more(&ledger, &root), "nothing was edited yet");
        let edited = live_path(&root, "a.rs");
        std::fs::write(&edited, "fn session_edit() {}\n").unwrap();
        record_hook_dirty_paths_at_path(
            &ledger,
            &BTreeMap::from([(root.clone(), vec![edited.clone()])]),
            &HashSet::from([root.clone()]),
        );
        live_drain_sent(&ledger, &root);
        assert!(!more(&ledger, &root), "sent, and unchanged since");
        assert!(!more(&ledger, "/elsewhere"));

        // Restored from a terminal, sent again, then deleted.
        live_git(Path::new(&root), &["restore", "."]);
        assert!(more(&ledger, &root), "restored");
        assert_eq!(
            recheck_observed_at_path(&ledger, &root),
            vec![edited.clone()]
        );
        live_drain_sent(&ledger, &root);
        assert!(!more(&ledger, &root), "sent again");
        std::fs::remove_file(&edited).unwrap();
        assert!(more(&ledger, &root), "deleted");

        // An upload that a process has under way, or left behind.
        let (project, workspace) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (_dir, ledger, versions) = ticket_f5d0441c_ledger();
        assert!(!more(&ledger, "/checkout"));
        ticket_f5d0441c_reserve(&ledger, project, workspace, &versions).expect("reserved");
        assert!(more(&ledger, "/checkout"), "an upload is under way");
    }

    /// Ticket 72415ca7: an untracked file the live index sent and that was
    /// deleted since is queued again, by the look after a shell command, and
    /// the drain builds its deletion.
    #[tokio::test]
    async fn ticket_72415ca7_a_deleted_untracked_file_is_queued_and_its_deletion_built() {
        let (_dir, root, ledger) = live_checkout(&[("a.rs", "fn a() {}\n")]);
        live_shell(Path::new(&root), "printf 'fn scratch() {}\\n' > scratch.rs");
        let created = live_look(&ledger, &root).await;
        let scratch = live_path(&root, "scratch.rs");
        assert_eq!(created.recorded, vec![scratch.clone()], "{created:?}");
        live_drain_sent(&ledger, &root);

        // Gone, it no longer appears in `git status` at all.
        live_shell(Path::new(&root), "rm scratch.rs");
        let look = live_look(&ledger, &root).await;
        assert!(look.recorded.is_empty(), "{look:?}");
        assert_eq!(look.rechecked, vec![scratch.clone()], "{look:?}");
        let queued = live_dirty(&ledger, &root).into_keys().collect::<Vec<_>>();
        assert_eq!(queued, vec![scratch]);
        let batch = build_ingest_batch(&queued, &root, None, MAX_DRAIN_FILES_PER_TURN);
        assert!(batch.files.is_empty(), "{batch:?}");
        assert_eq!(batch.deleted_paths, vec!["scratch.rs".to_string()]);
    }

    /// Ticket 72415ca7: what the live index remembers is bounded. Past the
    /// bound the oldest paths are forgotten, and because a change to them
    /// would no longer be noticed, the checkout is marked for a full scan. A
    /// complete full scan forgets everything: the index then matches disk.
    #[test]
    fn ticket_72415ca7_past_its_bound_the_oldest_observed_paths_are_forgotten() {
        let mut data =
            json!({ "workspaces": { "/checkout": { "files": {}, "generation": "g1" } } });
        let early = ts("2026-06-09T00:00:00Z");
        let many = (0..MAX_OBSERVED_PATHS_PER_WORKSPACE)
            .map(|index| (format!("/checkout/f{index:05}.rs"), "1:1".to_string()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(observe_in_ledger(&mut data, "/checkout", &many, early), 0);
        assert_ne!(data["workspaces"]["/checkout"]["force_full"], json!(true));
        // Outside the checkout, or a kind of file never indexed: not remembered.
        let ignored = BTreeMap::from([
            ("/elsewhere/x.rs".to_string(), "1:1".to_string()),
            ("/checkout/image.png".to_string(), "1:1".to_string()),
        ]);
        assert_eq!(
            observe_in_ledger(&mut data, "/checkout", &ignored, early),
            0
        );

        let newest = BTreeMap::from([("/checkout/new.rs".to_string(), "2:2".to_string())]);
        let later = ts("2026-06-09T01:00:00Z");
        assert_eq!(observe_in_ledger(&mut data, "/checkout", &newest, later), 1);
        let observed = observed_for_root(&data, "/checkout");
        assert_eq!(observed.len(), MAX_OBSERVED_PATHS_PER_WORKSPACE);
        assert!(observed.contains_key("/checkout/new.rs"));
        assert!(
            !observed.contains_key("/checkout/f00000.rs"),
            "the oldest is forgotten"
        );
        assert_eq!(data["workspaces"]["/checkout"]["force_full"], json!(true));

        // A complete full scan of the checkout clears what was remembered.
        let again = apply_committed_watch_versions(
            &mut data,
            "/checkout",
            &BTreeMap::new(),
            PendingSubmissionMode::Full,
            Some("g1"),
            true,
        );
        assert!(!again);
        assert!(observed_for_root(&data, "/checkout").is_empty());
    }

    #[test]
    fn ticket_0176c376_status_output_is_read_to_its_last_complete_entry() {
        let output = b" M src/a.rs\0?? notes.md\0R  new.rs\0old.rs\0?? dir/\0 D gone.rs\0?? cut";
        let (paths, cut) = parse_porcelain_z(output);
        assert_eq!(
            paths,
            vec!["src/a.rs", "notes.md", "new.rs", "old.rs", "gone.rs"]
        );
        assert!(cut, "the last entry was cut");
        let (_, cut) = parse_porcelain_z(b" M a.rs\0");
        assert!(!cut);
    }

    /// Ticket 0176c376, the boundary an edit made with the edit tool already
    /// keeps: the nearest `.contextstream/config.json` above a file decides its
    /// project. `git status` in a checkout also lists the files of a folder
    /// linked to another project; they are not queued under the parent, where
    /// they would be sent to the parent's index.
    #[tokio::test]
    async fn ticket_0176c376_a_folder_linked_to_another_project_is_not_queued_under_its_parent() {
        let (_dir, root, ledger) = live_checkout(&[("a.rs", "fn a() {}\n")]);
        let inner = Path::new(&root).join("inner");
        std::fs::create_dir_all(inner.join(".contextstream")).unwrap();
        std::fs::create_dir_all(inner.join("deep")).unwrap();
        std::fs::write(inner.join(".contextstream").join("config.json"), "{}\n").unwrap();
        std::fs::write(inner.join("theirs.rs"), "fn theirs() {}\n").unwrap();
        std::fs::write(inner.join("deep").join("also.rs"), "fn also() {}\n").unwrap();
        std::fs::write(live_path(&root, "ours.rs"), "fn ours() {}\n").unwrap();

        let look = live_look(&ledger, &root).await;
        assert_eq!(look.recorded, vec![live_path(&root, "ours.rs")], "{look:?}");
        assert_eq!(
            live_dirty(&ledger, &root).into_keys().collect::<Vec<_>>(),
            vec![live_path(&root, "ours.rs")]
        );
    }

    /// Tickets 0176c376 and 72415ca7: with as many paths remembered as the
    /// bound allows, a look still queues a changed file it remembers, leaves a
    /// file it has never seen to the full ingest, and forgets nothing: so it
    /// forces no full scan, which thousands of changed files would otherwise
    /// force again after every scan.
    #[tokio::test]
    async fn ticket_72415ca7_a_look_forgets_no_remembered_path_to_make_room() {
        let (_dir, root, ledger) = live_checkout(&[("a.rs", "fn a() {}\n")]);
        live_shell(Path::new(&root), "sed -i 's/fn a()/fn b()/' a.rs");
        let first = live_look(&ledger, &root).await;
        assert_eq!(first.recorded, vec![live_path(&root, "a.rs")], "{first:?}");
        live_drain_sent(&ledger, &root);

        // The bound is reached: files remembered as gone, which they are.
        let filler = (1..MAX_OBSERVED_PATHS_PER_WORKSPACE)
            .map(|index| {
                (
                    live_path(&root, &format!("gone{index:05}.rs")),
                    OBSERVED_GONE.to_string(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        with_locked_dirty_ledger_at_path(&ledger, |data| {
            assert_eq!(observe_in_ledger(data, &root, &filler, Utc::now()), 0);
            ((), true)
        })
        .unwrap();
        let remembered = || observed_for_root(&live_entry_ledger(&ledger), &root).len();
        assert_eq!(remembered(), MAX_OBSERVED_PATHS_PER_WORKSPACE);

        live_shell(
            Path::new(&root),
            "sed -i 's/fn b()/fn c()/' a.rs && echo 'fn n() {}' > never_seen.rs",
        );
        let look = live_look(&ledger, &root).await;
        assert_eq!(look.recorded, vec![live_path(&root, "a.rs")], "{look:?}");
        assert_eq!(look.deferred, 1, "{look:?}");
        assert!(look.rechecked.is_empty(), "{look:?}");
        assert_eq!(remembered(), MAX_OBSERVED_PATHS_PER_WORKSPACE);
        assert_ne!(live_entry(&ledger, &root)["force_full"], json!(true));
    }

    /// The whole ledger, as it is on disk.
    fn live_entry_ledger(ledger: &Path) -> Value {
        with_locked_dirty_ledger_at_path(ledger, |data| (data.clone(), false)).unwrap()
    }

    #[tokio::test]
    async fn live_selection_matches_full_scan_for_shell_and_drain() {
        let (_dir, root, ledger) = live_checkout(&[
            (".ignore", "excluded.tmpl\n"),
            ("home.tmpl", "<h1>v1</h1>\n"),
            ("go.mod", "module example.invalid/app\n"),
            ("app.conf", "port = 8080\n"),
            ("excluded.tmpl", "ignored\n"),
            ("blob.tmpl", "text before\n"),
            ("oversized.tmpl", "small before\n"),
            ("secret.key", "placeholder\n"),
        ]);
        std::fs::write(live_path(&root, "home.tmpl"), "<h1>v2</h1>\n").unwrap();
        std::fs::write(live_path(&root, "go.mod"), "module example.invalid/v2\n").unwrap();
        std::fs::write(live_path(&root, "app.conf"), "port = 9090\n").unwrap();
        std::fs::write(live_path(&root, "excluded.tmpl"), "ignored v2\n").unwrap();
        std::fs::write(live_path(&root, "blob.tmpl"), [0x00, 0xff, 0xfe]).unwrap();
        std::fs::write(
            live_path(&root, "oversized.tmpl"),
            vec![b'a'; 5 * 1024 * 1024 + 1],
        )
        .unwrap();
        std::fs::write(live_path(&root, "secret.key"), "placeholder v2\n").unwrap();

        let look = live_look(&ledger, &root).await;
        for expected in ["home.tmpl", "go.mod", "app.conf"] {
            assert!(
                look.recorded.contains(&live_path(&root, expected)),
                "{expected} must be observed on live shell edits: {look:?}"
            );
        }
        assert!(!observable(&root, &live_path(&root, "secret.key")));

        let all_paths: Vec<String> = [
            "home.tmpl",
            "go.mod",
            "app.conf",
            "excluded.tmpl",
            "blob.tmpl",
            "oversized.tmpl",
            "secret.key",
        ]
        .into_iter()
        .map(|rel| live_path(&root, rel))
        .collect();
        let batch = build_ingest_batch(&all_paths, &root, None, MAX_DRAIN_FILES_PER_TURN);
        let mut uploaded: Vec<String> = batch
            .files
            .iter()
            .filter_map(|file| file["path"].as_str().map(str::to_string))
            .collect();
        uploaded.sort();
        assert_eq!(uploaded, vec!["app.conf", "go.mod", "home.tmpl"]);
        let mut deleted = batch.deleted_paths.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            vec!["blob.tmpl", "excluded.tmpl", "oversized.tmpl", "secret.key"]
        );
    }
}
