//! `contextstream-mcp watch` — editor-agnostic content-freshness watcher.
//!
//! A debounced filesystem watcher over the user's mapped project folders
//! (read from `~/.contextstream/mappings.json` and
//! `~/.contextstream/indexed-projects.json`). On change it pushes an exact delta
//! ([`ContextStreamClient::ingest_files_content`]) with a full-scan fallback
//! ([`ContextStreamClient::ingest_local`]), but editor-agnostic and continuous —
//! so editors *without* ContextStream hooks (Codex, Kilo,
//! Antigravity, ...) still get their local edits indexed automatically.
//!
//! Boundary note (see ticket P6): the bytes are always pushed from the
//! client. The remote gateway cannot read a user's local filesystem, so the
//! only way un-pushed edits reach the server is via something running on the
//! user's machine — this watcher (or the `dirty-files.json` drain). The
//! server can *orchestrate* a refresh but never read the files directly.
//!
//! Behavior:
//! - **Singleton per machine.** A lockfile at `~/.contextstream/watch.lock`
//!   ensures only one watcher runs even if several editors try to launch one.
//! - **Debounced + coalesced.** Rapid saves within the quiet window collapse
//!   into a single re-ingest per project.
//! - **Ignore-aware.** Event paths under build/VCS dirs, and under a Unity
//!   project's generated root folders, are ignored up front; the actual ingest
//!   additionally honors `.gitignore` / `.p4ignore` / `.contextignore`, a
//!   Plastic workspace's `ignore.conf`, git excludes and the file-size cap
//!   (via `read_local_files`).
//! - **Few system watches.** Linux watches single folders, and only so many
//!   for one user. There the watcher registers only the folders the index
//!   reads, up to a limit (see [`folders`]). macOS and Windows watch a whole
//!   tree with one handle.
//! - **Background ingest.** Watch, keep-warm and the dirty drain share committed
//!   checkout hashes, in-flight receipts and a per-project upload rate on this
//!   machine.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use mcp_client::{
    ContextStreamClient, IngestFailure, IngestLocalParams, IngestRootLayout,
    SyncBridgeCheckoutRegistration, SyncBridgeRefreshClaim, TargetedFileDecision,
};
use mcp_types::config::VERSION;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::hook_handlers::dirty_drain::{
    self, PendingSubmissionMode, PendingSubmissionReservation, WatchSubmissionRetry, WATCH_ORIGIN,
};

mod folders;

use folders::{FolderNews, FolderReport, FolderThread, Order};

/// Quiet window after the last change before a project is re-ingested.
const DEBOUNCE: Duration = Duration::from_millis(1500);

/// How often the debounce queue is checked for due projects.
const FLUSH_TICK: Duration = Duration::from_millis(500);

/// How often accepted watcher jobs are polled. The first reconciliation also
/// runs at startup so a process restart resumes durable receipts immediately.
const JOB_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// How often the watcher re-reads the registries to pick up newly mapped
/// projects (and drop folders that disappeared).
const REENUMERATE_INTERVAL: Duration = Duration::from_secs(120);
/// How often the bridge re-checks which project each linked folder belongs to
/// (see `crate::link`). The first check runs shortly after start.
const LINK_AUDIT_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const LINK_AUDIT_FIRST_DELAY: Duration = Duration::from_secs(120);
/// The least time between two audits that hooks asked for (see
/// `request_link_audit`). A folder no project matches asks on every turn.
const LINK_AUDIT_REQUEST_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// How often the singleton lock's heartbeat timestamp is refreshed.
const LOCK_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// How often a running watcher checks that the home it serves and the binary
/// it runs are still there (see [`WatcherLiveness`]).
const LIVENESS_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// A checkout whose ingest was refused (403: no write access; 401: rejected
/// credentials) is rechecked after this long, then at the slower ceiling.
/// A managed reload rechecks at once.
const INGEST_DENIED_RECHECK: Duration = Duration::from_secs(10 * 60);
const INGEST_DENIED_RECHECK_MAX: Duration = Duration::from_secs(30 * 60);

/// Pause after a 429 that carried no usable `Retry-After`.
const INGEST_RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(120);

/// Exponential backoff for timeouts, network errors and 5xx, reset by the
/// next accepted ingest.
const INGEST_TRANSIENT_BACKOFF_MIN: Duration = Duration::from_secs(2);
const INGEST_TRANSIENT_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

/// Upper bound on the number of files the bulk fallback ingest will consider.
/// The ingest path's mtime/hash pre-filter means only *changed* files are
/// actually uploaded, but this caps the per-flush scan so a giant monorepo
/// can't turn one save into an unbounded walk.
const WATCH_MAX_FILES: usize = 20_000;

/// When a debounce window accumulates at most this many distinct changed paths,
/// the watcher pushes *only those files* (targeted POST) instead of re-scanning
/// the whole project tree. Above it (mass changes like `git checkout`/branch
/// switches) the watcher falls back to a full `ingest_local` scan, which
/// streams + mtime-filters + diffs deletions far more efficiently than reading
/// thousands of files into one request.
const WATCH_TARGETED_MAX: usize = 256;

/// Bounded channel between the (sync) notify callback and the async loop.
const EVENT_CHANNEL_CAP: usize = 4096;
/// How many waiting events are taken from the channel at once.
const EVENT_BATCH_MAX: usize = 1024;
/// How long changed files are gathered before they are written into the ledger.
/// It is shorter than [`DEBOUNCE`], so no upload waits for it. The ledger holds
/// the changes of every checkout and is written whole: once per event came to
/// 17 times a second on a busy machine.
const CHANGES_RECORD_INTERVAL: Duration = Duration::from_secs(1);
/// So many gathered files are written at once.
const CHANGES_GATHERED_MAX: usize = 16 * 1024;

/// The least rest of a checkout between two full scans. It doubles from scan to
/// scan up to [`FULL_SCAN_REST_MAX`], and is never less than
/// [`FULL_SCAN_REST_PER_SCAN`] times what the last scan took. Where file events
/// are lost all the time, every scan is out of date when it ends, and without a
/// rest one follows the other for as long as the machine is busy.
const FULL_SCAN_REST_MIN: Duration = Duration::from_secs(10);
/// The longest rest, and how long after a rest a checkout needs no full scan
/// before the next one starts with the least rest again.
const FULL_SCAN_REST_MAX: Duration = Duration::from_secs(10 * 60);
const FULL_SCAN_REST_PER_SCAN: u32 = 5;
/// How often lost file events are reported in the log while they go on.
const LOST_EVENTS_REPORT_INTERVAL: Duration = Duration::from_secs(60);

const WATCH_LOCK_FILE: &str = "watch.lock";
const WATCH_HEARTBEAT_FILE: &str = "watch.heartbeat.json";
const WATCH_STOP_REQUEST_FILE: &str = "watch.stop.json";
const WATCH_RELOAD_REQUEST_FILE: &str = "watch.reload";
const LINK_AUDIT_REQUEST_FILE: &str = "watch.link-audit";
const BRIDGE_CONTROL_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const BRIDGE_CONTROL_CLAIM_INTERVAL: Duration = Duration::from_secs(30);
const COORDINATION_CATCHUP_INTERVAL: Duration = Duration::from_secs(45);
const BRIDGE_CONTROL_LEASE_SECONDS: u64 = 180;
const BRIDGE_CONTROL_RENEW_INTERVAL: Duration = Duration::from_secs(45);
const WATCH_HEARTBEAT_SCHEMA_VERSION: u16 = 1;
const WATCH_HEARTBEAT_ROLE: &str = "hosted_sync_bridge";
const MAX_HEARTBEAT_BYTES: u64 = 64 * 1024;
const MAX_HEARTBEAT_FUTURE_SKEW: chrono::Duration = chrono::Duration::minutes(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBridgeHealthState {
    Running,
    Degraded,
    Stopped,
    Disabled,
}

/// Privacy-bounded health projection for doctor and local diagnostics.
///
/// Checkout roots and lock ownership tokens are deliberately omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncBridgeHealth {
    pub state: SyncBridgeHealthState,
    pub enabled: bool,
    pub lock_held: Option<bool>,
    pub heartbeat_fresh: bool,
    pub pid: Option<u32>,
    pub target_count: usize,
    pub refreshed_at: Option<String>,
    pub role: &'static str,
    pub version: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct WatchHeartbeat {
    schema_version: u16,
    role: String,
    version: String,
    pid: u32,
    owner_id: Uuid,
    target_count: usize,
    refreshed_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct WatchStopRequest {
    schema_version: u16,
    role: String,
    pid: u32,
    owner_id: Uuid,
    requested_at: String,
}

/// A single project folder the watcher keeps fresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchTarget {
    pub folder_path: String,
    pub project_id: Uuid,
    pub workspace_id: Option<Uuid>,
}

/// The background project-link audit, on unless
/// `CONTEXTSTREAM_LINK_AUDIT=0|false`.
fn link_audit_enabled() -> bool {
    !std::env::var("CONTEXTSTREAM_LINK_AUDIT")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false"))
        .unwrap_or(false)
}

/// Whether the watcher (the hosted sync bridge) is enabled. On by default;
/// `CONTEXTSTREAM_WATCH=0` (also false/off/no) turns it off, and so does
/// `CONTEXTSTREAM_WATCH_ENABLED=false` (also 0/off/no), the spelling test
/// harnesses reach for: no command starts a watcher or registers its service
/// then (see [`spawn_watch_helper`] and `register_managed_sync_bridge`).
pub fn watch_enabled() -> bool {
    let turned_off = |name: &str| {
        matches!(
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_ascii_lowercase())
                .as_deref(),
            Some("0" | "false" | "off" | "no")
        )
    };
    !turned_off("CONTEXTSTREAM_WATCH") && !turned_off("CONTEXTSTREAM_WATCH_ENABLED")
}

/// A watcher whose `~/.contextstream` is gone has nothing left to keep
/// fresh: a test's temporary home deleted under it, or a person removing the
/// folder. Test runs left such watchers running for hours, each holding an
/// inotify instance, until the host ran out (#457).
fn contextstream_dir_is_gone(dir: Option<&Path>) -> bool {
    dir.is_some_and(|dir| !dir.is_dir())
}

/// Why a running watcher stops on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LivenessLoss {
    /// `~/.contextstream` is gone.
    StateDirGone,
    /// `~/.contextstream` is there, but it is not the folder the watcher
    /// started in: it was removed and something wrote a new one.
    StateDirReplaced,
    /// The binary the watcher runs is gone from its path.
    BinaryGone,
}

impl LivenessLoss {
    fn describe(self) -> &'static str {
        match self {
            Self::StateDirGone => "~/.contextstream is gone",
            Self::StateDirReplaced => "~/.contextstream was removed and re-created",
            Self::BinaryGone => "its binary is gone",
        }
    }
}

/// What a watcher checks to know it still serves someone: the
/// `~/.contextstream` it started in, and the binary it runs.
///
/// Test suites start watchers in temporary homes, often from a copy of the
/// binary installed into that home, then remove the home. Checking only that
/// `~/.contextstream` exists (#457) was not enough: a watcher writes into it
/// (its dirty-file ledger, its heartbeat), and a write that lands while the
/// folder is being removed re-creates it, so the check passed forever. 141
/// such watchers, each holding hundreds of MB, piled up on one host. So the
/// folder must be the same one, and the binary must still be at its path.
///
/// "The same one" is its device and inode. The watcher keeps the folder open
/// for that: an open directory's inode cannot be handed to a new folder, so a
/// re-created `~/.contextstream` always reads as another inode. (Without the
/// handle, a filesystem may give the new folder the old number at once.)
///
/// A binary an update replaced in place is still there; only one missing on
/// two checks in a row counts, so a replace that is not atomic does not stop
/// the watcher.
struct WatcherLiveness {
    state_dir: Option<PathBuf>,
    /// Held open for as long as the watcher runs; see above.
    _state_dir_handle: Option<File>,
    state_dir_identity: Option<(u64, u64)>,
    binary: Option<PathBuf>,
    binary_missing_once: bool,
}

impl WatcherLiveness {
    /// Remember the state folder and binary as they are now.
    fn capture(state_dir: Option<PathBuf>, binary: Option<PathBuf>) -> Self {
        let handle = state_dir.as_deref().and_then(open_dir_handle);
        let state_dir_identity = handle.as_ref().and_then(handle_identity);
        Self {
            state_dir,
            _state_dir_handle: handle,
            state_dir_identity,
            binary,
            binary_missing_once: false,
        }
    }

    /// The running process's own state folder and binary.
    fn current() -> Self {
        Self::capture(contextstream_dir(), running_binary_path())
    }

    /// Whether the state folder is still the one the watcher started in.
    /// Cheap (one `stat`), so it runs before each write into that folder.
    fn state_dir_loss(&self) -> Option<LivenessLoss> {
        let dir = self.state_dir.as_deref()?;
        if contextstream_dir_is_gone(Some(dir)) {
            return Some(LivenessLoss::StateDirGone);
        }
        match (self.state_dir_identity, dir_identity(dir)) {
            (Some(started), Some(now)) if started != now => Some(LivenessLoss::StateDirReplaced),
            _ => None,
        }
    }

    /// The periodic check: the state folder, then the binary.
    fn check(&mut self) -> Option<LivenessLoss> {
        if let Some(loss) = self.state_dir_loss() {
            return Some(loss);
        }
        let binary = self.binary.as_deref()?;
        if binary.exists() {
            self.binary_missing_once = false;
            return None;
        }
        if std::mem::replace(&mut self.binary_missing_once, true) {
            return Some(LivenessLoss::BinaryGone);
        }
        None
    }
}

/// An open handle on a directory, where the platform allows one.
fn open_dir_handle(dir: &Path) -> Option<File> {
    #[cfg(unix)]
    {
        File::open(dir)
            .ok()
            .filter(|handle| handle.metadata().is_ok_and(|metadata| metadata.is_dir()))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

/// The device and inode behind an open handle.
fn handle_identity(handle: &File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        handle
            .metadata()
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = handle;
        None
    }
}

/// The device and inode of the directory at `dir` now.
fn dir_identity(dir: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir)
            .ok()
            .filter(std::fs::Metadata::is_dir)
            .map(|metadata| (metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

/// The path of the binary this process runs. On Linux a binary already
/// removed reads as `<path> (deleted)`, a path that does not exist, so a
/// watcher started from a removed binary stops at its second check.
fn running_binary_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

fn contextstream_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".contextstream"))
}

fn read_json_file(path: &Path) -> Option<Value> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Pure target collection from the two registry JSON documents, deduplicated
/// by canonical checkout root, filtered to existing directories (per
/// `dir_exists`).
///
/// Split out from disk IO so it can be unit-tested without touching `$HOME`.
fn collect_watch_targets<F>(
    indexed: Option<&Value>,
    mappings: Option<&Value>,
    dir_exists: F,
) -> Vec<WatchTarget>
where
    F: Fn(&str) -> bool,
{
    let mut by_root: HashMap<PathBuf, WatchTarget> = HashMap::new();
    let mut ambiguous_roots: HashSet<PathBuf> = HashSet::new();

    let mut consider = |folder: &str, project_id: Option<Uuid>, workspace_id: Option<Uuid>| {
        let Some(pid) = project_id else {
            return;
        };
        // Existing directory only (drops dead /tmp scratch + file-scope
        // entries), and never a filesystem root.
        let p = Path::new(folder);
        if p.parent().is_none() || !dir_exists(folder) {
            return;
        }
        let root = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if ambiguous_roots.contains(&root) {
            return;
        }
        let conflicts_with_existing = by_root.get(&root).is_some_and(|existing| {
            existing.project_id != pid
                || matches!(
                    (existing.workspace_id, workspace_id),
                    (Some(existing), Some(candidate)) if existing != candidate
                )
        });
        if conflicts_with_existing {
            by_root.remove(&root);
            ambiguous_roots.insert(root);
            return;
        }
        let entry = by_root.entry(root).or_insert_with(|| WatchTarget {
            folder_path: folder.to_string(),
            project_id: pid,
            workspace_id,
        });
        if entry.workspace_id.is_none() {
            entry.workspace_id = workspace_id;
        }
    };

    // 1) Local ingest registry (indexed-projects.json): { "projects": { path: { project_id } } }
    if let Some(projects) = indexed
        .and_then(|d| d.get("projects"))
        .and_then(|p| p.as_object())
    {
        for (path, info) in projects {
            let pid = info
                .get("project_id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            consider(path, pid, None);
        }
    }

    // 2) Global workspace mappings (mappings.json): richer — carries
    //    workspace_id, and covers folders mapped but not yet locally ingested.
    if let Some(data) = mappings {
        let arr = data
            .get("mappings")
            .and_then(|v| v.as_array())
            .cloned()
            .or_else(|| data.as_array().cloned())
            .unwrap_or_default();
        for m in arr {
            let path = m.get("path").and_then(|v| v.as_str());
            let pid = m
                .get("project_id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            let wid = m
                .get("workspace_id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            if let Some(path) = path {
                consider(path, pid, wid);
            }
        }
    }

    let mut targets: Vec<WatchTarget> = by_root.into_values().collect();
    // Deterministic order so longest-prefix resolution and watch setup are stable.
    targets.sort_by(|a, b| a.folder_path.cmp(&b.folder_path));
    targets
}

/// Read both registries from `~/.contextstream` and return watch targets.
fn enumerate_targets() -> Vec<WatchTarget> {
    let Some(dir) = contextstream_dir() else {
        return Vec::new();
    };
    enumerate_targets_at(&dir, &bridge_active_context())
}

/// [`enumerate_targets`] for the registries in `dir`, with on or off decided
/// by `context`.
fn enumerate_targets_at(
    dir: &Path,
    context: &mcp_session::active::ActiveContext,
) -> Vec<WatchTarget> {
    let indexed = read_json_file(&dir.join("indexed-projects.json"));
    let mappings = read_json_file(&dir.join("mappings.json"));
    collect_watch_targets(indexed.as_ref(), mappings.as_ref(), |p| {
        Path::new(p).is_dir()
    })
    .into_iter()
    .filter(|target| watch_target_is_on(target, context))
    .filter_map(authorize_watch_target)
    .collect()
}

/// What decides on or off for the bridge. It is one process for the whole
/// machine and outlives the session that started it, so that session's
/// `CONTEXTSTREAM_ACTIVE` does not decide for every folder: the files do
/// (the checkout's own config, this machine's list, the link, the setting).
fn bridge_active_context() -> mcp_session::active::ActiveContext {
    mcp_session::active::ActiveContext {
        env_value: None,
        home: dirs::home_dir(),
    }
}

/// Whether ContextStream is on in a target's folder
/// (`mcp_session::active`). The bridge watches nothing in a folder where it
/// is off, uploads nothing from it and serves no refresh for it; a folder
/// turned off while the bridge runs is dropped at its next reload
/// ([`request_active_recheck`]) or re-enumeration, and no flush runs for it
/// meanwhile ([`flush_project`]).
fn watch_target_is_on(target: &WatchTarget, context: &mcp_session::active::ActiveContext) -> bool {
    mcp_session::active::resolve_active_in(Path::new(&target.folder_path), context).is_on()
}

/// Ask the running bridge to decide again which folders it keeps fresh,
/// after ContextStream was turned on or off for a folder (`contextstream-mcp
/// on`, `off`, `configure --active`). Without it the bridge finds out at its
/// next re-enumeration, up to two minutes later. `Ok(false)`: no bridge is
/// running, and one that starts reads the current state.
pub fn request_active_recheck() -> Result<bool> {
    request_sync_bridge_reload()
}

/// Require the machine-local, checkout-bound config to agree with a watcher
/// registry entry. Registries are caches and may drift independently; neither
/// is sufficient authority for uploading or deleting source bytes.
fn authorize_watch_target(mut target: WatchTarget) -> Option<WatchTarget> {
    let configured_workspace_id =
        mcp_session::auto_init::checkout_binding_workspace(&target.folder_path, target.project_id)?;
    if target
        .workspace_id
        .is_some_and(|target_workspace| target_workspace != configured_workspace_id)
    {
        return None;
    }
    target.workspace_id = Some(configured_workspace_id);
    Some(target)
}

fn watch_target_matches_checkout_config(target: &WatchTarget) -> bool {
    authorize_watch_target(target.clone()).is_some()
}

#[derive(Clone, Debug)]
struct AuthorizedBridgeTarget {
    target: WatchTarget,
    registration: SyncBridgeCheckoutRegistration,
}

fn authorized_bridge_targets(targets: &[WatchTarget]) -> Vec<AuthorizedBridgeTarget> {
    let mut candidates = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for target in targets {
        let Some(workspace_id) = target.workspace_id else {
            continue;
        };
        let Ok(registration) = ContextStreamClient::sync_bridge_checkout_registration(
            &target.folder_path,
            target.project_id,
            workspace_id,
        ) else {
            continue;
        };
        let checkout_id = registration.checkout_id.clone();
        *counts.entry(checkout_id.clone()).or_default() += 1;
        candidates.push(AuthorizedBridgeTarget {
            target: target.clone(),
            registration,
        });
    }
    // A checkout ID that resolves to multiple local roots is ambiguous. Do
    // not advertise or service it until setup repairs the cloned identity.
    candidates.retain(|candidate| {
        counts
            .get(&candidate.registration.checkout_id)
            .copied()
            .unwrap_or_default()
            == 1
    });
    candidates.sort_by(|left, right| {
        left.registration
            .checkout_id
            .cmp(&right.registration.checkout_id)
    });
    candidates
}

fn target_for_refresh_claim<'a>(
    claim: &SyncBridgeRefreshClaim,
    targets: &'a [AuthorizedBridgeTarget],
) -> Option<&'a WatchTarget> {
    if claim.request_id.trim().is_empty()
        || claim.lease_token.trim().is_empty()
        || claim.checkout_id.trim().is_empty()
    {
        return None;
    }
    targets
        .iter()
        .find(|candidate| {
            candidate.registration.checkout_id == claim.checkout_id
                && candidate.registration.project_id == claim.project_id
                && candidate.registration.workspace_id == claim.workspace_id
        })
        .map(|candidate| &candidate.target)
}

/// Whether the API has no sync-bridge control endpoint: the router's own answer for a path it does not have, or a
/// method it does not serve. A resource's 404 (a checkout's project the caller may not open, which the API answers
/// as an unknown id) is not one: it never turns the bridge off.
fn bridge_control_endpoint_unsupported(error: &mcp_types::Error) -> bool {
    error.is_route_not_found()
        || matches!(
            error,
            mcp_types::Error::Http {
                status: 405 | 501,
                ..
            }
        )
}

fn bridge_ingest_summary(result: &Value) -> Value {
    let job_ids = result
        .get("job_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|raw| Uuid::parse_str(raw).ok())
        .map(|job_id| job_id.to_string())
        .collect::<Vec<_>>();
    let server_processing_status = result
        .get("server_processing_status")
        .and_then(Value::as_str)
        .filter(|status| matches!(*status, "not_required" | "in_progress" | "completed"))
        .unwrap_or("unknown");
    serde_json::json!({
        "schema_version": 1,
        "committed": ContextStreamClient::ingest_result_committed(result),
        "scan_complete": ContextStreamClient::ingest_scan_complete(result),
        "files_uploaded": result.get("files_uploaded").and_then(Value::as_u64).unwrap_or(0),
        "files_indexed": result.get("files_indexed").and_then(Value::as_u64).unwrap_or(0),
        "files_skipped": result.get("files_skipped").and_then(Value::as_u64).unwrap_or(0),
        "files_failed": result.get("files_failed").and_then(Value::as_u64).unwrap_or(0),
        "pending_jobs": result.get("pending_jobs").and_then(Value::as_u64).unwrap_or(0),
        "job_ids": job_ids,
        "server_processing_status": server_processing_status,
    })
}

fn hosted_refresh_ack_detail(result: &Value, summary: &Value) -> Option<&'static str> {
    let scan_complete = ContextStreamClient::ingest_scan_complete(result);
    let result_committed = ContextStreamClient::ingest_result_committed(result);
    if scan_complete && result_committed {
        None
    } else if !scan_complete {
        Some("scan_incomplete")
    } else if result
        .get("pending_jobs")
        .and_then(Value::as_u64)
        .is_some_and(|pending| pending > 0)
        || summary
            .get("job_ids")
            .and_then(Value::as_array)
            .is_some_and(|job_ids| !job_ids.is_empty())
    {
        Some("server_jobs_pending")
    } else {
        Some("commit_unconfirmed")
    }
}

/// The refresh requests a person made: `project(action="index"|"ingest_local")`
/// through the hosted MCP. A forced one asks the server to rebuild unchanged
/// files; a forced refresh made for any other reason (a sync bridge's first
/// refresh of a checkout, `bridge.enrollment`) only scans the checkout
/// completely.
fn refresh_rebuilds_unchanged(claim: &SyncBridgeRefreshClaim) -> bool {
    let asked = matches!(
        claim.reason.as_deref(),
        Some("project.index" | "project.ingest_local")
    );
    claim.force && asked
}

fn hosted_refresh_ingest_params(
    target: &WatchTarget,
    force: bool,
    rebuild_unchanged: bool,
) -> IngestLocalParams {
    IngestLocalParams {
        path: target.folder_path.clone(),
        workspace_id: target.workspace_id,
        project_id: Some(target.project_id),
        force: Some(force),
        generate_editor_rules: None,
        include_media: None,
        // A hosted project(index) request is an explicit refresh, not an
        // incidental filesystem-event flush. It must close the full checkout
        // scan epoch in one command so a bounded page cannot be mistaken for a
        // completed refresh. Ordinary watch fallbacks remain capped.
        max_files: None,
        background: Some(true),
        origin: Some("hosted_refresh".to_string()),
        reroot: None,
        rebuild_unchanged: Some(rebuild_unchanged),
    }
}

async fn process_hosted_refresh_claim(
    client: ContextStreamClient,
    claim: SyncBridgeRefreshClaim,
    targets: &[AuthorizedBridgeTarget],
) {
    let Some(target) = target_for_refresh_claim(&claim, targets).cloned() else {
        if !claim.request_id.trim().is_empty()
            && !claim.checkout_id.trim().is_empty()
            && !claim.lease_token.trim().is_empty()
        {
            let _ = client
                .acknowledge_sync_bridge_refresh(
                    &claim.request_id,
                    &claim.checkout_id,
                    &claim.lease_token,
                    "rejected",
                    Some("scope_mismatch"),
                    None,
                )
                .await;
        }
        return;
    };
    // Turned off since the targets were listed: the refresh is not served
    // and nothing is sent about the folder; its lease runs out.
    if !watch_target_is_on(&target, &bridge_active_context()) {
        return;
    }
    if !watch_target_matches_checkout_config(&target) {
        let _ = client
            .acknowledge_sync_bridge_refresh(
                &claim.request_id,
                &claim.checkout_id,
                &claim.lease_token,
                "rejected",
                Some("checkout_binding_changed"),
                None,
            )
            .await;
        return;
    }

    let (done_tx, mut done_rx) = tokio::sync::watch::channel(false);
    let renewal_client = client.clone();
    let renewal_request_id = claim.request_id.clone();
    let renewal_checkout_id = claim.checkout_id.clone();
    let renewal_lease_token = claim.lease_token.clone();
    let renewal = tokio::spawn(async move {
        let mut tick = tokio::time::interval(BRIDGE_CONTROL_RENEW_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.reset();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(error) = renewal_client
                        .renew_sync_bridge_refresh(
                            &renewal_request_id,
                            &renewal_checkout_id,
                            &renewal_lease_token,
                            BRIDGE_CONTROL_LEASE_SECONDS,
                        )
                        .await
                    {
                        tracing::debug!("watch: could not renew hosted refresh lease: {}", error);
                    }
                }
                changed = done_rx.changed() => {
                    if changed.is_err() || *done_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });

    let rebuild_unchanged = refresh_rebuilds_unchanged(&claim);
    let result = client
        .ingest_local(hosted_refresh_ingest_params(
            &target,
            claim.force,
            rebuild_unchanged,
        ))
        .await;
    let _ = done_tx.send(true);
    let _ = renewal.await;

    match result {
        Ok(result) => {
            let scan_complete = ContextStreamClient::ingest_scan_complete(&result);
            let result_committed = ContextStreamClient::ingest_result_committed(&result);
            let committed = scan_complete && result_committed;
            let summary = bridge_ingest_summary(&result);
            let status = if committed { "completed" } else { "pending" };
            let detail = hosted_refresh_ack_detail(&result, &summary);
            if let Err(error) = client
                .acknowledge_sync_bridge_refresh(
                    &claim.request_id,
                    &claim.checkout_id,
                    &claim.lease_token,
                    status,
                    detail,
                    Some(&summary),
                )
                .await
            {
                tracing::debug!("watch: could not acknowledge hosted refresh: {}", error);
            }
        }
        Err(error) => {
            tracing::warn!(
                project_id = %target.project_id,
                checkout_id = %claim.checkout_id,
                "watch: hosted refresh ingest failed: {}",
                error
            );
            let _ = client
                .acknowledge_sync_bridge_refresh(
                    &claim.request_id,
                    &claim.checkout_id,
                    &claim.lease_token,
                    "failed",
                    Some("ingest_failed"),
                    None,
                )
                .await;
        }
    }
}

async fn claim_and_process_hosted_refreshes(
    client: ContextStreamClient,
    bridge_instance_id: Uuid,
    targets: Vec<WatchTarget>,
    bridge_control_supported: Arc<AtomicBool>,
) {
    let authorized = authorized_bridge_targets(&targets);
    let registrations = authorized
        .iter()
        .map(|target| target.registration.clone())
        .collect::<Vec<_>>();
    match client
        .claim_sync_bridge_refreshes(
            bridge_instance_id,
            &registrations,
            1,
            BRIDGE_CONTROL_LEASE_SECONDS,
        )
        .await
    {
        Ok(claims) => {
            for claim in claims.into_iter().take(8) {
                process_hosted_refresh_claim(client.clone(), claim, &authorized).await;
            }
        }
        Err(error) if bridge_control_endpoint_unsupported(&error) => {
            bridge_control_supported.store(false, Ordering::Release);
            tracing::debug!(
                "watch: hosted refresh control endpoint is not available on this deployment"
            );
        }
        Err(error) => {
            tracing::debug!("watch: could not claim hosted refresh requests: {}", error);
        }
    }
}

async fn publish_bridge_control_heartbeat(
    client: ContextStreamClient,
    bridge_instance_id: Uuid,
    targets: Vec<WatchTarget>,
    bridge_control_supported: Arc<AtomicBool>,
) {
    let registrations = authorized_bridge_targets(&targets)
        .into_iter()
        .map(|target| target.registration)
        .collect::<Vec<_>>();
    if let Err(error) = client
        .sync_bridge_heartbeat(bridge_instance_id, &registrations, "running")
        .await
    {
        if bridge_control_endpoint_unsupported(&error) {
            bridge_control_supported.store(false, Ordering::Release);
            tracing::debug!(
                "watch: hosted bridge heartbeat endpoint is not available on this deployment"
            );
        } else {
            tracing::debug!(
                "watch: could not publish hosted bridge heartbeat: {}",
                error
            );
        }
    }
}

/// Resolve which target a changed path belongs to using longest-prefix match,
/// so nested mapped projects route to the most specific one.
fn resolve_target_for_path<'a>(path: &Path, targets: &'a [WatchTarget]) -> Option<&'a WatchTarget> {
    let mut best: Option<(usize, &WatchTarget)> = None;
    for target in targets {
        let root = Path::new(&target.folder_path);
        if path.starts_with(root) {
            let score = root.components().count();
            if best.map(|(b, _)| score > b).unwrap_or(true) {
                best = Some((score, target));
            }
        }
    }
    best.map(|(_, t)| t)
}

/// Coarse up-front filter: skip events whose path traverses a build/VCS dir.
fn path_has_ignored_component(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .map(ContextStreamClient::should_skip_ingest_directory)
            .unwrap_or(false)
    })
}

/// Root-aware half of the up-front filter: folders a name alone cannot rule
/// out, such as the `Library` Unity regenerates at a project's root.
fn path_is_pruned_for_target(path: &Path, target: &WatchTarget) -> bool {
    let root = Path::new(&target.folder_path);
    path.strip_prefix(root)
        .ok()
        .and_then(|relative| relative.to_str())
        .is_some_and(|relative| IngestRootLayout::detect(root).prunes_relative_path(relative))
}

// ===========================================================================
// Singleton lock
// ===========================================================================

/// Guards single-watcher-per-machine with a kernel-held advisory lock.
///
/// The open file descriptor is retained for this value's full lifetime. Human
/// diagnostic metadata lives in a separate heartbeat file: rewriting metadata
/// can therefore never replace the inode carrying the singleton lock.
struct SingletonLock {
    lock_file: File,
    heartbeat_path: PathBuf,
    pid: u32,
    owner_id: Uuid,
}

impl SingletonLock {
    fn write_heartbeat(&self, target_count: usize) {
        let body = WatchHeartbeat {
            schema_version: WATCH_HEARTBEAT_SCHEMA_VERSION,
            role: WATCH_HEARTBEAT_ROLE.to_string(),
            version: VERSION.to_string(),
            pid: self.pid,
            owner_id: self.owner_id,
            target_count,
            refreshed_at: chrono::Utc::now().to_rfc3339(),
        };
        if let Ok(mut serialized) = serde_json::to_string(&body) {
            serialized.push('\n');
            if let Err(error) = crate::setup::safe_edit::write_owned_file_if_changed(
                &self.heartbeat_path,
                &serialized,
            ) {
                tracing::debug!("watch: could not update heartbeat: {}", error);
            }
        }
    }
}

impl Drop for SingletonLock {
    fn drop(&mut self) {
        if let Ok(raw) = std::fs::read_to_string(&self.heartbeat_path) {
            let heartbeat_is_ours = serde_json::from_str::<WatchHeartbeat>(&raw)
                .ok()
                .is_some_and(|heartbeat| {
                    heartbeat.pid == self.pid && heartbeat.owner_id == self.owner_id
                });
            if heartbeat_is_ours {
                let _ = crate::setup::safe_edit::remove_owned_file_if_unchanged(
                    &self.heartbeat_path,
                    &raw,
                );
            }
        }
        let _ = fs2::FileExt::unlock(&self.lock_file);
    }
}

fn open_singleton_lock_file(dir: &Path) -> Option<File> {
    std::fs::create_dir_all(dir).ok()?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(WATCH_LOCK_FILE))
        .ok()
}

/// Try to become the singleton watcher. Returns `None` if another live watcher
/// already holds the lock.
fn acquire_singleton_lock_at(dir: &Path) -> Option<SingletonLock> {
    let lock_file = open_singleton_lock_file(dir)?;
    fs2::FileExt::try_lock_exclusive(&lock_file).ok()?;
    // Clear metadata written into watch.lock by pre-fs2 releases only after we
    // own this inode. The file itself remains in place forever to avoid split
    // lock races between an unlinked inode and a newly-created path.
    let _ = lock_file.set_len(0);
    let lock = SingletonLock {
        lock_file,
        heartbeat_path: dir.join(WATCH_HEARTBEAT_FILE),
        pid: std::process::id(),
        owner_id: Uuid::new_v4(),
    };
    lock.write_heartbeat(0);
    Some(lock)
}

fn acquire_singleton_lock() -> Option<SingletonLock> {
    acquire_singleton_lock_at(&contextstream_dir()?)
}

/// Best-effort launch probe. Failure to prove the lock is free fails closed;
/// the watcher process still repeats the authoritative acquisition itself.
fn singleton_lock_is_held_at(dir: &Path) -> bool {
    let Some(lock_file) = open_singleton_lock_file(dir) else {
        return true;
    };
    match fs2::FileExt::try_lock_exclusive(&lock_file) {
        Ok(()) => {
            let _ = fs2::FileExt::unlock(&lock_file);
            false
        }
        Err(_) => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockProbe {
    Held,
    Free,
    Unknown,
}

/// Read-only singleton probe used by diagnostics. Unlike the launch
/// optimization above, this never creates a directory or lock file.
fn probe_singleton_lock_at(dir: &Path) -> LockProbe {
    let lock_path = dir.join(WATCH_LOCK_FILE);
    let lock_file = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockProbe::Free,
        Err(_) => return LockProbe::Unknown,
    };
    match fs2::FileExt::try_lock_exclusive(&lock_file) {
        Ok(()) => {
            let _ = fs2::FileExt::unlock(&lock_file);
            LockProbe::Free
        }
        Err(_) => LockProbe::Held,
    }
}

fn read_watch_heartbeat(path: &Path) -> Result<Option<WatchHeartbeat>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_HEARTBEAT_BYTES
    {
        anyhow::bail!("invalid sync bridge heartbeat file");
    }
    let raw = std::fs::read_to_string(path)?;
    Ok(Some(serde_json::from_str(&raw)?))
}

fn read_watch_stop_request(path: &Path) -> Result<Option<(WatchStopRequest, String)>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_HEARTBEAT_BYTES
    {
        anyhow::bail!("invalid sync bridge stop request file");
    }
    let raw = std::fs::read_to_string(path)?;
    let request = serde_json::from_str(&raw)?;
    Ok(Some((request, raw)))
}

fn request_sync_bridge_stop_at(dir: &Path) -> Result<bool> {
    if probe_singleton_lock_at(dir) != LockProbe::Held {
        return Ok(false);
    }
    let heartbeat = read_watch_heartbeat(&dir.join(WATCH_HEARTBEAT_FILE))?
        .ok_or_else(|| anyhow::anyhow!("sync bridge lock is held but its heartbeat is missing"))?;
    if heartbeat.schema_version != WATCH_HEARTBEAT_SCHEMA_VERSION
        || heartbeat.role != WATCH_HEARTBEAT_ROLE
    {
        anyhow::bail!("sync bridge heartbeat identity is invalid");
    }
    let request = WatchStopRequest {
        schema_version: WATCH_HEARTBEAT_SCHEMA_VERSION,
        role: WATCH_HEARTBEAT_ROLE.to_string(),
        pid: heartbeat.pid,
        owner_id: heartbeat.owner_id,
        requested_at: chrono::Utc::now().to_rfc3339(),
    };
    let mut raw = serde_json::to_string(&request)?;
    raw.push('\n');
    crate::setup::safe_edit::write_owned_file_if_changed(&dir.join(WATCH_STOP_REQUEST_FILE), &raw)
}

/// Ask the exact currently-running managed singleton to exit gracefully.
///
/// The request is bound to the opaque lock owner token and PID from the
/// heartbeat. A racing replacement watcher therefore ignores a request meant
/// for its predecessor, and uninstall never sends a signal to a guessed PID.
pub fn request_sync_bridge_stop() -> Result<bool> {
    let Some(dir) = contextstream_dir() else {
        return Ok(false);
    };
    request_sync_bridge_stop_at(&dir)
}

/// Ask an already-running singleton to reload the machine mapping registry.
///
/// Enrollment writes a new exact-checkout mapping and then calls this helper;
/// without it, an existing watcher could take up to the normal two-minute
/// reconciliation interval to discover the target. The marker contains no
/// token, path, project id, or other sensitive state and is consumed once.
pub fn request_sync_bridge_reload() -> Result<bool> {
    let Some(dir) = contextstream_dir() else {
        return Ok(false);
    };
    if probe_singleton_lock_at(&dir) != LockProbe::Held {
        return Ok(false);
    }
    std::fs::create_dir_all(&dir)?;
    crate::setup::safe_edit::write_owned_file_if_changed(
        &dir.join(WATCH_RELOAD_REQUEST_FILE),
        "reload\n",
    )?;
    Ok(true)
}

fn consume_sync_bridge_reload_request_at(dir: &Path) -> bool {
    consume_request_marker(&dir.join(WATCH_RELOAD_REQUEST_FILE), "reload")
}

fn consume_request_marker(path: &Path, kind: &str) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::debug!("watch: could not consume {kind} request: {}", error);
            false
        }
    }
}

/// Ask the running bridge to check which project each folder on this machine
/// belongs to now, instead of at its next six-hourly audit.
///
/// Hooks call this when an agent works in a checkout that has no verified
/// link here. The audit links it only when its Git repository names the
/// project (see `crate::link`), and the bridge then syncs it. Like the reload
/// marker, the request holds no path or scope and is consumed once.
pub fn request_link_audit() -> Result<bool> {
    let Some(dir) = contextstream_dir() else {
        return Ok(false);
    };
    request_link_audit_at(&dir)
}

fn request_link_audit_at(dir: &Path) -> Result<bool> {
    if probe_singleton_lock_at(dir) != LockProbe::Held {
        return Ok(false);
    }
    crate::setup::safe_edit::write_owned_file_if_changed(
        &dir.join(LINK_AUDIT_REQUEST_FILE),
        "link-audit\n",
    )?;
    Ok(true)
}

/// Take a pending audit request, unless an audit is running (it may have
/// listed the folders before the request's folder was recorded) or one was
/// requested within the cooldown. A request left in place is taken later.
fn take_link_audit_request_at(
    dir: &Path,
    audit_running: bool,
    last_requested: Option<Instant>,
    now: Instant,
) -> bool {
    !audit_running
        && last_requested
            .is_none_or(|last| now.saturating_duration_since(last) >= LINK_AUDIT_REQUEST_COOLDOWN)
        && consume_request_marker(&dir.join(LINK_AUDIT_REQUEST_FILE), "link audit")
}

/// Run the background link audit unless one is already running. A repaired
/// link changes which folders the bridge may sync, so the bridge reloads.
fn spawn_link_audit(client: &ContextStreamClient, running: &Arc<AtomicBool>) {
    if running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let client = client.clone();
    let running = running.clone();
    tokio::spawn(async move {
        let relinked = crate::link::background_audit(&client).await;
        if relinked > 0 {
            let _ = request_sync_bridge_reload();
        }
        running.store(false, Ordering::Release);
    });
}

fn consume_sync_bridge_stop_request_at(dir: &Path, lock: &SingletonLock) -> bool {
    let path = dir.join(WATCH_STOP_REQUEST_FILE);
    let Ok(Some((request, raw))) = read_watch_stop_request(&path) else {
        return false;
    };
    if request.schema_version != WATCH_HEARTBEAT_SCHEMA_VERSION
        || request.role != WATCH_HEARTBEAT_ROLE
        || request.pid != lock.pid
        || request.owner_id != lock.owner_id
    {
        return false;
    }
    match crate::setup::safe_edit::remove_owned_file_if_unchanged(&path, &raw) {
        Ok(true) => true,
        Ok(false) => false,
        Err(error) => {
            tracing::debug!("watch: could not consume graceful stop request: {}", error);
            false
        }
    }
}

fn sync_bridge_health_at(dir: &Path, now: chrono::DateTime<chrono::Utc>) -> SyncBridgeHealth {
    if !watch_enabled() {
        return SyncBridgeHealth {
            state: SyncBridgeHealthState::Disabled,
            enabled: false,
            lock_held: None,
            heartbeat_fresh: false,
            pid: None,
            target_count: 0,
            refreshed_at: None,
            role: WATCH_HEARTBEAT_ROLE,
            version: None,
            detail: "the hosted sync bridge is disabled by CONTEXTSTREAM_WATCH or CONTEXTSTREAM_WATCH_ENABLED".to_string(),
        };
    }

    let lock_probe = probe_singleton_lock_at(dir);
    let heartbeat = read_watch_heartbeat(&dir.join(WATCH_HEARTBEAT_FILE));
    let parsed = heartbeat
        .as_ref()
        .ok()
        .and_then(|heartbeat| heartbeat.as_ref());
    let timestamp = parsed.and_then(|heartbeat| {
        chrono::DateTime::parse_from_rfc3339(&heartbeat.refreshed_at)
            .ok()
            .map(|value| value.with_timezone(&chrono::Utc))
    });
    let age = timestamp.map(|timestamp| now.signed_duration_since(timestamp));
    let heartbeat_shape_valid = parsed.is_some_and(|heartbeat| {
        heartbeat.schema_version == WATCH_HEARTBEAT_SCHEMA_VERSION
            && heartbeat.role == WATCH_HEARTBEAT_ROLE
    });
    let heartbeat_fresh = heartbeat_shape_valid
        && age.is_some_and(|age| {
            age <= chrono::Duration::from_std(LOCK_REFRESH_INTERVAL * 3)
                .unwrap_or_else(|_| chrono::Duration::minutes(3))
                && age >= -MAX_HEARTBEAT_FUTURE_SKEW
        });
    let running = lock_probe == LockProbe::Held && heartbeat_fresh;
    let state = if running {
        SyncBridgeHealthState::Running
    } else if lock_probe == LockProbe::Free && parsed.is_none() {
        SyncBridgeHealthState::Stopped
    } else {
        SyncBridgeHealthState::Degraded
    };
    let detail = match state {
        SyncBridgeHealthState::Running => "managed hosted sync bridge is running",
        SyncBridgeHealthState::Stopped => "managed hosted sync bridge is not running",
        SyncBridgeHealthState::Degraded if heartbeat.is_err() => {
            "managed hosted sync bridge heartbeat is unreadable"
        }
        SyncBridgeHealthState::Degraded if lock_probe == LockProbe::Unknown => {
            "managed hosted sync bridge lock state is unreadable"
        }
        SyncBridgeHealthState::Degraded if !heartbeat_fresh => {
            "managed hosted sync bridge heartbeat is stale or invalid"
        }
        SyncBridgeHealthState::Degraded => "managed hosted sync bridge state is inconsistent",
        SyncBridgeHealthState::Disabled => unreachable!(),
    };

    SyncBridgeHealth {
        state,
        enabled: true,
        lock_held: match lock_probe {
            LockProbe::Held => Some(true),
            LockProbe::Free => Some(false),
            LockProbe::Unknown => None,
        },
        heartbeat_fresh,
        pid: parsed.map(|heartbeat| heartbeat.pid),
        target_count: parsed.map_or(0, |heartbeat| heartbeat.target_count),
        refreshed_at: parsed.map(|heartbeat| heartbeat.refreshed_at.clone()),
        role: WATCH_HEARTBEAT_ROLE,
        version: parsed.map(|heartbeat| heartbeat.version.clone()),
        detail: detail.to_string(),
    }
}

pub fn sync_bridge_health() -> SyncBridgeHealth {
    let Some(dir) = contextstream_dir() else {
        return SyncBridgeHealth {
            state: if watch_enabled() {
                SyncBridgeHealthState::Stopped
            } else {
                SyncBridgeHealthState::Disabled
            },
            enabled: watch_enabled(),
            lock_held: None,
            heartbeat_fresh: false,
            pid: None,
            target_count: 0,
            refreshed_at: None,
            role: WATCH_HEARTBEAT_ROLE,
            version: None,
            detail: "the hosted sync bridge state directory is unavailable".to_string(),
        };
    };
    sync_bridge_health_at(&dir, chrono::Utc::now())
}

// ===========================================================================
// Run loop
// ===========================================================================

/// A project with a pending re-ingest: the target plus the exact set of paths
/// the OS reported changed during the current debounce window.
struct PendingProject {
    target: WatchTarget,
    changed: HashSet<PathBuf>,
    deadline: Instant,
    force_full: bool,
}

/// Why a checkout's ingest is paused, and until when.
///
/// Kept beside the pending queue rather than inside `PendingProject`, because
/// that entry leaves the queue while its flush is in flight. The hold has to
/// outlive it so every path that re-queues work (edits, job reconciliation,
/// dirty snapshots, re-enumeration) meets the same gate in
/// `take_due_watch_projects`. Queued paths and full-scan obligations are kept
/// while held and flush together once the hold ends.
#[derive(Debug, Clone, Copy)]
struct IngestHold {
    failure: IngestFailure,
    until: Instant,
    /// Consecutive failures of this kind, driving the backoff.
    streak: u32,
    /// The mapping the failure was seen under; a new mapping is retried at once.
    workspace_id: Option<Uuid>,
}

impl IngestHold {
    fn refused(&self) -> bool {
        matches!(
            self.failure,
            IngestFailure::Denied | IngestFailure::Unauthorized | IngestFailure::OutOfCredits
        )
    }
}

type IngestHolds = Arc<Mutex<HashMap<WatchTargetKey, IngestHold>>>;

/// The rest a checkout takes after a full scan. Only full scans wait for its
/// end: a few edited files are sent as always.
#[derive(Debug, Clone, Copy)]
struct FullScanRest {
    until: Instant,
    lasts: Duration,
}

type FullScanRests = Arc<Mutex<HashMap<WatchTargetKey, FullScanRest>>>;

/// Until when the checkout's next full scan has to wait, or `None` when it may
/// start.
fn full_scan_waits_until(
    rests: &FullScanRests,
    key: &WatchTargetKey,
    now: Instant,
) -> Option<Instant> {
    rests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(key)
        .map(|rest| rest.until)
        .filter(|until| *until > now)
}

/// A full scan was made: the checkout rests, longer than after the one before.
///
/// A large checkout is scanned in parts. A part that brought `files` is followed
/// by the next one at once. One that brought none may have passed over files that
/// did not change, or have got nowhere: it takes the least rest, which does not
/// grow. Only the end of a `whole` scan makes the next rest longer.
fn rest_after_full_scan(
    rests: &FullScanRests,
    key: WatchTargetKey,
    (started, ended): (Instant, Instant),
    whole: bool,
    files: i64,
) {
    if !whole && files > 0 {
        return;
    }
    let mut rests = rests.lock().unwrap_or_else(|error| error.into_inner());
    // No full scan was needed for a long time: such a checkout starts afresh.
    rests.retain(|_, rest| started < rest.until + FULL_SCAN_REST_MAX);
    let before = rests.get(&key).map(|rest| rest.lasts);
    let least = ended
        .saturating_duration_since(started)
        .saturating_mul(FULL_SCAN_REST_PER_SCAN)
        .max(FULL_SCAN_REST_MIN);
    let rest = match before {
        Some(before) if whole => least.max(before.saturating_mul(2)),
        _ => least,
    }
    .min(FULL_SCAN_REST_MAX);
    rests.insert(
        key,
        FullScanRest {
            until: ended + rest,
            lasts: if whole { rest } else { before.unwrap_or(rest) },
        },
    );
}

/// What one flush attempt did, so the scheduler can tell a request the API
/// refused from work that simply was not sent yet.
#[derive(Debug)]
enum WatchFlushOutcome {
    /// No ingest request was made; `Some` work waits for the next debounce.
    NotSent(Option<WatchSubmissionRetry>),
    /// The API accepted the ingest; `Some` work still needs another pass.
    Sent(Option<WatchSubmissionRetry>),
    /// The ingest request failed; the work is retried per `IngestFailure`.
    Failed(WatchSubmissionRetry, IngestFailure),
}

/// In-memory scheduling key for one mutable checkout.
///
/// The project UUID alone is deliberately insufficient: one project may have
/// several linked worktrees or clones on the same machine. The canonical root
/// keeps their debounce, in-flight, retry, and cooldown obligations isolated.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct WatchTargetKey {
    project_id: Uuid,
    checkout_root: PathBuf,
}

fn watch_target_key(target: &WatchTarget) -> WatchTargetKey {
    WatchTargetKey {
        project_id: target.project_id,
        checkout_root: std::fs::canonicalize(&target.folder_path)
            .unwrap_or_else(|_| PathBuf::from(&target.folder_path)),
    }
}

#[derive(Debug, Default)]
struct TargetedWatchDelta {
    files: Vec<Value>,
    deleted_paths: Vec<String>,
    completed_paths: Vec<String>,
    rejected: usize,
}

/// Build params for a non-billed, background *full-scan* watcher ingest of
/// `target` (the bulk fallback for mass changes).
fn watch_ingest_params(target: &WatchTarget) -> IngestLocalParams {
    IngestLocalParams {
        path: target.folder_path.clone(),
        workspace_id: target.workspace_id,
        project_id: Some(target.project_id),
        force: None,
        generate_editor_rules: None,
        include_media: None,
        max_files: Some(WATCH_MAX_FILES),
        background: Some(true),
        origin: Some(WATCH_ORIGIN.to_string()),
        reroot: None,
        rebuild_unchanged: None,
    }
}

fn validate_watch_root(root: &Path) -> bool {
    mcp_client::validate_ingest_root(root, &mcp_client::IngestRootOptions::from_env()).is_ok()
}

/// Build a bounded exact delta using the same canonical containment, ignore,
/// secret-name, size, UTF-8, and TOCTOU policy as every other automatic writer.
fn targeted_watch_delta(root: &Path, changed: &HashSet<PathBuf>) -> TargetedWatchDelta {
    let root_str = root.to_string_lossy();
    let mut delta = TargetedWatchDelta::default();

    for path in changed {
        let path_str = path.to_string_lossy();
        match ContextStreamClient::targeted_text_file_decision(&root_str, &path_str) {
            TargetedFileDecision::Upload(payload) => {
                delta.files.push(payload);
                delta.completed_paths.push(path_str.into_owned());
            }
            TargetedFileDecision::Delete(relative) => {
                delta.deleted_paths.push(relative);
                delta.completed_paths.push(path_str.into_owned());
            }
            TargetedFileDecision::Reject if !path.exists() => {
                if let Some(relative) =
                    ContextStreamClient::safe_project_relative_path(&root_str, &path_str, false)
                {
                    delta.deleted_paths.push(relative);
                    delta.completed_paths.push(path_str.into_owned());
                } else {
                    delta.rejected += 1;
                }
            }
            TargetedFileDecision::Reject => delta.rejected += 1,
        }
    }
    delta.completed_paths.sort();
    delta.completed_paths.dedup();
    delta.deleted_paths.sort();
    delta.deleted_paths.dedup();
    delta
}

/// Dispatch a flush: targeted POST for a modest change set, full scan for mass
/// changes (or when we somehow have no specific paths).
fn watch_submission_mode(
    force_full: bool,
    dirty_force_full: bool,
    changed_count: usize,
) -> PendingSubmissionMode {
    if force_full || dirty_force_full || changed_count == 0 || changed_count > WATCH_TARGETED_MAX {
        PendingSubmissionMode::Full
    } else {
        PendingSubmissionMode::Targeted
    }
}

/// Whether the edits at hand can be sent as they are, without a scan.
fn few_enough_to_send(changed_count: usize) -> bool {
    (1..=WATCH_TARGETED_MAX).contains(&changed_count)
}

async fn flush_project(
    client: ContextStreamClient,
    target: &WatchTarget,
    changed: HashSet<PathBuf>,
    force_full: bool,
    rests: &FullScanRests,
) -> WatchFlushOutcome {
    if !validate_watch_root(Path::new(&target.folder_path))
        || !watch_target_matches_checkout_config(target)
    {
        tracing::warn!(
            project_id = %target.project_id,
            path_chars = target.folder_path.chars().count(),
            "watch: skipped a checkout because its root, checkout binding, or API ownership is not current"
        );
        return WatchFlushOutcome::NotSent(None);
    }
    // Turned off since the targets were listed: nothing leaves the folder.
    if !watch_target_is_on(target, &bridge_active_context()) {
        return WatchFlushOutcome::NotSent(None);
    }
    let Some(workspace_id) = target.workspace_id else {
        return WatchFlushOutcome::NotSent(None);
    };
    let initial_snapshot = dirty_drain::snapshot_watch_dirty(&target.folder_path);
    let mut mode = watch_submission_mode(force_full, initial_snapshot.force_full, changed.len());
    // The checkout rests from its last full scan. The ledger keeps what asks for
    // the next one; a few edited files need not wait for it.
    let scan_waits = mode == PendingSubmissionMode::Full
        && full_scan_waits_until(rests, &watch_target_key(target), Instant::now()).is_some();
    if scan_waits && few_enough_to_send(changed.len()) {
        mode = PendingSubmissionMode::Targeted;
    }
    let retry = || WatchSubmissionRetry {
        paths: changed
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        mode,
    };

    if scan_waits && mode == PendingSubmissionMode::Full {
        return WatchFlushOutcome::NotSent(Some(retry()));
    }

    // A full scan owns a durable epoch even when overflow/error recovery has
    // only a root obligation and no retained path versions. The epoch lets a
    // concurrent edit force another pass instead of being cleared by this one.
    let dirty_snapshot = if mode == PendingSubmissionMode::Full {
        dirty_drain::begin_watch_full_scan(&target.folder_path)
    } else {
        initial_snapshot
    };

    let changed_paths = changed
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let submitted_versions = if mode == PendingSubmissionMode::Full {
        dirty_snapshot.path_versions
    } else {
        changed_paths
            .iter()
            .filter_map(|path| {
                dirty_snapshot
                    .path_versions
                    .get(path)
                    .map(|version| (path.clone(), version.clone()))
            })
            .collect()
    };
    if submitted_versions.is_empty() && scan_waits {
        // The ledger could not keep these paths. The scan that waits covers them.
        return WatchFlushOutcome::NotSent(None);
    }
    if submitted_versions.is_empty() && mode != PendingSubmissionMode::Full {
        tracing::warn!(
            project_id = %target.project_id,
            "watch: durable path-version snapshot unavailable; deferring submission"
        );
        return WatchFlushOutcome::NotSent(Some(retry()));
    }

    let checkout_guard = match ContextStreamClient::checkout_guard_for_scope(
        &target.folder_path,
        target.project_id,
        workspace_id,
    ) {
        Ok(checkout_guard) => checkout_guard,
        Err(error) => {
            tracing::warn!(
                project_id = %target.project_id,
                %error,
                "watch: could not bind submission to the current checkout; deferring"
            );
            return WatchFlushOutcome::NotSent(Some(retry()));
        }
    };
    let Some(reservation) = dirty_drain::reserve_pending_submission(
        &target.folder_path,
        target.project_id,
        workspace_id,
        &submitted_versions,
        WATCH_ORIGIN,
        mode,
        dirty_snapshot.root_version.as_deref(),
        checkout_guard.as_deref(),
        mode == PendingSubmissionMode::Targeted,
    ) else {
        return WatchFlushOutcome::NotSent(Some(retry()));
    };

    if mode == PendingSubmissionMode::Full {
        flush_project_full(client, target, submitted_versions, reservation, rests).await
    } else {
        // Paths withheld by the reservation stay durable and the receipt
        // reconciler makes them eligible when the older job settles.
        let submitted_versions = reservation.path_versions.clone();
        let changed = submitted_versions.keys().map(PathBuf::from).collect();
        flush_project_targeted(client, target, changed, submitted_versions, reservation).await
    }
}

fn ingest_result_job_ids(result: &Value) -> Vec<Uuid> {
    result
        .get("job_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|raw| Uuid::parse_str(raw).ok())
        .collect()
}

/// Keep accepted async jobs durable, or settle committed work immediately.
fn finalize_reserved_watch_submission(
    root: &str,
    reservation: &PendingSubmissionReservation,
    committed: bool,
    job_ids: &[Uuid],
    scan_complete: bool,
) -> Option<bool> {
    let finalized = if committed && job_ids.is_empty() {
        dirty_drain::complete_reserved_submission(root, reservation, scan_complete)
    } else if !committed
        && !job_ids.is_empty()
        && dirty_drain::finalize_pending_submission(
            root,
            reservation,
            job_ids,
            false,
            Some(scan_complete),
        )
    {
        Some(false)
    } else {
        None
    };
    if finalized.is_none() {
        let _ = dirty_drain::cancel_pending_submission(root, reservation);
    }
    finalized
}

/// Bulk fallback: full `ingest_local` scan (mtime/hash pre-filter + manifest
/// deletion diff). Used for mass changes like branch switches.
async fn flush_project_full(
    client: ContextStreamClient,
    target: &WatchTarget,
    submitted_versions: std::collections::BTreeMap<String, String>,
    reservation: PendingSubmissionReservation,
    rests: &FullScanRests,
) -> WatchFlushOutcome {
    let started = Instant::now();
    let retry = || WatchSubmissionRetry {
        paths: submitted_versions.keys().cloned().collect(),
        mode: PendingSubmissionMode::Full,
    };
    match client.ingest_local(watch_ingest_params(target)).await {
        Ok(result) => {
            if result
                .get("reconciled_pending_scan")
                .and_then(Value::as_bool)
                == Some(true)
            {
                let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
                return WatchFlushOutcome::NotSent(Some(retry()));
            }
            let files = result
                .get("files_indexed")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            tracing::info!(
                project_id = %target.project_id,
                path_chars = target.folder_path.chars().count(),
                files,
                "watch: re-ingested a checkout by a full scan"
            );
            let committed = result
                .get("committed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let scan_complete = result
                .get("scan_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let job_ids = ingest_result_job_ids(&result);
            // A scan that failed has a hold of its own (`IngestHold`).
            rest_after_full_scan(
                rests,
                watch_target_key(target),
                (started, Instant::now()),
                committed && scan_complete,
                files,
            );
            if !committed || !scan_complete {
                // The client preserves the actual job paths. Keep the watch
                // epoch dirty for a fresh scan without reserving unrelated paths.
                let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
                return WatchFlushOutcome::Sent(Some(retry()));
            }

            let retry_required = finalize_reserved_watch_submission(
                &target.folder_path,
                &reservation,
                committed,
                &job_ids,
                scan_complete,
            )
            .unwrap_or(true);
            WatchFlushOutcome::Sent(retry_required.then(retry))
        }
        Err(e) => {
            tracing::debug!(
                "watch: full ingest failed for {}: {}",
                target.folder_path,
                e
            );
            let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
            WatchFlushOutcome::Failed(retry(), IngestFailure::classify(&e))
        }
    }
}

/// Targeted fast path: push only the specific changed files (and deletions) the
/// OS reported, without walking the project tree. Mirrors the PostToolUse
/// hook's batched `/files/ingest` POST, but editor-agnostic and continuous.
async fn flush_project_targeted(
    client: ContextStreamClient,
    target: &WatchTarget,
    changed: HashSet<PathBuf>,
    observed_versions: std::collections::BTreeMap<String, String>,
    reservation: PendingSubmissionReservation,
) -> WatchFlushOutcome {
    let root = Path::new(&target.folder_path);
    if !validate_watch_root(root) {
        let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
        return WatchFlushOutcome::NotSent(None);
    }
    let delta = targeted_watch_delta(root, &changed);

    let submitted_versions = delta
        .completed_paths
        .iter()
        .filter_map(|path| {
            observed_versions
                .get(path)
                .map(|version| (path.clone(), version.clone()))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    if delta.rejected > 0
        || (delta.files.is_empty() && delta.deleted_paths.is_empty())
        || submitted_versions != observed_versions
    {
        let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
        let _ = dirty_drain::mark_watch_force_full(&target.folder_path);
        return WatchFlushOutcome::NotSent(Some(WatchSubmissionRetry {
            paths: changed
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            mode: PendingSubmissionMode::Full,
        }));
    }
    let retry = || WatchSubmissionRetry {
        paths: delta.completed_paths.clone(),
        mode: PendingSubmissionMode::Targeted,
    };

    // File reads can race a checkout replacement. Repeat local identity after
    // payload construction and immediately before sending. The client performs
    // the uncached API ownership check after receiving this prepared payload.
    if !validate_watch_root(root) || !watch_target_matches_checkout_config(target) {
        tracing::warn!(
            project_id = %target.project_id,
            path_chars = target.folder_path.chars().count(),
            "watch: discarded a prepared delta because the scope changed while it was built"
        );
        let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
        return WatchFlushOutcome::NotSent(None);
    }
    let Some(expected_workspace_id) = target.workspace_id else {
        let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
        return WatchFlushOutcome::NotSent(None);
    };

    // The client filters under the project ingest lease and durably records
    // accepted jobs for the next watch, drain, or keep-warm pass.
    match client
        .ingest_files_from_hook(
            target.project_id,
            expected_workspace_id,
            delta.files,
            delta.deleted_paths,
            true,
            Some(WATCH_ORIGIN),
            Some(&target.folder_path),
            false,
            false,
        )
        .await
    {
        Ok(outcome) => {
            let mut remaining = retry();
            if dirty_drain::finish_exact_ingest(
                &target.folder_path,
                &target.folder_path,
                &reservation,
                &outcome,
            ) {
                remaining.paths.retain(|path| {
                    ContextStreamClient::safe_project_relative_path(
                        &target.folder_path,
                        path,
                        false,
                    )
                    .is_none_or(|relative| outcome.deferred_paths.contains(&relative))
                });
            } else {
                let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
            }
            let remaining = (!remaining.paths.is_empty()).then_some(remaining);
            if outcome.submitted {
                tracing::info!(
                    project_id = %target.project_id,
                    path_chars = target.folder_path.chars().count(),
                    files_indexed = outcome.files_indexed,
                    pending_jobs = outcome.job_ids.len(),
                    "watch: targeted ingest"
                );
                WatchFlushOutcome::Sent(remaining)
            } else {
                WatchFlushOutcome::NotSent(remaining)
            }
        }
        Err(e) => {
            tracing::debug!(
                "watch: targeted ingest failed for {}: {}",
                target.folder_path,
                e
            );
            let _ = dirty_drain::cancel_pending_submission(&target.folder_path, &reservation);
            WatchFlushOutcome::Failed(retry(), IngestFailure::classify(&e))
        }
    }
}

fn enqueue_watch_retry(
    pending: &Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>>,
    target: &WatchTarget,
    retry: WatchSubmissionRetry,
) {
    if retry.paths.is_empty() && retry.mode != PendingSubmissionMode::Full {
        return;
    }
    let mut guard = pending.lock().unwrap_or_else(|error| error.into_inner());
    let entry = guard
        .entry(watch_target_key(target))
        .or_insert_with(|| PendingProject {
            target: target.clone(),
            changed: HashSet::new(),
            deadline: Instant::now() + DEBOUNCE,
            force_full: retry.mode == PendingSubmissionMode::Full,
        });
    entry.target = target.clone();
    entry.force_full |= retry.mode == PendingSubmissionMode::Full;
    entry.deadline = Instant::now() + DEBOUNCE;
    entry
        .changed
        .extend(retry.paths.into_iter().map(PathBuf::from));
}

fn enqueue_watch_snapshot(
    pending: &Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>>,
    target: &WatchTarget,
    snapshot: dirty_drain::WatchDirtySnapshot,
) {
    if !snapshot.force_full && snapshot.path_versions.is_empty() {
        return;
    }
    let mode = if snapshot.force_full || snapshot.path_versions.len() > WATCH_TARGETED_MAX {
        PendingSubmissionMode::Full
    } else {
        PendingSubmissionMode::Targeted
    };
    enqueue_watch_retry(
        pending,
        target,
        WatchSubmissionRetry {
            paths: snapshot.path_versions.into_keys().collect(),
            mode,
        },
    );
}

fn take_due_watch_projects(
    pending: &Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>>,
    inflight: &Arc<Mutex<HashSet<WatchTargetKey>>>,
    holds: &IngestHolds,
    rests: &FullScanRests,
    now: Instant,
) -> Vec<(WatchTarget, HashSet<PathBuf>, bool)> {
    // A held checkout keeps its queued work untouched until the hold ends.
    let held: HashSet<WatchTargetKey> = holds
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .filter(|(_, hold)| hold.until > now)
        .map(|(key, _)| key.clone())
        .collect();
    let mut guard = pending.lock().unwrap_or_else(|error| error.into_inner());
    let ready: Vec<WatchTargetKey> = guard
        .iter()
        .filter(|(key, entry)| entry.deadline <= now && !held.contains(*key))
        .map(|(key, _)| key.clone())
        .collect();
    let mut due = Vec::new();
    for key in ready {
        // Never run two generations for one checkout. Other roots for the same
        // project remain independent and may flush concurrently.
        let busy = inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&key);
        if busy {
            if let Some(entry) = guard.get_mut(&key) {
                entry.deadline = now + DEBOUNCE;
            }
            continue;
        }
        let Some(mut entry) = guard.remove(&key) else {
            continue;
        };
        let full = watch_submission_mode(entry.force_full, false, entry.changed.len())
            == PendingSubmissionMode::Full;
        let Some(until) = full_scan_waits_until(rests, &key, now).filter(|_| full) else {
            due.push((entry.target, entry.changed, entry.force_full));
            continue;
        };
        // The scan stays queued until the checkout has rested. The files edited
        // meanwhile go now, unless they are so many that only a scan covers them.
        if few_enough_to_send(entry.changed.len()) {
            let changed = std::mem::take(&mut entry.changed);
            due.push((entry.target.clone(), changed, false));
        }
        entry.force_full = true;
        entry.deadline = until;
        guard.insert(key, entry);
    }
    due
}

/// Apply one flush result: re-queue its remaining work and update the
/// checkout's hold. An accepted ingest ends any hold; a failed one starts or
/// extends it according to the failure. `jitter` in [0, 1] spreads clients
/// that failed together.
fn record_watch_flush_outcome(
    pending: &Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>>,
    holds: &IngestHolds,
    target: &WatchTarget,
    outcome: WatchFlushOutcome,
    now: Instant,
    jitter: f64,
) {
    let key = watch_target_key(target);
    let retry = match outcome {
        WatchFlushOutcome::NotSent(retry) => retry,
        WatchFlushOutcome::Sent(retry) => {
            let released = holds
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&key);
            if released.is_some_and(|hold| hold.refused()) {
                tracing::info!(
                    project_id = %target.project_id,
                    path_chars = target.folder_path.chars().count(),
                    "watch: ingest accepted again; sync resumed for this checkout"
                );
            }
            // An accepted ingest is the proof credits are back (the client also
            // clears the shared record when its request is accepted).
            mcp_client::credit_hold::clear(target.project_id);
            retry
        }
        WatchFlushOutcome::Failed(retry, failure) => {
            let mut guard = holds.lock().unwrap_or_else(|error| error.into_inner());
            let streak = match guard.get(&key) {
                Some(previous)
                    if std::mem::discriminant(&previous.failure)
                        == std::mem::discriminant(&failure) =>
                {
                    previous.streak.saturating_add(1)
                }
                _ => 1,
            };
            let delay = ingest_hold_delay(failure, streak, jitter);
            guard.insert(
                key,
                IngestHold {
                    failure,
                    until: now + delay,
                    streak,
                    workspace_id: target.workspace_id,
                },
            );
            drop(guard);
            log_ingest_hold(target, failure, streak, delay);
            Some(retry)
        }
    };
    if let Some(retry) = retry {
        enqueue_watch_retry(pending, target, retry);
    }
}

/// How long a checkout waits after its `streak`-th consecutive failure of one
/// kind. Jitter only lengthens the wait, by up to a tenth.
fn ingest_hold_delay(failure: IngestFailure, streak: u32, jitter: f64) -> Duration {
    let base = match failure {
        IngestFailure::Denied | IngestFailure::Unauthorized => {
            if streak <= 1 {
                INGEST_DENIED_RECHECK
            } else {
                INGEST_DENIED_RECHECK_MAX
            }
        }
        // Credits can be added at any time: recheck soon, then back off to 30 min.
        IngestFailure::OutOfCredits => mcp_client::credit_hold::recheck_delay(streak),
        // The server's instruction wins, bounded by the slowest recheck.
        IngestFailure::RateLimited { retry_after } => retry_after
            .map(Duration::from_secs)
            .unwrap_or(INGEST_RATE_LIMIT_FALLBACK)
            .min(INGEST_DENIED_RECHECK_MAX),
        IngestFailure::Transient => {
            let doublings = streak.saturating_sub(1).min(16);
            INGEST_TRANSIENT_BACKOFF_MIN
                .saturating_mul(1 << doublings)
                .min(INGEST_TRANSIENT_BACKOFF_MAX)
        }
    };
    let jitter = if jitter.is_finite() {
        jitter.clamp(0.0, 1.0)
    } else {
        0.0
    };
    base + base.mul_f64(0.1 * jitter)
}

fn ingest_hold_jitter() -> f64 {
    (Uuid::new_v4().as_u128() as u64) as f64 / u64::MAX as f64
}

fn log_ingest_hold(target: &WatchTarget, failure: IngestFailure, streak: u32, delay: Duration) {
    let minutes = delay.as_secs().div_ceil(60);
    match failure {
        IngestFailure::Denied if streak == 1 => tracing::warn!(
            project_id = %target.project_id,
            path_chars = target.folder_path.chars().count(),
            "watch: this account has no write access to the project, so sync for this checkout is paused. Local changes stay queued; rechecking in {minutes} min or after a bridge reload"
        ),
        IngestFailure::Unauthorized if streak == 1 => tracing::warn!(
            project_id = %target.project_id,
            path_chars = target.folder_path.chars().count(),
            "watch: the API rejected the saved credentials, so sync is paused. Run `contextstream-mcp setup` to sign in again; rechecking in {minutes} min"
        ),
        // The person is told once by the hooks (`mcp_client::credit_hold`); the
        // log line is the first refusal of a hold only, not every recheck.
        IngestFailure::OutOfCredits if streak == 1 => tracing::warn!(
            project_id = %target.project_id,
            path_chars = target.folder_path.chars().count(),
            "watch: the account is out of credits, so sync for this checkout is paused. Local changes stay queued and nothing is lost; add credits or upgrade at https://contextstream.io/pricing. Rechecking in {minutes} min, then less often"
        ),
        IngestFailure::RateLimited { .. } => tracing::info!(
            project_id = %target.project_id,
            "watch: the server paused ingest for this checkout; next attempt in {}s",
            delay.as_secs()
        ),
        _ => tracing::debug!(
            project_id = %target.project_id,
            ?failure,
            streak,
            "watch: ingest failed; next attempt in {}s",
            delay.as_secs()
        ),
    }
}

/// Keep holds only for checkouts still mapped under the same binding: a
/// removed or re-bound checkout starts fresh. With `recheck_refused` (a
/// managed reload, e.g. after setup changed access or sign-in), refused
/// checkouts are retried at once; server-requested pauses and transient
/// backoff still run out.
fn refresh_ingest_holds(holds: &IngestHolds, targets: &[WatchTarget], recheck_refused: bool) {
    let mapped: HashMap<WatchTargetKey, Option<Uuid>> = targets
        .iter()
        .map(|target| (watch_target_key(target), target.workspace_id))
        .collect();
    holds
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|key, hold| {
            mapped
                .get(key)
                .is_some_and(|workspace_id| *workspace_id == hold.workspace_id)
                && !(recheck_refused && hold.refused())
        });
}

async fn reconcile_watch_targets(
    client: ContextStreamClient,
    targets: Vec<WatchTarget>,
    pending: Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>>,
) {
    for target in targets {
        let Some(workspace_id) = target.workspace_id else {
            continue;
        };
        if !validate_watch_root(Path::new(&target.folder_path))
            || !watch_target_matches_checkout_config(&target)
        {
            continue;
        }
        for retry in dirty_drain::reconcile_watch_submissions(
            &client,
            &target.folder_path,
            target.project_id,
            workspace_id,
        )
        .await
        {
            enqueue_watch_retry(&pending, &target, retry);
        }

        // Restore durable work that the current receipts leave unprotected.
        enqueue_watch_snapshot(
            &pending,
            &target,
            dirty_drain::watch_retry_snapshot(&target.folder_path, target.project_id, workspace_id),
        );
    }
}

fn watch_roots(targets: &[WatchTarget]) -> Vec<String> {
    targets
        .iter()
        .map(|target| target.folder_path.clone())
        .collect()
}

/// The targets whose folders are watched: all but the filesystem root, a home
/// folder, a folder that holds one, and a temporary folder itself. These hold
/// everything a person or the system writes. A project inside one is a target of
/// its own.
fn watchable_targets(
    targets: &[WatchTarget],
    places: &crate::project_folder::Places,
) -> Vec<WatchTarget> {
    use crate::project_folder::{broad_folder, canonical, Broad};
    targets
        .iter()
        .filter(|target| {
            let root = canonical(Path::new(&target.folder_path));
            !matches!(
                broad_folder(&root, places),
                Some(Broad::HomeFolder | Broad::HoldsHomeFolder | Broad::Temporary)
            )
        })
        .cloned()
        .collect()
}

/// [`watchable_targets`] on this machine.
fn watchable_here(targets: &[WatchTarget]) -> Vec<WatchTarget> {
    let places = crate::project_folder::Places::of(&bridge_active_context());
    let watchable = watchable_targets(targets, &places);
    static TOLD: AtomicBool = AtomicBool::new(false);
    if watchable.len() < targets.len() && !TOLD.swap(true, Ordering::AcqRel) {
        tracing::warn!(
            folders = targets.len() - watchable.len(),
            "watch: a home folder, a temporary folder or the filesystem root is linked as a project; it is not watched, the projects in it are"
        );
    }
    watchable
}

fn mark_full_rescan_obligations(roots: &[String], reason: &str) {
    let marked = dirty_drain::mark_watch_roots_force_full(roots);
    tracing::warn!(
        reason = %reason,
        targets = roots.len(),
        persisted = marked,
        "watch: filesystem notification fidelity lost; scheduled durable full rescans"
    );
}

/// The checkouts file events were lost for since the last [`Self::settle`].
///
/// Notify's callback only notes them here. On a busy machine it hears of losses
/// many times a second, and a callback that writes the ledger each time is slow
/// enough to lose the next events itself. The loop writes them down together,
/// every [`FLUSH_TICK`].
#[derive(Default)]
struct LostEvents {
    roots: std::collections::BTreeSet<String>,
    /// Not reported in the log yet: how often, and why the last time.
    times: usize,
    reason: String,
    reported: Option<Instant>,
}

impl LostEvents {
    fn note(&mut self, roots: Vec<String>, reason: &str) {
        if roots.is_empty() {
            return;
        }
        self.roots.extend(roots);
        self.times += 1;
        if self.reason != reason {
            self.reason = reason.to_string();
        }
    }

    /// Ask for a full scan of the noted checkouts. `mark` returns how many carry
    /// the obligation now; if it is not all of them, they stay noted.
    fn settle(&mut self, now: Instant, mark: impl FnOnce(&[String]) -> usize) {
        if self.roots.is_empty() {
            return;
        }
        let roots: Vec<String> = self.roots.iter().cloned().collect();
        let marked = mark(&roots);
        if marked == roots.len() {
            self.roots.clear();
        }
        if self
            .reported
            .is_some_and(|at| now.saturating_duration_since(at) < LOST_EVENTS_REPORT_INTERVAL)
        {
            return;
        }
        tracing::warn!(
            reason = %self.reason,
            times = self.times,
            targets = roots.len(),
            persisted = marked,
            "watch: file events were lost; full scans of these checkouts are asked for"
        );
        self.times = 0;
        self.reported = Some(now);
    }
}

/// Write down what notify's callback noted. The lock is not held meanwhile, so
/// the callback never waits for the disk.
fn settle_lost_events(lost: &Mutex<LostEvents>) {
    let mut noted = {
        let mut lost = lost.lock().unwrap_or_else(|error| error.into_inner());
        if lost.roots.is_empty() {
            return;
        }
        std::mem::take(&mut *lost)
    };
    noted.settle(Instant::now(), dirty_drain::mark_watch_roots_force_full);
    let mut lost = lost.lock().unwrap_or_else(|error| error.into_inner());
    let newer = std::mem::replace(&mut *lost, noted);
    lost.times += newer.times;
    if !newer.roots.is_empty() {
        lost.roots.extend(newer.roots);
        lost.reason = newer.reason;
    }
}

/// Forward paths without blocking notify's callback thread, and return those the
/// bounded channel had no place for: their checkouts need a full scan. Paths
/// under a build or VCS folder are never indexed, so they take no place in the
/// channel: a build alone used to fill it.
fn forward_notify_paths(
    paths: Vec<PathBuf>,
    tx: &tokio::sync::mpsc::Sender<PathBuf>,
) -> Vec<PathBuf> {
    use tokio::sync::mpsc::error::TrySendError;
    paths
        .into_iter()
        .filter(|path| !path_has_ignored_component(path))
        .filter_map(|path| match tx.try_send(path) {
            Ok(()) => None,
            Err(TrySendError::Full(path) | TrySendError::Closed(path)) => Some(path),
        })
        .collect()
}

/// The checkouts that miss something when what happened at `paths` is not known:
/// the closest one above each path, and every one below it. A folder no index
/// holds is nobody's, and neither is a path outside every checkout.
fn roots_missing(paths: &[PathBuf], roots: &[String]) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for path in paths {
        if path_has_ignored_component(path) {
            continue;
        }
        let closest = roots
            .iter()
            .filter(|root| path.starts_with(Path::new(root.as_str())))
            .max_by_key(|root| Path::new(root.as_str()).components().count());
        let below = roots
            .iter()
            .filter(|root| Path::new(root.as_str()).starts_with(path));
        for root in closest.into_iter().chain(below) {
            if !missing.contains(root) {
                missing.push(root.clone());
            }
        }
    }
    missing
}

/// The path that came and those already waiting behind it, as many as
/// [`EVENT_BATCH_MAX`].
fn waiting_paths(first: PathBuf, rx: &mut tokio::sync::mpsc::Receiver<PathBuf>) -> Vec<PathBuf> {
    let mut paths = vec![first];
    while paths.len() < EVENT_BATCH_MAX {
        match rx.try_recv() {
            Ok(path) => paths.push(path),
            Err(_) => break,
        }
    }
    paths
}

/// Changed files the ledger does not have yet, each with the time of its last
/// event.
#[derive(Default)]
struct GatheredChanges {
    files: HashMap<PathBuf, Instant>,
    since: Option<Instant>,
}

impl GatheredChanges {
    fn add(&mut self, paths: Vec<PathBuf>, now: Instant) {
        self.since.get_or_insert(now);
        self.files.extend(paths.into_iter().map(|path| (path, now)));
    }

    fn is_due(&self, now: Instant) -> bool {
        self.files.len() >= CHANGES_GATHERED_MAX
            || self
                .since
                .is_some_and(|since| now.duration_since(since) >= CHANGES_RECORD_INTERVAL)
    }

    fn take(&mut self) -> HashMap<PathBuf, Instant> {
        self.since = None;
        std::mem::take(&mut self.files)
    }
}

/// Write changed files into the ledger and queue their checkouts. Each checkout
/// is due [`DEBOUNCE`] after its own last event, however long the files were
/// gathered.
fn record_changes(
    files: HashMap<PathBuf, Instant>,
    targets: &[WatchTarget],
    pending: &Mutex<HashMap<WatchTargetKey, PendingProject>>,
) {
    for (target, paths) in changed_by_target(files.keys().cloned().collect(), targets) {
        let path_strings: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        let versions = dirty_drain::record_dirty_paths(&target.folder_path, &path_strings);
        let lost = path_strings
            .iter()
            .filter(|path| !versions.contains_key(*path))
            .count();
        if lost > 0 {
            let persisted = dirty_drain::mark_watch_force_full(&target.folder_path);
            tracing::warn!(
                project_id = %target.project_id,
                paths = paths.len(),
                lost,
                persisted,
                "watch: could not retain an exact dirty version; requiring a full rescan"
            );
        }
        let last = paths.iter().filter_map(|path| files.get(path)).max();
        let deadline = last.copied().unwrap_or_else(Instant::now) + DEBOUNCE;
        queue_changes(pending, target, paths, lost > 0, deadline);
    }
}

fn queue_changes(
    pending: &Mutex<HashMap<WatchTargetKey, PendingProject>>,
    target: &WatchTarget,
    paths: Vec<PathBuf>,
    requires_full_repair: bool,
    deadline: Instant,
) {
    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard
        .entry(watch_target_key(target))
        .or_insert_with(|| PendingProject {
            target: target.clone(),
            changed: HashSet::new(),
            deadline,
            force_full: false,
        });
    entry.target = target.clone();
    entry.deadline = deadline;
    entry.force_full |= requires_full_repair;
    // Bound memory if a single window goes wild; the bulk-scan
    // fallback (changed.len() > WATCH_TARGETED_MAX) covers it.
    for path in paths {
        if entry.changed.len() <= WATCH_TARGETED_MAX {
            entry.changed.insert(path);
            entry.force_full |= entry.changed.len() > WATCH_TARGETED_MAX;
        } else {
            entry.force_full = true;
            break;
        }
    }
}

/// The changed paths each watched checkout has to record, each path once. The
/// others are left out: outside every checkout, or in a folder no index holds.
fn changed_by_target(
    paths: Vec<PathBuf>,
    targets: &[WatchTarget],
) -> Vec<(&WatchTarget, Vec<PathBuf>)> {
    let mut seen = HashSet::new();
    let mut changed: Vec<(&WatchTarget, Vec<PathBuf>)> = Vec::new();
    for path in paths {
        if path_has_ignored_component(&path) || !seen.insert(path.clone()) {
            continue;
        }
        let Some(target) = resolve_target_for_path(&path, targets) else {
            continue;
        };
        if path_is_pruned_for_target(&path, target) {
            continue;
        }
        match changed.iter_mut().find(|(of, _)| std::ptr::eq(*of, target)) {
            Some((_, paths)) => paths.push(path),
            None => changed.push((target, vec![path])),
        }
    }
    changed
}

/// The roots to scan in full because `event` says the system lost changes: its
/// queue ran over, for example. None for every other event. Such an event
/// often names no path, and is then about every root; one that names paths is
/// about the roots at, above or below them.
fn roots_to_rescan(event: &notify::Event, roots: &[String]) -> Option<Vec<String>> {
    if !event.need_rescan() {
        return None;
    }
    let touched: Vec<String> = roots
        .iter()
        .filter(|root| {
            let root = Path::new(root.as_str());
            event
                .paths
                .iter()
                .any(|path| path.starts_with(root) || root.starts_with(path))
        })
        .cloned()
        .collect();
    Some(if touched.is_empty() {
        roots.to_vec()
    } else {
        touched
    })
}

/// Whether a filesystem event can mean a file's content, or its existence,
/// changed. Reads (open, close after reading) and metadata-only changes
/// (`touch`, chmod, xattrs) cannot, and used to queue an upload of unchanged
/// bytes. A close after writing is kept: a write through mmap reports nothing
/// else on Linux. Anything else, including unknown kinds, is kept.
fn event_may_change_content(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode, ModifyKind};
    match kind {
        notify::EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        notify::EventKind::Access(_) => false,
        notify::EventKind::Modify(ModifyKind::Metadata(_)) => false,
        _ => true,
    }
}

/// Run the long-lived watcher. Returns `Ok(())` when disabled, when another
/// watcher already holds the singleton lock, or on shutdown signal.
/// launchd sets `XPC_SERVICE_NAME` to the job label for every job it starts.
const LAUNCHD_SYNC_BRIDGE_LABEL: &str = "io.contextstream.sync-bridge";

/// How often a launchd-managed watcher that lost the singleton race re-checks
/// the lock instead of exiting.
const SUPERVISED_LOCK_POLL: std::time::Duration = std::time::Duration::from_secs(30);

fn is_launchd_sync_bridge_job(xpc_service_name: Option<&str>) -> bool {
    xpc_service_name == Some(LAUNCHD_SYNC_BRIDGE_LABEL)
}

pub async fn run_watch() -> Result<()> {
    if !watch_enabled() {
        eprintln!(
            "ContextStream watch is disabled (CONTEXTSTREAM_WATCH=0 or CONTEXTSTREAM_WATCH_ENABLED=false)."
        );
        return Ok(());
    }

    let lock = match acquire_singleton_lock() {
        Some(lock) => lock,
        None if is_launchd_sync_bridge_job(std::env::var("XPC_SERVICE_NAME").ok().as_deref()) => {
            // Another watcher (for example one an update started before the
            // service manager owned the job) holds the lock. Exiting 0 here
            // made launchd respawn this process every few seconds for as long
            // as that watcher lived (KeepAlive=true), thousands of restarts a
            // day. Wait instead, so the service takes over the moment the lock
            // is free.
            eprintln!(
                "Another ContextStream watcher holds the lock; waiting to take over as the launchd-managed bridge."
            );
            loop {
                tokio::time::sleep(SUPERVISED_LOCK_POLL).await;
                if !watch_enabled() || contextstream_dir_is_gone(contextstream_dir().as_deref()) {
                    return Ok(());
                }
                if let Some(lock) = acquire_singleton_lock() {
                    break lock;
                }
            }
        }
        None => {
            eprintln!("Another ContextStream watcher is already running on this machine.");
            return Ok(());
        }
    };

    // Credentials: reuse the same resolution as the stdio server / hooks
    // (env -> saved `~/.contextstream/credentials.json`). `load_config`
    // already errors unless an API key, JWT, or header-auth is available; a
    // long-lived watcher should normally be backed by the saved API key.
    let config = match crate::config::load_config() {
        Ok(config) => config,
        Err(e) => {
            eprintln!(
                "ContextStream watch: no credentials ({e}). Run `contextstream-mcp setup` first."
            );
            return Ok(());
        }
    };
    let client = ContextStreamClient::new(config);
    let mut liveness = WatcherLiveness::current();

    let mut targets = enumerate_targets();
    lock.write_heartbeat(targets.len());
    let starting_targets = targets.clone();
    tokio::task::spawn_blocking(move || {
        for target in starting_targets {
            if let Some(workspace_id) = target.workspace_id {
                ContextStreamClient::sweep_checkout_ingest_retries(
                    &target.folder_path,
                    target.project_id,
                    workspace_id,
                );
            }
        }
    });
    eprintln!(
        "ContextStream watch started — monitoring {} mapped project(s). Edits re-ingest automatically (debounce {:?}).",
        targets.len(),
        DEBOUNCE
    );

    // Bridge the sync notify callback to the async loop. The callback keeps a
    // current root list so overflow, disconnect, and notify backend errors can
    // persist a repository-wide repair obligation even when no path fits in
    // the lossy in-memory channel.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<PathBuf>(EVENT_CHANNEL_CAP);
    let watchable = watchable_here(&targets);
    let notify_roots = Arc::new(Mutex::new(watch_roots(&watchable)));
    let callback_roots = notify_roots.clone();
    let lost_events = Arc::new(Mutex::new(LostEvents::default()));
    let callback_lost = lost_events.clone();
    let files_found = tx.clone();
    let folder_news = Arc::new(Mutex::new(FolderNews::default()));
    let (folder_orders, folder_inbox) = std::sync::mpsc::channel();
    let callback_folders =
        WATCH_SINGLE_FOLDERS.then(|| (folder_news.clone(), folder_orders.clone()));
    let on_event = move |res: notify::Result<notify::Event>| {
        let roots = callback_roots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let lose = |roots: Vec<String>, reason: &str| {
            callback_lost
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .note(roots, reason);
        };
        // Before any look at the event's kind or paths: a rescan can come without paths, or with a kind that
        // means nothing by itself.
        if let Some(lost) = res
            .as_ref()
            .ok()
            .and_then(|event| roots_to_rescan(event, &roots))
        {
            lose(lost, "the system lost file events");
        }
        if let (Some((news, orders)), Ok(event)) = (&callback_folders, &res) {
            let first = news
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .note(event);
            if first {
                let _ = orders.send(Order::News);
            }
        }
        match res {
            Ok(event) if !event_may_change_content(&event.kind) => {}
            Ok(event) => {
                let dropped = forward_notify_paths(event.paths, &tx);
                if !dropped.is_empty() {
                    lose(
                        roots_missing(&dropped, &roots),
                        "more events than the watcher can hold",
                    );
                }
            }
            // An error names the folder it is about: one that could not be watched, for example. Without a
            // name it can be about any of them. The names stay out of the log.
            Err(mut error) => {
                let paths = std::mem::take(&mut error.paths);
                let missing = if paths.is_empty() {
                    roots
                } else {
                    roots_missing(&paths, &roots)
                };
                lose(missing, &error.to_string());
            }
        }
    };
    let watcher_result =
        <notify::RecommendedWatcher as notify::Watcher>::new(on_event, notify_config());
    let watches = watcher_result.and_then(|watcher| {
        Ok(if WATCH_SINGLE_FOLDERS {
            let orders = (folder_orders, folder_inbox);
            Watches::Folders(FolderThread::start(
                watcher,
                orders,
                folder_news,
                files_found,
            )?)
        } else {
            Watches::Trees {
                watcher,
                watched: HashSet::new(),
            }
        })
    });
    let mut watches = match watches {
        Ok(watches) => watches,
        Err(error) => {
            let roots = notify_roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            mark_full_rescan_obligations(&roots, &error.to_string());
            return Err(error.into());
        }
    };

    watches.apply(&watchable);

    let pending: Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let inflight: Arc<Mutex<HashSet<WatchTargetKey>>> = Arc::new(Mutex::new(HashSet::new()));
    let holds = IngestHolds::default();
    let rests = FullScanRests::default();
    let reconcile_running = Arc::new(AtomicBool::new(false));

    // Restore durable 202/attestation-only receipts before the normal debounce
    // loop starts. The timeout bounds startup; unresolved receipts remain on
    // disk and the periodic reconciler resumes them.
    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        reconcile_watch_targets(client.clone(), targets.clone(), pending.clone()),
    )
    .await;

    let mut flush_tick = tokio::time::interval(FLUSH_TICK);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut job_reconcile_tick = tokio::time::interval(JOB_RECONCILE_INTERVAL);
    job_reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    job_reconcile_tick.reset();
    let mut catch_up = CatchUpQueue::default();
    let mut reenumerate_tick = tokio::time::interval(REENUMERATE_INTERVAL);
    reenumerate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut link_audit_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + LINK_AUDIT_FIRST_DELAY,
        LINK_AUDIT_INTERVAL,
    );
    link_audit_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let link_audit_running = Arc::new(AtomicBool::new(false));
    let mut last_requested_link_audit: Option<Instant> = None;
    let mut lock_tick = tokio::time::interval(LOCK_REFRESH_INTERVAL);
    lock_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut liveness_tick = tokio::time::interval(LIVENESS_CHECK_INTERVAL);
    liveness_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut bridge_heartbeat_tick = tokio::time::interval(BRIDGE_CONTROL_HEARTBEAT_INTERVAL);
    bridge_heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut bridge_claim_tick = tokio::time::interval(BRIDGE_CONTROL_CLAIM_INTERVAL);
    bridge_claim_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut coordination_catchup_tick = tokio::time::interval(COORDINATION_CATCHUP_INTERVAL);
    coordination_catchup_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let bridge_control_supported = Arc::new(AtomicBool::new(true));
    let bridge_heartbeat_running = Arc::new(AtomicBool::new(false));
    let bridge_claim_running = Arc::new(AtomicBool::new(false));
    let coordination_catchup_running = Arc::new(AtomicBool::new(false));
    let bridge_instance_id = lock.owner_id;
    let mut gathered = GatheredChanges::default();
    // Checkouts with folders that are not watched, or with many new files at
    // once: to be marked for a full scan.
    let mut unread = std::collections::BTreeSet::new();

    loop {
        tokio::select! {
            maybe_path = rx.recv() => {
                let Some(path) = maybe_path else { break; };
                gathered.add(waiting_paths(path, &mut rx), Instant::now());
                if !gathered.is_due(Instant::now()) {
                    continue;
                }
                // Recording the changes writes into ~/.contextstream; a
                // write while the home is being removed would re-create it.
                if let Some(loss) = liveness.state_dir_loss() {
                    tracing::info!("watch: {}; stopping", loss.describe());
                    break;
                }
                record_changes(gathered.take(), &targets, &pending);
            }
            _ = flush_tick.tick() => {
                if let Some(dir) = contextstream_dir() {
                    if consume_sync_bridge_stop_request_at(&dir, &lock) {
                        tracing::info!("watch: received managed graceful stop request");
                        break;
                    }
                    if consume_sync_bridge_reload_request_at(&dir) {
                        targets = enumerate_targets();
                        refresh_ingest_holds(&holds, &targets, true);
                        let watchable = watchable_here(&targets);
                        *notify_roots
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = watch_roots(&watchable);
                        let started = watches.apply(&watchable);
                        catch_up.add(&started, Instant::now());
                        run_catch_up(&mut catch_up, &targets);
                        lock.write_heartbeat(targets.len());
                        tracing::info!(
                            targets = targets.len(),
                            "watch: reloaded managed checkout mappings"
                        );
                    }
                    let now = Instant::now();
                    if link_audit_enabled()
                        && take_link_audit_request_at(
                            &dir,
                            link_audit_running.load(Ordering::Acquire),
                            last_requested_link_audit,
                            now,
                        )
                    {
                        last_requested_link_audit = Some(now);
                        spawn_link_audit(&client, &link_audit_running);
                    }
                }
                // Both write into ~/.contextstream, like the branch above.
                if liveness.state_dir_loss().is_none() {
                    if gathered.is_due(Instant::now()) {
                        record_changes(gathered.take(), &targets, &pending);
                    }
                    settle_lost_events(&lost_events);
                    let FolderReport { started, scan, .. } = watches.take_report();
                    if !started.is_empty() {
                        catch_up.add(&started, Instant::now());
                        run_catch_up(&mut catch_up, &targets);
                    }
                    unread.extend(scan);
                    let scans: Vec<String> = unread.iter().cloned().collect();
                    if dirty_drain::mark_watch_roots_force_full(&scans) == scans.len() {
                        unread.clear();
                    }
                }
                let now = Instant::now();
                let due = take_due_watch_projects(&pending, &inflight, &holds, &rests, now);

                for (target, changed, force_full) in due {
                    let key = watch_target_key(&target);
                    inflight.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone());
                    let client = client.clone();
                    let inflight = inflight.clone();
                    let pending = pending.clone();
                    let holds = holds.clone();
                    let rests = rests.clone();
                    tokio::spawn(async move {
                        let outcome =
                            flush_project(client, &target, changed, force_full, &rests).await;
                        record_watch_flush_outcome(
                            &pending,
                            &holds,
                            &target,
                            outcome,
                            Instant::now(),
                            ingest_hold_jitter(),
                        );
                        inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                    });
                }
            }
            _ = job_reconcile_tick.tick() => {
                if reconcile_running
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let client = client.clone();
                    let targets = targets.clone();
                    let pending = pending.clone();
                    let running = reconcile_running.clone();
                    tokio::spawn(async move {
                        reconcile_watch_targets(client, targets, pending).await;
                        running.store(false, Ordering::Release);
                    });
                }
            }
            _ = reenumerate_tick.tick() => {
                if let Some(loss) = liveness.state_dir_loss() {
                    tracing::info!("watch: {}; stopping", loss.describe());
                    break;
                }
                targets = enumerate_targets();
                refresh_ingest_holds(&holds, &targets, false);
                let watchable = watchable_here(&targets);
                *notify_roots
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = watch_roots(&watchable);
                let started = watches.apply(&watchable);
                catch_up.add(&started, Instant::now());
                run_catch_up(&mut catch_up, &targets);
                lock.write_heartbeat(targets.len());
            }
            _ = lock_tick.tick() => {
                if let Some(loss) = liveness.state_dir_loss() {
                    tracing::info!("watch: {}; stopping", loss.describe());
                    break;
                }
                lock.write_heartbeat(targets.len());
            }
            _ = liveness_tick.tick() => {
                if let Some(loss) = liveness.check() {
                    tracing::info!("watch: {}; stopping", loss.describe());
                    break;
                }
            }
            _ = link_audit_tick.tick() => {
                if link_audit_enabled() {
                    spawn_link_audit(&client, &link_audit_running);
                }
            }
            _ = bridge_heartbeat_tick.tick() => {
                if bridge_control_supported.load(Ordering::Acquire)
                    && bridge_heartbeat_running
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    let client = client.clone();
                    let targets = targets.clone();
                    let supported = bridge_control_supported.clone();
                    let running = bridge_heartbeat_running.clone();
                    tokio::spawn(async move {
                        publish_bridge_control_heartbeat(
                            client,
                            bridge_instance_id,
                            targets,
                            supported,
                        )
                        .await;
                        running.store(false, Ordering::Release);
                    });
                }
            }
            _ = bridge_claim_tick.tick() => {
                if bridge_control_supported.load(Ordering::Acquire)
                    && bridge_claim_running
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    let client = client.clone();
                    let targets = targets.clone();
                    let supported = bridge_control_supported.clone();
                    let running = bridge_claim_running.clone();
                    tokio::spawn(async move {
                        claim_and_process_hosted_refreshes(
                            client,
                            bridge_instance_id,
                            targets,
                            supported,
                        )
                        .await;
                        running.store(false, Ordering::Release);
                    });
                }
            }
            _ = coordination_catchup_tick.tick() => {
                if coordination_catchup_running
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let running = coordination_catchup_running.clone();
                    tokio::spawn(async move {
                        crate::hook_handlers::mid_run_notices::poll_active_sessions_for_watch()
                            .await;
                        running.store(false, Ordering::Release);
                    });
                }
            }
        }
    }

    if liveness.state_dir_loss().is_none() {
        record_changes(gathered.take(), &targets, &pending);
        settle_lost_events(&lost_events);
    }
    drop(lock);
    Ok(())
}

/// Whether the system watches single folders, so that a tree costs one of the
/// user's watches for each folder in it (see [`folders`]).
const WATCH_SINGLE_FOLDERS: bool = cfg!(target_os = "linux");

fn notify_config() -> notify::Config {
    let config = notify::Config::default();
    if !WATCH_SINGLE_FOLDERS {
        return config;
    }
    // The kinds `event_may_change_content` keeps. inotify then leaves out the
    // others, such as every opening of a file, before they take a place in its
    // queue.
    use notify::EventKindMask;
    config.with_event_kinds(
        EventKindMask::CREATE
            | EventKindMask::REMOVE
            | EventKindMask::MODIFY_DATA
            | EventKindMask::MODIFY_NAME
            | EventKindMask::ACCESS_CLOSE,
    )
}

/// What the watcher has registered with the system.
enum Watches {
    /// Each checkout with everything below it.
    Trees {
        watcher: notify::RecommendedWatcher,
        watched: HashSet<String>,
    },
    /// Single folders.
    Folders(FolderThread),
}

impl Watches {
    /// Watch exactly these targets. Returns the folders it started watching;
    /// a [`FolderThread`] names them in a later report.
    fn apply(&mut self, targets: &[WatchTarget]) -> Vec<String> {
        match self {
            Self::Trees { watcher, watched } => apply_watches(watcher, watched, targets),
            Self::Folders(thread) => {
                thread.watch(watch_roots(targets));
                Vec::new()
            }
        }
    }

    fn take_report(&self) -> FolderReport {
        match self {
            Self::Trees { .. } => FolderReport::default(),
            Self::Folders(thread) => thread.take_report(),
        }
    }
}

/// Reconcile the set of actively-watched folders with the current targets.
/// Returns the folders it started watching on this call.
fn apply_watches<W: notify::Watcher>(
    watcher: &mut W,
    watched: &mut HashSet<String>,
    targets: &[WatchTarget],
) -> Vec<String> {
    use notify::RecursiveMode;

    let desired: HashSet<String> = targets.iter().map(|t| t.folder_path.clone()).collect();
    let mut started = Vec::new();

    // Add new folders.
    for folder in &desired {
        if watched.contains(folder) {
            continue;
        }
        match watcher.watch(Path::new(folder), RecursiveMode::Recursive) {
            Ok(()) => {
                watched.insert(folder.clone());
                started.push(folder.clone());
                tracing::debug!("watch: now watching {}", folder);
            }
            Err(e) => {
                let _ = dirty_drain::mark_watch_force_full(folder);
                tracing::debug!("watch: failed to watch {}: {}", folder, e);
            }
        }
    }

    // Drop folders that are no longer mapped or have disappeared.
    let stale: Vec<String> = watched.difference(&desired).cloned().collect();
    for folder in stale {
        let _ = watcher.unwatch(Path::new(&folder));
        watched.remove(&folder);
        tracing::debug!("watch: stopped watching {}", folder);
    }
    started
}

/// How long a newly monitored checkout may wait to be indexed before the
/// bridge gives up on catching it up.
const CATCH_UP_MAX_WAIT: Duration = Duration::from_secs(30 * 60);

/// Checkouts that started being monitored while the bridge was running and
/// still need one catch-up scan (#306).
///
/// Setup starts the bridge, then maps the checkout, then indexes it in the
/// background, so a file written after the index walked the tree but before
/// the bridge noticed the checkout is in neither: the filesystem watch only
/// sees later changes. One durable full rescan, which the periodic reconcile
/// submits through the normal ingest path against the stored file hashes,
/// closes that gap. It waits until the checkout is indexed, because a
/// checkout nobody indexed stays that way: indexing is the person's choice.
#[derive(Default)]
struct CatchUpQueue {
    waiting: HashMap<String, Instant>,
}

impl CatchUpQueue {
    fn add(&mut self, folders: &[String], now: Instant) {
        for folder in folders {
            self.waiting.entry(folder.clone()).or_insert(now);
        }
    }

    /// The folders to scan now. An entry leaves the queue when it is ready,
    /// when its target is no longer monitored, or after `CATCH_UP_MAX_WAIT`.
    fn take_ready(
        &mut self,
        targets: &[WatchTarget],
        now: Instant,
        is_indexed: impl Fn(&WatchTarget) -> bool,
    ) -> Vec<String> {
        let mut ready = Vec::new();
        self.waiting.retain(|folder, since| {
            if now.saturating_duration_since(*since) > CATCH_UP_MAX_WAIT {
                return false;
            }
            let Some(target) = targets.iter().find(|target| &target.folder_path == folder) else {
                return false;
            };
            if is_indexed(target) {
                ready.push(folder.clone());
                return false;
            }
            true
        });
        ready
    }
}

/// Whether `indexed-projects.json` records a completed local index of this
/// checkout for this project.
fn root_is_indexed(indexed: Option<&Value>, folder: &str, project_id: Uuid) -> bool {
    let canonical =
        |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let wanted = canonical(folder);
    indexed
        .and_then(|document| document.get("projects"))
        .and_then(Value::as_object)
        .is_some_and(|projects| {
            projects.iter().any(|(path, info)| {
                info.get("project_id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                    == Some(project_id)
                    && canonical(path) == wanted
            })
        })
}

/// Schedule the catch-up scan for every waiting checkout that is now indexed.
fn run_catch_up(queue: &mut CatchUpQueue, targets: &[WatchTarget]) {
    if queue.waiting.is_empty() {
        return;
    }
    let indexed =
        contextstream_dir().and_then(|dir| read_json_file(&dir.join("indexed-projects.json")));
    let ready = queue.take_ready(targets, Instant::now(), |target| {
        root_is_indexed(indexed.as_ref(), &target.folder_path, target.project_id)
    });
    for folder in ready {
        let marked = dirty_drain::mark_watch_force_full(&folder);
        tracing::info!(
            path_chars = folder.chars().count(),
            marked,
            "watch: scheduled one catch-up scan for a newly monitored, already indexed checkout"
        );
    }
}

// ===========================================================================
// Launch helper
// ===========================================================================

/// Best-effort: launch a detached `contextstream-mcp watch` singleton.
///
/// Called from the setup flow so that editors *without* lifecycle hooks
/// (Codex, Kilo, Antigravity, ...) still get continuous content freshness.
/// Safe to call repeatedly — the singleton lock dedupes, and a watcher
/// already holding the lock means we do nothing.
pub fn spawn_watch_helper() {
    if !watch_enabled() {
        return;
    }

    // Avoid a redundant helper when the kernel says a watcher owns the lock.
    // This is only an optimization: run_watch repeats the authoritative
    // lifetime-held acquisition, closing the probe/spawn TOCTOU window.
    if let Some(dir) = contextstream_dir() {
        if singleton_lock_is_held_at(&dir) {
            return;
        }
    }

    let binary = watch_helper_binary();
    let mut command = std::process::Command::new(binary);
    command
        .arg("watch")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    if let Err(e) = command.spawn() {
        tracing::debug!("watch: failed to launch background watcher: {}", e);
    }
}

/// Resolve the binary used to launch the watcher: prefer the stable managed
/// helper path, fall back to the currently running executable.
fn watch_helper_binary() -> PathBuf {
    let managed = crate::setup::managed_binary_path();
    if managed.exists() {
        return managed;
    }
    std::env::current_exe().unwrap_or(managed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    /// Only the API router's own 404 for a path it lacks (or a method it does not serve) turns the
    /// bridge off. A checkout's project the caller may not open answers 404 too, and must not stop
    /// every other checkout's heartbeats and claims.
    #[test]
    fn only_the_routers_own_404_turns_the_bridge_off() {
        assert!(bridge_control_endpoint_unsupported(
            &mcp_types::Error::route_not_found("Endpoint not found")
        ));
        assert!(bridge_control_endpoint_unsupported(
            &mcp_types::Error::http(405, "Method not allowed")
        ));
        assert!(bridge_control_endpoint_unsupported(
            &mcp_types::Error::http(501, "Not implemented")
        ));
        assert!(!bridge_control_endpoint_unsupported(
            &mcp_types::Error::http(404, "Not found: Project not found")
        ));
        assert!(!bridge_control_endpoint_unsupported(
            &mcp_types::Error::http(403, "Forbidden")
        ));
    }

    fn target_for(folder: &str) -> WatchTarget {
        WatchTarget {
            folder_path: folder.to_string(),
            project_id: Uuid::from_u128(7),
            workspace_id: None,
        }
    }

    #[test]
    fn apply_watches_reports_only_the_roots_it_starts_watching() {
        let temp = tempdir().expect("tempdir");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let first = first.to_string_lossy().to_string();
        let second = second.to_string_lossy().to_string();

        let mut watcher = notify::recommended_watcher(|_: notify::Result<notify::Event>| {})
            .expect("a filesystem watcher");
        let mut watched = HashSet::new();

        let mut started = apply_watches(&mut watcher, &mut watched, &[target_for(&first)]);
        started.sort();
        assert_eq!(started, std::slice::from_ref(&first));

        // Nothing is new on the next pass, then one more root appears.
        assert!(apply_watches(&mut watcher, &mut watched, &[target_for(&first)]).is_empty());
        let started = apply_watches(
            &mut watcher,
            &mut watched,
            &[target_for(&first), target_for(&second)],
        );
        assert_eq!(started, [second]);
    }

    #[test]
    fn a_folder_that_holds_everything_is_not_watched_but_a_project_in_it_is() {
        let temp = tempdir().expect("tempdir");
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let temporary = base.join("temporary");
        let home = base.join("homes/person");
        let other_home = base.join("homes/other");
        let projects = [
            home.join("project"),
            home.join("Documents"),
            temporary.join("project"),
        ];
        for folder in projects.iter().chain([&other_home]) {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::create_dir_all(other_home.join(".contextstream")).unwrap();
        std::fs::write(other_home.join(".contextstream/credentials.json"), "{}").unwrap();
        let places = crate::project_folder::Places {
            home: Some(home.clone()),
            temporary: vec![temporary.clone()],
            personal: vec![home.join("Documents")],
        };
        let targets: Vec<WatchTarget> = [
            Path::new("/"),
            &base.join("homes"),
            &home,
            &other_home,
            &temporary,
        ]
        .into_iter()
        .chain(projects.iter().map(PathBuf::as_path))
        .map(|folder| target_for(&folder.to_string_lossy()))
        .collect();

        let watched: Vec<PathBuf> = watchable_targets(&targets, &places)
            .into_iter()
            .map(|target| PathBuf::from(target.folder_path))
            .collect();
        assert_eq!(watched, projects);
    }

    #[test]
    fn a_new_root_is_caught_up_once_and_only_after_it_is_indexed() {
        let now = Instant::now();
        let folder = "/work/app".to_string();
        let targets = vec![target_for(&folder)];
        let mut queue = CatchUpQueue::default();
        queue.add(std::slice::from_ref(&folder), now);

        // Not indexed yet: it keeps waiting and nothing is scanned.
        assert!(queue.take_ready(&targets, now, |_| false).is_empty());
        assert!(queue.take_ready(&targets, now, |_| false).is_empty());
        assert_eq!(queue.waiting.len(), 1);

        // Indexed: scanned once, then it is gone.
        assert_eq!(
            queue.take_ready(&targets, now, |_| true),
            std::slice::from_ref(&folder)
        );
        assert!(queue.take_ready(&targets, now, |_| true).is_empty());
        assert!(queue.waiting.is_empty());

        // Adding a root again does not move its original deadline.
        queue.add(std::slice::from_ref(&folder), now);
        queue.add(std::slice::from_ref(&folder), now + Duration::from_secs(60));
        assert_eq!(queue.waiting[&folder], now);
    }

    #[test]
    fn a_root_that_never_gets_indexed_or_disappears_stops_waiting() {
        let now = Instant::now();
        let folder = "/work/app".to_string();
        let targets = vec![target_for(&folder)];

        let mut waited_too_long = CatchUpQueue::default();
        waited_too_long.add(std::slice::from_ref(&folder), now);
        let later = now + CATCH_UP_MAX_WAIT + Duration::from_secs(1);
        assert!(waited_too_long
            .take_ready(&targets, later, |_| true)
            .is_empty());
        assert!(waited_too_long.waiting.is_empty());

        let mut vanished = CatchUpQueue::default();
        vanished.add(std::slice::from_ref(&folder), now);
        assert!(vanished.take_ready(&[], now, |_| true).is_empty());
        assert!(vanished.waiting.is_empty());
    }

    #[test]
    fn a_checkout_counts_as_indexed_only_for_its_own_project() {
        let temp = tempdir().expect("tempdir");
        let folder = temp.path().join("app");
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.to_string_lossy().to_string();
        let project = Uuid::from_u128(7);
        let registry = json!({
            "projects": { folder.clone(): { "project_id": project.to_string() } }
        });

        assert!(root_is_indexed(Some(&registry), &folder, project));
        assert!(!root_is_indexed(
            Some(&registry),
            &folder,
            Uuid::from_u128(8)
        ));
        assert!(!root_is_indexed(
            Some(&registry),
            temp.path().join("other").to_str().unwrap(),
            project
        ));
        assert!(!root_is_indexed(None, &folder, project));
        assert!(!root_is_indexed(Some(&json!({})), &folder, project));
    }

    fn ws() -> Uuid {
        Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap()
    }
    fn pid_a() -> Uuid {
        Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap()
    }
    fn pid_b() -> Uuid {
        Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap()
    }

    #[test]
    fn singleton_lock_is_exclusive_for_guard_lifetime_and_heartbeat_is_separate() {
        let directory = tempdir().expect("tempdir");
        let first = acquire_singleton_lock_at(directory.path()).expect("first lock");

        assert!(singleton_lock_is_held_at(directory.path()));
        assert!(
            acquire_singleton_lock_at(directory.path()).is_none(),
            "a second watcher must not acquire the same machine lock"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join(WATCH_LOCK_FILE)).unwrap(),
            "",
            "heartbeat metadata must never be written into the locked inode"
        );
        let heartbeat = read_json_file(&directory.path().join(WATCH_HEARTBEAT_FILE))
            .expect("heartbeat metadata");
        assert_eq!(
            heartbeat.get("pid").and_then(Value::as_u64),
            Some(std::process::id() as u64)
        );
        assert_eq!(
            heartbeat
                .get("owner_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok()),
            Some(first.owner_id)
        );
        assert_eq!(
            heartbeat.get("role").and_then(Value::as_str),
            Some(WATCH_HEARTBEAT_ROLE)
        );
        assert_eq!(
            heartbeat.get("target_count").and_then(Value::as_u64),
            Some(0)
        );

        drop(first);
        assert!(!directory.path().join(WATCH_HEARTBEAT_FILE).exists());
        assert!(!singleton_lock_is_held_at(directory.path()));
        assert!(acquire_singleton_lock_at(directory.path()).is_some());
    }

    #[test]
    fn graceful_stop_is_bound_to_the_exact_lock_owner() {
        let directory = tempdir().expect("tempdir");
        let first = acquire_singleton_lock_at(directory.path()).expect("first lock");
        assert!(request_sync_bridge_stop_at(directory.path()).expect("request stop"));
        assert!(consume_sync_bridge_stop_request_at(
            directory.path(),
            &first
        ));
        assert!(!directory.path().join(WATCH_STOP_REQUEST_FILE).exists());

        let stale = WatchStopRequest {
            schema_version: WATCH_HEARTBEAT_SCHEMA_VERSION,
            role: WATCH_HEARTBEAT_ROLE.to_string(),
            pid: first.pid,
            owner_id: Uuid::new_v4(),
            requested_at: chrono::Utc::now().to_rfc3339(),
        };
        let mut raw = serde_json::to_string(&stale).unwrap();
        raw.push('\n');
        crate::setup::safe_edit::write_owned_file_if_changed(
            &directory.path().join(WATCH_STOP_REQUEST_FILE),
            &raw,
        )
        .unwrap();
        assert!(!consume_sync_bridge_stop_request_at(
            directory.path(),
            &first
        ));
        assert!(directory.path().join(WATCH_STOP_REQUEST_FILE).exists());
    }

    #[test]
    fn link_audit_request_needs_a_running_bridge_and_waits_out_a_running_audit_or_cooldown() {
        let directory = tempdir().expect("tempdir");
        let marker = directory.path().join(LINK_AUDIT_REQUEST_FILE);
        assert!(!request_link_audit_at(directory.path()).unwrap());
        assert!(!marker.exists());

        let _lock = acquire_singleton_lock_at(directory.path()).expect("lock");
        assert!(request_link_audit_at(directory.path()).unwrap());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "link-audit\n");

        let now = Instant::now();
        assert!(!take_link_audit_request_at(
            directory.path(),
            true,
            None,
            now
        ));
        assert!(!take_link_audit_request_at(
            directory.path(),
            false,
            Some(now),
            now + Duration::from_secs(60)
        ));
        assert!(marker.exists(), "a request left in place is taken later");
        assert!(take_link_audit_request_at(
            directory.path(),
            false,
            Some(now),
            now + LINK_AUDIT_REQUEST_COOLDOWN
        ));
        assert!(!marker.exists());
        assert!(!take_link_audit_request_at(
            directory.path(),
            false,
            None,
            now
        ));
    }

    #[test]
    fn reload_request_is_one_shot_and_contains_no_scope_data() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join(WATCH_RELOAD_REQUEST_FILE);
        crate::setup::safe_edit::write_owned_file_if_changed(&path, "reload\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "reload\n");
        assert!(consume_sync_bridge_reload_request_at(directory.path()));
        assert!(!consume_sync_bridge_reload_request_at(directory.path()));
    }

    #[test]
    fn bridge_health_is_fresh_and_privacy_bounded_while_the_lock_is_held() {
        // watch_enabled_respects_opt_out sets CONTEXTSTREAM_WATCH=0 under this
        // lock; reading it unlocked answered "Disabled" when the two ran at
        // once (the 1.0.47 release gate).
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempdir().expect("tempdir");
        let lock = acquire_singleton_lock_at(directory.path()).expect("lock");
        lock.write_heartbeat(3);

        let health = sync_bridge_health_at(directory.path(), chrono::Utc::now());
        assert_eq!(health.state, SyncBridgeHealthState::Running);
        assert_eq!(health.lock_held, Some(true));
        assert!(health.heartbeat_fresh);
        assert_eq!(health.target_count, 3);
        assert_eq!(health.role, WATCH_HEARTBEAT_ROLE);
        assert_eq!(health.version.as_deref(), Some(VERSION));
        let serialized = serde_json::to_string(&health).unwrap();
        assert!(!serialized.contains(directory.path().to_string_lossy().as_ref()));
        assert!(!serialized.contains(&lock.owner_id.to_string()));
    }

    #[test]
    fn stale_heartbeat_is_degraded_and_health_probe_never_creates_state() {
        // watch_enabled_respects_opt_out sets CONTEXTSTREAM_WATCH=0 under this
        // lock; reading it unlocked answered "Disabled" when the two ran at
        // once (the 1.0.47 release gate).
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempdir().expect("tempdir");
        let state_dir = directory.path().join("not-created");
        let stopped = sync_bridge_health_at(&state_dir, chrono::Utc::now());
        assert_eq!(stopped.state, SyncBridgeHealthState::Stopped);
        assert!(
            !state_dir.exists(),
            "doctor-style health probes are read-only"
        );

        let lock = acquire_singleton_lock_at(directory.path()).expect("lock");
        let heartbeat = WatchHeartbeat {
            schema_version: WATCH_HEARTBEAT_SCHEMA_VERSION,
            role: WATCH_HEARTBEAT_ROLE.to_string(),
            version: VERSION.to_string(),
            pid: lock.pid,
            owner_id: lock.owner_id,
            target_count: 2,
            refreshed_at: (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339(),
        };
        std::fs::write(
            directory.path().join(WATCH_HEARTBEAT_FILE),
            serde_json::to_string(&heartbeat).unwrap(),
        )
        .unwrap();

        let degraded = sync_bridge_health_at(directory.path(), chrono::Utc::now());
        assert_eq!(degraded.state, SyncBridgeHealthState::Degraded);
        assert_eq!(degraded.lock_held, Some(true));
        assert!(!degraded.heartbeat_fresh);
        assert_eq!(degraded.target_count, 2);
    }

    #[test]
    fn hosted_refresh_claim_requires_exact_checkout_project_and_workspace() {
        let target = WatchTarget {
            folder_path: "/repo/worktree-a".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let authorized = vec![AuthorizedBridgeTarget {
            target: target.clone(),
            registration: SyncBridgeCheckoutRegistration {
                checkout_id: "checkout-v1:44444444-4444-4444-8444-444444444444".to_string(),
                checkout_locator:
                    "checkout-locator-v1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .to_string(),
                project_id: pid_a(),
                workspace_id: ws(),
                repository_fingerprint: "git-common-dir-v1:55555555-5555-4555-8555-555555555555"
                    .to_string(),
                repository_identity: Some("git-remote-v1:github.com/acme/mcp".to_string()),
                git_ref_kind: "branch".to_string(),
                git_branch: Some("main".to_string()),
                git_commit_sha: Some("0123456789abcdef".to_string()),
                git_commit_timestamp: Some("2026-07-29T00:00:00Z".to_string()),
                is_default_branch: Some(true),
                dirty: Some(false),
                captured_at: "2026-07-29T00:00:01Z".to_string(),
            },
        }];
        let claim = SyncBridgeRefreshClaim {
            request_id: "request-1".to_string(),
            checkout_id: authorized[0].registration.checkout_id.clone(),
            project_id: pid_a(),
            workspace_id: ws(),
            lease_token: "lease-1".to_string(),
            force: true,
            reason: Some("project.index".to_string()),
            expires_at: None,
        };
        assert_eq!(target_for_refresh_claim(&claim, &authorized), Some(&target));

        let mut wrong_project = claim.clone();
        wrong_project.project_id = pid_b();
        assert!(target_for_refresh_claim(&wrong_project, &authorized).is_none());
        let mut wrong_workspace = claim.clone();
        wrong_workspace.workspace_id = Uuid::new_v4();
        assert!(target_for_refresh_claim(&wrong_workspace, &authorized).is_none());
        let mut empty_lease = claim;
        empty_lease.lease_token.clear();
        assert!(target_for_refresh_claim(&empty_lease, &authorized).is_none());
    }

    #[test]
    fn hosted_refresh_ack_summary_is_path_free_and_bounded() {
        let pending_job = Uuid::new_v4();
        let result = serde_json::json!({
            "committed": false,
            "scan_complete": true,
            "files_uploaded": 4,
            "files_indexed": 3,
            "files_skipped": 1,
            "files_failed": 0,
            "pending_jobs": 1,
            "job_ids": [
                pending_job,
                "not-a-job-uuid",
                "/home/alice/private/repo/job-id"
            ],
            "server_processing_status": "in_progress",
            "progress_urls": ["/api/v1/projects/private/ingest/jobs/secret"],
            "local_root": "/home/alice/private/repo",
            "errors": [{"path": "/home/alice/private/repo/secret.rs"}],
        });
        let summary = bridge_ingest_summary(&result);
        assert_eq!(summary["schema_version"], 1);
        assert_eq!(summary["committed"], false);
        assert_eq!(summary["files_indexed"], 3);
        assert_eq!(summary["job_ids"], serde_json::json!([pending_job]));
        assert_eq!(summary["server_processing_status"], "in_progress");
        let serialized = summary.to_string();
        assert!(!serialized.contains("/home/alice"));
        assert!(!serialized.contains("progress_urls"));
        assert!(summary.get("errors").is_none());
    }

    #[test]
    fn hosted_refresh_ack_detail_distinguishes_each_nonterminal_state() {
        let completed = serde_json::json!({
            "committed": true,
            "scan_complete": true,
            "pending_jobs": 0,
            "job_ids": [Uuid::new_v4()],
        });
        let completed_summary = bridge_ingest_summary(&completed);
        assert_eq!(
            hosted_refresh_ack_detail(&completed, &completed_summary),
            None
        );

        let incomplete = serde_json::json!({
            "committed": true,
            "scan_complete": false,
            "pending_jobs": 0,
        });
        let incomplete_summary = bridge_ingest_summary(&incomplete);
        assert_eq!(
            hosted_refresh_ack_detail(&incomplete, &incomplete_summary),
            Some("scan_incomplete")
        );

        let pending_job = serde_json::json!({
            "committed": false,
            "scan_complete": true,
            "pending_jobs": 1,
            "job_ids": [Uuid::new_v4()],
        });
        let pending_summary = bridge_ingest_summary(&pending_job);
        assert_eq!(
            hosted_refresh_ack_detail(&pending_job, &pending_summary),
            Some("server_jobs_pending")
        );

        let unconfirmed = serde_json::json!({
            "committed": false,
            "scan_complete": true,
            "pending_jobs": 0,
            "job_ids": [],
        });
        let unconfirmed_summary = bridge_ingest_summary(&unconfirmed);
        assert_eq!(
            hosted_refresh_ack_detail(&unconfirmed, &unconfirmed_summary),
            Some("commit_unconfirmed")
        );
    }

    #[test]
    fn hosted_refresh_closes_the_full_checkout_scan_epoch() {
        let target = WatchTarget {
            folder_path: "/repo/worktree-a".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let params = hosted_refresh_ingest_params(&target, true, false);

        assert_eq!(params.path, target.folder_path);
        assert_eq!(params.project_id, Some(target.project_id));
        assert_eq!(params.workspace_id, target.workspace_id);
        assert_eq!(params.force, Some(true));
        assert_eq!(params.max_files, None);
        assert_eq!(params.background, Some(true));
        assert_eq!(params.origin.as_deref(), Some("hosted_refresh"));
        assert_eq!(params.reroot, None);
        assert_eq!(params.rebuild_unchanged, Some(false));
    }

    // A forced `project(action="index"|"ingest_local")` through the hosted MCP
    // asks the server to rebuild unchanged files; a sync bridge's first
    // refresh of a checkout is forced only to scan it completely, and must not
    // make the account pay to embed the whole checkout again.
    #[test]
    fn only_a_forced_refresh_a_person_asked_for_rebuilds_unchanged_files() {
        let claim = |force: bool, reason: Option<&str>| SyncBridgeRefreshClaim {
            request_id: "request-1".to_string(),
            checkout_id: "checkout-v1:44444444-4444-4444-8444-444444444444".to_string(),
            project_id: pid_a(),
            workspace_id: ws(),
            lease_token: "lease-1".to_string(),
            force,
            reason: reason.map(str::to_string),
            expires_at: None,
        };
        assert!(refresh_rebuilds_unchanged(&claim(
            true,
            Some("project.index")
        )));
        assert!(refresh_rebuilds_unchanged(&claim(
            true,
            Some("project.ingest_local")
        )));
        assert!(!refresh_rebuilds_unchanged(&claim(
            true,
            Some("bridge.enrollment")
        )));
        assert!(!refresh_rebuilds_unchanged(&claim(true, None)));
        assert!(!refresh_rebuilds_unchanged(&claim(
            false,
            Some("project.index")
        )));
        assert!(!refresh_rebuilds_unchanged(&claim(
            true,
            Some("search.checkout_scope_refresh")
        )));
    }

    /// A lost event marked every checkout there is, and all of them were scanned.
    #[test]
    fn a_full_channel_asks_for_a_scan_of_the_checkouts_whose_events_it_dropped() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(PathBuf::from("already-queued.rs")).unwrap();
        let roots = vec!["/repo/a".to_string(), "/repo/b".to_string()];

        let dropped = forward_notify_paths(
            vec![
                PathBuf::from("/repo/a/node_modules/x/index.js"),
                PathBuf::from("/repo/b/overflowed.rs"),
                PathBuf::from("/elsewhere/too.rs"),
            ],
            &tx,
        );
        assert_eq!(
            dropped,
            [
                PathBuf::from("/repo/b/overflowed.rs"),
                PathBuf::from("/elsewhere/too.rs")
            ],
            "a file no index holds takes no place in a full channel"
        );
        assert_eq!(roots_missing(&dropped, &roots), ["/repo/b"]);

        rx.try_recv().unwrap();
        assert!(forward_notify_paths(vec![PathBuf::from("/repo/a/x.rs")], &tx).is_empty());
        rx.close();
        let gone = vec![PathBuf::from("/repo/a/y.rs")];
        assert_eq!(forward_notify_paths(gone.clone(), &tx), gone);
    }

    #[test]
    fn what_is_missed_at_a_path_is_missed_by_the_closest_checkout_and_those_below() {
        let roots: Vec<String> = ["/repo", "/repo/a", "/repo/a/sub", "/repo/ab", "/other"]
            .map(String::from)
            .to_vec();
        let missing = |path: &str| roots_missing(&[PathBuf::from(path)], &roots);
        assert_eq!(missing("/repo/x/new-folder"), ["/repo"]);
        assert_eq!(
            missing("/repo/a/src"),
            ["/repo/a"],
            "not the checkout above it"
        );
        assert_eq!(missing("/repo/a"), ["/repo/a", "/repo/a/sub"]);
        assert_eq!(missing("/repo/a/.git/objects/00"), [""; 0]);
        assert_eq!(missing("/elsewhere"), [""; 0]);
        assert_eq!(
            roots_missing(
                &["/repo/ab/one", "/repo/ab/two", "/other/three"].map(PathBuf::from),
                &roots
            ),
            ["/repo/ab", "/other"]
        );
    }

    #[test]
    fn lost_events_are_written_down_together_and_kept_until_that_worked() {
        let start = Instant::now();
        let mut lost = LostEvents::default();
        lost.settle(start, |_| panic!("nothing was lost"));
        lost.note(Vec::new(), "a folder of nobody");
        lost.settle(start, |_| panic!("nothing was lost"));

        for _ in 0..500 {
            lost.note(vec!["/repo/b".to_string(), "/repo/a".to_string()], "full");
        }
        lost.note(vec!["/repo/b".to_string()], "full");
        let mut written = Vec::new();
        lost.settle(start, |roots| {
            written.push(roots.to_vec());
            0
        });
        assert_eq!(
            written,
            [["/repo/a", "/repo/b"]],
            "one write for all of them"
        );
        assert_eq!(lost.times, 0, "reported");

        // The ledger could not be written: asked again at the next look.
        lost.settle(start + FLUSH_TICK, |roots| {
            written.push(roots.to_vec());
            roots.len()
        });
        assert_eq!(written.len(), 2);
        lost.settle(start + FLUSH_TICK * 2, |_| panic!("all of it is written"));

        // Losses that go on are written each time, and reported once a minute.
        lost.note(vec!["/repo/a".to_string()], "full");
        lost.settle(start + secs(30), |roots| roots.len());
        assert_eq!((lost.roots.len(), lost.times), (0, 1));
        lost.note(vec!["/repo/a".to_string()], "full");
        lost.settle(start + LOST_EVENTS_REPORT_INTERVAL, |roots| roots.len());
        assert_eq!((lost.roots.len(), lost.times), (0, 0));
    }

    #[test]
    fn waiting_events_are_recorded_together_and_each_path_once() {
        let target = |folder: &str| WatchTarget {
            folder_path: folder.to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let targets = vec![target("/repo/a"), target("/repo/b")];
        let (tx, mut rx) = tokio::sync::mpsc::channel(EVENT_CHANNEL_CAP);
        for path in [
            "/repo/b/one.rs",
            "/repo/a/two.rs",
            "/repo/a/two.rs",
            "/repo/a/node_modules/x/index.js",
            "/elsewhere/three.rs",
            "/repo/a/four.rs",
        ] {
            tx.try_send(PathBuf::from(path)).unwrap();
        }
        let first = rx.try_recv().unwrap();
        let paths = waiting_paths(first, &mut rx);
        assert_eq!(paths.len(), 6);
        let changed: Vec<_> = changed_by_target(paths, &targets)
            .into_iter()
            .map(|(target, paths)| (target.folder_path.as_str(), paths))
            .collect();
        assert_eq!(
            changed,
            vec![
                ("/repo/b", vec![PathBuf::from("/repo/b/one.rs")]),
                (
                    "/repo/a",
                    vec![
                        PathBuf::from("/repo/a/two.rs"),
                        PathBuf::from("/repo/a/four.rs")
                    ]
                ),
            ]
        );

        for n in 0..EVENT_BATCH_MAX + 1 {
            tx.try_send(PathBuf::from(format!("/repo/a/{n}.rs")))
                .unwrap();
        }
        let first = rx.try_recv().unwrap();
        assert_eq!(waiting_paths(first, &mut rx).len(), EVENT_BATCH_MAX);
        assert!(rx.try_recv().is_ok(), "the rest waits for the next round");
    }

    #[test]
    fn changed_files_are_gathered_for_a_second_and_no_upload_waits_for_it() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let file = |name: &str| PathBuf::from(format!("/repo/a/{name}"));
        let mut gathered = GatheredChanges::default();
        assert!(!gathered.is_due(at(0)), "nothing came");

        // A file written 50 times a second, and one more: one record of both.
        for n in 0..50 {
            gathered.add(vec![file("log.txt")], at(n * 20));
            assert!(!gathered.is_due(at(n * 20)));
        }
        gathered.add(vec![file("lib.rs")], at(990));
        assert!(gathered.is_due(at(1_000)));
        let files = gathered.take();
        assert_eq!(files.len(), 2);
        assert_eq!(files[&file("log.txt")], at(980), "its last event counts");
        assert!(!gathered.is_due(at(5_000)), "all of it is taken");
        assert!(CHANGES_RECORD_INTERVAL < DEBOUNCE);

        // The next second starts with the next event, and a flood ends it early.
        gathered.add(vec![file("lib.rs")], at(7_000));
        assert!(!gathered.is_due(at(7_500)));
        let flood = (0..CHANGES_GATHERED_MAX).map(|n| file(&n.to_string()));
        gathered.add(flood.collect(), at(7_600));
        assert!(gathered.is_due(at(7_600)));
    }

    #[test]
    fn a_checkout_is_due_after_its_own_last_event() {
        let target = WatchSim::new().target;
        let pending = Mutex::new(HashMap::new());
        let key = watch_target_key(&target);
        let start = Instant::now();
        let file = |n: usize| PathBuf::from(format!("/repo/held-checkout/{n}.rs"));
        queue_changes(&pending, &target, vec![file(1)], false, start);
        queue_changes(&pending, &target, vec![file(2)], false, start + secs(1));
        {
            let queue = pending.lock().unwrap();
            assert_eq!(queue[&key].deadline, start + secs(1));
            assert_eq!(
                (queue[&key].changed.len(), queue[&key].force_full),
                (2, false)
            );
        }
        let many = (0..5_000).map(file).collect();
        queue_changes(&pending, &target, many, false, start + secs(2));
        let queue = pending.lock().unwrap();
        assert_eq!(queue[&key].changed.len(), WATCH_TARGETED_MAX + 1);
        assert!(queue[&key].force_full, "so many are a scan's work");
    }

    /// The kernel's queue ran over: notify reports a rescan, on Linux without a
    /// path. The event went through as one without paths, so nothing was scanned.
    #[test]
    fn lost_file_events_ask_for_a_full_scan_of_the_roots_they_are_about() {
        use notify::event::{Event, EventKind, Flag, MetadataKind, ModifyKind};
        let roots = vec!["/repo/a".to_string(), "/repo/ab".to_string()];
        let lost = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert_eq!(roots_to_rescan(&lost, &roots), Some(roots.clone()));

        let one = vec!["/repo/a".to_string()];
        let below = lost.clone().add_path(PathBuf::from("/repo/a/src"));
        assert_eq!(roots_to_rescan(&below, &roots), Some(one.clone()));
        let above = lost.clone().add_path(PathBuf::from("/repo"));
        assert_eq!(roots_to_rescan(&above, &roots), Some(roots.clone()));
        let elsewhere = lost.clone().add_path(PathBuf::from("/other"));
        assert_eq!(roots_to_rescan(&elsewhere, &roots), Some(roots.clone()));

        // Its kind does not matter, and an event that lost nothing asks for none.
        let quiet = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        let quiet = Event::new(quiet).add_path(PathBuf::from("/repo/a/x.rs"));
        assert_eq!(roots_to_rescan(&quiet, &roots), None);
        let lost_quiet = quiet.set_flag(Flag::Rescan);
        assert_eq!(roots_to_rescan(&lost_quiet, &roots), Some(one));
    }

    #[test]
    fn root_only_startup_obligation_reaches_full_flush_queue_without_paths() {
        let target = WatchTarget {
            folder_path: "/repo/root-only".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let pending = Arc::new(Mutex::new(HashMap::new()));
        enqueue_watch_snapshot(
            &pending,
            &target,
            dirty_drain::WatchDirtySnapshot {
                path_versions: Default::default(),
                root_version: Some(Uuid::new_v4().to_string()),
                force_full: true,
            },
        );
        pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(&watch_target_key(&target))
            .expect("root-only pending project")
            .deadline = Instant::now();

        let due = take_due_watch_projects(
            &pending,
            &Arc::new(Mutex::new(HashSet::new())),
            &IngestHolds::default(),
            &FullScanRests::default(),
            Instant::now(),
        );
        assert_eq!(due.len(), 1);
        let (due_target, changed, force_full) = &due[0];
        assert_eq!(due_target, &target);
        assert!(changed.is_empty());
        assert!(*force_full);
        assert_eq!(
            watch_submission_mode(*force_full, false, changed.len()),
            PendingSubmissionMode::Full
        );
    }

    #[test]
    fn reads_and_metadata_only_events_do_not_queue_uploads() {
        use notify::event::{
            AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind,
            RenameMode,
        };
        use notify::EventKind;
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Permissions)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
        ] {
            assert!(!event_may_change_content(&kind), "{kind:?}");
        }
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::File),
            EventKind::Any,
            EventKind::Other,
        ] {
            assert!(event_may_change_content(&kind), "{kind:?}");
        }
    }

    #[test]
    fn debounce_and_inflight_state_are_isolated_per_checkout_root() {
        let first = WatchTarget {
            folder_path: "/repo/worktree-a".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let second = WatchTarget {
            folder_path: "/repo/worktree-b".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let pending = Arc::new(Mutex::new(HashMap::new()));
        for target in [&first, &second] {
            enqueue_watch_retry(
                &pending,
                target,
                WatchSubmissionRetry {
                    paths: vec![format!("{}/src/lib.rs", target.folder_path)],
                    mode: PendingSubmissionMode::Targeted,
                },
            );
            pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_mut(&watch_target_key(target))
                .expect("pending checkout")
                .deadline = Instant::now();
        }

        let inflight = Arc::new(Mutex::new(HashSet::from([watch_target_key(&first)])));
        let due = take_due_watch_projects(
            &pending,
            &inflight,
            &IngestHolds::default(),
            &FullScanRests::default(),
            Instant::now(),
        );
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, second);
        assert!(
            pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains_key(&watch_target_key(&first)),
            "an in-flight worktree must retain only its own obligation"
        );
    }

    /// Drives the real queue, hold and outcome code on a virtual clock. The
    /// `api` closure stands in for the ingest endpoint and answers each
    /// submission the way the client reports it.
    struct WatchSim {
        target: WatchTarget,
        pending: Arc<Mutex<HashMap<WatchTargetKey, PendingProject>>>,
        inflight: Arc<Mutex<HashSet<WatchTargetKey>>>,
        holds: IngestHolds,
        rests: FullScanRests,
        start: Instant,
        now: Instant,
        /// Re-queued on every job-reconcile tick while set, like durable
        /// dirty paths re-seeded by `reconcile_watch_targets`.
        reseed: Option<WatchSubmissionRetry>,
        /// File events are lost all the time: what is re-queued stays asked for
        /// after a scan as well.
        losing: bool,
        submissions: Vec<(Duration, HashSet<PathBuf>, bool)>,
    }

    impl WatchSim {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                target: WatchTarget {
                    folder_path: "/repo/held-checkout".to_string(),
                    project_id: pid_a(),
                    workspace_id: Some(ws()),
                },
                pending: Arc::new(Mutex::new(HashMap::new())),
                inflight: Arc::new(Mutex::new(HashSet::new())),
                holds: IngestHolds::default(),
                rests: FullScanRests::default(),
                start,
                now: start,
                reseed: None,
                losing: false,
                submissions: Vec::new(),
            }
        }

        fn edit(&self, path: &str, mode: PendingSubmissionMode) {
            enqueue_watch_retry(
                &self.pending,
                &self.target,
                WatchSubmissionRetry {
                    paths: vec![path.to_string()],
                    mode,
                },
            );
        }

        fn run_until<F>(&mut self, elapsed: Duration, api: &mut F)
        where
            F: FnMut(usize) -> std::result::Result<(), mcp_types::Error>,
        {
            let reconcile_ticks = JOB_RECONCILE_INTERVAL.as_millis() / FLUSH_TICK.as_millis();
            while self.now < self.start + elapsed {
                self.now += FLUSH_TICK;
                let tick = (self.now - self.start).as_millis() / FLUSH_TICK.as_millis();
                if tick.is_multiple_of(reconcile_ticks) {
                    if let Some(retry) = self.reseed.clone() {
                        enqueue_watch_retry(&self.pending, &self.target, retry);
                    }
                }
                for (target, changed, force_full) in take_due_watch_projects(
                    &self.pending,
                    &self.inflight,
                    &self.holds,
                    &self.rests,
                    self.now,
                ) {
                    self.submissions
                        .push((self.now - self.start, changed.clone(), force_full));
                    let outcome = match api(self.submissions.len()) {
                        Ok(()) => {
                            // As in `flush_project_full`; here a scan takes no time.
                            if watch_submission_mode(force_full, false, changed.len())
                                == PendingSubmissionMode::Full
                            {
                                let key = watch_target_key(&target);
                                rest_after_full_scan(
                                    &self.rests,
                                    key,
                                    (self.now, self.now),
                                    true,
                                    0,
                                );
                            }
                            self.reseed = self.reseed.take().filter(|_| self.losing);
                            WatchFlushOutcome::Sent(None)
                        }
                        Err(error) => WatchFlushOutcome::Failed(
                            WatchSubmissionRetry {
                                paths: changed
                                    .iter()
                                    .map(|path| path.to_string_lossy().into_owned())
                                    .collect(),
                                mode: if force_full {
                                    PendingSubmissionMode::Full
                                } else {
                                    PendingSubmissionMode::Targeted
                                },
                            },
                            IngestFailure::classify(&error),
                        ),
                    };
                    record_watch_flush_outcome(
                        &self.pending,
                        &self.holds,
                        &target,
                        outcome,
                        self.now,
                        0.0,
                    );
                }
            }
        }

        fn submission_times(&self) -> Vec<Duration> {
            self.submissions.iter().map(|(at, _, _)| *at).collect()
        }
    }

    fn secs(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    /// On a busy machine events are lost during every scan. One scan followed the
    /// other, 45 in ten minutes for each checkout, and none found a change.
    #[test]
    fn full_scans_rest_longer_and_longer_while_events_are_lost() {
        let mut sim = WatchSim::new();
        sim.losing = true;
        sim.reseed = Some(WatchSubmissionRetry {
            paths: Vec::new(),
            mode: PendingSubmissionMode::Full,
        });
        sim.run_until(secs(3600), &mut |_| Ok(()));
        let times = sim.submission_times();
        assert!(sim.submissions.iter().all(|(_, _, full)| *full));
        let pauses: Vec<Duration> = times.windows(2).map(|two| two[1] - two[0]).collect();
        let slack = JOB_RECONCILE_INTERVAL + DEBOUNCE + FLUSH_TICK;
        for (pause, rest) in pauses.iter().zip([10, 20, 40, 80, 160, 320, 600, 600]) {
            assert!(
                *pause >= secs(rest) && *pause <= secs(rest) + slack,
                "a pause of {pause:?} where the rest is {rest} s"
            );
        }
        assert_eq!(times.iter().filter(|at| **at <= secs(600)).count(), 6);
        assert!(
            times.len() <= 12,
            "{} scans in an hour, all of them needed no more than that",
            times.len()
        );
    }

    #[test]
    fn edited_files_are_sent_while_the_next_full_scan_waits() {
        let mut sim = WatchSim::new();
        let scan = |sim: &WatchSim| {
            enqueue_watch_retry(
                &sim.pending,
                &sim.target,
                WatchSubmissionRetry {
                    paths: Vec::new(),
                    mode: PendingSubmissionMode::Full,
                },
            )
        };
        let mut accept = |_| Ok(());
        for minute in 0..4 {
            scan(&sim);
            sim.run_until(secs(60 * (minute + 1)), &mut accept);
        }
        assert_eq!(sim.submissions.len(), 4);
        scan(&sim);
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Full,
        );
        let asked = sim.now;
        sim.run_until(asked - sim.start + secs(3), &mut accept);
        let (_, changed, full) = sim.submissions.last().unwrap();
        assert_eq!((sim.submissions.len(), *full), (5, false));
        assert_eq!(changed.len(), 1, "the edit went at once, without a scan");

        // The scan it waits for still comes, and brings no file twice.
        sim.run_until(asked - sim.start + secs(30), &mut accept);
        let (_, changed, full) = sim.submissions.last().unwrap();
        assert_eq!((sim.submissions.len(), *full), (6, true));
        assert!(changed.is_empty());

        // Many edited files are the scan's work: they wait for it.
        for n in 0..=WATCH_TARGETED_MAX {
            let path = format!("/repo/held-checkout/src/{n}.rs");
            sim.edit(&path, PendingSubmissionMode::Targeted);
        }
        let asked = sim.now;
        sim.run_until(asked - sim.start + secs(60), &mut accept);
        assert_eq!(sim.submissions.len(), 6);
        sim.run_until(asked - sim.start + secs(330), &mut accept);
        assert_eq!(sim.submissions.len(), 7);
        assert_eq!(sim.submissions[6].1.len(), WATCH_TARGETED_MAX + 1);
    }

    #[test]
    fn a_rest_starts_afresh_after_a_quiet_time_and_grows_with_the_scan() {
        let rests = FullScanRests::default();
        let key = watch_target_key(&WatchSim::new().target);
        let start = Instant::now();
        let rest = |started: Duration, took: Duration| {
            let ended = start + started + took;
            rest_after_full_scan(&rests, key.clone(), (start + started, ended), true, 0);
            full_scan_waits_until(&rests, &key, ended).unwrap() - ended
        };
        assert_eq!(rest(secs(0), secs(0)), FULL_SCAN_REST_MIN);
        assert_eq!(rest(secs(10), secs(0)), FULL_SCAN_REST_MIN * 2);
        assert_eq!(rest(secs(30), secs(20)), secs(100), "five times the scan");
        assert_eq!(rest(secs(150), secs(300)), FULL_SCAN_REST_MAX);
        assert_eq!(
            full_scan_waits_until(&rests, &key, start + secs(1050)),
            None,
            "the rest is over"
        );
        assert_eq!(
            rest(secs(1050) + FULL_SCAN_REST_MAX, secs(0)),
            FULL_SCAN_REST_MIN
        );
    }

    #[test]
    fn the_parts_of_a_large_scan_follow_each_other() {
        let rests = FullScanRests::default();
        let key = watch_target_key(&WatchSim::new().target);
        let start = Instant::now();
        let part = |at: u64, whole: bool, files: i64| {
            let now = start + secs(at);
            rest_after_full_scan(&rests, key.clone(), (now, now), whole, files);
            full_scan_waits_until(&rests, &key, now).map(|until| until - now)
        };
        assert_eq!(part(0, false, 20_000), None, "more to come");
        for at in 1..50 {
            let rest = part(at * 11, false, 0);
            assert_eq!(rest, Some(FULL_SCAN_REST_MIN), "it may pass over a part");
        }
        assert_eq!(part(600, false, 3), None);
        assert_eq!(part(601, true, 3), Some(FULL_SCAN_REST_MIN * 2));
        assert_eq!(part(622, true, 0), Some(FULL_SCAN_REST_MIN * 4));
    }

    fn rate_limited(retry_after: u64) -> mcp_types::Error {
        mcp_types::Error::RateLimited {
            message: "ingest paused".to_string(),
            retry_after: Some(retry_after),
        }
    }

    #[test]
    fn refused_ingest_is_sent_once_then_held_until_the_slow_recheck() {
        for status in [403, 401] {
            let mut sim = WatchSim::new();
            sim.edit(
                "/repo/held-checkout/src/lib.rs",
                PendingSubmissionMode::Targeted,
            );
            sim.reseed = Some(WatchSubmissionRetry {
                paths: vec!["/repo/held-checkout/src/lib.rs".to_string()],
                mode: PendingSubmissionMode::Targeted,
            });
            let mut refuse = |_| Err(mcp_types::Error::http(status, "refused"));

            // Edits and the 5 s reconcile keep re-queuing the path; none of
            // them may send it again before the recheck.
            sim.run_until(INGEST_DENIED_RECHECK - secs(1), &mut refuse);
            assert_eq!(
                sim.submissions.len(),
                1,
                "HTTP {status}: one attempt, then held"
            );
            let first = sim.submission_times()[0];
            assert!(
                first <= secs(2),
                "HTTP {status}: first attempt after the debounce"
            );

            sim.run_until(first + INGEST_DENIED_RECHECK + secs(1), &mut refuse);
            assert_eq!(sim.submissions.len(), 2, "HTTP {status}: the recheck");

            // Still refused: the next recheck is the slow ceiling.
            let second = sim.submission_times()[1];
            sim.run_until(second + INGEST_DENIED_RECHECK_MAX - secs(1), &mut refuse);
            assert_eq!(sim.submissions.len(), 2, "HTTP {status}: slow recheck");
            sim.run_until(second + INGEST_DENIED_RECHECK_MAX + secs(1), &mut refuse);
            assert_eq!(sim.submissions.len(), 3, "HTTP {status}");
        }
    }

    fn out_of_credits() -> mcp_types::Error {
        mcp_types::Error::InsufficientCredits {
            message: "You've run out of credits.".to_string(),
            required: Some(20),
            available: Some(3),
        }
    }

    #[test]
    fn a_credit_refusal_is_sent_once_then_held_and_rechecked_less_often() {
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        // The same edit is re-queued every 5 s (the job reconcile), as it is
        // while a refused batch's files stay dirty. None of it may be sent.
        sim.reseed = Some(WatchSubmissionRetry {
            paths: vec!["/repo/held-checkout/src/lib.rs".to_string()],
            mode: PendingSubmissionMode::Targeted,
        });
        let mut refuse = |_| Err(out_of_credits());

        sim.run_until(secs(5 * 60 - 1), &mut refuse);
        assert_eq!(sim.submissions.len(), 1, "one attempt, then held");
        let first = sim.submission_times()[0];
        assert!(first <= secs(2), "first attempt after the debounce");

        // First recheck after 5 minutes; still refused, the next is after 10.
        sim.run_until(first + secs(5 * 60) + secs(1), &mut refuse);
        assert_eq!(sim.submissions.len(), 2, "the 5 minute recheck");
        let second = sim.submission_times()[1];
        sim.run_until(second + secs(10 * 60) - secs(1), &mut refuse);
        assert_eq!(sim.submissions.len(), 2, "held for 10 minutes now");
        sim.run_until(second + secs(10 * 60) + secs(1), &mut refuse);
        assert_eq!(sim.submissions.len(), 3);

        // The wait stops growing at 30 minutes.
        let third = sim.submission_times()[2];
        sim.run_until(third + secs(20 * 60) + secs(1), &mut refuse);
        assert_eq!(sim.submissions.len(), 4);
        let fourth = sim.submission_times()[3];
        sim.run_until(fourth + secs(30 * 60) + secs(1), &mut refuse);
        assert_eq!(sim.submissions.len(), 5);
        let fifth = sim.submission_times()[4];
        sim.run_until(fifth + secs(30 * 60) + secs(1), &mut refuse);
        assert_eq!(sim.submissions.len(), 6, "30 minutes is the ceiling");
    }

    #[test]
    fn indexing_resumes_by_itself_once_credits_are_added() {
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        sim.reseed = Some(WatchSubmissionRetry {
            paths: vec!["/repo/held-checkout/src/lib.rs".to_string()],
            mode: PendingSubmissionMode::Targeted,
        });
        // Out of credits for the first attempt and its recheck, then credits
        // are added and the third attempt is accepted.
        let mut api = |attempt: usize| match attempt {
            1 | 2 => Err(out_of_credits()),
            _ => Ok(()),
        };
        sim.run_until(secs(60 * 60), &mut api);

        assert_eq!(sim.submissions.len(), 3, "refused twice, then accepted");
        let times = sim.submission_times();
        assert!(times[2] - times[1] >= secs(10 * 60), "{times:?}");
        assert!(
            sim.holds.lock().unwrap().is_empty(),
            "an accepted ingest ends the hold"
        );
        assert!(
            sim.pending.lock().unwrap().is_empty(),
            "the queued edit was sent, not dropped"
        );
    }

    #[test]
    fn a_managed_reload_rechecks_a_credit_hold_at_once() {
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        let mut refuse = |_: usize| Err(out_of_credits());
        sim.run_until(secs(30), &mut refuse);
        assert_eq!(sim.submissions.len(), 1);
        assert!(sim.holds.lock().unwrap().values().all(IngestHold::refused));

        refresh_ingest_holds(&sim.holds, std::slice::from_ref(&sim.target), true);
        assert!(sim.holds.lock().unwrap().is_empty());
    }

    #[test]
    fn credits_reserved_for_queued_work_stay_a_short_transient_backoff() {
        // 503 CREDITS_TEMPORARILY_RESERVED: the balance covers the request and
        // the holds settle by themselves, so it is not a credit refusal.
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        let mut reserved =
            |_: usize| Err(mcp_types::Error::http(503, "Credits temporarily reserved"));
        sim.run_until(secs(30), &mut reserved);
        assert!(
            sim.submissions.len() >= 3,
            "it keeps the 2 s..5 min transient backoff, not a 5 minute hold: {:?}",
            sim.submission_times()
        );
    }

    #[test]
    fn rate_limit_after_denials_holds_for_the_full_retry_after() {
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        let mut api = |attempt: usize| match attempt {
            1..=3 => Err(mcp_types::Error::http(403, "no write role")),
            4 => Err(rate_limited(120)),
            _ => Ok(()),
        };
        sim.run_until(secs(3 * 60 * 60), &mut api);

        let times = sim.submission_times();
        assert_eq!(times.len(), 5, "three denials, one 429, one accepted");
        let wait_after_429 = times[4] - times[3];
        assert!(
            wait_after_429 >= secs(120),
            "no request inside Retry-After: {wait_after_429:?}"
        );
        assert!(wait_after_429 <= secs(121), "{wait_after_429:?}");
        assert!(
            sim.holds.lock().unwrap().is_empty(),
            "an accepted ingest ends the hold"
        );
    }

    #[test]
    fn restored_access_flushes_preserved_paths_and_full_scan_once() {
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/a.rs",
            PendingSubmissionMode::Targeted,
        );
        let mut denied = |_: usize| Err(mcp_types::Error::http(403, "no write role"));
        sim.run_until(secs(5), &mut denied);
        assert_eq!(sim.submissions.len(), 1);

        // While held: another edit, and a lost-event full-scan obligation.
        sim.edit(
            "/repo/held-checkout/src/b.rs",
            PendingSubmissionMode::Targeted,
        );
        sim.reseed = Some(WatchSubmissionRetry {
            paths: Vec::new(),
            mode: PendingSubmissionMode::Full,
        });
        sim.run_until(secs(3 * 60), &mut denied);
        assert_eq!(sim.submissions.len(), 1, "nothing is sent while denied");

        // Access is granted and setup asks the bridge to reload.
        let mut accepted = |_: usize| Ok(());
        refresh_ingest_holds(&sim.holds, std::slice::from_ref(&sim.target), true);
        sim.run_until(secs(60 * 60), &mut accepted);

        assert_eq!(sim.submissions.len(), 2, "one flush once access returns");
        let (_, changed, force_full) = &sim.submissions[1];
        assert!(changed.contains(Path::new("/repo/held-checkout/src/a.rs")));
        assert!(changed.contains(Path::new("/repo/held-checkout/src/b.rs")));
        assert!(*force_full, "the full-scan obligation survives the hold");
        assert!(sim.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn transient_backoff_grows_and_resets_after_an_accepted_ingest() {
        let mut sim = WatchSim::new();
        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        let mut api = |attempt: usize| match attempt {
            1..=3 => Err(mcp_types::Error::http(503, "unavailable")),
            4 => Ok(()),
            _ => Err(mcp_types::Error::Timeout(60)),
        };
        sim.run_until(secs(60), &mut api);
        let times = sim.submission_times();
        assert_eq!(times.len(), 4);
        let gaps = times
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect::<Vec<_>>();
        for (gap, expected) in gaps.iter().zip([2, 4, 8]) {
            assert!(
                *gap >= secs(expected) && *gap <= secs(expected) + FLUSH_TICK,
                "gap {gap:?}, expected about {expected}s"
            );
        }

        sim.edit(
            "/repo/held-checkout/src/lib.rs",
            PendingSubmissionMode::Targeted,
        );
        sim.run_until(secs(64), &mut api);
        let times = sim.submission_times();
        assert_eq!(
            times.len(),
            6,
            "a fresh failure streak after the accepted ingest"
        );
        let reset_gap = times[5] - times[4];
        assert!(
            reset_gap >= secs(2) && reset_gap <= secs(2) + FLUSH_TICK,
            "backoff restarts at the minimum: {reset_gap:?}"
        );
    }

    #[test]
    fn hold_schedule_honours_the_server_and_caps_every_wait() {
        let denied = IngestFailure::Denied;
        assert_eq!(ingest_hold_delay(denied, 1, 0.0), INGEST_DENIED_RECHECK);
        assert_eq!(ingest_hold_delay(denied, 2, 0.0), INGEST_DENIED_RECHECK_MAX);
        assert_eq!(ingest_hold_delay(denied, 9, 0.0), INGEST_DENIED_RECHECK_MAX);
        assert_eq!(
            ingest_hold_delay(IngestFailure::Unauthorized, 1, 0.0),
            INGEST_DENIED_RECHECK
        );
        let limited = |retry_after| IngestFailure::RateLimited { retry_after };
        assert_eq!(ingest_hold_delay(limited(Some(120)), 1, 0.0), secs(120));
        assert_eq!(
            ingest_hold_delay(limited(None), 1, 0.0),
            INGEST_RATE_LIMIT_FALLBACK
        );
        assert_eq!(
            ingest_hold_delay(limited(Some(86_400)), 1, 0.0),
            INGEST_DENIED_RECHECK_MAX
        );
        let credits = |streak| ingest_hold_delay(IngestFailure::OutOfCredits, streak, 0.0);
        assert_eq!(
            [1, 2, 3, 4, 20].map(credits),
            [secs(300), secs(600), secs(1200), secs(1800), secs(1800)]
        );
        let transient = (1..=12)
            .map(|streak| ingest_hold_delay(IngestFailure::Transient, streak, 0.0))
            .collect::<Vec<_>>();
        assert_eq!(transient[0], INGEST_TRANSIENT_BACKOFF_MIN);
        assert!(transient.windows(2).all(|pair| pair[1] >= pair[0]));
        assert_eq!(transient[11], INGEST_TRANSIENT_BACKOFF_MAX);
        // Jitter only ever lengthens a wait, by at most a tenth.
        assert_eq!(ingest_hold_delay(limited(Some(120)), 1, 1.0), secs(132));
        assert_eq!(
            ingest_hold_delay(limited(Some(120)), 1, f64::NAN),
            secs(120)
        );
        let sampled = ingest_hold_jitter();
        assert!((0.0..=1.0).contains(&sampled));
    }

    #[test]
    fn remapped_or_removed_checkouts_drop_their_holds() {
        let target = WatchTarget {
            folder_path: "/repo/remapped".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let other = WatchTarget {
            folder_path: "/repo/paused".to_string(),
            project_id: pid_b(),
            workspace_id: Some(ws()),
        };
        let holds = IngestHolds::default();
        let hold = |failure, workspace_id| IngestHold {
            failure,
            until: Instant::now() + INGEST_DENIED_RECHECK,
            streak: 1,
            workspace_id,
        };
        let seed = || {
            let mut guard = holds.lock().unwrap();
            guard.clear();
            guard.insert(
                watch_target_key(&target),
                hold(IngestFailure::Denied, target.workspace_id),
            );
            guard.insert(
                watch_target_key(&other),
                hold(
                    IngestFailure::RateLimited {
                        retry_after: Some(120),
                    },
                    other.workspace_id,
                ),
            );
        };

        seed();
        refresh_ingest_holds(&holds, &[target.clone(), other.clone()], false);
        assert_eq!(
            holds.lock().unwrap().len(),
            2,
            "unchanged mappings keep holds"
        );

        // A reload rechecks refusals but keeps the server-requested pause.
        refresh_ingest_holds(&holds, &[target.clone(), other.clone()], true);
        let guard = holds.lock().unwrap();
        assert!(!guard.contains_key(&watch_target_key(&target)));
        assert!(guard.contains_key(&watch_target_key(&other)));
        drop(guard);

        // A new workspace binding, or an unmapped checkout, starts fresh.
        seed();
        let rebound = WatchTarget {
            workspace_id: Some(Uuid::new_v4()),
            ..target.clone()
        };
        refresh_ingest_holds(&holds, &[rebound], false);
        assert!(holds.lock().unwrap().is_empty());
    }

    #[test]
    fn collect_targets_unions_registries_and_dedupes_by_checkout_root() {
        let indexed = json!({
            "projects": {
                "/home/u/proj-a": { "project_id": pid_a().to_string() },
                "/home/u/proj-b": { "project_id": pid_b().to_string() },
            }
        });
        // mappings repeats proj-a (carrying workspace_id) and proj-b.
        let mappings = json!({
            "mappings": [
                { "path": "/home/u/proj-a", "project_id": pid_a().to_string(), "workspace_id": ws().to_string() },
                { "path": "/home/u/proj-b", "project_id": pid_b().to_string() },
            ]
        });

        let targets = collect_watch_targets(Some(&indexed), Some(&mappings), |_| true);
        assert_eq!(targets.len(), 2, "deduped by checkout root");
        let a = targets.iter().find(|t| t.project_id == pid_a()).unwrap();
        // workspace_id backfilled from mappings even though indexed lacked it.
        assert_eq!(a.workspace_id, Some(ws()));
    }

    #[test]
    fn collect_targets_skips_missing_dirs_and_entries_without_project_id() {
        let indexed = json!({
            "projects": {
                "/home/u/gone": { "project_id": pid_a().to_string() },
                "/home/u/keep": { "project_id": pid_b().to_string() },
                "/home/u/no-id": { "indexed_at": "2026-01-01T00:00:00Z" },
            }
        });
        let targets = collect_watch_targets(Some(&indexed), None, |p| p == "/home/u/keep");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].folder_path, "/home/u/keep");
    }

    #[test]
    fn collect_targets_keeps_every_root_for_one_project() {
        let indexed = json!({
            "projects": {
                "/home/u/clone-a": { "project_id": pid_a().to_string() },
                "/home/u/clone-b": { "project_id": pid_a().to_string() },
            }
        });
        let targets = collect_watch_targets(Some(&indexed), None, |_| true);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].project_id, pid_a());
        assert_eq!(targets[1].project_id, pid_a());
        assert_ne!(watch_target_key(&targets[0]), watch_target_key(&targets[1]));
    }

    #[test]
    fn watcher_requires_checkout_bound_config_that_agrees_with_registry() {
        let temp = tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        let fingerprint =
            mcp_session::checkout_identity::ensure_repository_fingerprint(temp.path()).unwrap();
        let config_dir = temp.path().join(".contextstream");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let target = WatchTarget {
            folder_path: temp.path().to_string_lossy().into_owned(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let write_config = |project_id: Uuid, checkout_root: Option<String>| {
            std::fs::write(
                config_dir.join("config.json"),
                serde_json::to_string(&json!({
                    "project_id": project_id.to_string(),
                    "workspace_id": ws().to_string(),
                    "checkout_root": checkout_root,
                    "repository_fingerprint": fingerprint.as_str(),
                }))
                .unwrap(),
            )
            .unwrap();
        };

        write_config(
            pid_a(),
            Some(crate::setup::canonical_checkout_root(temp.path())),
        );
        assert!(watch_target_matches_checkout_config(&target));

        write_config(
            pid_b(),
            Some(crate::setup::canonical_checkout_root(temp.path())),
        );
        assert!(!watch_target_matches_checkout_config(&target));

        write_config(pid_a(), None);
        assert!(!watch_target_matches_checkout_config(&target));

        std::fs::write(
            config_dir.join("config.json"),
            serde_json::to_string(&json!({
                "project_id": pid_a().to_string(),
                "checkout_root": crate::setup::canonical_checkout_root(temp.path()),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            !watch_target_matches_checkout_config(&target),
            "missing workspace ownership must fail closed"
        );

        write_config(
            pid_a(),
            Some(crate::setup::canonical_checkout_root(temp.path())),
        );
        let config_path = config_dir.join("config.json");
        let mut legacy: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("repository_fingerprint");
        std::fs::write(&config_path, serde_json::to_string(&legacy).unwrap()).unwrap();
        assert!(
            !watch_target_matches_checkout_config(&target),
            "legacy configs without repository identity must fail closed"
        );

        write_config(
            pid_a(),
            Some(crate::setup::canonical_checkout_root(temp.path())),
        );
        std::fs::remove_file(temp.path().join(".git/contextstream/repository-id")).unwrap();
        let replacement =
            mcp_session::checkout_identity::ensure_repository_fingerprint(temp.path()).unwrap();
        assert_ne!(replacement, fingerprint);
        assert!(
            !watch_target_matches_checkout_config(&target),
            "same-path repository replacement must fail closed"
        );
    }

    #[test]
    fn resolve_target_prefers_longest_prefix_for_nested_projects() {
        let targets = vec![
            WatchTarget {
                folder_path: "/home/u/proj".to_string(),
                project_id: pid_a(),
                workspace_id: None,
            },
            WatchTarget {
                folder_path: "/home/u/proj/sub".to_string(),
                project_id: pid_b(),
                workspace_id: None,
            },
        ];

        let outer = resolve_target_for_path(Path::new("/home/u/proj/src/main.rs"), &targets);
        assert_eq!(outer.map(|t| t.project_id), Some(pid_a()));

        let inner = resolve_target_for_path(Path::new("/home/u/proj/sub/lib.rs"), &targets);
        assert_eq!(inner.map(|t| t.project_id), Some(pid_b()));

        let unmapped = resolve_target_for_path(Path::new("/somewhere/else.rs"), &targets);
        assert!(unmapped.is_none());
    }

    #[test]
    fn ignored_components_are_filtered() {
        for path in [
            "/home/u/proj/target/debug/x.rs",
            "/home/u/proj/node_modules/pkg/index.js",
            "/home/u/proj/.git/HEAD",
            "/home/u/proj/.dev-data/droid/session.json",
            "/home/u/proj/.caches/npm/package.json",
            "/home/u/proj/.claude-worktrees/task/src/lib.rs",
        ] {
            assert!(
                path_has_ignored_component(Path::new(path)),
                "{path} should not wake the watcher"
            );
        }
        for path in [
            "/home/u/proj/src/main.rs",
            "/home/u/proj/src/bin/cli.rs",
            "/home/u/proj/.github/workflows/ci.yml",
            "/home/u/proj/.agents/reviewer.md",
        ] {
            assert!(
                !path_has_ignored_component(Path::new(path)),
                "{path} should wake the watcher"
            );
        }
    }

    #[test]
    fn unity_generated_root_folders_do_not_wake_the_watcher() {
        let unity = tempdir().unwrap();
        let plain = tempdir().unwrap();
        std::fs::create_dir_all(unity.path().join("ProjectSettings")).unwrap();
        std::fs::write(
            unity.path().join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 6000.0.23f1\n",
        )
        .unwrap();
        let target = |root: &Path| WatchTarget {
            folder_path: root.to_string_lossy().into_owned(),
            project_id: pid_a(),
            workspace_id: None,
        };

        let unity_target = target(unity.path());
        for generated in [
            "Library/ArtifactDB",
            "Temp/Bee/x.cs",
            "Logs/AssetImportWorker0.log",
        ] {
            assert!(
                path_is_pruned_for_target(&unity.path().join(generated), &unity_target),
                "{generated} should not wake the watcher"
            );
        }
        assert!(!path_is_pruned_for_target(
            &unity.path().join("Assets/Scripts/Library/Foo.cs"),
            &unity_target,
        ));
        assert!(!path_is_pruned_for_target(
            &plain.path().join("Library/Foo.cs"),
            &target(plain.path()),
        ));
    }

    #[test]
    fn watch_ingest_params_use_non_billed_watch_lane() {
        let target = WatchTarget {
            folder_path: "/home/u/proj".to_string(),
            project_id: pid_a(),
            workspace_id: Some(ws()),
        };
        let params = watch_ingest_params(&target);
        assert_eq!(params.background, Some(true));
        assert_eq!(params.origin.as_deref(), Some("watch"));
        assert_eq!(params.project_id, Some(pid_a()));
        assert_eq!(params.workspace_id, Some(ws()));
        assert_eq!(params.max_files, Some(WATCH_MAX_FILES));
    }

    #[test]
    fn a_watcher_stops_once_its_contextstream_dir_is_gone() {
        // #457: watchers outlived the temporary homes the tests ran setup in.
        let home = tempfile::tempdir().expect("temp home");
        let dir = home.path().join(".contextstream");
        std::fs::create_dir_all(&dir).expect("contextstream dir");
        assert!(!contextstream_dir_is_gone(Some(&dir)));
        drop(home);
        assert!(contextstream_dir_is_gone(Some(&dir)));
        assert!(!contextstream_dir_is_gone(None));
    }

    #[test]
    fn watch_enabled_respects_opt_out() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_WATCH").ok();

        std::env::set_var("CONTEXTSTREAM_WATCH", "0");
        assert!(!watch_enabled());
        std::env::set_var("CONTEXTSTREAM_WATCH", "off");
        assert!(!watch_enabled());
        std::env::set_var("CONTEXTSTREAM_WATCH", "1");
        assert!(watch_enabled());
        std::env::remove_var("CONTEXTSTREAM_WATCH");
        assert!(watch_enabled());

        match prev {
            Some(v) => std::env::set_var("CONTEXTSTREAM_WATCH", v),
            None => std::env::remove_var("CONTEXTSTREAM_WATCH"),
        }
    }

    #[test]
    fn watch_enabled_false_is_an_opt_out_too() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_watch = std::env::var("CONTEXTSTREAM_WATCH").ok();
        let prev_enabled = std::env::var("CONTEXTSTREAM_WATCH_ENABLED").ok();
        std::env::remove_var("CONTEXTSTREAM_WATCH");

        for off in ["false", "FALSE", " 0 ", "off", "no"] {
            std::env::set_var("CONTEXTSTREAM_WATCH_ENABLED", off);
            assert!(!watch_enabled(), "CONTEXTSTREAM_WATCH_ENABLED={off:?}");
        }
        for on in ["true", "1", ""] {
            std::env::set_var("CONTEXTSTREAM_WATCH_ENABLED", on);
            assert!(watch_enabled(), "CONTEXTSTREAM_WATCH_ENABLED={on:?}");
        }
        // Either variable turning it off wins.
        std::env::set_var("CONTEXTSTREAM_WATCH", "1");
        std::env::set_var("CONTEXTSTREAM_WATCH_ENABLED", "false");
        assert!(!watch_enabled());
        std::env::set_var("CONTEXTSTREAM_WATCH", "0");
        std::env::set_var("CONTEXTSTREAM_WATCH_ENABLED", "true");
        assert!(!watch_enabled());

        for (name, prev) in [
            ("CONTEXTSTREAM_WATCH", prev_watch),
            ("CONTEXTSTREAM_WATCH_ENABLED", prev_enabled),
        ] {
            match prev {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }

    /// A home with `.contextstream` and an installed binary, as a test makes.
    fn liveness_home() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let home = tempdir().expect("tempdir");
        let state = home.path().join(".contextstream");
        std::fs::create_dir_all(state.join("bin")).unwrap();
        let binary = state.join("bin/contextstream-mcp");
        std::fs::write(&binary, b"binary").unwrap();
        (home, state, binary)
    }

    #[test]
    fn liveness_holds_while_home_and_binary_are_there() {
        let (_home, state, binary) = liveness_home();
        let mut liveness = WatcherLiveness::capture(Some(state), Some(binary));
        for _ in 0..3 {
            assert_eq!(liveness.check(), None);
        }
    }

    #[test]
    fn liveness_is_lost_once_the_home_is_removed() {
        let (home, state, binary) = liveness_home();
        let mut liveness = WatcherLiveness::capture(Some(state), Some(binary));
        drop(home);
        assert_eq!(liveness.state_dir_loss(), Some(LivenessLoss::StateDirGone));
        assert_eq!(liveness.check(), Some(LivenessLoss::StateDirGone));
    }

    /// The case #457 missed: the watcher's own write re-creates
    /// `~/.contextstream` while its home is being removed.
    #[cfg(unix)]
    #[test]
    fn liveness_is_lost_once_the_state_dir_is_re_created() {
        let (_home, state, binary) = liveness_home();
        let mut liveness = WatcherLiveness::capture(Some(state.clone()), Some(binary));
        std::fs::remove_dir_all(&state).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("dirty-files.json"), "{}").unwrap();
        assert!(!contextstream_dir_is_gone(Some(&state)));
        assert_eq!(
            liveness.state_dir_loss(),
            Some(LivenessLoss::StateDirReplaced)
        );
        assert_eq!(liveness.check(), Some(LivenessLoss::StateDirReplaced));
    }

    #[test]
    fn liveness_is_lost_once_the_binary_stays_gone() {
        let (_home, state, binary) = liveness_home();
        let mut liveness = WatcherLiveness::capture(Some(state), Some(binary.clone()));
        std::fs::remove_file(&binary).unwrap();
        // The first miss may be an update between remove and write.
        assert_eq!(liveness.check(), None);
        assert_eq!(liveness.check(), Some(LivenessLoss::BinaryGone));
    }

    #[test]
    fn liveness_survives_a_binary_replaced_in_place_or_briefly_missing() {
        let (_home, state, binary) = liveness_home();
        let mut liveness = WatcherLiveness::capture(Some(state), Some(binary.clone()));
        let staged = binary.with_extension("new");
        std::fs::write(&staged, b"newer binary").unwrap();
        std::fs::rename(&staged, &binary).unwrap();
        assert_eq!(liveness.check(), None);
        std::fs::remove_file(&binary).unwrap();
        assert_eq!(liveness.check(), None);
        std::fs::write(&binary, b"newer binary").unwrap();
        assert_eq!(liveness.check(), None);
        assert_eq!(liveness.check(), None);
    }

    #[test]
    fn liveness_without_a_known_home_or_binary_never_stops_the_watcher() {
        let mut liveness = WatcherLiveness::capture(None, None);
        assert_eq!(liveness.check(), None);
        assert_eq!(liveness.state_dir_loss(), None);
    }

    #[test]
    fn only_the_launchd_sync_bridge_job_waits_for_the_singleton_lock() {
        // Only the job launchd runs under the managed label waits for the lock
        // instead of exiting (which would respawn it every few seconds).
        assert!(is_launchd_sync_bridge_job(Some(
            "io.contextstream.sync-bridge"
        )));
        assert!(!is_launchd_sync_bridge_job(None));
        assert!(!is_launchd_sync_bridge_job(Some("")));
        assert!(!is_launchd_sync_bridge_job(Some("io.contextstream.other")));
        assert!(!is_launchd_sync_bridge_job(Some(
            "application.io.contextstream.workspace"
        )));
    }

    #[test]
    fn targeted_delta_uses_shared_upload_ignore_and_reject_policy() {
        let dir = tempfile::tempdir().unwrap();
        let keep = dir.path().join("keep.rs");
        let ignored = dir.path().join("ignored.rs");
        let secret = dir.path().join(".mcp.json");
        let invalid = dir.path().join("invalid.rs");
        std::fs::write(&keep, "fn keep() {}\n").unwrap();
        std::fs::write(&ignored, "fn secret() {}\n").unwrap();
        std::fs::write(&secret, r#"{"headers":{"Authorization":"secret"}}"#).unwrap();
        // Binary (a NUL): not text in any encoding, so it is rejected.
        std::fs::write(&invalid, [0x00, 0xff, 0xfe]).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();

        let changed = HashSet::from([
            keep.clone(),
            ignored.clone(),
            secret.clone(),
            invalid.clone(),
        ]);
        let mut delta = targeted_watch_delta(dir.path(), &changed);

        assert_eq!(delta.files.len(), 1);
        assert_eq!(delta.files[0]["path"], "keep.rs");
        delta.deleted_paths.sort();
        assert_eq!(
            delta.deleted_paths,
            vec![
                ".mcp.json".to_string(),
                "ignored.rs".to_string(),
                "invalid.rs".to_string(),
            ]
        );
        let mut expected_completed = vec![
            ignored.to_string_lossy().into_owned(),
            invalid.to_string_lossy().into_owned(),
            keep.to_string_lossy().into_owned(),
            secret.to_string_lossy().into_owned(),
        ];
        expected_completed.sort();
        assert_eq!(delta.completed_paths, expected_completed);
        assert_eq!(
            delta.rejected, 0,
            "safe contained invalid UTF-8 is tombstoned to avoid a watcher hot loop"
        );
    }

    #[test]
    fn targeted_delta_sends_safe_missing_file_as_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("removed.rs");
        let changed = HashSet::from([missing.clone()]);

        let delta = targeted_watch_delta(dir.path(), &changed);

        assert!(delta.files.is_empty());
        assert_eq!(delta.deleted_paths, vec!["removed.rs".to_string()]);
        assert_eq!(
            delta.completed_paths,
            vec![missing.to_string_lossy().into_owned()]
        );
        assert_eq!(delta.rejected, 0);
    }

    #[cfg(unix)]
    #[test]
    fn targeted_delta_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.rs");
        std::fs::write(&outside_file, "fn outside() {}\n").unwrap();
        let escaped = dir.path().join("escaped.rs");
        symlink(&outside_file, &escaped).unwrap();

        let delta = targeted_watch_delta(dir.path(), &HashSet::from([escaped]));

        assert!(delta.files.is_empty());
        assert!(delta.deleted_paths.is_empty());
        assert!(delta.completed_paths.is_empty());
        assert_eq!(delta.rejected, 1);
    }

    #[test]
    fn live_selection_matches_full_scan_for_watch_delta() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_OPTIONAL_LOCKS", "0")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "watch@example.invalid"]);
        git(&["config", "user.name", "Watch"]);
        std::fs::write(root.join(".gitignore"), "/custom/*\n").unwrap();
        std::fs::write(root.join(".ignore"), "/options/\n").unwrap();
        std::fs::create_dir_all(root.join("custom/conf")).unwrap();
        std::fs::create_dir_all(root.join("options")).unwrap();
        let selected_rels = [
            "home.tmpl",
            "index.gohtml",
            "go.mod",
            "app.conf",
            "custom/conf/app.example.conf",
        ];
        let rejected_rels = [
            "blob.tmpl",
            "options/excluded.tmpl",
            "oversized.tmpl",
            "secret.key",
        ];
        for rel in selected_rels {
            std::fs::write(root.join(rel), format!("content for {rel}\n")).unwrap();
        }
        std::fs::write(root.join("options/excluded.tmpl"), "ignored by .ignore\n").unwrap();
        std::fs::write(root.join("blob.tmpl"), [0x00, 0xff, 0xfe]).unwrap();
        std::fs::write(root.join("oversized.tmpl"), vec![b'a'; 5 * 1024 * 1024 + 1]).unwrap();
        std::fs::write(root.join("secret.key"), "placeholder\n").unwrap();
        let mut add = vec!["add", "-f", ".gitignore", ".ignore"];
        add.extend(selected_rels);
        add.extend(rejected_rels);
        git(&add);
        git(&["commit", "-qm", "init"]);

        let changed: HashSet<PathBuf> = selected_rels
            .iter()
            .chain(&rejected_rels)
            .map(|rel| root.join(rel))
            .collect();
        let mut delta = targeted_watch_delta(root, &changed);
        let mut uploaded: Vec<String> = delta
            .files
            .iter()
            .filter_map(|file| file["path"].as_str().map(str::to_string))
            .collect();
        uploaded.sort();
        let mut expected_selected: Vec<String> =
            selected_rels.iter().map(|s| s.to_string()).collect();
        expected_selected.sort();
        assert_eq!(uploaded, expected_selected);
        delta.deleted_paths.sort();
        assert_eq!(delta.deleted_paths, rejected_rels);
        assert_eq!(delta.rejected, 0);
    }
    /// A linked checkout under `base`, as `link` leaves it.
    fn linked_checkout(base: &Path, name: &str, project_id: Uuid) -> PathBuf {
        let root = base.join(name);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let fingerprint =
            mcp_session::checkout_identity::ensure_repository_fingerprint(&root).unwrap();
        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
        std::fs::write(
            root.join(".contextstream/config.json"),
            json!({
                "project_id": project_id.to_string(),
                "workspace_id": ws().to_string(),
                "checkout_root": crate::setup::canonical_checkout_root(&root),
                "repository_fingerprint": fingerprint.as_str(),
            })
            .to_string(),
        )
        .unwrap();
        root
    }

    #[test]
    fn the_bridge_skips_a_folder_where_contextstream_is_off() {
        let temp = tempdir().expect("tempdir");
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let home = base.join("home");
        let state = home.join(".contextstream");
        std::fs::create_dir_all(&state).unwrap();
        let kept = linked_checkout(&base, "kept", pid_a());
        let client = linked_checkout(&base, "client", pid_b());
        std::fs::write(
            state.join("mappings.json"),
            json!({"mappings": [
                {"path": kept, "project_id": pid_a().to_string(), "workspace_id": ws().to_string()},
                {"path": client, "project_id": pid_b().to_string(), "workspace_id": ws().to_string()},
            ]})
            .to_string(),
        )
        .unwrap();
        let context = mcp_session::active::ActiveContext {
            env_value: None,
            home: Some(home.clone()),
        };
        let folders = |context: &mcp_session::active::ActiveContext| -> Vec<String> {
            enumerate_targets_at(&state, context)
                .into_iter()
                .map(|target| target.folder_path)
                .collect()
        };
        let path = |root: &Path| root.to_string_lossy().into_owned();

        // Nothing says off: both are watched, as before.
        assert_eq!(folders(&context), vec![path(&client), path(&kept)]);

        // This machine's list turns one off: it is not a target, so it is
        // not watched, flushed, reconciled or advertised for refreshes.
        std::fs::write(
            state.join("active.json"),
            json!({"version": 1, "folders": [{"path": client, "state": "off"}]}).to_string(),
        )
        .unwrap();
        assert_eq!(folders(&context), vec![path(&kept)]);
        let off_target = WatchTarget {
            folder_path: path(&client),
            project_id: pid_b(),
            workspace_id: Some(ws()),
        };
        assert!(!watch_target_is_on(&off_target, &context));

        // The checkout's own file turns the other off as well.
        let config_path = kept.join(".contextstream/config.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        config["active"] = json!(false);
        std::fs::write(&config_path, config.to_string()).unwrap();
        assert!(folders(&context).is_empty());

        // A list that cannot be read: off everywhere.
        config["active"] = json!(true);
        std::fs::write(&config_path, config.to_string()).unwrap();
        std::fs::write(state.join("active.json"), "not json").unwrap();
        assert!(folders(&context).is_empty());

        // Turned on again: both come back at the next enumeration.
        std::fs::remove_file(state.join("active.json")).unwrap();
        assert_eq!(folders(&context), vec![path(&client), path(&kept)]);

        // One session's environment does not decide for the bridge.
        assert_eq!(bridge_active_context().env_value, None);
    }
}
