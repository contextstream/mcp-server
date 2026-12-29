//! Mid-run delivery of coordination notices (plus new lessons and
//! preferences) to long-running sessions, headless ones included, between
//! prompts.
//!
//! Tool-call hooks (Claude Code and Codex `PreToolUse`, Antigravity
//! `PreInvocation`) call [`notice_for_hook`], which never touches the network:
//! - Each session has a small state file in `~/.contextstream/mid-run-notices/`.
//!   Most calls read it and return `None`.
//! - Notices a background poll fetched wait in that file's `pending` list; the
//!   next hook takes them under the file's lock and shows them, so each is
//!   shown exactly once.
//! - At most every 35 s per session (`CONTEXTSTREAM_NOTICE_POLL_SECS`,
//!   5..=300) the hook starts a detached `contextstream-mcp hook mid-run-poll`
//!   process and returns at once. That process calls `POST /api/v1/context/hook`
//!   with `hook_type = "mid_run_poll"` and `consume_notices = true` (the API
//!   acknowledges what it returns), keeps what is new, and adds it to `pending`.
//! - A session working from a scratch or temp folder is scoped to the
//!   repository its tool calls, prompt, or `brief.md` point at, never to a
//!   project made for the scratch folder.
//!
//! - The same detached process asks what a person answered or wrote to the
//!   runs the session reported with `progress`
//!   (`GET /api/v1/decision-requests/deliveries`, see [`check_deliveries`]),
//!   and leaves a pointer in `pending`: that something waits, for which run,
//!   and the `progress` call that reads it. The words themselves are shown
//!   where the delivery is claimed, by that call; the hooks claim nothing.
//!
//! `CONTEXTSTREAM_MID_RUN_NOTICES=0` turns delivery off.
//!
//! The same state file also holds what the prompt hook needs to show its
//! standing text once per window instead of with every prompt (see
//! [`plan_prompt_standing_text`]), and a coordination notice in full once
//! and then as a count. That part does not depend on the switch above: its own
//! switches are `CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS` (`0` repeats
//! everything with every prompt) and `CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS`
//! (`0` repeats every pending notice in full with every prompt).

use chrono::Utc;
use mcp_session::auto_init::checkout_binding_workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use super::answer::{Record, RECORD_LOCK_WAIT};
use super::common::{self, ApiConfig};
use super::durable_capture::{
    plain_session_id, session_api_session_id, session_primary_scope, sha256_hex, state_dir,
    with_locked_json, with_locked_json_within,
};

const DEFAULT_POLL_INTERVAL_SECS: u64 = 35;
const MIN_POLL_INTERVAL_SECS: u64 = 5;
const MAX_POLL_INTERVAL_SECS: u64 = 300;
/// Session state files untouched this long are removed by the next poll.
const MAX_SESSION_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_DELIVERED_IDS: usize = 256;
const MAX_SEEN_STATIC_LINES: usize = 256;
/// Notices waiting for the next hook; older ones give way to newer.
const MAX_PENDING_NOTICES: usize = 16;
/// API session ids remembered as told ([`session_was_named`]).
const MAX_TOLD_SESSION_IDS: usize = 16;
/// How long the prompt hook leaves out standing lines it already showed.
const DEFAULT_STANDING_REPEAT_SECS: u64 = 600;
/// A session's state file is removed after `MAX_SESSION_AGE`, so no window
/// outlives it.
const MAX_STANDING_REPEAT_SECS: u64 = 24 * 60 * 60;
/// Standing lines remembered per window. Past this the oldest are forgotten,
/// and a forgotten line is simply shown again.
const MAX_STANDING_LINE_HASHES: usize = 256;
/// How long the prompt hook only counts a coordination notice it printed in
/// full: a notice still unacknowledged after this is printed in full again.
const DEFAULT_NOTICE_REPEAT_SECS: u64 = 30 * 60;
/// How long the prompt hook waits for another hook's lock on the session
/// state before it gives up and delivers the whole text: well inside the
/// hook's 5 s limit.
const STANDING_LOCK_WAIT: Duration = Duration::from_secs(1);
/// Notice ids the prompt hook's one-line count spells out; the rest are counted.
const MAX_LISTED_UNACKED_NOTICES: usize = 5;
/// The background poll is off the hook's path, so it can wait for a slow API.
const POLL_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const ACK_HTTP_TIMEOUT: Duration = Duration::from_secs(3);
/// Hook name of the detached poll process.
pub(crate) const BACKGROUND_POLL_HOOK: &str = "mid-run-poll";
/// Hook name of the detached two-phase `delivered` confirmation process.
pub(crate) const BACKGROUND_CONFIRM_HOOK: &str = "mid-run-confirm";
/// Runs of a session the poll asks about; the ones reported longest ago
/// give way.
const MAX_REPORTED_RUNS: usize = 8;
/// How long an API that answered 404 for deliveries is not asked again.
const DELIVERIES_NOT_THERE_MS: u64 = 10 * 60 * 1000;
/// Once-per-session reminder tokens remembered per session. Past this the
/// oldest are forgotten, and a forgotten reminder may be shown once more.
const MAX_SHOWN_ONCE: usize = 64;
/// Titles of a session's own saves remembered; older ones give way.
const MAX_SELF_AUTHORED_TITLES: usize = 64;
/// A saved title shorter than this would match unrelated lines, so it is not
/// remembered.
const MIN_SELF_AUTHORED_TITLE_CHARS: usize = 6;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct MidRunSessionState {
    #[serde(default)]
    pub last_poll_unix_ms: u64,
    /// When the watcher last asked for the session
    /// ([`poll_active_sessions_for_watch`]). A clock of its own: a hook's poll
    /// is what says that the session is at work, and it waited its turn
    /// whenever the watcher had just asked.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_catch_up_unix_ms: u64,
    /// The first poll sends the session's task summary; later ones do not.
    #[serde(default)]
    pub checked_in_summary: bool,
    /// Lessons and preferences seen once are a baseline, not news.
    #[serde(default)]
    pub baselined_static: bool,
    #[serde(default)]
    pub delivered_notice_ids: Vec<String>,
    #[serde(default)]
    pub seen_lesson_lines: Vec<String>,
    #[serde(default)]
    pub seen_preference_lines: Vec<String>,
    /// Rendered notices fetched by a background poll, waiting for a hook.
    #[serde(default)]
    pub pending: Vec<String>,
    /// Notices a hook took to show and has not printed yet
    /// ([`notice_to_show`]). Each goes back to `pending` once that hook's
    /// process has ended without printing it, or after [`NOTICE_LEND_LIMIT`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lent: Vec<LentNotice>,
    /// Notice IDs that were emitted to the model and await server-side
    /// `delivered` confirmation (two-phase delivery — never auto-acked).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_delivered_confirm: Vec<String>,
    /// Host session id recorded for this state file (used so hooks for
    /// Session A in `cwd` never suppress stdio delivery for Session B).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_session_id: Option<String>,
    /// API session id linked to this session, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_session_id: Option<String>,
    /// The API session ids the API was told are this session's
    /// ([`session_was_named`]; at most `MAX_TOLD_SESSION_IDS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub told_session_ids: Vec<String>,
    /// Human-readable agent title (spaces allowed, e.g. `"Lead Architect"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_title: Option<String>,
    /// Incremental cursor (`next_after`) returned by the coordination backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cursor: Option<String>,
    /// Editor/harness name recorded for watch catch-up polling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<String>,
    /// When the prompt hook last delivered its standing text in full. Zero:
    /// the next prompt is delivered in full (a new session, or one whose
    /// context was just compacted).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub standing_window_started_unix_ms: u64,
    /// Short hashes of the standing lines the prompt hook delivered in this
    /// window (at most `MAX_STANDING_LINE_HASHES`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub standing_line_hashes: Vec<String>,
    /// When the prompt hook last printed each `[COORDINATION]` notice in full,
    /// by notice id (`id:<id>`) and by its item together with its words
    /// (`item:<uuid>:<hash of the words without notice ids>`); at most
    /// `MAX_DELIVERED_IDS`. Not tied to the standing window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub standing_notice_copies: Vec<NoticeCopy>,
    /// The folder the hooks ran in, which the MCP server compares with its
    /// own to tell whether hooks deliver notices for its session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Runs the session reported with `progress` and has not finished: the
    /// poll asks what a person sent each (at most `MAX_REPORTED_RUNS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reported_runs: Vec<ReportedRun>,
    /// Deliveries the session was pointed at, by id and how many claims on
    /// it had lapsed (`<id>#<n>`), and deliveries a `progress` answer showed
    /// (`<id>#tool`); at most `MAX_DELIVERED_IDS`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub noticed_deliveries: Vec<String>,
    /// The API said it has no delivery routes: not asked again before this.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deliveries_not_there_until_unix_ms: u64,
    /// The standing window was opened by the session-start hook, which printed
    /// the lines it holds, and no prompt has been answered in it yet: that
    /// prompt's text does not count the lines left out (see
    /// [`seed_standing_window`]).
    #[serde(default, skip_serializing_if = "is_false")]
    pub standing_seeded_at_session_start: bool,
    /// Reminders a hook shows at most once per session, by token (at most
    /// `MAX_SHOWN_ONCE`); see [`claim_once_per_session`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shown_once: Vec<String>,
    /// When the session last wrote here ([`Writer::Session`]). The watcher's
    /// catch-up ([`poll_active_sessions_for_watch`]) writes this file too, so
    /// the file's own age does not say when the session was last at work.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_hook_unix_ms: u64,
    /// Titles of the lessons, preferences and decisions this session saved
    /// itself, lowercased with whitespace collapsed (at most
    /// `MAX_SELF_AUTHORED_TITLES`): a poll that returns one does not announce
    /// it as new.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_authored_titles: Vec<String>,
    /// What the session's person ordered it to do on the Agent Hub.
    #[serde(default, skip_serializing_if = "super::orders::Ordered::is_empty")]
    pub ordered: super::orders::Ordered,
    #[serde(default)]
    pub updated_at: String,
}

/// A notice a hook took to show and has not printed yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LentNotice {
    pub notice: String,
    /// The process of the hook that took it.
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub at_unix_ms: u64,
}

/// How long a notice stays lent to a hook that is still running: past the
/// 5 s any client gives a hook ahead of a tool call, with room to spare.
const NOTICE_LEND_LIMIT: Duration = Duration::from_secs(30);

/// Whether a lent notice goes back to `pending`: its hook's process has
/// ended without printing it, or it was lent too long ago.
fn lent_notice_is_back(lent: &LentNotice, now_ms: u64) -> bool {
    now_ms.saturating_sub(lent.at_unix_ms) >= NOTICE_LEND_LIMIT.as_millis() as u64
        || !process_is_running(lent.pid)
}

#[cfg(unix)]
pub(super) fn process_is_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 sends nothing; it only asks whether `pid` exists.
    let asked = unsafe { libc::kill(pid, 0) };
    asked == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
pub(super) fn process_is_running(_pid: u32) -> bool {
    true
}

/// Put the notices whose hook ended without printing them back in front of
/// `pending`, ahead of the ones fetched since.
fn take_back_unprinted(entry: &mut MidRunSessionState, now_ms: u64) {
    if !entry
        .lent
        .iter()
        .any(|lent| lent_notice_is_back(lent, now_ms))
    {
        return;
    }
    let (back, still_lent): (Vec<_>, Vec<_>) = std::mem::take(&mut entry.lent)
        .into_iter()
        .partition(|lent| lent_notice_is_back(lent, now_ms));
    entry.lent = still_lent;
    let mut pending: Vec<String> = back.into_iter().map(|lent| lent.notice).collect();
    pending.retain(|notice| !entry.pending.contains(notice));
    pending.append(&mut entry.pending);
    entry.pending = pending;
}

/// What tells one tagged block from another: a notice by its id, anything
/// else (and a notice without one) by its words.
fn block_token(block: &str) -> String {
    block
        .starts_with("[COORDINATION]")
        .then(|| extract_notice_id_from_line(block))
        .flatten()
        .unwrap_or_else(|| sha256_hex(block.as_bytes()))
}

/// `notice`, as [`filter_and_record_polled_context`] rendered it, without the
/// blocks in `shown`; `None` when it then says nothing any more.
fn without_shown(notice: &str, shown: &[String]) -> Option<String> {
    let is_block = |line: &str| {
        ["[COORDINATION]", "[LESSONS_WARNING]", "[PREFERENCE]"]
            .iter()
            .any(|tag| line.starts_with(tag))
    };
    let (gone, left): (Vec<&str>, Vec<&str>) = notice
        .lines()
        .partition(|line| is_block(line) && shown.contains(&block_token(line)));
    if gone.is_empty() {
        return Some(notice.to_string());
    }
    left.iter()
        .any(|line| is_block(line))
        .then(|| left.join("\n"))
}

/// Takes what the agent has just been shown out of what waits for its next
/// tool call, which showed it a second time. A notice that a hook took and has
/// not printed goes too when it holds nothing else: it would come back.
fn drop_shown(entry: &mut MidRunSessionState, shown: &[String]) {
    if shown.is_empty() {
        return;
    }
    entry.pending = std::mem::take(&mut entry.pending)
        .iter()
        .filter_map(|notice| without_shown(notice, shown))
        .collect();
    entry
        .lent
        .retain(|lent| without_shown(&lent.notice, shown).is_some());
}

/// The agent is about to be shown the notice `id`, whatever waits for its next
/// tool call. `false`: it was shown it before. A poll records a notice when it
/// fetches it, so one that still waits was not shown.
pub(super) fn take_unshown(entry: &mut MidRunSessionState, id: &str) -> bool {
    let is_it = |block: String| block_token(&block) == id;
    let was_fetched = entry.delivered_notice_ids.iter().any(|known| known == id);
    let still_waits = entry
        .pending
        .iter()
        .chain(entry.lent.iter().map(|lent| &lent.notice))
        .flat_map(|notice| tagged_blocks(notice))
        .any(is_it);
    push_bounded(
        &mut entry.delivered_notice_ids,
        id.to_string(),
        MAX_DELIVERED_IDS,
    );
    drop_shown(entry, &[id.to_string()]);
    still_waits || !was_fetched
}

/// The agent's next tool call says `say`.
pub(super) fn says_next(entry: &mut MidRunSessionState, say: &str) {
    if !entry.pending.iter().any(|notice| notice == say) {
        entry.pending.push(say.to_owned());
    }
}

/// The agent is told `say` in another way now, whatever waits for its next tool
/// call.
pub(super) fn drop_said(entry: &mut MidRunSessionState, say: &str) {
    entry.pending.retain(|notice| notice != say);
    entry.lent.retain(|lent| lent.notice != say);
}

/// The agent was shown the notices `ids`, and the API could not be told: the
/// next poll tells it.
pub(super) fn confirm_later(entry: &mut MidRunSessionState, ids: &[String]) {
    for id in ids {
        push_bounded(
            &mut entry.pending_delivered_confirm,
            id.clone(),
            MAX_DELIVERED_IDS,
        );
    }
}

/// A run the session reported with `progress`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportedRun {
    pub run_id: String,
    /// The workspace the report named; the session's own when it named none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// The subagent (`agent_id`) that reported it; `None`: the main agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_by: Option<String>,
}

/// The last full copy of a coordination notice the prompt hook printed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NoticeCopy {
    pub token: String,
    #[serde(default)]
    pub at_unix_ms: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedHookScope {
    pub config: ApiConfig,
    pub effective_folder_path: String,
    pub agent_name: Option<String>,
    pub agent_title: Option<String>,
    pub coordination_session_id: Option<String>,
    pub host_session_id: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn sessions_dir() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("mid-run-notices"))
}

pub(super) fn session_path(key: &str) -> Option<PathBuf> {
    // Keys are sha256 hex; anything else never names a file.
    (key.len() == 64 && key.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| sessions_dir().map(|dir| dir.join(format!("{key}.json"))))
        .flatten()
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn poll_interval_ms() -> u64 {
    let secs = std::env::var("CONTEXTSTREAM_NOTICE_POLL_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|s| s.clamp(MIN_POLL_INTERVAL_SECS, MAX_POLL_INTERVAL_SECS))
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    secs * 1_000
}

pub(crate) fn mid_run_notices_enabled() -> bool {
    !std::env::var("CONTEXTSTREAM_MID_RUN_NOTICES").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }) && !std::env::var("CONTEXTSTREAM_REMINDER_ENABLED")
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("false"))
}

pub(super) fn push_bounded(vec: &mut Vec<String>, item: String, max_len: usize) {
    if !vec.contains(&item) {
        if vec.len() >= max_len {
            let drain = vec.len() + 1 - max_len;
            vec.drain(0..drain);
        }
        vec.push(item);
    }
}

pub(crate) fn session_state_key(input: &Value, cwd: &str) -> String {
    if let Some(host_key) = common::host_session_key(input) {
        sha256_hex(format!("session:{host_key}").as_bytes())
    } else {
        sha256_hex(format!("cwd:{}", cwd.trim_end_matches('/')).as_bytes())
    }
}

fn read_session_entry(path: &Path) -> Option<MidRunSessionState> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn read_session_entry_fast(key: &str) -> Option<MidRunSessionState> {
    read_session_entry(&session_path(key)?)
}

fn update_session_entry<T>(
    key: &str,
    update: impl FnOnce(&mut MidRunSessionState) -> T,
) -> Option<T> {
    update_session_entry_within(key, None, update)
}

/// [`update_session_entry`] for a hook ahead of or after a tool call: it waits
/// for the session's state no longer than the hook's budget for it
/// ([`hook_state_wait`], or [`STANDING_LOCK_WAIT`] for the clients whose
/// session-start and prompt hooks wait as released). `None`, and nothing
/// changed, when another process holds the state past that: the hook records
/// or shows nothing this time, and what waits is left for the next hook.
pub(super) fn update_session_entry_for_hook<T>(
    input: &Value,
    key: &str,
    update: impl FnOnce(&mut MidRunSessionState) -> T,
) -> Option<T> {
    let wait = hook_state_wait(input).unwrap_or(STANDING_LOCK_WAIT);
    update_session_entry_within(key, Some(wait), update)
}

/// [`update_session_entry`] for a hook with a time limit: with `wait`, `None`
/// and nothing changed when another process holds the session's state for
/// longer than that.
pub(super) fn update_session_entry_within<T>(
    key: &str,
    wait: Option<Duration>,
    update: impl FnOnce(&mut MidRunSessionState) -> T,
) -> Option<T> {
    write_session_entry(Writer::Session, key, wait, update)
}

/// Who writes a session's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Writer {
    /// The session: a hook of it, a process one started, or its server.
    Session,
    /// The catch-up of `contextstream-mcp watch`, and what waits beside a
    /// session to wake it (`super::orders`). When the session last wrote
    /// stays as it is; a state from before that was written down counts from
    /// now, so the watcher leaves it after its window at most.
    Watcher,
}

pub(super) fn write_session_entry<T>(
    writer: Writer,
    key: &str,
    wait: Option<Duration>,
    update: impl FnOnce(&mut MidRunSessionState) -> T,
) -> Option<T> {
    let path = session_path(key)?;
    let update = |entry: &mut MidRunSessionState| {
        let result = update(entry);
        entry.updated_at = Utc::now().to_rfc3339();
        if writer == Writer::Session || entry.last_hook_unix_ms == 0 {
            entry.last_hook_unix_ms = now_unix_ms();
        }
        result
    };
    match wait {
        Some(wait) => with_locked_json_within(&path, wait, update),
        None => with_locked_json(&path, update),
    }
}

/// How long a hook may still wait for the session's state (a session-start
/// or prompt hook, or one ahead of or after a tool call through
/// [`update_session_entry_for_hook`]): [`STANDING_LOCK_WAIT`] in all for one
/// hook process, however many records it makes, so a state that another
/// process holds costs the hook one wait and none of its text. `None` for Codex and for the clients with
/// hook names of their own (`super::host`), whose hooks wait as released.
/// The session-start hook's init gate and the prompt hook's record on a live
/// run's state take their waits from the same budget.
pub(crate) fn hook_state_wait(input: &Value) -> Option<Duration> {
    if keeps_released_waits(input) {
        return None;
    }
    static DEADLINE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let deadline = DEADLINE.get_or_init(|| std::time::Instant::now() + STANDING_LOCK_WAIT);
    Some(deadline.saturating_duration_since(std::time::Instant::now()))
}

/// Codex and the clients with hook names of their own (`super::host`): their
/// hooks wait for the session's state as the release before this change did
/// and leave no marker.
fn keeps_released_waits(input: &Value) -> bool {
    super::input_is_codex(input) || super::host::named_host().is_some()
}

/// Where a session start leaves word that it could not reset the session's
/// standing window: beside the state file, and written without its lock.
fn standing_reset_marker(state: &Path) -> PathBuf {
    state.with_extension("reset")
}

/// Forget what the prompt hook showed this session.
fn forget_standing_window(entry: &mut MidRunSessionState) {
    entry.standing_window_started_unix_ms = 0;
    entry.standing_line_hashes.clear();
    entry.standing_notice_copies.clear();
    entry.standing_seeded_at_session_start = false;
}

/// True the first time this session claims `token`, false every time after,
/// so a reminder shown under it appears at most once per session. False too
/// when the session state cannot be written: without a record, the reminder
/// would otherwise come back with every call.
pub(crate) fn claim_once_per_session(input: &Value, cwd: &str, token: &str) -> bool {
    let key = session_state_key(input, cwd);
    if read_session_entry_fast(&key)
        .is_some_and(|entry| entry.shown_once.iter().any(|t| t == token))
    {
        return false;
    }
    update_session_entry_for_hook(input, &key, |entry| claim_once(entry, token)).unwrap_or(false)
}

/// [`claim_once_per_session`] for a hook that prints its answer later: the
/// claim of `token`, to make once the answer that shows the reminder is
/// printed. `None`, and the reminder not shown, when this session had it
/// shown already, or when its state cannot be written (without a record the
/// reminder would come back with every call). Read without the lock: two
/// calls at the same moment can both show it, and one not printed is shown
/// with a later call.
pub(crate) fn once_per_session_claim(input: &Value, cwd: &str, token: &str) -> Option<Record> {
    let key = session_state_key(input, cwd);
    if read_session_entry_fast(&key)
        .is_some_and(|entry| entry.shown_once.iter().any(|t| t == token))
    {
        return None;
    }
    if !session_state_can_be_written(&key) {
        return None;
    }
    let token = token.to_string();
    Some(std::sync::Arc::new(move || {
        let _ = update_session_entry_within(&key, Some(RECORD_LOCK_WAIT), |entry| {
            claim_once(entry, &token)
        });
    }))
}

/// Whether the session's state can be written: its folder and its lock file
/// can be made (as an update of the state makes them).
fn session_state_can_be_written(key: &str) -> bool {
    let Some(path) = session_path(key) else {
        return false;
    };
    path.parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .is_ok()
}

fn claim_once(entry: &mut MidRunSessionState, token: &str) -> bool {
    if entry.shown_once.iter().any(|shown| shown == token) {
        return false;
    }
    push_bounded(&mut entry.shown_once, token.to_string(), MAX_SHOWN_ONCE);
    true
}

/// Remember that this session saved a lesson, preference or decision under
/// `title`, so a later poll that returns it does not play it back as news.
pub(crate) fn record_self_authored_title(input: &Value, cwd: &str, title: &str) {
    if !mid_run_notices_enabled() {
        return;
    }
    let key = session_state_key(input, cwd);
    let _ = update_session_entry_for_hook(input, &key, |entry| {
        remember_self_authored_title(entry, title)
    });
}

fn remember_self_authored_title(entry: &mut MidRunSessionState, title: &str) {
    let normalized = normalize_for_match(title);
    if normalized.chars().count() >= MIN_SELF_AUTHORED_TITLE_CHARS {
        push_bounded(
            &mut entry.self_authored_titles,
            normalized,
            MAX_SELF_AUTHORED_TITLES,
        );
    }
}

/// Lowercase, with every run of whitespace as one space.
fn normalize_for_match(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// True when a lesson or preference line names something this session saved
/// itself.
fn is_self_authored(entry: &MidRunSessionState, block: &str) -> bool {
    if entry.self_authored_titles.is_empty() {
        return false;
    }
    let line = normalize_for_match(block);
    entry
        .self_authored_titles
        .iter()
        .any(|title| line.contains(title.as_str()))
}

/// True when `path` is a scratch, temp, or agent-harness state directory that
/// must never auto-create or bind its own ContextStream project.
pub fn is_scratch_or_temp_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    if mcp_session::project_link::is_generated_path(trimmed) {
        return true;
    }
    let normalized = trimmed.replace('\\', "/");
    let lower = normalized.trim_end_matches('/').to_ascii_lowercase();
    for prefix in [
        "/tmp/",
        "/private/tmp/",
        "/var/tmp/",
        "/private/var/",
        "/dev/shm/",
    ] {
        if lower == prefix.trim_end_matches('/') || lower.starts_with(prefix) {
            return true;
        }
    }
    for segment in lower.split('/').filter(|s| !s.is_empty()) {
        if matches!(
            segment,
            "tmp"
                | "temp"
                | "scratch"
                | "scratchpad"
                | ".tmp"
                | ".scratch"
                | "own-actions-runs"
                | ".claude"
                | ".codex"
                | ".gemini"
                | ".cursor"
                | ".contextstream"
        ) {
            return true;
        }
    }
    if let Some(base) = lower.rsplit('/').next() {
        if base.starts_with("tmp.") || base.starts_with("temp.") {
            return true;
        }
        if let Some((stem, suffix)) = base.rsplit_once('.') {
            if stem.starts_with("agent-")
                && (3..=10).contains(&suffix.len())
                && suffix.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return true;
            }
        }
    }
    false
}

/// Normalize an agent handle such as `agent-cc-qa.Cz5v` -> `cc-qa`.
pub use mcp_client::agent_handle::normalize_agent_handle;

fn extract_heading_agent_name(text: &str) -> Option<String> {
    for line in text.lines().take(12) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let head = rest.split(':').next().unwrap_or(rest).trim();
            if !head.contains(char::is_whitespace) {
                if let Some(handle) = normalize_agent_handle(head) {
                    return Some(handle);
                }
            }
        }
    }
    None
}

fn read_brief_snippet(cwd: &str) -> Option<String> {
    if cwd.trim().is_empty() {
        return None;
    }
    let brief_path = Path::new(cwd).join("brief.md");
    // Its text goes to the server: a file of this checkout only, and no credential file.
    if mcp_client::path_inside::leaves_checkout(&brief_path, Some(Path::new(cwd)))
        || mcp_client::secret_path_rejection_reason(&brief_path, &mcp_client::CREDENTIAL_DIR_NAMES)
            .is_some()
    {
        return None;
    }
    let content = std::fs::read_to_string(brief_path).ok()?;
    (!content.trim().is_empty()).then_some(content)
}

/// Derive a human-readable agent title (spaces allowed, e.g. `"Lead Architect"`).
pub(crate) fn derive_agent_title(input: &Value, cwd: &str) -> Option<String> {
    for env_key in [
        "CONTEXTSTREAM_AGENT_TITLE",
        "CONTEXTSTREAM_AGENT_NAME",
        "AGENT_NAME",
    ] {
        if let Ok(val) = std::env::var(env_key) {
            if let Some(title) = mcp_client::agent_handle::normalize_agent_title(&val) {
                return Some(title);
            }
        }
    }
    for field in ["agent_title", "agentTitle", "agent_name", "agentName"] {
        if let Some(raw) = input.get(field).and_then(Value::as_str) {
            if let Some(title) = mcp_client::agent_handle::normalize_agent_title(raw) {
                return Some(title);
            }
        }
    }
    derive_agent_name(input, cwd)
}

pub(crate) fn derive_agent_name(input: &Value, cwd: &str) -> Option<String> {
    for env_key in ["CONTEXTSTREAM_AGENT_NAME", "AGENT_NAME"] {
        if let Ok(val) = std::env::var(env_key) {
            if let Some(handle) = normalize_agent_handle(&val) {
                return Some(handle);
            }
        }
    }
    for field in ["agent_name", "agentName"] {
        if let Some(raw) = input.get(field).and_then(Value::as_str) {
            if let Some(handle) = normalize_agent_handle(raw) {
                return Some(handle);
            }
        }
    }
    // Check scratch folder basename (e.g. `.../scratchpad/agent-cc-qa.Cz5v` -> `cc-qa`).
    if let Some(base) = Path::new(cwd.trim_end_matches('/'))
        .file_name()
        .and_then(|n| n.to_str())
    {
        if base.to_ascii_lowercase().starts_with("agent-") {
            if let Some(handle) = normalize_agent_handle(base) {
                return Some(handle);
            }
        }
    }
    // An agent started in a folder of its own is given a brief whose heading
    // names it (`# cc-qa: ...`). Anywhere else a heading is the person's own
    // ("# Checkout"), and the agent went by that word for everybody.
    if !is_scratch_or_temp_path(cwd) || crate::link::is_agent_worktree(cwd) {
        return None;
    }
    let brief = || read_brief_snippet(cwd);
    ["prompt", "lastUserInput"]
        .iter()
        .filter_map(|key| input.get(*key).and_then(Value::as_str))
        .find_map(extract_heading_agent_name)
        .or_else(|| brief().as_deref().and_then(extract_heading_agent_name))
}

/// Extract `(workspace_id, project_id, repo_root)` from a local non-scratch
/// directory if it (or an ancestor) has `.contextstream/config.json` or an
/// entry in `~/.contextstream/mappings.json`.
fn resolve_local_checkout_binding(candidate_path: &Path) -> Option<(String, String, String)> {
    checkout_binding_with(
        candidate_path,
        || {
            let raw = std::fs::read_to_string(state_dir()?.join("mappings.json")).ok()?;
            serde_json::from_str::<Value>(&raw).ok()
        },
        is_scratch_or_temp_path,
    )
}

/// [`resolve_local_checkout_binding`] with the parsed `mappings.json` (read
/// only when a folder config does not bind the path) and the test for a
/// scratch or temporary path given.
fn checkout_binding_with(
    candidate_path: &Path,
    mappings: impl FnOnce() -> Option<Value>,
    is_scratch: impl Fn(&str) -> bool,
) -> Option<(String, String, String)> {
    let start = if candidate_path.is_file() {
        candidate_path.parent()?
    } else {
        candidate_path
    };
    let canonical = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let canonical_str = canonical.to_string_lossy().to_string();
    if is_scratch(&canonical_str) && !canonical.join(".contextstream/config.json").is_file() {
        return None;
    }

    // 1. Walk up to the nearest `.contextstream/config.json` that names a
    //    workspace or a project: it decides, as for every hook's scope
    //    (`common::hook_scope`). A config that names only a workspace (or an
    //    id that is not one) binds no project there, so the walk stops and a
    //    parent folder's project is not this one's; the mappings below still
    //    answer for the folder.
    let mut dir = canonical.clone();
    // The folder whose config stopped the walk without binding a project: a
    // mapping answers for it only at or under that folder.
    let mut stopped_at: Option<String> = None;
    for _ in 0..10 {
        let dir_str = dir.to_string_lossy().to_string();
        let cfg_path = dir.join(".contextstream").join("config.json");
        if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
            if let Ok(cfg) = serde_json::from_str::<Value>(&raw) {
                let names_scope = ["workspace_id", "project_id"].iter().any(|key| {
                    cfg.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.trim().is_empty())
                });
                if names_scope {
                    let proj = cfg
                        .get("project_id")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s.trim()).ok());
                    let ws = cfg
                        .get("workspace_id")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s.trim()).ok())
                        .or_else(|| proj.and_then(|pid| checkout_binding_workspace(&dir_str, pid)));
                    if let (Some(ws_id), Some(proj_id)) = (ws, proj) {
                        return Some((ws_id.to_string(), proj_id.to_string(), dir_str));
                    }
                    stopped_at = Some(dir_str);
                    break;
                }
            }
        }
        if !dir.pop() {
            break;
        }
    }

    // 2. Match against `~/.contextstream/mappings.json`.
    if let Some(parsed) = mappings() {
        let entries = parsed
            .get("mappings")
            .and_then(Value::as_array)
            .or_else(|| parsed.as_array());
        if let Some(arr) = entries {
            let mut best: Option<(usize, String, String, String)> = None;
            for item in arr {
                let Some(mapped_path) = item.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let mapped_norm = mapped_path.trim_end_matches('/');
                if mapped_norm.is_empty() || is_scratch(mapped_norm) {
                    continue;
                }
                if stopped_at.as_deref().is_some_and(|stop| {
                    mapped_norm != stop && !mapped_norm.starts_with(&format!("{stop}/"))
                }) {
                    continue;
                }
                if canonical_str == mapped_norm
                    || canonical_str.starts_with(&format!("{mapped_norm}/"))
                {
                    let ws = item
                        .get("workspace_id")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s.trim()).ok());
                    let proj = item
                        .get("project_id")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s.trim()).ok());
                    if let (Some(ws_id), Some(proj_id)) = (ws, proj) {
                        if best.as_ref().is_none_or(|b| mapped_norm.len() > b.0) {
                            best = Some((
                                mapped_norm.len(),
                                ws_id.to_string(),
                                proj_id.to_string(),
                                mapped_norm.to_string(),
                            ));
                        }
                    }
                }
            }
            if let Some((_, ws_id, proj_id, root)) = best {
                return Some((ws_id, proj_id, root));
            }
        }
    }

    None
}

fn expand_tilde(token: &str) -> PathBuf {
    if let Some(rest) = token.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(token)
}

/// Resolve a repo short name (from `--repo <name>` or `owner/<name>`) against
/// checkouts mapped in `~/.contextstream/mappings.json`, then common developer
/// directories (`~/dev/<name>`, `~/code/<name>`, `~/src/<name>`, `~/<name>`,
/// `/workspace/<name>`).
fn resolve_repo_name_locally(repo_name: &str) -> Option<(String, String, String)> {
    let target = repo_name.trim().trim_matches('/').to_ascii_lowercase();
    if target.is_empty() {
        return None;
    }
    let short_name = target.rsplit('/').next().unwrap_or(&target);

    if let Some(mappings_dir) = state_dir() {
        if let Ok(raw) = std::fs::read_to_string(mappings_dir.join("mappings.json")) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(arr) = parsed
                    .get("mappings")
                    .and_then(Value::as_array)
                    .or_else(|| parsed.as_array())
                {
                    let mut matches = Vec::new();
                    for item in arr {
                        let Some(mapped_path) = item.get("path").and_then(Value::as_str) else {
                            continue;
                        };
                        if is_scratch_or_temp_path(mapped_path) {
                            continue;
                        }
                        let base = mapped_path
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let pname = item
                            .get("project_name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if base == short_name || pname == short_name {
                            if let Some(found) =
                                resolve_local_checkout_binding(Path::new(mapped_path))
                            {
                                matches.push(found);
                            }
                        }
                    }
                    matches.dedup_by(|a, b| a.1 == b.1);
                    if matches.len() == 1 {
                        return matches.into_iter().next();
                    }
                }
            }
        }
    }

    let mut candidate_dirs = vec![PathBuf::from("/workspace").join(short_name)];
    if let Some(home) = dirs::home_dir() {
        for dir in ["dev", "code", "src"] {
            candidate_dirs.push(home.join(dir).join(short_name));
        }
        candidate_dirs.push(home.join(short_name));
    }
    for dir in candidate_dirs {
        if dir.is_dir() {
            if let Some(found) = resolve_local_checkout_binding(&dir) {
                return Some(found);
            }
        }
    }
    None
}

/// Scan free-form text (a shell command, prompt, or `brief.md`) for filesystem
/// paths or `--repo <name>` / `owner/repo` hints that resolve to a local bound
/// repository checkout.
fn discover_repo_binding_from_text(text: &str) -> Option<(String, String, String)> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for (idx, raw_tok) in tokens.iter().enumerate() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
            )
        });
        if tok.is_empty() {
            continue;
        }
        if tok == "--repo" {
            if let Some(next) = tokens.get(idx + 1) {
                let clean = next.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';'));
                if let Some(found) = resolve_repo_name_locally(clean) {
                    return Some(found);
                }
            }
            continue;
        }
        if let Some(repo) = tok.strip_prefix("--repo=") {
            if let Some(found) = resolve_repo_name_locally(repo) {
                return Some(found);
            }
            continue;
        }
        if tok.starts_with('/') || tok.starts_with("~/") {
            let candidate = expand_tilde(tok);
            if candidate.exists() {
                if let Some(found) = resolve_local_checkout_binding(&candidate) {
                    return Some(found);
                }
            }
        } else if let Some((org, repo)) = tok.split_once('/') {
            if !org.is_empty()
                && !repo.is_empty()
                && !repo.contains('/')
                && org
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                && repo
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                if let Some(found) = resolve_repo_name_locally(repo) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn discover_repo_binding_from_tool_args(
    cwd: &str,
    tool_args: &Value,
) -> Option<(String, String, String)> {
    // 1. Direct path arguments across Claude Code, Codex, Cursor, and Antigravity.
    for key in [
        "file_path",
        "path",
        "Path",
        "TargetFile",
        "DirectoryPath",
        "SearchPath",
        "workdir",
        "cwd",
    ] {
        if let Some(raw) = tool_args.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let candidate = if trimmed.starts_with('/') || trimmed.starts_with("~/") {
                    expand_tilde(trimmed)
                } else {
                    Path::new(cwd).join(trimmed)
                };
                if candidate.exists() {
                    if let Some(found) = resolve_local_checkout_binding(&candidate) {
                        return Some(found);
                    }
                }
            }
        }
    }
    if let Some(paths) = tool_args.get("paths").and_then(Value::as_array) {
        for item in paths.iter().filter_map(Value::as_str) {
            let candidate = expand_tilde(item.trim());
            if candidate.exists() {
                if let Some(found) = resolve_local_checkout_binding(&candidate) {
                    return Some(found);
                }
            }
        }
    }
    // 2. Shell command strings (`command` in Claude/Codex, `CommandLine` in Antigravity).
    for cmd_key in ["command", "CommandLine"] {
        if let Some(cmd_val) = tool_args.get(cmd_key) {
            let cmd_text = match cmd_val {
                Value::String(s) => Some(s.clone()),
                Value::Array(arr) => {
                    let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                    (!parts.is_empty()).then(|| parts.join(" "))
                }
                _ => None,
            };
            if let Some(text) = cmd_text {
                if let Some(found) = discover_repo_binding_from_text(&text) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Record the repository a scratch-folder session works in, read from one
/// tool call's arguments. The first repository found sticks. Sessions in a
/// real folder return at once; scoped ones cost one small file read.
pub(crate) fn observe_tool_args(input: &Value, cwd: &str, tool_args: &Value) {
    if !mid_run_notices_enabled() || !is_scratch_or_temp_path(cwd) {
        return;
    }
    let key = session_state_key(input, cwd);
    if read_session_entry_fast(&key).is_some_and(|entry| entry.observed_project_id.is_some()) {
        return;
    }
    let Some((workspace_id, project_id, repo_root)) =
        discover_repo_binding_from_tool_args(cwd, tool_args)
    else {
        return;
    };
    let _ = update_session_entry_for_hook(input, &key, |entry| {
        if entry.observed_project_id.is_none() {
            entry.observed_workspace_id = Some(workspace_id);
            entry.observed_project_id = Some(project_id);
            entry.observed_repo_root = Some(repo_root);
        }
    });
}

/// Record what a session start or prompt says about the session: the
/// repository it names and the agent's handle.
pub(crate) fn observe_session_context(input: &Value, cwd: &str) {
    if !mid_run_notices_enabled() {
        return;
    }
    let mut discovered = if !is_scratch_or_temp_path(cwd) {
        resolve_local_checkout_binding(Path::new(cwd))
    } else {
        None
    };
    if discovered.is_none() {
        for key in ["prompt", "lastUserInput"] {
            if let Some(text) = input.get(key).and_then(Value::as_str) {
                discovered = discover_repo_binding_from_text(text);
                if discovered.is_some() {
                    break;
                }
            }
        }
    }
    if discovered.is_none() {
        if let Some(brief) = read_brief_snippet(cwd) {
            discovered = discover_repo_binding_from_text(&brief);
        }
    }
    let derived_agent = derive_agent_name(input, cwd);
    let derived_title = derive_agent_title(input, cwd);
    if discovered.is_none() && derived_agent.is_none() && derived_title.is_none() {
        return;
    }
    let key = session_state_key(input, cwd);
    let host_sid = common::host_session_key(input);
    let _ = update_session_entry_within(&key, hook_state_wait(input), |entry| {
        if let Some((workspace_id, project_id, repo_root)) = discovered {
            entry.observed_workspace_id = Some(workspace_id);
            entry.observed_project_id = Some(project_id);
            entry.observed_repo_root = Some(repo_root);
        }
        if derived_agent.is_some() {
            entry.agent_name = derived_agent;
        }
        if derived_title.is_some() {
            entry.agent_title = derived_title;
        }
        if entry.host_session_id.is_none() {
            entry.host_session_id = host_sid;
        }
    });
}

/// Forget the checkout this host session was seen in if it is bound to the
/// workspace `refused`, where the API does not let this account save.
pub(crate) fn forget_observed_workspace(host_session_id: &str, cwd: &str, refused: &str) {
    let key = session_state_key(&serde_json::json!({ "session_id": host_session_id }), cwd);
    let is_refused = |entry: &MidRunSessionState| {
        entry
            .observed_workspace_id
            .as_deref()
            .is_some_and(|id| common::scope_id_matches(Some(id), refused))
    };
    if !read_session_entry_fast(&key)
        .as_ref()
        .is_some_and(is_refused)
    {
        return;
    }
    let _ = update_session_entry(&key, |entry| {
        if is_refused(entry) {
            entry.observed_workspace_id = None;
            entry.observed_project_id = None;
            entry.observed_repo_root = None;
        }
    });
}

/// Resolve the best `(ApiConfig, effective_folder_path, agent_name)` for hook
/// calls, substituting a scratch directory with the observed repo checkout when
/// available.
pub(crate) fn resolve_hook_scope(input: &Value, cwd: &str) -> ResolvedHookScope {
    let host_session_id = common::host_session_key(input);
    let coordination_session_id = input
        .get(NAMED_SESSION_KEY)
        .and_then(Value::as_str)
        .and_then(super::durable_capture::plain_session_id)
        .or_else(|| host_session_id.as_deref().and_then(session_api_session_id));
    let key = session_state_key(input, cwd);
    let cached = read_session_entry_fast(&key);

    let mut config = common::folder_config(cwd);
    let own = (config.workspace_id.clone(), config.project_id.clone());
    let mut effective_folder = cwd.to_string();

    // 1. If the session initialized via MCP (`init`/`context`), trust that scope.
    if config.workspace_id.is_none() || config.project_id.is_none() {
        if let Some((ws, proj)) = host_session_id.as_deref().and_then(session_primary_scope) {
            // The workspace setup chose for this machine stands in only for
            // a folder that names none: the project the session resolved
            // comes with its own workspace.
            let machine_workspace_only =
                config.project_id.is_none() && common::folder_scope(cwd) == (None, None);
            let (ws, proj) = (ws.to_string(), proj.to_string());
            if machine_workspace_only {
                config.workspace_id = Some(ws);
                config.project_id = Some(proj);
            } else if common::scope_id_matches(config.workspace_id.as_deref(), &ws)
                && common::scope_id_matches(config.project_id.as_deref(), &proj)
            {
                config.workspace_id.get_or_insert(ws);
                config.project_id.get_or_insert(proj);
            }
        }
    }

    // 2. If `cwd` is a scratch/temp folder (or still has no project), check
    //    observed repo state, prompt/brief text, or non-scratch local bindings.
    if config.project_id.is_none() || is_scratch_or_temp_path(cwd) {
        let mut repo_match = cached.as_ref().and_then(|e| {
            Some((
                e.observed_workspace_id.clone()?,
                e.observed_project_id.clone()?,
                e.observed_repo_root.clone().unwrap_or_default(),
            ))
        });

        if repo_match.is_none() && !is_scratch_or_temp_path(cwd) {
            repo_match = resolve_local_checkout_binding(Path::new(cwd));
        }
        if repo_match.is_none() {
            for prompt_key in ["prompt", "lastUserInput"] {
                if let Some(text) = input.get(prompt_key).and_then(Value::as_str) {
                    repo_match = discover_repo_binding_from_text(text);
                    if repo_match.is_some() {
                        break;
                    }
                }
            }
        }
        if repo_match.is_none() {
            if let Some(brief) = read_brief_snippet(cwd) {
                repo_match = discover_repo_binding_from_text(&brief);
            }
        }

        if let Some((ws_id, proj_id, repo_root)) = repo_match {
            // An observed checkout supplies a single binding. Its path and
            // project cannot follow an override to another workspace.
            let (workspace, project) = common::env_scope();
            if common::scope_id_matches(workspace.as_deref(), &ws_id)
                && common::scope_id_matches(project.as_deref(), &proj_id)
            {
                config.workspace_id = Some(workspace.unwrap_or(ws_id));
                config.project_id = Some(project.unwrap_or(proj_id));
                if !repo_root.is_empty() {
                    effective_folder = repo_root;
                }
            }
        } else if config.workspace_id.is_none() {
            // Even when only a single workspace is mapped on this machine, pick
            // up its workspace_id from ~/.contextstream/mappings.json so
            // workspace-targeted / agent-targeted shares reach scratch agents.
            if let Some(ws_id) = single_mapped_workspace_id() {
                config.workspace_id = Some(ws_id);
            }
        }
    }

    (config.workspace_id, config.project_id) = with_resolved_scope(own, &config, cwd);
    let agent_name = cached
        .as_ref()
        .and_then(|e| e.agent_name.clone())
        .or_else(|| derive_agent_name(input, cwd));
    let agent_title = cached
        .and_then(|e| e.agent_title)
        .or_else(|| derive_agent_title(input, cwd))
        .or_else(|| agent_name.clone());

    ResolvedHookScope {
        config,
        effective_folder_path: effective_folder,
        agent_name,
        agent_title,
        coordination_session_id,
        host_session_id,
    }
}

/// The workspace and project the prompt hook asks for the session's context
/// with, for the session `input` names in `cwd`: the folder's scope as every
/// hook reads it (`common::hook_scope`), with what [`resolve_hook_scope`]
/// resolved for the session ([`with_resolved_scope`]). The hooks that save
/// the session's transcript save it with the same ids, so it is kept where
/// the session's context comes from.
pub(crate) fn context_scope(input: &Value, cwd: &str) -> (Option<String>, Option<String>) {
    with_resolved_scope(
        common::hook_scope(cwd),
        &resolve_hook_scope(input, cwd).config,
        cwd,
    )
}

/// `own`, the folder's scope (`common::hook_scope`), with what
/// [`resolve_hook_scope`] resolved for the session (`resolved`): its
/// workspace where `own` names none, and its project, with its own
/// workspace, where `own` names no project or `cwd` is a scratch folder (a
/// scratch-folder session takes the repository scope its prompt, brief, or
/// tool calls point at).
pub(crate) fn with_resolved_scope(
    own: (Option<String>, Option<String>),
    resolved: &ApiConfig,
    cwd: &str,
) -> (Option<String>, Option<String>) {
    let (mut workspace_id, mut project_id) = own;
    if workspace_id.is_none() {
        workspace_id = resolved.workspace_id.clone();
    }
    if (project_id.is_none() || is_scratch_or_temp_path(cwd)) && resolved.project_id.is_some() {
        project_id = resolved.project_id.clone();
        if resolved.workspace_id.is_some() {
            workspace_id = resolved.workspace_id.clone();
        }
    }
    (workspace_id, project_id)
}

fn single_mapped_workspace_id() -> Option<String> {
    let dir = state_dir()?;
    let raw = std::fs::read_to_string(dir.join("mappings.json")).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let arr = parsed
        .get("mappings")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())?;
    let mut workspaces: Vec<String> = arr
        .iter()
        .filter_map(|item| item.get("workspace_id").and_then(Value::as_str))
        .filter_map(|s| Uuid::parse_str(s.trim()).ok().map(|u| u.to_string()))
        .collect();
    workspaces.sort();
    workspaces.dedup();
    (workspaces.len() == 1).then(|| workspaces.remove(0))
}

/// Parse `notice_id="<id>"` out of a `[COORDINATION]` line.
pub fn extract_notice_id_from_line(line: &str) -> Option<String> {
    let marker = "notice_id=\"";
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    plain_session_id(&rest[..end])
}

/// True when `line` opens a tagged block such as `[COORDINATION]`.
fn starts_with_tag(line: &str) -> bool {
    line.strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .is_some_and(|(tag, _)| {
            !tag.is_empty()
                && tag
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || matches!(c, '_' | ' '))
        })
}

/// Split hook context into tagged blocks; a line without a tag continues the
/// block before it (a notice whose reason spans lines stays one notice).
fn tagged_blocks(raw: &str) -> Vec<String> {
    let mut blocks: Vec<String> = Vec::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if starts_with_tag(line) {
            blocks.push(line.to_string());
        } else if let Some(block) = blocks.last_mut() {
            block.push(' ');
            block.push_str(line);
        }
    }
    blocks
}

/// Record the `[COORDINATION]`, `[LESSONS_WARNING]`, and `[PREFERENCE]` lines
/// a prompt hook already showed, so a mid-run poll never shows them again.
/// The prompt does not wait on it: when the session's state stays held past
/// [`hook_state_wait`], nothing is recorded and a later poll may show them.
///
/// The prompt hook makes this record only once its answer has been printed,
/// with the text it printed, waiting at most `wait` for the session's state
/// (`None`: as long as it takes): a notice the person was not shown must not
/// count as delivered.
pub(crate) fn record_prompt_delivery(
    input: &Value,
    cwd: &str,
    context_text: &str,
    wait: Option<Duration>,
) {
    if !mid_run_notices_enabled() {
        return;
    }
    let key = session_state_key(input, cwd);
    let now_ms = now_unix_ms();
    let agent = derive_agent_name(input, cwd);
    let title = derive_agent_title(input, cwd);
    let host_sid = common::host_session_key(input);
    let api_sid = host_sid.as_deref().and_then(session_api_session_id);
    let cwd = cwd.to_string();
    let mut delivered_ids_for_confirm = Vec::new();
    let _ = update_session_entry_within(&key, wait.or_else(|| hook_state_wait(input)), |entry| {
        entry.last_poll_unix_ms = now_ms;
        entry.checked_in_summary = true;
        entry.cwd = Some(cwd.clone());
        if entry.host_session_id.is_none() {
            entry.host_session_id = host_sid;
        }
        if api_sid.is_some() {
            entry.api_session_id = api_sid;
        }
        if entry.agent_name.is_none() {
            entry.agent_name = agent;
        }
        if entry.agent_title.is_none() {
            entry.agent_title = title;
        }
        let blocks = tagged_blocks(context_text);
        let shown: Vec<String> = blocks.iter().map(|block| block_token(block)).collect();
        drop_shown(entry, &shown);
        for block in blocks {
            if block.starts_with("[COORDINATION]") {
                let extracted = extract_notice_id_from_line(&block);
                if let Some(ref id) = extracted {
                    delivered_ids_for_confirm.push(id.clone());
                    push_bounded(
                        &mut entry.pending_delivered_confirm,
                        id.clone(),
                        MAX_DELIVERED_IDS,
                    );
                }
                let id = extracted.unwrap_or_else(|| sha256_hex(block.as_bytes()));
                push_bounded(&mut entry.delivered_notice_ids, id, MAX_DELIVERED_IDS);
            } else if block.starts_with("[LESSONS_WARNING]") {
                push_bounded(&mut entry.seen_lesson_lines, block, MAX_SEEN_STATIC_LINES);
            } else if block.starts_with("[PREFERENCE]") {
                push_bounded(
                    &mut entry.seen_preference_lines,
                    block,
                    MAX_SEEN_STATIC_LINES,
                );
            }
        }
    });
    if !delivered_ids_for_confirm.is_empty() {
        start_background_confirm(input, &cwd, &key, "claude");
    }
}

// ---------------------------------------------------------------------------
// Prompt hook: standing text once per window
// ---------------------------------------------------------------------------

/// How long the prompt hook leaves out what it showed, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StandingRepeat {
    /// Standing lines: `CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS` (default
    /// 600). Zero turns the whole throttle off: every prompt gets everything,
    /// notices included.
    pub standing_ms: u64,
    /// The full copy of a coordination notice:
    /// `CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS` (default 1800). Zero prints
    /// every pending notice in full with every prompt.
    pub notice_ms: u64,
}

impl StandingRepeat {
    pub(crate) fn from_env() -> Self {
        Self {
            standing_ms: repeat_ms_from_env(
                "CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS",
                DEFAULT_STANDING_REPEAT_SECS,
            ),
            notice_ms: repeat_ms_from_env(
                "CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS",
                DEFAULT_NOTICE_REPEAT_SECS,
            ),
        }
    }
}

/// A number of seconds from the environment, as milliseconds; the default
/// when it is unset or no number.
fn repeat_ms_from_env(name: &str, default_secs: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|secs| secs.min(MAX_STANDING_REPEAT_SECS))
        .unwrap_or(default_secs)
        * 1_000
}

/// Remember `at_unix_ms` as the last full copy of the notice these tokens name.
fn record_notice_copy(entry: &mut MidRunSessionState, tokens: Vec<String>, at_unix_ms: u64) {
    for token in tokens {
        if let Some(copy) = entry
            .standing_notice_copies
            .iter_mut()
            .find(|copy| copy.token == token)
        {
            copy.at_unix_ms = at_unix_ms;
            continue;
        }
        if entry.standing_notice_copies.len() >= MAX_DELIVERED_IDS {
            let excess = entry.standing_notice_copies.len() + 1 - MAX_DELIVERED_IDS;
            entry.standing_notice_copies.drain(0..excess);
        }
        entry
            .standing_notice_copies
            .push(NoticeCopy { token, at_unix_ms });
    }
}

/// True when `line` opens a block of hook text: `[PREFERENCE] ...`, and also
/// `[CONTEXTSTREAM WORKFLOW harness_teaching_v4]`, whose name `starts_with_tag`
/// does not take.
fn opens_standing_block(line: &str) -> bool {
    line.strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .is_some_and(|(tag, _)| {
            tag.len() <= 64
                && tag.starts_with(|c: char| c.is_ascii_uppercase())
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' ' | '-' | '.'))
        })
}

/// Blocks the prompt hook never leaves out: they are about this prompt, or
/// the API hands them out once.
fn is_per_prompt_block(header: &str) -> bool {
    header.starts_with("[INSTRUCT]") || header.starts_with("[CONTEXTSTREAM_NOTICE]")
}

/// The item a `[COORDINATION]` notice is about, read only where the API
/// writes it: `[COORDINATION] (<urgency>) from <origin>: item=<uuid> ...`.
/// An `item=` anywhere else (quoted in a reason) is not this notice's item.
fn notice_item_from_header(header: &str) -> Option<String> {
    let rest = header
        .trim_start()
        .strip_prefix("[COORDINATION]")?
        .trim_start();
    let rest = match rest.strip_prefix('(') {
        Some(after) => after.split_once(')')?.1.trim_start(),
        None => rest,
    };
    let (origin, after) = rest.strip_prefix("from ")?.split_once(": item=")?;
    if origin.contains(": ") {
        return None;
    }
    let candidate = after.get(..36)?;
    Uuid::parse_str(candidate).ok().map(|item| item.to_string())
}

/// A short hash of a notice's words with every `notice_id="..."` value left
/// out: the same notice re-addressed under a new id reads the same, and a
/// reply or a new verdict on the same item reads new.
fn notice_words_hash(joined: &str) -> String {
    const MARKER: &str = "notice_id=\"";
    let mut words = String::with_capacity(joined.len());
    let mut rest = joined;
    while let Some(start) = rest.find(MARKER) {
        let value_start = start + MARKER.len();
        words.push_str(&rest[..value_start]);
        rest = &rest[value_start..];
        match rest.find('"') {
            Some(end) => rest = &rest[end..],
            None => break,
        }
    }
    words.push_str(rest);
    let mut hash = sha256_hex(words.as_bytes());
    hash.truncate(16);
    hash
}

/// What a standing line is remembered by: the trimmed line and, for a line
/// without a tag of its own, the header it stands under.
fn standing_line_hash(header: &str, line: &str) -> String {
    let mut hash = sha256_hex(format!("{}\n{}", header.trim(), line.trim()).as_bytes());
    hash.truncate(16);
    hash
}

/// A header line (or none, for text before any header) and the untagged lines
/// under it, up to the next header or blank line.
struct StandingBlock<'a> {
    header: Option<&'a str>,
    lines: Vec<&'a str>,
    /// A blank line separated this block from the one before it.
    after_blank: bool,
    /// Lines from `<name>` to `</name>` (the API wraps critical alerts in
    /// `<system-reminder>`): delivered whole or not at all, so a closing tag
    /// never goes out without its opening one.
    wrapped: bool,
}

/// The name in a line that is exactly `<name>`.
fn wrapper_open_name(line: &str) -> Option<&str> {
    let name = line.strip_prefix('<')?.strip_suffix('>')?;
    (!name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
    .then_some(name)
}

fn standing_blocks(text: &str) -> Vec<StandingBlock<'_>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks: Vec<StandingBlock<'_>> = Vec::new();
    let mut open = false;
    let mut after_blank = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        index += 1;
        if trimmed.is_empty() {
            open = false;
            after_blank = true;
            continue;
        }
        let wrapped_end = wrapper_open_name(trimmed).and_then(|name| {
            let close = format!("</{name}>");
            lines[index..]
                .iter()
                .position(|later| later.trim() == close)
                .map(|offset| index + offset)
        });
        if let Some(end) = wrapped_end {
            blocks.push(StandingBlock {
                header: None,
                lines: lines[index - 1..=end].to_vec(),
                after_blank,
                wrapped: true,
            });
            index = end + 1;
            open = false;
            after_blank = false;
        } else if opens_standing_block(trimmed) {
            blocks.push(StandingBlock {
                header: Some(line),
                lines: Vec::new(),
                after_blank,
                wrapped: false,
            });
            open = true;
            after_blank = false;
        } else if let Some(block) = blocks.last_mut().filter(|_| open) {
            block.lines.push(line);
        } else {
            blocks.push(StandingBlock {
                header: None,
                lines: vec![line],
                after_blank,
                wrapped: false,
            });
            open = true;
            after_blank = false;
        }
    }
    blocks
}

/// The tokens a `[COORDINATION]` block is remembered by, and its notice id.
fn coordination_tokens(block: &StandingBlock<'_>) -> (Vec<String>, Option<String>) {
    let mut joined = block.header.unwrap_or_default().trim().to_string();
    for line in &block.lines {
        joined.push(' ');
        joined.push_str(line.trim());
    }
    let notice_id = extract_notice_id_from_line(&joined);
    let mut tokens: Vec<String> = Vec::new();
    if let Some(id) = notice_id.as_deref() {
        tokens.push(format!("id:{id}"));
    }
    // The item alone would hide a reply, which keeps the item of the notice it
    // answers: an item stands for a notice only with the same words.
    if let Some(item) = block.header.and_then(notice_item_from_header) {
        tokens.push(format!("item:{item}:{}", notice_words_hash(&joined)));
    }
    if tokens.is_empty() {
        tokens.push(format!("text:{}", sha256_hex(joined.as_bytes())));
    }
    (tokens, notice_id)
}

fn push_standing_block<'a>(out: &mut Vec<&'a str>, after_blank: bool, lines: &[&'a str]) {
    if lines.is_empty() {
        return;
    }
    if after_blank && !out.is_empty() {
        out.push("");
    }
    out.extend_from_slice(lines);
}

/// One line for the notices left out: how many, and how to act on them.
fn unacknowledged_notices_line(count: usize, ids: &[String]) -> String {
    let (noun, verb) = if count == 1 {
        ("notice", "is")
    } else {
        ("notices", "are")
    };
    let mut line =
        format!("[COORDINATION] {count} {noun} shown earlier {verb} still unacknowledged: ");
    let listed: Vec<&String> = ids.iter().take(MAX_LISTED_UNACKED_NOTICES).collect();
    if let Some((first, rest)) = listed.split_first() {
        line.push_str(&format!(
            "ack via coordination(action=\"ack\", notice_id=\"{first}\")"
        ));
        for id in rest {
            line.push_str(&format!(" / \"{id}\""));
        }
        line.push_str(", or read coordination(action=\"inbox\").");
    } else {
        line.push_str("read coordination(action=\"inbox\").");
    }
    line
}

/// What the prompt hook shows of its standing text (workflow block, hook
/// context, lifecycle note) for one prompt, and what it remembers of it.
///
/// - No window open (first prompt of a session, a reset, or `window_ms` since
///   the last full delivery): `text` is returned as it is and a window starts.
/// - Inside a window: a line already delivered in it is left out, by equality
///   of the trimmed line (not by its tag). A line that is new is delivered; a
///   new line without a tag of its own (a numbered step, a `- ` bullet) comes
///   with its header, and a new header comes with its whole block. One line
///   says how much was left out and when it was shown.
/// - A `[COORDINATION]` notice is printed in full once, by notice id or by
///   the item it names with the same words (a reply on the item is new
///   words, so it is printed); after that one line counts the notices still coming
///   back and names their ids. Nothing is acknowledged here. This has its own
///   clock: a full delivery of the standing text does not bring a notice
///   back. A notice still pending `repeat.notice_ms` after its last full copy
///   is printed in full again.
/// - `[INSTRUCT]` and `[CONTEXTSTREAM_NOTICE]` blocks are always delivered.
///
/// The memory is bounded: `MAX_STANDING_LINE_HASHES` lines per window and
/// `MAX_DELIVERED_IDS` notice tokens, the oldest giving way (what is
/// forgotten is shown again), and the state file itself is removed after
/// `MAX_SESSION_AGE` without a hook call, after which the next prompt is full.
pub(crate) fn filter_standing_text(
    entry: &mut MidRunSessionState,
    text: &str,
    now_ms: u64,
    repeat: StandingRepeat,
) -> String {
    let started = entry.standing_window_started_unix_ms;
    let window_open = started != 0 && now_ms >= started && now_ms - started < repeat.standing_ms;
    // The first prompt of a window the session-start hook opened: what is
    // left out stands right above it, so no line says it was shown earlier.
    let follows_session_start =
        std::mem::take(&mut entry.standing_seeded_at_session_start) && window_open;
    let blocks = standing_blocks(text);
    if !window_open {
        entry.standing_window_started_unix_ms = now_ms;
        entry.standing_line_hashes.clear();
    }
    // A full copy older than the notice window stands in for nothing.
    entry
        .standing_notice_copies
        .retain(|copy| now_ms.saturating_sub(copy.at_unix_ms) < repeat.notice_ms);
    // What was delivered before this prompt: a line this text holds twice is
    // judged the same way both times.
    let seen_lines: HashSet<String> = entry.standing_line_hashes.iter().cloned().collect();
    let seen_copies: Vec<NoticeCopy> = entry.standing_notice_copies.clone();

    let mut out: Vec<&str> = Vec::new();
    let mut omitted_lines = 0usize;
    let mut unacked_count = 0usize;
    let mut unacked_ids: Vec<String> = Vec::new();

    for block in &blocks {
        let header = block.header.unwrap_or_default();
        let whole: Vec<&str> = block
            .header
            .iter()
            .copied()
            .chain(block.lines.iter().copied())
            .collect();

        if is_per_prompt_block(header.trim()) {
            push_standing_block(&mut out, block.after_blank, &whole);
            continue;
        }

        if header.trim().starts_with("[COORDINATION]") {
            if repeat.notice_ms == 0 {
                push_standing_block(&mut out, block.after_blank, &whole);
                continue;
            }
            let (tokens, notice_id) = coordination_tokens(block);
            // The last full copy of this notice, or of the same words on its item.
            let shown_at = seen_copies
                .iter()
                .filter(|copy| tokens.contains(&copy.token) && now_ms >= copy.at_unix_ms)
                .map(|copy| copy.at_unix_ms)
                .max();
            record_notice_copy(entry, tokens, shown_at.unwrap_or(now_ms));
            if shown_at.is_some() {
                unacked_count += 1;
                if let Some(id) = notice_id.filter(|id| !unacked_ids.contains(id)) {
                    unacked_ids.push(id);
                }
            } else {
                push_standing_block(&mut out, block.after_blank, &whole);
            }
            continue;
        }

        if block.wrapped {
            let region: Vec<&str> = block.lines.iter().map(|line| line.trim()).collect();
            let hash = standing_line_hash("", &region.join("\n"));
            if seen_lines.contains(&hash) {
                omitted_lines += whole.len();
            } else {
                push_standing_block(&mut out, block.after_blank, &whole);
            }
            push_bounded(
                &mut entry.standing_line_hashes,
                hash,
                MAX_STANDING_LINE_HASHES,
            );
            continue;
        }

        let header_hash = block.header.map(|line| standing_line_hash("", line));
        let header_is_new = header_hash
            .as_ref()
            .is_some_and(|hash| !seen_lines.contains(hash));
        let line_hashes: Vec<String> = block
            .lines
            .iter()
            .map(|line| standing_line_hash(header, line))
            .collect();
        let mut keep: Vec<&str> = Vec::new();
        if header_is_new {
            // A header not shown yet brings its whole block.
            keep = whole;
        } else {
            let new_lines: Vec<&str> = block
                .lines
                .iter()
                .zip(&line_hashes)
                .filter(|(_, hash)| !seen_lines.contains(*hash))
                .map(|(line, _)| *line)
                .collect();
            if !new_lines.is_empty() {
                keep.extend(block.header);
                keep.extend(new_lines);
            }
            omitted_lines += whole.len() - keep.len();
        }
        for hash in header_hash.into_iter().chain(line_hashes) {
            push_bounded(
                &mut entry.standing_line_hashes,
                hash,
                MAX_STANDING_LINE_HASHES,
            );
        }
        push_standing_block(&mut out, block.after_blank, &keep);
    }

    if omitted_lines == 0 && unacked_count == 0 {
        // Nothing was left out: the text goes out byte for byte.
        return text.to_string();
    }

    let mut rendered: Vec<String> = Vec::new();
    if omitted_lines > 0 && !follows_session_start {
        let lines = if omitted_lines == 1 { "line" } else { "lines" };
        let minutes = now_ms.saturating_sub(started) / 60_000;
        let ago = if minutes == 0 {
            "under a minute ago".to_string()
        } else {
            format!("{minutes} min ago")
        };
        rendered.push(format!(
            "[CONTEXTSTREAM] Standing guidance ({omitted_lines} {lines}) was shown {ago} and still applies."
        ));
    }
    rendered.extend(out.into_iter().map(str::to_string));
    if unacked_count > 0 {
        rendered.push(unacknowledged_notices_line(unacked_count, &unacked_ids));
    }
    rendered.join("\n")
}

/// The standing text of a prompt hook's answer, with what this session was
/// already shown in the current window left out (see [`filter_standing_text`]),
/// and the record of what it shows ([`StandingRecord`]). Nothing is written
/// here: the hook makes the record once the answer is printed, so a text the
/// person never got does not count as shown.
///
/// The text comes back unchanged, with no record, when the throttle is off
/// (`CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS=0`, which also repeats every
/// notice; `CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS=0` repeats only the notices)
/// and when the payload names no session (the state would be keyed by folder,
/// which several sessions share). The state is read without its lock (it is
/// replaced whole); one that cannot be read is no state, and the text is
/// shown in full. `CONTEXTSTREAM_MID_RUN_NOTICES=0` does not turn this off.
pub(crate) fn plan_prompt_standing_text(
    input: &Value,
    cwd: &str,
    text: String,
) -> (String, Option<StandingRecord>) {
    let repeat = StandingRepeat::from_env();
    if repeat.standing_ms == 0 || common::host_session_key(input).is_none() {
        return (text, None);
    }
    let Some(path) = session_path(&session_state_key(input, cwd)) else {
        return (text, None);
    };
    // A session start that could not take the lock left word: what was shown
    // before it is not in the model's view, so nothing counts as delivered.
    let marker = standing_reset_marker(&path);
    let reset = marker.exists();
    let entry = read_session_entry(&path).unwrap_or_default();
    let before = StandingState::of(&entry);
    let mut planned = entry;
    if reset {
        forget_standing_window(&mut planned);
    }
    let started = planned.standing_window_started_unix_ms;
    let shown = filter_standing_text(&mut planned, &text, now_unix_ms(), repeat);
    let record = StandingRecord {
        new_window: planned.standing_window_started_unix_ms != started,
        after: StandingState::of(&planned),
        before,
        reset,
        marker,
        path,
    };
    (shown, Some(record))
}

/// What the prompt hook's standing window keeps: when it opened and what it
/// showed in it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StandingState {
    window_started_unix_ms: u64,
    line_hashes: Vec<String>,
    notice_copies: Vec<NoticeCopy>,
    seeded_at_session_start: bool,
}

impl StandingState {
    fn of(entry: &MidRunSessionState) -> Self {
        Self {
            window_started_unix_ms: entry.standing_window_started_unix_ms,
            line_hashes: entry.standing_line_hashes.clone(),
            notice_copies: entry.standing_notice_copies.clone(),
            seeded_at_session_start: entry.standing_seeded_at_session_start,
        }
    }

    fn apply(&self, entry: &mut MidRunSessionState) {
        entry.standing_window_started_unix_ms = self.window_started_unix_ms;
        entry.standing_line_hashes = self.line_hashes.clone();
        entry.standing_notice_copies = self.notice_copies.clone();
        entry.standing_seeded_at_session_start = self.seeded_at_session_start;
    }
}

/// What [`plan_prompt_standing_text`] showed, to record once it is printed.
#[derive(Debug, Clone)]
pub(crate) struct StandingRecord {
    path: PathBuf,
    marker: PathBuf,
    /// The session start's word ([`standing_reset_marker`]) was there.
    reset: bool,
    /// The window as the plan read it, and as it is with this text shown.
    before: StandingState,
    after: StandingState,
    new_window: bool,
}

impl StandingRecord {
    /// Record the text as shown, waiting at most `wait` for the session's
    /// state (`None`: as long as it takes). Not when the window changed since the plan read it (a session
    /// start began a new one, another prompt recorded first): what the plan
    /// left out was judged against a window that is gone, so nothing is
    /// recorded and the next prompt is judged afresh. Whether it was made.
    pub(crate) fn make(&self, wait: Option<Duration>) -> bool {
        let update = |entry: &mut MidRunSessionState| {
            if self.marker.exists() != self.reset || StandingState::of(entry) != self.before {
                return false;
            }
            self.after.apply(entry);
            entry.updated_at = Utc::now().to_rfc3339();
            if self.reset {
                let _ = std::fs::remove_file(&self.marker);
            }
            if self.new_window {
                // Under the session's lock no writer of its state is between
                // its copy and its rename: a copy an hour old was left.
                super::durable_capture::remove_leftover_copies(
                    &self.path,
                    super::durable_capture::LEFTOVER_COPY_AGE,
                );
            }
            true
        };
        let made = super::durable_capture::with_locked_json_then(&self.path, wait, update, |_| {})
            .unwrap_or(false);
        // Old sessions' files are otherwise removed only by the mid-run
        // poll, which `CONTEXTSTREAM_MID_RUN_NOTICES=0` turns off.
        if made && self.new_window {
            prune_stale_sessions();
        }
        made
    }
}

/// Open a standing window in which `held` counts as delivered: the standing
/// lines the session-start hook has just written into the session, and the
/// ones the session's rules file says. The prompt hook then leaves them out
/// of the session's first prompt as it leaves out a line it delivered itself
/// (by the same hashes, so a line that differs by a word is delivered), and
/// that prompt carries no count of them. Coordination notices and the blocks
/// that belong to one prompt are never held.
pub(crate) fn seed_standing_window(entry: &mut MidRunSessionState, held: &str, now_ms: u64) {
    entry.standing_window_started_unix_ms = now_ms;
    entry.standing_line_hashes.clear();
    entry.standing_seeded_at_session_start = true;
    for block in standing_blocks(held) {
        let header = block.header.unwrap_or_default();
        if block.wrapped
            || is_per_prompt_block(header.trim())
            || header.trim().starts_with("[COORDINATION]")
        {
            continue;
        }
        let hashes = block
            .header
            .map(|line| standing_line_hash("", line))
            .into_iter()
            .chain(
                block
                    .lines
                    .iter()
                    .map(|line| standing_line_hash(header, line)),
            );
        for hash in hashes {
            push_bounded(
                &mut entry.standing_line_hashes,
                hash,
                MAX_STANDING_LINE_HASHES,
            );
        }
    }
}

/// What a session-start hook records once it has written its text: the
/// session's standing window starts over (what the prompt hook showed before
/// a start, resume or compaction is no longer in the model's view), and the
/// standing lines in `held`, which the hook has just written, count as
/// delivered ([`seed_standing_window`]). `held` is empty for a client whose
/// prompt hook is not told what session start printed.
///
/// The hook never waits on this for longer than [`hook_state_wait`]. When
/// the session's state stays held, nothing is recorded and word is left
/// beside it ([`standing_reset_marker`]), so the next prompt forgets the old
/// window and is delivered in full. Whether the record was made.
pub(crate) fn restart_prompt_standing_window(input: &Value, cwd: &str, held: &str) -> bool {
    if common::host_session_key(input).is_none() {
        return false;
    }
    let key = session_state_key(input, cwd);
    let Some(path) = session_path(&key) else {
        return false;
    };
    let held = Some(held)
        .filter(|held| !held.trim().is_empty() && StandingRepeat::from_env().standing_ms != 0);
    // A session no prompt hook has throttled has nothing to forget.
    if held.is_none()
        && read_session_entry(&path).is_none_or(|entry| entry.standing_window_started_unix_ms == 0)
        && !standing_reset_marker(&path).exists()
    {
        return true;
    }
    restart_standing_window_at(
        &path,
        held,
        hook_state_wait(input).unwrap_or(STANDING_LOCK_WAIT),
    )
}

/// What a session-start hook does before anything else: it leaves word beside
/// the session's state ([`standing_reset_marker`]) that what the prompt hook
/// showed before is no longer in the model's view. The word is a file written
/// without the state's lock, so it neither waits nor fails the hook. A session
/// start stopped before it prints, or before it records
/// ([`restart_prompt_standing_window`], which takes the word back once the new
/// window is recorded), thus leaves the next prompt delivered in full. A
/// session whose state does not exist has nothing to forget.
pub(crate) fn invalidate_prompt_standing_window(input: &Value, cwd: &str) {
    if common::host_session_key(input).is_none() {
        return;
    }
    let Some(path) = session_path(&session_state_key(input, cwd)) else {
        return;
    };
    if path.exists() {
        let _ = std::fs::write(standing_reset_marker(&path), b"");
    }
}

/// [`restart_prompt_standing_window`] on the state file at `path`, waiting at
/// most `wait` for its lock.
fn restart_standing_window_at(path: &Path, held: Option<&str>, wait: Duration) -> bool {
    let recorded = with_locked_json_within(path, wait, |entry: &mut MidRunSessionState| {
        forget_standing_window(entry);
        if let Some(held) = held {
            seed_standing_window(entry, held, now_unix_ms());
        }
        entry.updated_at = Utc::now().to_rfc3339();
    })
    .is_some();
    let marker = standing_reset_marker(path);
    if recorded {
        let _ = std::fs::remove_file(marker);
    } else {
        let _ = std::fs::write(marker, b"");
    }
    recorded
}

/// [`seed_standing_window`] on the state file at `path`, waiting at most
/// `wait` for its lock; whether the window was recorded.
#[cfg(test)]
fn seed_standing_window_at(path: &Path, held: &str, wait: Duration) -> bool {
    restart_standing_window_at(path, Some(held), wait)
}

/// Forget what the prompt hook showed this session, so its next prompt is
/// delivered in full, coordination notices included. Called when a session
/// comes back from a compaction, and by the session start of Codex and of the
/// clients with hook names of their own (`super::host`), which wait for the
/// state as released: what was shown earlier is no longer in the model's
/// view. Claude Code's session start does it after writing its text
/// ([`restart_prompt_standing_window`]), and so does this function for any
/// other client.
pub(crate) fn reset_prompt_standing_window(input: &Value, cwd: &str) {
    if common::host_session_key(input).is_none() {
        return;
    }
    if !keeps_released_waits(input) {
        restart_prompt_standing_window(input, cwd, "");
        return;
    }
    let key = session_state_key(input, cwd);
    // A session no prompt hook has throttled has nothing to forget.
    if read_session_entry_fast(&key).is_none_or(|entry| entry.standing_window_started_unix_ms == 0)
    {
        return;
    }
    let _ = update_session_entry(&key, forget_standing_window);
}

/// What the session was asked, or its brief: one line of at most 500
/// characters, its credentials masked.
fn initial_task_summary(input: &Value, cwd: &str) -> Option<String> {
    let summary = |text: &str| {
        let masked = common::scrub_credential_tokens(text);
        let collapsed = masked.split_whitespace().collect::<Vec<_>>().join(" ");
        (!collapsed.is_empty()).then(|| collapsed.chars().take(500).collect::<String>())
    };
    ["prompt", "lastUserInput"]
        .iter()
        .filter_map(|key| input.get(*key).and_then(Value::as_str))
        .find_map(summary)
        .or_else(|| read_brief_snippet(cwd).as_deref().and_then(summary))
}

/// `hook mid-run-notices`: the `PreToolUse` hook setup installs for Codex,
/// where no ContextStream hook refuses a tool call. Shows waiting notices as
/// `additionalContext` (Codex accepts the Claude Code shape) and otherwise
/// prints an empty result.
///
/// It is the one hook of ContextStream's that Codex runs before a tool call,
/// so a run this session has open hears here that a tool call starts (no
/// network; nothing where live progress from the hooks is off).
pub async fn handle_notice_hook() -> anyhow::Result<()> {
    let input = super::read_stdin_json()?;
    let cwd = common::extract_cwd(&input);
    let tool = input
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Its person stopped it on the Agent Hub: no call goes on.
    if let Some(refused) = super::orders::refusal(&input, &cwd).await {
        return super::write_stdout_json(&refused);
    }
    super::run_progress::tool_started(&input, &cwd, tool);
    if let Some(args) = input.get("tool_input") {
        observe_tool_args(&input, &cwd, args);
    }
    match notice_to_show(&input, &cwd, "codex") {
        Some(notice) => {
            super::write_context_for_input(&input, notice.text.clone())?;
            notice.confirm_printed(&input, &cwd, "codex");
            Ok(())
        }
        None => super::write_stdout_json(&super::HookOutput::empty()),
    }
}

/// Every string inside a tool result, joined by lines.
fn tool_result_text(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|item| tool_result_text(item, out)),
        Value::Object(object) => object.values().for_each(|item| tool_result_text(item, out)),
        _ => {}
    }
}

/// Record the `[COORDINATION]` notices a ContextStream tool result (such as
/// `context` or `init`) already showed, so a mid-run poll that later returns
/// the same notice does not show it a second time.
///
/// What `init` or `context` showed a subagent counts as delivered to the
/// session for the API, which cannot tell the two apart; its main agent has
/// not read it, so it is left for that agent's next tool call.
pub(crate) fn record_tool_result_delivery(
    input: &Value,
    cwd: &str,
    tool: &str,
    tool_response: &Value,
) {
    if !mid_run_notices_enabled() {
        return;
    }
    let mut text = String::new();
    tool_result_text(tool_response, &mut text);
    if super::run_progress::Actor::of(input).agent_id.is_some() {
        if matches!(tool, "init" | "context") && text.contains("[COORDINATION]") {
            let key = session_state_key(input, cwd);
            let _ = update_session_entry_for_hook(input, &key, |entry| {
                queue_polled_context(entry, &text, false)
            });
        }
        return;
    }
    let ids: Vec<String> = tagged_blocks(&text)
        .iter()
        .filter(|block| block.starts_with("[COORDINATION]"))
        .filter_map(|block| extract_notice_id_from_line(block))
        .collect();
    if ids.is_empty() {
        return;
    }
    let key = session_state_key(input, cwd);
    let _ = update_session_entry_for_hook(input, &key, |entry| {
        drop_shown(entry, &ids);
        for id in ids {
            push_bounded(&mut entry.delivered_notice_ids, id, MAX_DELIVERED_IDS);
        }
    });
}

/// What a `progress` answer means for the deliveries the poll asks about.
#[derive(Debug, Default, PartialEq, Eq)]
struct ProgressFinding {
    /// A run the session reported, and the workspace the call named.
    reported: Option<ReportedRun>,
    /// That run is over.
    ended: bool,
    /// Deliveries the answer showed the agent.
    shown: Vec<String>,
}

/// The word after `mark` in a tool's text (`run_id=...`, `state=...`).
fn word_after(text: &str, mark: &str) -> Option<String> {
    let rest = text.get(text.find(mark)? + mark.len()..)?;
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    (!word.is_empty()).then_some(word)
}

fn uuid_text(raw: Option<&str>) -> Option<String> {
    Uuid::parse_str(raw?.trim()).ok().map(|id| id.to_string())
}

/// Read a `progress` call and its answer: the hosted gateway answers with a
/// structured part, a local server in words.
fn progress_finding(
    tool_input: &Value,
    answer: &super::run_progress::Answer,
    all_text: &str,
) -> ProgressFinding {
    let mut finding = ProgressFinding::default();
    if !answer.succeeded {
        return finding;
    }
    // Every delivery the answer showed: the tool ends each one's block (an
    // answer's frame, or a message in the server's own wrapper) with one
    // line on how to confirm it, which names the delivery. A person's words
    // are quoted wherever they are shown, so no line of theirs begins so.
    for line in all_text
        .lines()
        .filter(|line| line.starts_with(mcp_tools::domains::run_deliveries::CONFIRM_PREFIX))
    {
        if let Some(id) = uuid_text(word_after(line, "delivery_id=\"").as_deref()) {
            if !finding.shown.contains(&id) {
                finding.shown.push(id);
            }
        }
    }
    let action = tool_input
        .get("action")
        .and_then(Value::as_str)
        .map(|action| action.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !(action.is_empty() || action == "report") {
        return finding;
    }
    let run = answer.json.and_then(|json| json.get("run"));
    // In words, the run is named on the answer's first line. What follows may
    // quote what a person wrote, which names no run and ends none.
    let text = answer
        .text
        .and_then(|text| text.lines().next())
        .filter(|line| line.starts_with("[PROGRESS] Recorded"));
    let run_id = uuid_text(
        run.and_then(|run| run.get("run_id"))
            .and_then(Value::as_str),
    )
    .or_else(|| {
        uuid_text(
            text.and_then(|text| word_after(text, " run_id="))
                .as_deref(),
        )
    });
    let Some(run_id) = run_id else {
        return finding;
    };
    let state = run
        .and_then(|run| run.get("state"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| text.and_then(|text| word_after(text, " state=")));
    let said_finished = tool_input
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| {
            matches!(
                status.trim().to_ascii_lowercase().as_str(),
                "completed" | "partial" | "stopped" | "failed" | "cancelled"
            )
        });
    finding.ended = said_finished
        || matches!(state.as_deref(), Some("finished" | "stopped" | "failed"))
        || run
            .and_then(|run| run.get("liveness"))
            .and_then(Value::as_str)
            == Some("ended");
    finding.reported = Some(ReportedRun {
        run_id,
        workspace_id: uuid_text(tool_input.get("workspace_id").and_then(Value::as_str)).or_else(
            || {
                uuid_text(
                    run.and_then(|run| run.get("workspace_id"))
                        .and_then(Value::as_str),
                )
            },
        ),
        // The hook knows who called ([`record_progress_answer`]).
        reported_by: None,
    });
    finding
}

fn apply_progress_finding(entry: &mut MidRunSessionState, finding: ProgressFinding) {
    if let Some(run) = finding.reported {
        entry
            .reported_runs
            .retain(|known| known.run_id != run.run_id);
        if !finding.ended {
            entry.reported_runs.push(run);
            let excess = entry.reported_runs.len().saturating_sub(MAX_REPORTED_RUNS);
            entry.reported_runs.drain(0..excess);
        }
    }
    for id in finding.shown {
        // The agent has read it: a pointer at it would only send it back.
        let named = format!("(delivery_id={id})");
        // Old state files can contain several pointers in a single entry.
        entry.pending.retain_mut(|notice| {
            if notice.lines().any(|line| {
                line.starts_with("[CONTEXTSTREAM LIVE NOTICE]") && line.contains(&named)
            }) {
                *notice = notice
                    .lines()
                    .filter(|line| {
                        !(line.starts_with("[CONTEXTSTREAM LIVE NOTICE]") && line.contains(&named))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            !notice.is_empty()
        });
        push_bounded(
            &mut entry.noticed_deliveries,
            format!("{id}#tool"),
            MAX_DELIVERED_IDS,
        );
    }
}

/// PostToolUse of ContextStream's `progress` tool: remember the run the
/// session reported, so the poll can ask what a person sent it; forget a run
/// the session finished; and note the deliveries the answer itself showed.
/// The run also goes on the session's own list
/// ([`super::hook_rules::note_run`]), which keeps a finished one and does not
/// depend on the notices.
/// Never touches the network.
pub(crate) fn record_progress_answer(
    input: &Value,
    cwd: &str,
    tool_input: &Value,
    tool_response: &Value,
    answer: &super::run_progress::Answer,
) {
    let notices = mid_run_notices_enabled();
    if !notices && !super::hook_rules::enabled() {
        return;
    }
    let mut all_text = String::new();
    tool_result_text(tool_response, &mut all_text);
    let mut finding = progress_finding(tool_input, answer, &all_text);
    if let Some(run) = finding.reported.as_mut() {
        run.reported_by = super::run_progress::Actor::of(input)
            .agent_id
            .map(str::to_string);
    }
    if let (Some(reported), Some(session)) = (&finding.reported, common::host_session_key(input)) {
        if let Ok(run) = Uuid::parse_str(&reported.run_id) {
            super::hook_rules::note_run(&session, cwd, run, reported.workspace_id.as_deref());
        }
    }
    if !notices || finding == ProgressFinding::default() {
        return;
    }
    let key = session_state_key(input, cwd);
    let _ =
        update_session_entry_for_hook(input, &key, |entry| apply_progress_finding(entry, finding));
}

/// One delivery the poll found waiting.
struct Waiting {
    id: String,
    previous_claims: usize,
    pointer: String,
}

/// Queue a pointer for each delivery the session has not been pointed at.
fn queue_delivery_pointers(entry: &mut MidRunSessionState, found: Vec<Waiting>) {
    for waiting in found {
        let token = format!("{}#{}", waiting.id, waiting.previous_claims);
        if entry.noticed_deliveries.contains(&token) {
            continue;
        }
        push_bounded(&mut entry.noticed_deliveries, token, MAX_DELIVERED_IDS);
        // A `progress` answer showed it while this read was on its way.
        if waiting.previous_claims == 0
            && entry
                .noticed_deliveries
                .contains(&format!("{}#tool", waiting.id))
        {
            continue;
        }
        entry.pending.push(waiting.pointer);
    }
    let excess = entry.pending.len().saturating_sub(MAX_PENDING_NOTICES);
    entry.pending.drain(0..excess);
}

/// Ask what a person answered or wrote to the runs the session reported, and
/// leave a pointer for each delivery the session has not been pointed at.
/// The read counts an offer and changes nothing else: the claim is made by
/// the `progress` call the pointer names, where the words are shown and the
/// claim's token is kept for the reply. An API without the routes (404), or
/// whose database cannot hold deliveries yet (503 `deliveries_not_ready`),
/// is not asked again for ten minutes; any failure says nothing.
async fn check_deliveries(key: &str, editor: &str, config: &ApiConfig) {
    use mcp_client::deliveries::{is_no_way_back, is_not_ready, is_not_there, DeliveryReader};
    use mcp_tools::domains::run_deliveries::{pointer, CLAUDE_TOOL, TOOL};

    let Some(entry) = read_session_entry_fast(key) else {
        return;
    };
    if entry.reported_runs.is_empty() || now_unix_ms() < entry.deliveries_not_there_until_unix_ms {
        return;
    }
    let client = mcp_client::ContextStreamClient::new(mcp_types::Config {
        api_url: config.api_url.clone(),
        api_key: Some(config.api_key.clone()),
        ..Default::default()
    });
    let tool = if editor == "claude" {
        CLAUDE_TOOL
    } else {
        TOOL
    };
    let mut found = Vec::new();
    let mut not_there = false;
    for run in &entry.reported_runs {
        let ids = (
            Uuid::parse_str(&run.run_id).ok(),
            run.workspace_id
                .as_deref()
                .or(config.workspace_id.as_deref())
                .and_then(|id| Uuid::parse_str(id.trim()).ok()),
        );
        let (Some(run_id), Some(workspace_id)) = ids else {
            continue;
        };
        let reader = DeliveryReader {
            workspace_id,
            run_id: Some(run_id),
        };
        match client.read_deliveries(&reader).await {
            Ok(deliveries) => found.extend(deliveries.iter().map(|delivery| Waiting {
                id: delivery.id.to_string(),
                previous_claims: delivery.previous_claims,
                pointer: pointer(delivery, run_id, tool),
            })),
            // No such routes, or not yet; or this folder's key is not one
            // anything comes back to (the client asks nothing under it).
            Err(error)
                if is_not_there(&error) || is_not_ready(&error) || is_no_way_back(&error) =>
            {
                not_there = true;
                break;
            }
            Err(_) => {}
        }
    }
    if found.is_empty() && !not_there {
        return;
    }
    let _ = update_session_entry(key, |entry| {
        if not_there {
            entry.deliveries_not_there_until_unix_ms = now_unix_ms() + DELIVERIES_NOT_THERE_MS;
        }
        queue_delivery_pointers(entry, found);
    });
}

/// [`filter_and_record_polled_context`], left for the session's next hook.
fn queue_polled_context(entry: &mut MidRunSessionState, raw_context: &str, complete: bool) {
    let (rendered, _) = filter_and_record_polled_context(entry, raw_context, complete);
    if let Some(rendered) = rendered {
        entry.pending.push(rendered);
        let excess = entry.pending.len().saturating_sub(MAX_PENDING_NOTICES);
        entry.pending.drain(0..excess);
    }
}

/// Keep what a poll returned that this session has not seen: every new
/// `[COORDINATION]` notice, and lessons or preferences that appeared after
/// the first complete context, except the ones this session saved itself
/// (recorded, never announced). `complete` is false when the API answered
/// from its cache-miss fallback, which leaves lessons and preferences out:
/// those are then neither recorded nor announced. Returns the rendered
/// message (if any) and the notice ids to acknowledge.
pub(crate) fn filter_and_record_polled_context(
    entry: &mut MidRunSessionState,
    raw_context: &str,
    complete: bool,
) -> (Option<String>, Vec<String>) {
    let mut emit_lines: Vec<String> = Vec::new();
    let mut ack_ids: Vec<String> = Vec::new();
    let was_baselined = entry.baselined_static;

    for block in tagged_blocks(raw_context) {
        if block.starts_with("[COORDINATION]") {
            let notice_id = extract_notice_id_from_line(&block);
            let dedup_token = notice_id
                .clone()
                .unwrap_or_else(|| sha256_hex(block.as_bytes()));
            if entry.delivered_notice_ids.contains(&dedup_token) {
                continue;
            }
            push_bounded(
                &mut entry.delivered_notice_ids,
                dedup_token,
                MAX_DELIVERED_IDS,
            );
            if let Some(id) = notice_id {
                ack_ids.push(id);
            }
            emit_lines.push(block);
        } else if !complete {
            continue;
        } else if block.starts_with("[LESSONS_WARNING]") {
            let already_seen = entry.seen_lesson_lines.contains(&block);
            push_bounded(
                &mut entry.seen_lesson_lines,
                block.clone(),
                MAX_SEEN_STATIC_LINES,
            );
            if was_baselined && !already_seen && !is_self_authored(entry, &block) {
                emit_lines.push(block);
            }
        } else if block.starts_with("[PREFERENCE]") {
            let already_seen = entry.seen_preference_lines.contains(&block);
            push_bounded(
                &mut entry.seen_preference_lines,
                block.clone(),
                MAX_SEEN_STATIC_LINES,
            );
            if was_baselined && !already_seen && !is_self_authored(entry, &block) {
                emit_lines.push(block);
            }
        }
    }
    if complete {
        entry.baselined_static = true;
    }

    if emit_lines.is_empty() {
        return (None, ack_ids);
    }
    let mut rendered = String::from(
        "[CONTEXTSTREAM LIVE NOTICE] New while you were working (delivered — ack via coordination(action=\"ack\", notice_id=\"...\") or reply):\n",
    );
    rendered.push_str(&emit_lines.join("\n"));
    rendered.push_str("\nRead it now and act on anything above that applies to your current work.");
    (Some(rendered), ack_ids)
}

/// What one hook call does with the session state: reclaim any notices lent to
/// dead hook processes, take the waiting notices, and claim a poll when due.
fn claim_for_hook(
    entry: &mut MidRunSessionState,
    now_ms: u64,
    interval_ms: u64,
    cwd: &str,
) -> (Vec<String>, bool, bool) {
    take_back_unprinted(entry, now_ms);
    let notices = std::mem::take(&mut entry.pending);
    let (start_poll, first_poll) = claim_poll(entry, now_ms, interval_ms, cwd);
    (notices, start_poll, first_poll)
}

/// Whether this hook starts a poll, and whether it is the session's first.
fn claim_poll(
    entry: &mut MidRunSessionState,
    now_ms: u64,
    interval_ms: u64,
    cwd: &str,
) -> (bool, bool) {
    let start_poll = poll_is_due(entry, now_ms, interval_ms);
    let first_poll = start_poll && !entry.checked_in_summary;
    if start_poll {
        entry.last_poll_unix_ms = now_ms;
        entry.checked_in_summary = true;
    }
    entry.cwd = Some(cwd.to_string());
    (start_poll, first_poll)
}

/// Whether a waiting notice points at what a person sent a run that the
/// subagent `agent_id` reported.
fn is_for_a_run_of(entry: &MidRunSessionState, notice: &str, agent_id: &str) -> bool {
    entry.reported_runs.iter().any(|run| {
        run.reported_by.as_deref() == Some(agent_id)
            && notice.contains(&format!("run_id=\"{}\"", run.run_id))
    })
}

/// The notices that stop work among what waits, each with the token that says
/// the subagent `agent_id` was shown it.
fn blocking_notices(entry: &MidRunSessionState, agent_id: &str) -> Vec<(String, String)> {
    entry
        .pending
        .iter()
        .flat_map(|notice| tagged_blocks(notice))
        .filter(|block| block.starts_with("[COORDINATION] (blocking)"))
        .map(|block| {
            let mut token = sha256_hex(format!("{agent_id}\n{block}").as_bytes());
            token.truncate(24);
            (format!("subagent:{token}"), block)
        })
        .filter(|(token, _)| !entry.shown_once.contains(token))
        .collect()
}

/// What a tool call of the subagent `agent_id` is shown. The session's notices
/// are its main agent's: they were used up by whichever agent made the next
/// tool call, and the one they were sent to never read them. They wait for it
/// now, and a subagent is shown two kinds: what a person sent a run that it
/// reported itself, which is its own (the first part), and, once, a copy of a
/// notice that stops work, since the main agent may be hours away from its
/// next call while the subagent does the work the notice is about.
fn claim_for_subagent(
    entry: &mut MidRunSessionState,
    agent_id: &str,
    now_ms: u64,
) -> (Vec<String>, Option<String>) {
    take_back_unprinted(entry, now_ms);
    let (own, waiting) = std::mem::take(&mut entry.pending)
        .into_iter()
        .partition(|notice| is_for_a_run_of(entry, notice, agent_id));
    entry.pending = waiting;
    let blocking: Vec<String> = blocking_notices(entry, agent_id)
        .into_iter()
        .filter(|(token, _)| claim_once(entry, token))
        .map(|(_, block)| block)
        .collect();
    let copy = (!blocking.is_empty()).then(|| {
        format!(
            "[CONTEXTSTREAM LIVE NOTICE] For the agent that started you, which gets it too:\n{}\nIf it changes what you are doing, act on it and say so in your result. Leave the reply to that agent.",
            blocking.join("\n")
        )
    });
    (own, copy)
}

fn poll_is_due(entry: &MidRunSessionState, now_ms: u64, interval_ms: u64) -> bool {
    now_ms.saturating_sub(entry.last_poll_unix_ms) >= interval_ms
}

/// Whether the watcher asks for the session: nobody did within the interval,
/// neither a hook of it nor the watcher.
fn catch_up_is_due(entry: &MidRunSessionState, now_ms: u64, interval_ms: u64) -> bool {
    poll_is_due(entry, now_ms, interval_ms)
        && now_ms.saturating_sub(entry.last_catch_up_unix_ms) >= interval_ms
}

/// Whether a read of the session's state, without its lock, finds nothing
/// for a hook to show or start: no notice waits (for `subagent`, when it is
/// one's hook), none comes back from a hook that ended without printing it,
/// and no poll is due.
fn nothing_for_hook(key: &str, subagent: Option<&str>, now_ms: u64, interval_ms: u64) -> bool {
    read_session_entry_fast(key).is_some_and(|entry| {
        let nothing_waits = match subagent {
            None => entry.pending.is_empty(),
            Some(agent_id) => {
                !entry
                    .pending
                    .iter()
                    .any(|notice| is_for_a_run_of(&entry, notice, agent_id))
                    && blocking_notices(&entry, agent_id).is_empty()
            }
        };
        nothing_waits
            && !entry
                .lent
                .iter()
                .any(|lent| lent_notice_is_back(lent, now_ms))
            && !poll_is_due(&entry, now_ms, interval_ms)
    })
}

/// A notice batch lent to a hook until its answer is printed to stdout.
pub(crate) struct NoticeToShow {
    pub text: String,
    /// Two-phase confirmation callback run once stdout has been written:
    /// removes the `lent` reservation and queues server-side `delivered`
    /// confirmation (never auto-ack).
    pub printed: Record,
}

impl NoticeToShow {
    /// Convenience wrapper for hooks that invoke confirmation directly after
    /// writing stdout rather than passing `self.printed` to `deadline.kept`.
    pub(crate) fn confirm_printed(self, _input: &Value, _cwd: &str, _editor: &str) {
        (self.printed)();
    }
}

/// [`notice_for_hook`] for a hook that prints its answer later (the
/// tool-call hook, Antigravity pre-invocation, or Codex mid-run-notices):
/// notices stay lent until [`NoticeToShow::printed`] runs after stdout write.
/// A subagent's hook leaves the session's notices to its main agent
/// ([`claim_for_subagent`]).
pub(crate) fn notice_to_show(input: &Value, cwd: &str, editor: &str) -> Option<NoticeToShow> {
    if !mid_run_notices_enabled() {
        return None;
    }
    let key = session_state_key(input, cwd);
    let now_ms = now_unix_ms();
    let interval_ms = poll_interval_ms();
    let subagent = super::run_progress::Actor::of(input).agent_id;
    if nothing_for_hook(&key, subagent, now_ms, interval_ms) {
        return None;
    }
    let pid = std::process::id();
    let host_sid = common::host_session_key(input);
    let api_sid = host_sid.as_deref().and_then(session_api_session_id);
    let claim = |entry: &mut MidRunSessionState| {
        if entry.host_session_id.is_none() {
            entry.host_session_id = host_sid;
        }
        if api_sid.is_some() {
            entry.api_session_id = api_sid;
        }
        entry.editor = Some(editor.to_string());
        let (notices, copy, (start_poll, first_poll)) = match subagent {
            Some(agent_id) => {
                let (own, copy) = claim_for_subagent(entry, agent_id, now_ms);
                (own, copy, claim_poll(entry, now_ms, interval_ms, cwd))
            }
            None => {
                let (notices, start, first) = claim_for_hook(entry, now_ms, interval_ms, cwd);
                (notices, None, (start, first))
            }
        };
        entry.lent.extend(notices.iter().map(|notice| LentNotice {
            notice: notice.clone(),
            pid,
            at_unix_ms: now_ms,
        }));
        (notices, copy, start_poll, first_poll)
    };
    let (notices, copy, start_poll, first_poll) =
        update_session_entry_for_hook(input, &key, claim)?;
    if start_poll {
        start_background_poll(input, cwd, &key, editor, first_poll);
    }
    if notices.is_empty() && copy.is_none() {
        return None;
    }
    let shown: Vec<&str> = notices.iter().chain(&copy).map(String::as_str).collect();
    let text = shown.join("\n\n");
    if notices.is_empty() {
        // A copy is nobody's receipt: the notice still waits for its agent.
        let printed: Record = std::sync::Arc::new(|| {});
        return Some(NoticeToShow { text, printed });
    }
    let input_bg = input.clone();
    let cwd_bg = cwd.to_string();
    let editor_bg = editor.to_string();
    let printed: Record = std::sync::Arc::new(move || {
        let mut emitted_ids = Vec::new();
        for notice in &notices {
            for block in tagged_blocks(notice) {
                if block.starts_with("[COORDINATION]") {
                    if let Some(id) = extract_notice_id_from_line(&block) {
                        if !emitted_ids.contains(&id) {
                            emitted_ids.push(id);
                        }
                    }
                }
            }
        }
        let ids_copy = emitted_ids.clone();
        let _ = update_session_entry_within(&key, Some(RECORD_LOCK_WAIT), |entry| {
            entry.lent.retain(|lent| {
                !(lent.pid == pid && lent.at_unix_ms == now_ms && notices.contains(&lent.notice))
            });
            for id in ids_copy {
                push_bounded(&mut entry.pending_delivered_confirm, id, MAX_DELIVERED_IDS);
            }
        });
        if !emitted_ids.is_empty() {
            start_background_confirm(&input_bg, &cwd_bg, &key, &editor_bg);
        }
    });
    Some(NoticeToShow { text, printed })
}

/// Notices for this hook to show, if a background poll fetched any, and the
/// start of the next background poll when one is due. Never waits on the
/// network: the common case is one small file read.
#[allow(dead_code)]
pub(crate) fn notice_for_hook(input: &Value, cwd: &str, editor: &str) -> Option<String> {
    let shown = notice_to_show(input, cwd, editor)?;
    let text = shown.text.clone();
    (shown.printed)();
    Some(text)
}

fn poll_request_body(
    input: &Value,
    cwd: &str,
    key: &str,
    editor: &str,
    resolved: &ResolvedHookScope,
    first_poll: bool,
    after_cursor: Option<&str>,
) -> Value {
    let mut body = serde_json::Map::new();
    if let Some(ref workspace_id) = resolved.config.workspace_id {
        body.insert("workspace_id".into(), Value::String(workspace_id.clone()));
    }
    if let Some(ref project_id) = resolved.config.project_id {
        body.insert("project_id".into(), Value::String(project_id.clone()));
    }
    let session_id = resolved
        .host_session_id
        .clone()
        .unwrap_or_else(|| format!("cwd-{}", &key[..16]));
    body.insert("session_id".into(), Value::String(session_id.clone()));
    body.insert("host_session_id".into(), Value::String(session_id));
    if let Some(ref coordination_session_id) = resolved.coordination_session_id {
        body.insert(
            "coordination_session_id".into(),
            Value::String(coordination_session_id.clone()),
        );
    }
    body.insert("hook_type".into(), Value::String("mid_run_poll".into()));
    if !resolved.effective_folder_path.trim().is_empty() {
        body.insert(
            "folder_path".into(),
            Value::String(resolved.effective_folder_path.clone()),
        );
        if let Some(repo_name) = Path::new(resolved.effective_folder_path.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
        {
            body.insert("repo_name".into(), Value::String(repo_name.to_string()));
        }
    }
    body.insert("editor".into(), Value::String(editor.to_string()));
    body.insert("harness".into(), Value::String(editor.to_string()));
    body.insert("transport".into(), Value::String("hook".into()));
    if let Some(ref agent_name) = resolved.agent_name {
        body.insert("agent_name".into(), Value::String(agent_name.clone()));
    }
    if let Some(ref agent_title) = resolved.agent_title {
        body.insert("agent_title".into(), Value::String(agent_title.clone()));
        body.insert("title".into(), Value::String(agent_title.clone()));
        if let Some(role) = mcp_client::agent_handle::infer_role_from_title(agent_title) {
            body.insert("agent_role".into(), Value::String(role.to_string()));
            body.insert("role".into(), Value::String(role.to_string()));
        }
    }
    if let Some(device_id) = mcp_client::ContextStreamClient::local_machine_id() {
        body.insert("device_id".into(), Value::String(device_id));
    }
    if let Some(device_name) = mcp_client::agent_handle::local_device_name() {
        body.insert("device_name".into(), Value::String(device_name));
    }
    body.insert(
        "device_os".into(),
        Value::String(mcp_client::agent_handle::local_device_os().to_string()),
    );
    if let Some(after) = after_cursor.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("after".into(), Value::String(after.to_string()));
    }
    if first_poll {
        if let Some(summary) = initial_task_summary(input, cwd) {
            body.insert("task_summary".into(), Value::String(summary));
            if !common::keeps_transcripts(input, cwd) {
                body.insert("transcripts_off".into(), Value::Bool(true));
            }
        }
    }
    // What the Agent Hub shows of the session: the tool it is about to use
    // (its name only, never its input) and the branch it works on (not where
    // Git capture is off).
    if let Some(tool) = input
        .get("tool_name")
        .and_then(Value::as_str)
        .and_then(|tool| common::one_name(tool, 120))
    {
        body.insert("tool_name".into(), Value::String(tool.to_string()));
    }
    if let Some(branch) = super::git_common::branch_to_send(cwd) {
        body.insert("git_branch".into(), Value::String(branch));
    }
    // Two-phase delivery: NEVER eagerly consume/ack notices before a hook
    // actually emits them to the model.
    body.insert("consume_notices".into(), Value::Bool(false));
    Value::Object(body)
}

/// The session works under the id `api_session_id`, which `init` gave it or
/// `context` was called with: the API hears at once, in a poll that names both
/// ids, which session of the client that is. It knew the session by the
/// client's id alone (from the prompt hook), and until the next poll the Agent
/// Hub showed one agent twice. Nothing for an id it was told of before.
pub(crate) fn session_was_named(input: &Value, cwd: &str, api_session_id: &str) {
    if !mid_run_notices_enabled()
        || common::host_session_key(input).as_deref() == Some(api_session_id)
    {
        return;
    }
    let key = session_state_key(input, cwd);
    let known =
        |entry: &MidRunSessionState| entry.told_session_ids.iter().any(|id| id == api_session_id);
    // Every `context` call names the id it works under: one small read.
    if read_session_entry_fast(&key).as_ref().is_some_and(known) {
        return;
    }
    let now_ms = now_unix_ms();
    let named = update_session_entry_for_hook(input, &key, |entry| {
        if known(entry) {
            return None;
        }
        push_bounded(
            &mut entry.told_session_ids,
            api_session_id.to_string(),
            MAX_TOLD_SESSION_IDS,
        );
        entry.api_session_id = Some(api_session_id.to_string());
        let editor = entry.editor.clone().unwrap_or_else(|| {
            if super::input_is_codex(input) {
                "codex".to_string()
            } else {
                "claude".to_string()
            }
        });
        // Due now, whenever the last one was.
        let (_, first_poll) = claim_poll(entry, now_ms, 0, cwd);
        Some((editor, first_poll))
    });
    if let Some((editor, first_poll)) = named.flatten() {
        let mut input = input.clone();
        input[NAMED_SESSION_KEY] = Value::String(api_session_id.to_string());
        start_background_poll(&input, cwd, &key, &editor, first_poll);
    }
}

/// The field of a poll's input that holds the API session id to name, when it
/// may be another than the one recorded for the session.
const NAMED_SESSION_KEY: &str = "contextstream_session_id";

/// Hook payload fields the background poll needs to resolve the session's
/// scope, identity, and first task summary.
const POLL_JOB_INPUT_KEYS: &[&str] = &[
    NAMED_SESSION_KEY,
    "session_id",
    "sessionId",
    "conversation_id",
    "conversationId",
    "prompt",
    "lastUserInput",
    "agent_name",
    "agentName",
    "agent_title",
    "agentTitle",
    "tool_name",
    "transcripts_enabled",
    "save_transcript",
    "cwd",
    "workspacePaths",
];
const POLL_JOB_MAX_FIELD_CHARS: usize = 8_000;

/// Hand the poll to a detached process. Everything that reads files (scope,
/// credentials, agent name) happens there, not on the hook's path.
fn start_background_poll(input: &Value, cwd: &str, key: &str, editor: &str, first_poll: bool) {
    let mut fields = serde_json::Map::new();
    for name in POLL_JOB_INPUT_KEYS {
        let Some(value) = input.get(*name) else {
            continue;
        };
        let value = match value.as_str() {
            Some(text) if text.chars().count() > POLL_JOB_MAX_FIELD_CHARS => {
                Value::String(text.chars().take(POLL_JOB_MAX_FIELD_CHARS).collect())
            }
            _ => value.clone(),
        };
        fields.insert((*name).to_string(), value);
    }
    let job = serde_json::json!({
        "cwd": cwd,
        "state_key": key,
        "editor": editor,
        "first_poll": first_poll,
        // Only the hook knows which client runs it.
        "carries": super::orders::Carries::of(input).map(super::orders::Carries::word),
        "input": Value::Object(fields),
    });
    spawn_detached_hook(BACKGROUND_POLL_HOOK, &job);
}

/// Hand two-phase `delivered` confirmation to a detached process so hook
/// latency stays <1 ms and server state advances only after stdout emission.
fn start_background_confirm(input: &Value, cwd: &str, key: &str, editor: &str) {
    let mut fields = serde_json::Map::new();
    for name in [
        "session_id",
        "sessionId",
        "conversation_id",
        "conversationId",
    ] {
        if let Some(value) = input.get(name) {
            fields.insert(name.to_string(), value.clone());
        }
    }
    let job = serde_json::json!({
        "cwd": cwd,
        "state_key": key,
        "editor": editor,
        "input": Value::Object(fields),
    });
    spawn_detached_hook(BACKGROUND_CONFIRM_HOOK, &job);
}

/// The workspace of each of Claude Code's, Codex's and Antigravity's
/// ContextStream entries that names one: what setup chose for this machine.
pub(crate) fn configured_mcp_workspaces() -> Vec<Uuid> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    [
        home.join(".claude.json"),
        home.join(".codex").join("config.toml"),
        home.join(".gemini").join("config").join("mcp_config.json"),
    ]
    .iter()
    .filter_map(|path| configured_workspace_in(path))
    .filter_map(|id| Uuid::parse_str(&id).ok())
    .collect()
}

/// Preferred workspace configured for `editor`'s ContextStream MCP server.
fn configured_mcp_workspace(editor: &str) -> Option<String> {
    let home = dirs::home_dir()?;
    let claude = home.join(".claude.json");
    let antigravity = home.join(".gemini").join("config").join("mcp_config.json");
    let codex = home.join(".codex").join("config.toml");
    let order: [PathBuf; 3] = match editor {
        "antigravity" => [antigravity, claude, codex],
        "codex" => [codex, claude, antigravity],
        _ => [claude, codex, antigravity],
    };
    order
        .into_iter()
        .find_map(|path| configured_workspace_in(&path))
        .or_else(|| common::load_transcript_hook_config("", "", false).workspace_id)
}

fn configured_workspace_in(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    if path.extension().is_some_and(|ext| ext == "toml") {
        workspace_from_codex_toml(&text)
    } else {
        workspace_from_mcp_json(&text)
    }
}

fn workspace_from_mcp_json(text: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    let server = parsed.get("mcpServers")?.get("contextstream")?;
    server
        .get("headers")
        .and_then(|headers| headers.get("X-ContextStream-Workspace-Id"))
        .or_else(|| {
            server
                .get("env")
                .and_then(|env| env.get("CONTEXTSTREAM_WORKSPACE_ID"))
        })
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
        .map(|id| id.to_string())
}

/// Codex keeps the header inside `[mcp_servers.contextstream]`.
fn workspace_from_codex_toml(text: &str) -> Option<String> {
    let mut in_contextstream = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_contextstream = line
                .trim_matches(|c| c == '[' || c == ']')
                .starts_with("mcp_servers.contextstream");
            continue;
        }
        if !in_contextstream {
            continue;
        }
        for marker in [
            "\"X-ContextStream-Workspace-Id\"",
            "CONTEXTSTREAM_WORKSPACE_ID",
        ] {
            if let Some(at) = line.find(marker) {
                let rest = &line[at + marker.len()..];
                let value = rest.split('"').nth(1)?;
                if let Ok(id) = Uuid::parse_str(value.trim()) {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

/// Start `contextstream-mcp hook <subcommand>` detached, hand it `job` on
/// stdin, and return without waiting. Its own process group keeps it alive
/// when the host reaps the hook's group.
pub(super) fn spawn_detached_hook(subcommand: &str, job: &Value) {
    if cfg!(test) {
        return;
    }
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .args(["hook", subcommand])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Some KB: fits the pipe buffer, so this never waits on the child.
        let _ = serde_json::to_writer(&mut stdin, job);
    }
}

/// Detached confirmation worker: flushes `pending_delivered_confirm` notice IDs
/// to `POST /api/v1/coordination/deliveries/mark` (`state="delivered"`),
/// keeping notices open/unacked until the agent explicitly acks or replies.
pub async fn run_background_confirm() -> anyhow::Result<()> {
    let job = super::read_stdin_json()?;
    let Some(key) = job.get("state_key").and_then(Value::as_str) else {
        return Ok(());
    };
    let cwd = job.get("cwd").and_then(Value::as_str).unwrap_or_default();
    let editor = job
        .get("editor")
        .and_then(Value::as_str)
        .unwrap_or("claude");
    let input = job
        .get("input")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let mut resolved = resolve_hook_scope(&input, cwd);
    if resolved.config.workspace_id.is_none() {
        resolved.config.workspace_id = configured_mcp_workspace(editor);
    }
    if resolved.config.is_configured() {
        flush_pending_delivered_confirms(
            Writer::Session,
            key,
            &resolved.config,
            resolved
                .coordination_session_id
                .as_deref()
                .or(resolved.host_session_id.as_deref()),
        )
        .await;
    }
    Ok(())
}

/// Flush any queued `pending_delivered_confirm` notice IDs for session `key`.
async fn flush_pending_delivered_confirms(
    writer: Writer,
    key: &str,
    config: &ApiConfig,
    session_id: Option<&str>,
) {
    let ids = write_session_entry(writer, key, None, |entry| {
        std::mem::take(&mut entry.pending_delivered_confirm)
    })
    .unwrap_or_default();
    if ids.is_empty() {
        return;
    }
    let confirmed = mark_notices_delivered(config, &ids, session_id).await;
    if !confirmed {
        // Put them back for the next poll so a transient network blip doesn't lose confirmation.
        let _ = write_session_entry(writer, key, None, |entry| {
            for id in ids {
                push_bounded(&mut entry.pending_delivered_confirm, id, MAX_DELIVERED_IDS);
            }
        });
    }
}

/// The detached poll: fetch non-destructively (`consume_notices=false`),
/// queue new notices in `pending`, and flush any already-printed confirmations.
pub async fn run_background_poll() -> anyhow::Result<()> {
    let job = super::read_stdin_json()?;
    let Some(key) = job.get("state_key").and_then(Value::as_str) else {
        return Ok(());
    };
    let cwd = job.get("cwd").and_then(Value::as_str).unwrap_or_default();
    let editor = job
        .get("editor")
        .and_then(Value::as_str)
        .unwrap_or("claude");
    let first_poll = job
        .get("first_poll")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let input = job
        .get("input")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let resolved = resolve_hook_scope(&input, cwd);
    let config = resolved.config.clone();
    if config.is_configured() {
        let prior = read_session_entry_fast(key).unwrap_or_default();
        let mut body = poll_request_body(
            &input,
            cwd,
            key,
            editor,
            &resolved,
            first_poll,
            prior.last_cursor.as_deref(),
        );
        let asked = now_unix_ms();
        // What the session's client does with a stop, for a session with an id
        // of its client's: what holds it must hold no other in its folder.
        let carries = job
            .get("carries")
            .and_then(Value::as_str)
            .and_then(super::orders::Carries::from_word)
            .filter(|_| resolved.host_session_id.is_some());
        if let Some(body) = body.as_object_mut() {
            let has_tools = resolved.coordination_session_id.is_some();
            prior.ordered.says(carries, has_tools, asked).add_to(body);
        }
        if let Some(polled) = fetch_poll_context(&config, &body).await {
            let is_asking = super::asks::stands_open(key);
            let _ = update_session_entry(key, |entry| {
                if let Some(cursor) = polled.next_cursor {
                    entry.last_cursor = Some(cursor);
                }
                if let Some(orders) = &polled.orders {
                    super::orders::polled(entry, orders, asked, is_asking);
                }
                if entry.host_session_id.is_none() {
                    entry.host_session_id = resolved.host_session_id.clone();
                }
                if resolved.coordination_session_id.is_some() {
                    entry.api_session_id = resolved.coordination_session_id.clone();
                }
                entry.editor = Some(editor.to_string());
                queue_polled_context(entry, &polled.context, polled.complete);
            });
        }
        flush_pending_delivered_confirms(
            Writer::Session,
            key,
            &config,
            resolved
                .coordination_session_id
                .as_deref()
                .or(resolved.host_session_id.as_deref()),
        )
        .await;
        check_deliveries(key, editor, &config).await;
    }
    prune_stale_sessions();
    Ok(())
}

/// What the API answers a poll.
struct Polled {
    /// The hook context text.
    context: String,
    /// Whether it was served from the API's context cache rather than its
    /// cache-miss fallback.
    complete: bool,
    next_cursor: Option<String>,
    /// What the session's person ordered it to do, where the poll asked.
    orders: Option<Vec<super::orders::Order>>,
}

async fn fetch_poll_context(config: &ApiConfig, body: &Value) -> Option<Polled> {
    let response = super::api_http_client()
        .post(format!("{}/api/v1/context/hook", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(body)
        .timeout(POLL_HTTP_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload: Value = response.json().await.ok()?;
    let (context, complete) = hook_context_of(&payload)?;
    let next_cursor = payload
        .get("data")
        .and_then(|d| {
            d.get("next_after")
                .or_else(|| d.get("coordination_cursor"))
                .or_else(|| d.get("cursor"))
        })
        .and_then(json_cursor_string);
    let orders = payload.get("data").and_then(super::orders::Order::all_in);
    Some(Polled {
        context,
        complete,
        next_cursor,
        orders,
    })
}

fn json_cursor_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn hook_context_of(payload: &Value) -> Option<(String, bool)> {
    let data = payload.get("data")?;
    let context = data.get("context").and_then(Value::as_str)?.to_string();
    let complete = data.get("cached").and_then(Value::as_bool).unwrap_or(false);
    Some((context, complete))
}

/// Two-phase `delivered` confirmation sent ONLY AFTER a hook printed the notice.
/// Never auto-acks; includes `workspace_id`, `device_id`, and `session_id`
/// (honoring #309 workspace home-primary routing).
pub(super) async fn mark_notices_delivered(
    config: &ApiConfig,
    notice_ids: &[String],
    session_id: Option<&str>,
) -> bool {
    mark_notices(config, notice_ids, DELIVERED, session_id).await
}

const DELIVERED: &str = "delivered";

/// Tells the API what became of the notices: `state` as it has it.
pub(super) async fn mark_notices(
    config: &ApiConfig,
    notice_ids: &[String],
    state: &str,
    session_id: Option<&str>,
) -> bool {
    let valid: Vec<&String> = notice_ids
        .iter()
        .filter(|id| !id.trim().is_empty())
        .collect();
    if valid.is_empty() {
        return true;
    }
    let mut body = serde_json::json!({
        "notice_ids": valid,
        "state": state,
    });
    if let Some(ref ws) = config.workspace_id {
        body["workspace_id"] = serde_json::json!(ws);
    }
    if let Some(device_id) = mcp_client::ContextStreamClient::local_machine_id() {
        body["device_id"] = serde_json::json!(device_id);
    }
    if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
        body["session_id"] = serde_json::json!(sid);
    }
    let resp = super::api_http_client()
        .post(format!(
            "{}/api/v1/coordination/deliveries/mark",
            config.api_url
        ))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&body)
        .timeout(ACK_HTTP_TIMEOUT)
        .send()
        .await;
    match resp {
        Ok(r) if mcp_client::http::taken(&r) => true,
        Ok(r) if r.status().as_u16() == 404 && state == DELIVERED => {
            // Older backend without batch mark: try per-notice /delivered with workspace_id.
            let ws_query = config
                .workspace_id
                .as_deref()
                .map(|ws| format!("?workspace_id={ws}"))
                .unwrap_or_default();
            for id in valid {
                let _ = super::api_http_client()
                    .post(format!(
                        "{}/api/v1/coordination/notices/{id}/delivered{ws_query}",
                        config.api_url
                    ))
                    .header("X-API-Key", &config.api_key)
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .timeout(ACK_HTTP_TIMEOUT)
                    .send()
                    .await;
            }
            true
        }
        _ => false,
    }
}

/// How long after a session's last hook the watcher still asks for it.
const WATCH_WINDOW: Duration = Duration::from_secs(15 * 60);

/// Whether the watcher asks what waits for a session: one of its hooks ran in
/// the last [`WATCH_WINDOW`]. A state from before that was written down goes
/// by the file's age once; the watcher's own write starts its window.
fn watcher_asks_for(entry: &MidRunSessionState, file_age: Option<Duration>, now_ms: u64) -> bool {
    if entry.last_hook_unix_ms == 0 {
        return file_age.is_some_and(|age| age <= WATCH_WINDOW);
    }
    now_ms.saturating_sub(entry.last_hook_unix_ms) <= WATCH_WINDOW.as_millis() as u64
}

/// Periodic coordination catch-up for `contextstream-mcp watch`: refreshes
/// recently active local sessions on this device so idle/waking sessions find
/// cross-device notices waiting immediately on their next hook or tool call.
///
/// It says nothing about whether the session is still open, and tells the
/// API so (`catch_up`): the Agent Hub showed closed sessions at work for as
/// long as this went on asking for them.
pub async fn poll_active_sessions_for_watch() {
    if !mid_run_notices_enabled() {
        return;
    }
    let Some(dir) = sessions_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let now_ms = now_unix_ms();
    let interval_ms = poll_interval_ms();

    let mut polled = 0usize;
    for entry in entries.flatten() {
        if polled >= 8 {
            break;
        }
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let file_age = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        // No hook of a session leaves its file older than its window.
        if file_age.is_none_or(|age| age > WATCH_WINDOW) {
            continue;
        }
        let Some(key) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Some(state) = read_session_entry(&path) else {
            continue;
        };
        if !watcher_asks_for(&state, file_age, now_ms) {
            continue;
        }
        let ask = catch_up_is_due(&state, now_ms, interval_ms);
        if !ask && state.pending_delivered_confirm.is_empty() {
            continue;
        }
        let cwd = state.cwd.as_deref().unwrap_or_default();
        let editor = state.editor.as_deref().unwrap_or("claude");
        let mut fake_input = serde_json::json!({ "cwd": cwd });
        if let Some(ref sid) = state.host_session_id {
            fake_input["session_id"] = Value::String(sid.clone());
        }
        if let Some(ref name) = state.agent_name {
            fake_input["agent_name"] = Value::String(name.clone());
        }
        if let Some(ref title) = state.agent_title {
            fake_input["agent_title"] = Value::String(title.clone());
        }
        let mut resolved = resolve_hook_scope(&fake_input, cwd);
        if resolved.config.workspace_id.is_none() {
            resolved.config.workspace_id = configured_mcp_workspace(editor);
        }
        if !resolved.config.is_configured() {
            continue;
        }
        polled += 1;
        if ask {
            let mut body = poll_request_body(
                &fake_input,
                cwd,
                &key,
                editor,
                &resolved,
                false,
                state.last_cursor.as_deref(),
            );
            body["catch_up"] = Value::Bool(true);
            if super::orders::reads_queue(&state) {
                body["reads_queue"] = Value::Bool(true);
            }
            if let Some(polled) = fetch_poll_context(&resolved.config, &body).await {
                let _ = write_session_entry(Writer::Watcher, &key, None, |entry| {
                    entry.last_catch_up_unix_ms = now_unix_ms();
                    if let Some(cursor) = polled.next_cursor {
                        entry.last_cursor = Some(cursor);
                    }
                    queue_polled_context(entry, &polled.context, polled.complete);
                });
            }
        }
        if !state.pending_delivered_confirm.is_empty() {
            flush_pending_delivered_confirms(
                Writer::Watcher,
                &key,
                &resolved.config,
                resolved
                    .coordination_session_id
                    .as_deref()
                    .or(resolved.host_session_id.as_deref()),
            )
            .await;
        }
    }
}

/// Remove session state no hook has touched for a day.
fn prune_stale_sessions() {
    let Some(dir) = sessions_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let age = || {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
        };
        // A copy of a state file a writer left behind (it was ended between
        // the copy and its rename). No hook runs for a day: one that old is
        // no live writer's.
        if path.extension().is_some_and(|ext| ext == "tmp") {
            if age().is_some_and(|age| age > MAX_SESSION_AGE) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        // Every hook call rewrites the session's JSON, so its age is the
        // session's; a lock file's own age says nothing.
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        if age().is_some_and(|age| age > MAX_SESSION_AGE) {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("lock"));
            let _ = std::fs::remove_file(super::orders::seat_of(&path));
            let _ = std::fs::remove_file(super::asks::seat_of(&path));
            let _ = std::fs::remove_file(standing_reset_marker(&path));
        }
    }
}

/// True when hooks running in `cwd` handled mid-run notices within `within`,
/// so an MCP server started there leaves mid-run delivery to them.
pub fn hooks_deliver_notices_in(cwd: &Path, within: Duration) -> bool {
    hooks_deliver_notices_for_session(cwd, None, within)
}

/// True when hooks running for `session_id` (or for any session in `cwd` when
/// `session_id` is `None`) handled mid-run notices within `within`. A session's
/// own hooks count wherever it works now; the folder decides only where they
/// named no session. Checking `session_id` prevents Session A's hooks in
/// `/repo` from silencing Session B's stdio MCP fallback in the same `/repo`.
pub fn hooks_deliver_notices_for_session(
    cwd: &Path,
    session_id: Option<&str>,
    within: Duration,
) -> bool {
    let Some(dir) = sessions_dir() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let wanted = cwd.to_string_lossy();
    let wanted = wanted.trim_end_matches(['/', '\\']);
    let wanted_sid = session_id.map(str::trim).filter(|s| !s.is_empty());
    let now = SystemTime::now();
    entries.flatten().any(|entry| {
        let path = entry.path();
        let recent = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age <= within);
        if !recent || path.extension().is_none_or(|ext| ext != "json") {
            return false;
        }
        let Some(state) = read_session_entry(&path) else {
            return false;
        };
        // The hook state belongs to a session by its host or its linked api
        // session id. A state file explicitly tagged for a *different* session
        // must NOT silence this session.
        let ids = [&state.host_session_id, &state.api_session_id];
        if let Some(sid) = wanted_sid {
            if ids.iter().any(|id| id.is_some()) {
                return ids.iter().any(|id| id.as_deref() == Some(sid));
            }
        }
        state
            .cwd
            .as_deref()
            .is_some_and(|hook_cwd| hook_cwd.trim_end_matches(['/', '\\']) == wanted)
    })
}

// ---------------------------------------------------------------------------
// MCP server fallback for clients without hooks
// ---------------------------------------------------------------------------

/// Hooks that touched their session state this recently count as live.
const HOOKS_LIVE_WINDOW: Duration = Duration::from_secs(180);
/// ContextStream tools whose results carry coordination notices themselves.
const NOTICE_CARRYING_TOOLS: &[&str] = &["context", "init", "coordination"];

#[derive(Default)]
struct ServerFallbackState {
    session: MidRunSessionState,
    polling: bool,
    loaded_key: Option<String>,
}

fn server_fallback() -> std::sync::MutexGuard<'static, ServerFallbackState> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<ServerFallbackState>> =
        std::sync::OnceLock::new();
    STATE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn payload_text(payload: &Value) -> String {
    payload
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// For a client without hooks, the stdio MCP server shows mid-run notices on
/// the next ContextStream tool result instead: it polls non-destructively
/// (`consume_notices=false`) at most every 35 s, persists pending notices to
/// disk across restarts, appends what arrived as one more text block, and
/// marks those notices `delivered` only after attaching them.
pub async fn attach_to_tool_result(
    payload: &mut Value,
    tool_name: &str,
    client: &mcp_client::ContextStreamClient,
    session: &mcp_session::SessionManager,
) {
    if !mid_run_notices_enabled() {
        return;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let session_state = session.state().await;
    let session_id = mcp_tools::domains::current_session_id(Some(session)).await;
    // Hooks know a session by its client's id, and by no other where the client
    // runs none after a tool call.
    let host = mcp_client::host_session::current().map(|host| host.id);
    let asked = host.as_deref().or(session_id.as_deref());
    if hooks_deliver_notices_for_session(&cwd, asked, HOOKS_LIVE_WINDOW) {
        return;
    }
    if NOTICE_CARRYING_TOOLS.contains(&tool_name) {
        let shown = payload_text(payload);
        let mut state = server_fallback();
        for block in tagged_blocks(&shown) {
            if block.starts_with("[COORDINATION]") {
                if let Some(id) = extract_notice_id_from_line(&block) {
                    push_bounded(
                        &mut state.session.delivered_notice_ids,
                        id,
                        MAX_DELIVERED_IDS,
                    );
                }
            }
        }
        return;
    }
    let Some(session_id) = session_id else {
        return;
    };
    let disk_key = sha256_hex(format!("stdio-session:{session_id}").as_bytes());
    let now_ms = now_unix_ms();
    let (notices, start_poll, prior_cursor) = {
        let mut state = server_fallback();
        if state.loaded_key.as_deref() != Some(disk_key.as_str()) {
            if let Some(persisted) = read_session_entry_fast(&disk_key) {
                state.session = persisted;
            }
            state.loaded_key = Some(disk_key.clone());
        }
        let start_poll = !state.polling && poll_is_due(&state.session, now_ms, poll_interval_ms());
        if start_poll {
            state.polling = true;
            state.session.last_poll_unix_ms = now_ms;
        }
        let cursor = state.session.last_cursor.clone();
        (
            std::mem::take(&mut state.session.pending),
            start_poll,
            cursor,
        )
    };
    if start_poll {
        let folder = session_state
            .folder_path
            .clone()
            .unwrap_or_else(|| cwd.to_string_lossy().to_string());
        let identity = mcp_client::agent_handle::resolve_caller_identity(
            false,
            Some(&folder),
            mcp_client::ContextStreamClient::local_machine_id(),
        );
        let mut body = serde_json::json!({
            "session_id": session_id,
            "coordination_session_id": session_id,
            "hook_type": "mid_run_poll",
            "editor": "mcp",
            "harness": "mcp",
            "transport": "stdio",
            "folder_path": folder,
            "consume_notices": false,
        });
        mcp_client::host_session::name_in(&mut body);
        if let Some(workspace_id) = session_state.workspace_id {
            body["workspace_id"] = Value::String(workspace_id.to_string());
        }
        if let Some(project_id) = session_state.project_id {
            body["project_id"] = Value::String(project_id.to_string());
        }
        if let Some(agent_name) = identity
            .handle
            .or_else(|| derive_agent_name(&serde_json::json!({}), &folder))
        {
            body["agent_name"] = Value::String(agent_name);
        }
        if let Some(title) = session_state.agent_title.clone().or(identity.title) {
            body["agent_title"] = Value::String(title.clone());
            body["title"] = Value::String(title);
        }
        if let Some(role) = session_state
            .agent_role
            .clone()
            .or_else(|| identity.role.map(str::to_string))
        {
            body["agent_role"] = Value::String(role.clone());
            body["role"] = Value::String(role);
        }
        if let Some(device_id) = identity.device_id {
            body["device_id"] = Value::String(device_id);
        }
        if let Some(device_name) = identity.device_name {
            body["device_name"] = Value::String(device_name);
        }
        if let Some(device_os) = identity.device_os {
            body["device_os"] = Value::String(device_os);
        }
        if let Some(after) = prior_cursor {
            body["after"] = Value::String(after);
        }
        let client = client.clone();
        let disk_key_bg = disk_key.clone();
        let sid_bg = session_id.clone();
        tokio::spawn(async move {
            let fetched = client
                .post::<Value, _>("/context/hook", body)
                .await
                .ok()
                .and_then(|payload| {
                    let (ctx, complete) = hook_context_of(&payload)?;
                    let next_cursor = payload
                        .get("data")
                        .and_then(|d| {
                            d.get("next_after")
                                .or_else(|| d.get("coordination_cursor"))
                                .or_else(|| d.get("cursor"))
                        })
                        .and_then(json_cursor_string);
                    Some((ctx, complete, next_cursor))
                });
            let mut state = server_fallback();
            state.polling = false;
            if let Some((raw_context, complete, next_cursor)) = fetched {
                if let Some(cursor) = next_cursor {
                    state.session.last_cursor = Some(cursor);
                }
                state.session.api_session_id = Some(sid_bg);
                let (rendered, _) =
                    filter_and_record_polled_context(&mut state.session, &raw_context, complete);
                if let Some(rendered) = rendered {
                    state.session.pending.push(rendered);
                    let excess = state
                        .session
                        .pending
                        .len()
                        .saturating_sub(MAX_PENDING_NOTICES);
                    state.session.pending.drain(0..excess);
                }
                let snapshot = state.session.clone();
                drop(state);
                let _ = update_session_entry(&disk_key_bg, |entry| *entry = snapshot);
            }
        });
    }
    if notices.is_empty() {
        return;
    }
    let joined = notices.join("\n\n");
    match payload.get_mut("content").and_then(Value::as_array_mut) {
        Some(content) => {
            content.push(serde_json::json!({
                "type": "text",
                "text": joined,
            }));
            // Persist cleared `pending` and confirm `delivered` ONLY AFTER attachment.
            let snapshot = server_fallback().session.clone();
            let _ = update_session_entry(&disk_key, |entry| *entry = snapshot);
            let notice_ids: Vec<String> = tagged_blocks(&joined)
                .iter()
                .filter(|b| b.starts_with("[COORDINATION]"))
                .filter_map(|b| extract_notice_id_from_line(b))
                .collect();
            if !notice_ids.is_empty() {
                let client = client.clone();
                let ws = session_state.workspace_id;
                let sid = session_id.clone();
                let dev = mcp_client::ContextStreamClient::local_machine_id();
                tokio::spawn(async move {
                    let _ = client
                        .mark_coordination_deliveries(
                            &notice_ids,
                            "delivered",
                            ws,
                            dev.as_deref(),
                            Some(&sid),
                        )
                        .await;
                });
            }
        }
        // Nowhere to show them: keep them for the next result.
        None => server_fallback().session.pending.extend(notices),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `brief.md` that leads out of the checkout, or to a credential file in it, is not the
    /// session's task; one that is a link within the checkout is.
    #[cfg(unix)]
    #[test]
    fn a_brief_is_read_only_from_its_own_checkout() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(base.path().join("private.txt"), "outside").unwrap();
        std::fs::write(repo.join(".env"), "KEY=value").unwrap();
        std::fs::write(repo.join("task.md"), "the task").unwrap();
        let cwd = repo.to_string_lossy().to_string();
        let brief = repo.join("brief.md");
        for (target, read) in [
            ("../private.txt", None),
            (".env", None),
            ("task.md", Some("the task".to_string())),
        ] {
            let _ = std::fs::remove_file(&brief);
            symlink(target, &brief).unwrap();
            assert_eq!(
                initial_task_summary(&serde_json::json!({}), &cwd),
                read,
                "{target}"
            );
        }
    }

    /// The Agent Hub (2026-12-09) shows each agent session with the branch it
    /// works on and what it last did: the poll before a tool call sends the
    /// tool's name and the checkout's branch, never the tool's input.
    #[test]
    fn the_poll_names_the_tool_and_the_branch_and_nothing_of_the_tools_input() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().expect("a folder");
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/fix/hub\n").unwrap();
        let cwd = root.path().to_str().unwrap();
        let resolved = ResolvedHookScope {
            config: ApiConfig {
                api_key: "key".to_string(),
                api_url: "https://api.example".to_string(),
                workspace_id: Some("ws".to_string()),
                project_id: None,
            },
            effective_folder_path: cwd.to_string(),
            agent_name: None,
            agent_title: None,
            coordination_session_id: None,
            host_session_id: Some("host-1".to_string()),
        };
        let input = serde_json::json!({
            "session_id": "host-1",
            "tool_name": "Bash",
            "tool_input": {"command": "cat secrets.env"},
        });
        let body = poll_request_body(
            &input,
            cwd,
            "0123456789abcdef0123",
            "claude",
            &resolved,
            false,
            None,
        );
        assert_eq!(body["hook_type"], "mid_run_poll");
        assert_eq!(body["tool_name"], "Bash");
        assert_eq!(body["git_branch"], "fix/hub");
        assert!(!body.to_string().contains("secrets"), "{body}");

        let elsewhere = tempfile::tempdir().expect("a folder");
        let body = poll_request_body(
            &serde_json::json!({"session_id": "host-1"}),
            elsewhere.path().to_str().unwrap(),
            "0123456789abcdef0123",
            "claude",
            &resolved,
            false,
            None,
        );
        assert!(
            body.get("tool_name").is_none() && body.get("git_branch").is_none(),
            "{body}"
        );
        assert!(
            POLL_JOB_INPUT_KEYS.contains(&"tool_name"),
            "the background poll gets the tool's name"
        );
        assert!(!POLL_JOB_INPUT_KEYS.contains(&"tool_input"));
    }

    fn hub_scope(cwd: &str) -> ResolvedHookScope {
        ResolvedHookScope {
            config: ApiConfig {
                api_key: "key".to_string(),
                api_url: "https://api.example".to_string(),
                workspace_id: Some("ws".to_string()),
                project_id: None,
            },
            effective_folder_path: cwd.to_string(),
            agent_name: None,
            agent_title: None,
            coordination_session_id: None,
            host_session_id: Some("host-1".to_string()),
        }
    }

    /// Cold look at 2457ccfb + Coordination v3: the poll's body, key by key.
    /// Nothing else leaves with it, whatever the hook's input holds.
    #[test]
    fn the_poll_body_holds_these_keys_and_no_others() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().expect("a folder");
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/fix/hub\n").unwrap();
        let cwd = root.path().to_str().unwrap();
        // Claude Code's and Codex's PreToolUse input, with everything a tool
        // call carries.
        let input = serde_json::json!({
            "session_id": "host-1",
            "transcript_path": "/home/someone/.claude/projects/x/host-1.jsonl",
            "cwd": cwd,
            "hook_event_name": "PreToolUse",
            "permission_mode": "default",
            "tool_name": "mcp__github__create_pull_request",
            "tool_input": {"command": "cat secrets.env", "description": "Read the secrets"},
            "tool_use_id": "toolu_01",
            "model": "gpt-5-codex",
        });
        let body = poll_request_body(
            &input,
            cwd,
            "0123456789abcdef0123",
            "codex",
            &hub_scope(cwd),
            false,
            None,
        );
        let allowed = [
            "consume_notices",
            "device_id",
            "device_name",
            "device_os",
            "editor",
            "folder_path",
            "git_branch",
            "harness",
            "hook_type",
            "host_session_id",
            "repo_name",
            "session_id",
            "tool_name",
            "transport",
            "workspace_id",
        ];
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        for key in &keys {
            assert!(allowed.contains(key), "unexpected key {key:?} in {body}");
        }
        for required in [
            "consume_notices",
            "device_os",
            "editor",
            "folder_path",
            "git_branch",
            "harness",
            "hook_type",
            "host_session_id",
            "repo_name",
            "session_id",
            "tool_name",
            "transport",
            "workspace_id",
        ] {
            assert!(keys.contains(&required), "missing {required:?} in {body}");
        }
        assert_eq!(body["consume_notices"], false);
        assert_eq!(body["tool_name"], "mcp__github__create_pull_request");
        for word in ["secrets", "Read the", "toolu_01", "transcript", "gpt-5"] {
            assert!(!body.to_string().contains(word), "{word}: {body}");
        }
    }

    /// A tool's name is one word: a value with white space or a control
    /// character in it is no name (it could be a description or a command
    /// line) and is not sent; neither is one past 120 bytes.
    #[test]
    fn only_a_tool_name_that_is_a_name_is_sent() {
        let cwd = tempfile::tempdir().expect("a folder");
        let cwd = cwd.path().to_str().unwrap();
        for tool in [
            "Run the test suite in the payments service",
            "Bash\ncat secrets.env",
            "Bash\u{1b}]0;title\u{7}",
            "Bash\tcat",
        ] {
            let input = serde_json::json!({"session_id": "host-1", "tool_name": tool});
            let body = poll_request_body(
                &input,
                cwd,
                "0123456789abcdef0123",
                "claude",
                &hub_scope(cwd),
                false,
                None,
            );
            assert!(body.get("tool_name").is_none(), "{tool:?}: {body}");
        }
        let longest = format!("mcp__{}", "t".repeat(115));
        let input =
            serde_json::json!({"session_id": "host-1", "tool_name": format!("  {longest}  ")});
        let body = poll_request_body(
            &input,
            cwd,
            "0123456789abcdef0123",
            "claude",
            &hub_scope(cwd),
            false,
            None,
        );
        assert_eq!(body["tool_name"], longest.as_str());
        let input = serde_json::json!({"session_id": "host-1", "tool_name": format!("{longest}x")});
        let body = poll_request_body(
            &input,
            cwd,
            "0123456789abcdef0123",
            "claude",
            &hub_scope(cwd),
            false,
            None,
        );
        assert!(body.get("tool_name").is_none(), "121 bytes: {body}");
    }

    /// Git capture off (`CONTEXTSTREAM_GIT_CAPTURE=off`, or `git_capture`
    /// `enabled: false` in the checkout's `.contextstream/config.json`) is the
    /// switch docs/data-handling.md gives for branch names leaving the
    /// machine. The poll sent the branch anyway.
    #[test]
    fn the_poll_sends_no_branch_where_git_capture_is_off() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var("CONTEXTSTREAM_GIT_CAPTURE").ok();
        let root = tempfile::tempdir().expect("a folder");
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/fix/hub\n").unwrap();
        let cwd = root.path().to_str().unwrap();
        let input = serde_json::json!({"session_id": "host-1", "tool_name": "Bash"});
        let body_now = || {
            poll_request_body(
                &input,
                cwd,
                "0123456789abcdef0123",
                "claude",
                &hub_scope(cwd),
                false,
                None,
            )
        };

        std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", "off");
        let switched_off = body_now();
        std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE");
        std::fs::create_dir_all(root.path().join(".contextstream")).unwrap();
        std::fs::write(
            root.path().join(".contextstream/config.json"),
            r#"{"git_capture": {"enabled": false}}"#,
        )
        .unwrap();
        let configured_off = body_now();
        match previous {
            Some(value) => std::env::set_var("CONTEXTSTREAM_GIT_CAPTURE", value),
            None => std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE"),
        }
        for body in [switched_off, configured_off] {
            assert!(body.get("git_branch").is_none(), "{body}");
            assert_eq!(body["tool_name"], "Bash");
        }
    }

    /// Review of ticket f2ef22bd: the nearest folder config that names an id
    /// decides the checkout binding. One that names only a workspace (or an
    /// id that is not one) takes no parent folder's project, and the folder's
    /// entry in `mappings.json` still binds it.
    #[test]
    fn a_config_that_binds_no_project_stops_the_walk_but_keeps_the_mapped_checkout() {
        let workspace = "11111111-1111-4111-8111-111111111111";
        let project = "22222222-2222-4222-8222-222222222222";
        let (mapped_workspace, mapped_project) = (
            "33333333-3333-4333-8333-333333333333",
            "44444444-4444-4444-8444-444444444444",
        );
        let root = tempfile::tempdir().expect("a folder");
        let parent = root.path().join("monorepo");
        let child = parent.join("tools");
        let odd = parent.join("odd");
        for (folder, config) in [
            (
                &parent,
                serde_json::json!({"workspace_id": workspace, "project_id": project}),
            ),
            (&child, serde_json::json!({"workspace_id": workspace})),
            (
                &odd,
                serde_json::json!({"workspace_id": workspace, "project_id": "not-an-id"}),
            ),
        ] {
            std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
            std::fs::write(
                folder.join(".contextstream").join("config.json"),
                config.to_string(),
            )
            .unwrap();
        }
        let canonical = |path: &Path| {
            std::fs::canonicalize(path)
                .unwrap()
                .to_string_lossy()
                .to_string()
        };
        let no_scratch = |_: &str| false;

        // A config naming a project is the binding.
        assert_eq!(
            checkout_binding_with(&parent, || None, no_scratch),
            Some((
                workspace.to_string(),
                project.to_string(),
                canonical(&parent)
            ))
        );
        for folder in [&child, &odd] {
            // No parent folder's project...
            assert_eq!(checkout_binding_with(folder, || None, no_scratch), None);
            // ...but the folder's mapping still binds it.
            let mappings = serde_json::json!({"mappings": [{
                "path": canonical(folder),
                "workspace_id": mapped_workspace,
                "project_id": mapped_project,
            }]});
            assert_eq!(
                checkout_binding_with(folder, || Some(mappings), no_scratch),
                Some((
                    mapped_workspace.to_string(),
                    mapped_project.to_string(),
                    canonical(folder)
                )),
                "{folder:?}"
            );
        }
    }

    /// The mapping a folder falls back to is its own, never a parent
    /// folder's: a folder whose nearest config binds no project is not bound
    /// to the project `mappings.json` gives the parent folder.
    #[test]
    fn a_config_that_binds_no_project_takes_no_parent_folders_mapping() {
        let workspace = "11111111-1111-4111-8111-111111111111";
        let (mapped_workspace, mapped_project) = (
            "33333333-3333-4333-8333-333333333333",
            "44444444-4444-4444-8444-444444444444",
        );
        let root = tempfile::tempdir().expect("a folder");
        let parent = root.path().join("monorepo");
        let child = parent.join("tools");
        std::fs::create_dir_all(child.join(".contextstream")).unwrap();
        std::fs::write(
            child.join(".contextstream").join("config.json"),
            serde_json::json!({"workspace_id": workspace}).to_string(),
        )
        .unwrap();
        let parent_path = std::fs::canonicalize(&parent)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mappings = serde_json::json!({"mappings": [{
            "path": parent_path,
            "workspace_id": mapped_workspace,
            "project_id": mapped_project,
        }]});
        assert_eq!(
            checkout_binding_with(&child, || Some(mappings), |_: &str| false),
            None,
            "the folder took its parent folder's mapped project"
        );
    }

    #[test]
    fn scratch_and_temp_paths_are_detected_without_false_positives() {
        assert!(is_scratch_or_temp_path(
            "/private/tmp/claude-501/scratchpad/agent-cc-eng.7sYW"
        ));
        assert!(is_scratch_or_temp_path(
            "/tmp/scratchpad/agent-proof-claude"
        ));
        assert!(is_scratch_or_temp_path("/home/dev/.gemini/config"));
        assert!(!is_scratch_or_temp_path("/home/alice/code/mcp-server"));
        assert!(!is_scratch_or_temp_path("/Users/alice/code/contextstream"));
    }

    #[test]
    fn agent_handle_normalizes_scratch_suffixes_and_headings() {
        assert_eq!(
            normalize_agent_handle("agent-cc-qa.Cz5v"),
            Some("cc-qa".to_string())
        );
        assert_eq!(
            normalize_agent_handle("agent-mcp-eng2"),
            Some("mcp-eng2".to_string())
        );
        assert_eq!(
            extract_heading_agent_name("# cc-eng: engineer for contextcode\nMore details"),
            Some("cc-eng".to_string())
        );
    }

    /// Whoever starts an agent in a scratch folder names it in its brief. A
    /// person's own message in a checkout has headings too, and "# Checkout"
    /// became the agent's name for everybody.
    #[test]
    fn a_heading_names_an_agent_only_in_a_folder_of_its_own() {
        with_temp_home(|| {
            let named = |cwd: &str, input: Value| derive_agent_name(&input, cwd);
            let prompt = serde_json::json!({"prompt": "# Checkout: make it faster\nIt takes 3 s."});
            for checkout in [
                "/home/dev/code/shop",
                "/home/dev/code/shop/.claude/worktrees/checkout",
                "/tmp/clones/shop/.claude/worktrees/checkout",
            ] {
                assert_eq!(named(checkout, prompt.clone()), None, "{checkout}");
            }
            assert_eq!(
                named("/tmp/scratchpad/run-7", prompt).as_deref(),
                Some("checkout")
            );

            // The same for a brief: one in a checkout is a document of it.
            let folders = tempfile::Builder::new()
                .prefix("work")
                .tempdir()
                .expect("a folder");
            let brief = |folder: &Path| {
                std::fs::create_dir_all(folder).unwrap();
                std::fs::write(folder.join("brief.md"), "# cc-qa: checks the cart\n").unwrap();
                named(folder.to_str().unwrap(), serde_json::json!({}))
            };
            let own = folders.path().join("scratchpad/run-8");
            assert_eq!(brief(&own).as_deref(), Some("cc-qa"));
            let worktree = folders.path().join("shop/.claude/worktrees/cart");
            assert_eq!(brief(&worktree), None);

            // A name that was given counts everywhere.
            let given = serde_json::json!({"agent_name": "cc-eng", "prompt": "# Checkout"});
            assert_eq!(
                named("/home/dev/code/shop", given).as_deref(),
                Some("cc-eng")
            );
        });
    }

    #[test]
    fn filter_delivers_each_coordination_notice_once_and_only_new_lessons_after_baseline() {
        let mut state = MidRunSessionState::default();
        let poll_1 = "[LESSONS_WARNING] Existing lesson\n[PREFERENCE] Prefer concise diffs\n[COORDINATION] (important) from Engineering/contextcode: item=x For cc-qa: Kimi key funded. — ack via coordination(action=\"ack\", notice_id=\"11111111-1111-1111-1111-111111111111\")";
        let (msg_1, ack_1) = filter_and_record_polled_context(&mut state, poll_1, true);
        let msg_1 = msg_1.expect("coordination notice should emit on first poll");
        assert!(msg_1.contains("For cc-qa: Kimi key funded."));
        assert!(
            !msg_1.contains("Existing lesson"),
            "initial static lessons are baselined, not re-injected"
        );
        assert_eq!(ack_1, vec!["11111111-1111-1111-1111-111111111111"]);

        let (msg_2, ack_2) = filter_and_record_polled_context(&mut state, poll_1, true);
        assert!(msg_2.is_none());
        assert!(ack_2.is_empty());

        let poll_3 =
            "[LESSONS_WARNING] Existing lesson\n[LESSONS_WARNING] Brand new mid-run lesson";
        let (msg_3, ack_3) = filter_and_record_polled_context(&mut state, poll_3, true);
        let msg_3 = msg_3.expect("new lesson should emit");
        assert!(msg_3.contains("Brand new mid-run lesson"));
        assert!(!msg_3.contains("Existing lesson"));
        assert!(ack_3.is_empty());
    }

    #[test]
    fn a_cache_miss_context_delivers_notices_but_does_not_baseline_lessons() {
        let mut state = MidRunSessionState::default();
        // The API's cache-miss fallback has no lessons or preferences yet.
        let fallback = "[CONTEXTSTREAM] reminder\n[COORDINATION] (info) from W: x — ack via coordination(action=\"ack\", notice_id=\"44444444-4444-4444-8444-444444444444\")";
        let (msg, ack) = filter_and_record_polled_context(&mut state, fallback, false);
        assert!(msg.expect("notice emits").contains("[COORDINATION]"));
        assert_eq!(ack.len(), 1);
        assert!(!state.baselined_static);

        // The first complete context is the baseline, not news.
        let full = "[PREFERENCE] Prefer concise diffs\n[LESSONS_WARNING] Old lesson";
        let (msg, _) = filter_and_record_polled_context(&mut state, full, true);
        assert!(msg.is_none());
        assert!(state.baselined_static);

        // A cache miss later neither announces nor forgets anything.
        let (msg, _) = filter_and_record_polled_context(&mut state, "[PREFERENCE] Other", false);
        assert!(msg.is_none());
        let (msg, _) = filter_and_record_polled_context(
            &mut state,
            "[PREFERENCE] Prefer concise diffs\n[PREFERENCE] New preference",
            true,
        );
        let msg = msg.expect("new preference emits");
        assert!(msg.contains("New preference") && !msg.contains("concise diffs"));
    }

    #[test]
    fn a_notice_whose_reason_spans_lines_stays_one_notice_with_its_id() {
        let mut state = MidRunSessionState::default();
        let raw = "[COORDINATION] (info) from Engineering/contextcode: Resume Kimi\nlive tests [now]. — ack via coordination(action=\"ack\", notice_id=\"22222222-2222-2222-2222-222222222222\")\n[CONTEXTSTREAM] other";
        let (msg, ack) = filter_and_record_polled_context(&mut state, raw, true);
        let msg = msg.expect("notice emits");
        assert!(msg.contains("Resume Kimi live tests [now]."));
        assert_eq!(ack, vec!["22222222-2222-2222-2222-222222222222"]);
        assert!(!msg.contains("[CONTEXTSTREAM] other"));
    }

    #[test]
    fn hooks_take_waiting_notices_once_and_poll_at_most_once_per_interval() {
        let mut entry = MidRunSessionState::default();
        // First hook of a session: nothing waiting, first poll starts.
        let (notices, start, first) = claim_for_hook(&mut entry, 100_000, 35_000, "/w");
        assert!(notices.is_empty() && start && first);
        assert_eq!(entry.cwd.as_deref(), Some("/w"));

        // The poll left a notice; the next hook shows it and polls no sooner.
        entry.pending.push("[CONTEXTSTREAM LIVE NOTICE] x".into());
        let (notices, start, _) = claim_for_hook(&mut entry, 110_000, 35_000, "/w");
        assert_eq!(notices, vec!["[CONTEXTSTREAM LIVE NOTICE] x".to_string()]);
        assert!(!start);
        let (notices, start, _) = claim_for_hook(&mut entry, 120_000, 35_000, "/w");
        assert!(notices.is_empty() && !start);

        // After the interval the next poll starts, without the task summary.
        let (_, start, first) = claim_for_hook(&mut entry, 135_000, 35_000, "/w");
        assert!(start && !first);
    }

    /// A notice lent to a hook that is still running is not shown by
    /// another hook (parallel tool calls each run the hook); once that
    /// hook's process has ended without printing it, or it was lent past
    /// the limit, the next hook takes it, ahead of notices fetched since.
    #[cfg(unix)]
    #[test]
    fn a_lent_notice_comes_back_only_from_a_hook_that_ended_without_printing_it() {
        let running = std::process::id();
        let ended = {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            pid
        };
        let lent = |notice: &str, pid: u32, at_unix_ms: u64| LentNotice {
            notice: notice.to_string(),
            pid,
            at_unix_ms,
        };
        let now = now_unix_ms();
        let mut entry = MidRunSessionState {
            last_poll_unix_ms: now,
            pending: vec!["newer".into()],
            lent: vec![lent("in a running hook", running, now)],
            ..Default::default()
        };
        let (notices, _, _) = claim_for_hook(&mut entry, now, 35_000, "/w");
        assert_eq!(notices, vec!["newer".to_string()]);
        assert_eq!(entry.lent, vec![lent("in a running hook", running, now)]);

        entry.lent.push(lent("from an ended hook", ended, now));
        entry.pending.push("newest".into());
        let (notices, _, _) = claim_for_hook(&mut entry, now, 35_000, "/w");
        assert_eq!(
            notices,
            vec!["from an ended hook".to_string(), "newest".to_string()]
        );
        assert_eq!(entry.lent, vec![lent("in a running hook", running, now)]);

        let later = now + NOTICE_LEND_LIMIT.as_millis() as u64;
        let (notices, _, _) = claim_for_hook(&mut entry, later, 35_000, "/w");
        assert_eq!(notices, vec!["in a running hook".to_string()]);
        assert!(entry.lent.is_empty());
    }

    #[test]
    fn notices_a_tool_result_showed_are_found_anywhere_in_it() {
        let response = serde_json::json!([{
            "type": "text",
            "text": "ok\n[COORDINATION] (important) from W/P: Kimi funded — ack via coordination(action=\"ack\", notice_id=\"33333333-3333-3333-3333-333333333333\")"
        }]);
        let mut text = String::new();
        tool_result_text(&response, &mut text);
        let ids: Vec<String> = tagged_blocks(&text)
            .iter()
            .filter_map(|block| extract_notice_id_from_line(block))
            .collect();
        assert_eq!(
            ids,
            vec!["33333333-3333-3333-3333-333333333333".to_string()]
        );
    }

    #[test]
    fn the_configured_workspace_is_read_from_each_editor_mcp_config() {
        let ws = "550e8400-e29b-41d4-a716-446655440000";
        let claude = serde_json::json!({
            "projects": {"/x": {"mcpServers": {"contextstream": {"headers": {"X-ContextStream-Workspace-Id": "not-this"}}}}},
            "mcpServers": {"contextstream": {"type": "http", "headers": {"X-ContextStream-Workspace-Id": ws}}}
        });
        assert_eq!(
            workspace_from_mcp_json(&claude.to_string()).as_deref(),
            Some(ws)
        );
        let local = serde_json::json!({"mcpServers": {"contextstream": {"env": {"CONTEXTSTREAM_WORKSPACE_ID": ws}}}});
        assert_eq!(
            workspace_from_mcp_json(&local.to_string()).as_deref(),
            Some(ws)
        );
        assert_eq!(workspace_from_mcp_json("{}"), None);
        let toml = format!(
            "[mcp_servers.other]\nhttp_headers = {{ \"X-ContextStream-Workspace-Id\" = \"00000000-0000-4000-8000-000000000042\" }}\n[mcp_servers.contextstream]\nurl = \"https://mcp.example\"\nhttp_headers = {{ \"X-ContextStream-Client\" = \"codex\", \"X-ContextStream-Workspace-Id\" = \"{ws}\" }}\n"
        );
        assert_eq!(workspace_from_codex_toml(&toml).as_deref(), Some(ws));
        assert_eq!(
            workspace_from_codex_toml("[mcp_servers.contextstream]\nurl = \"x\"\n"),
            None
        );
    }

    /// The workspace setup chose for the machine stands in for a folder that
    /// names none, and only there: the project a session resolved keeps its
    /// own workspace, and a folder's config keeps its own.
    #[test]
    fn the_machines_workspace_stands_in_only_for_a_folder_that_names_none() {
        with_temp_home(|| {
            let saved: Vec<_> = ["CONTEXTSTREAM_WORKSPACE_ID", "CONTEXTSTREAM_PROJECT_ID"]
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect();
            for (key, _) in &saved {
                std::env::remove_var(key);
            }
            let home = dirs::home_dir().expect("a home");
            let (machine, other, project) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            std::fs::create_dir_all(home.join(".contextstream")).unwrap();
            std::fs::write(
                home.join(".contextstream").join("installation.json"),
                serde_json::json!({
                    "schema_version": 1,
                    "installation_id": Uuid::new_v4(),
                    "created_at": "2026-11-03T00:00:00Z",
                    "configured_clients": ["claude"],
                    "workspace_id": machine,
                })
                .to_string(),
            )
            .unwrap();
            let notes = home.join("notes");
            std::fs::create_dir_all(&notes).unwrap();
            let cwd = notes.to_str().unwrap();

            let input = serde_json::json!({"session_id": "machine-scope-session", "cwd": cwd});
            let scope = resolve_hook_scope(&input, cwd);
            assert_eq!(scope.config.workspace_id, Some(machine.to_string()));
            assert_eq!(scope.config.project_id, None);

            // The session resolved a project of another workspace: both come
            // from it.
            super::super::durable_capture::record_session_scope(
                "machine-scope-session",
                cwd,
                other,
                Some(project),
                None,
            );
            let scope = resolve_hook_scope(&input, cwd);
            assert_eq!(scope.config.workspace_id, Some(other.to_string()));
            assert_eq!(scope.config.project_id, Some(project.to_string()));

            // A folder whose config names a workspace keeps it.
            let shared = home.join("shared");
            std::fs::create_dir_all(shared.join(".contextstream")).unwrap();
            let named = Uuid::new_v4();
            std::fs::write(
                shared.join(".contextstream").join("config.json"),
                serde_json::json!({"workspace_id": named}).to_string(),
            )
            .unwrap();
            let cwd = shared.to_str().unwrap();
            let input = serde_json::json!({"session_id": "machine-scope-session", "cwd": cwd});
            let named_scope = resolve_hook_scope(&input, cwd).config;

            // Changing workspaces must not import the last checkout's project or path.
            let scratch = shared.join("scratch");
            std::fs::create_dir_all(&scratch).unwrap();
            let cwd = scratch.to_str().unwrap();
            let input = serde_json::json!({"session_id": "observed-scope-session", "cwd": cwd});
            update_session_entry(&session_state_key(&input, cwd), |entry| {
                entry.observed_workspace_id = Some(other.to_string());
                entry.observed_project_id = Some(project.to_string());
                entry.observed_repo_root = Some("/example/repo".to_string());
            })
            .unwrap();
            std::env::set_var("CONTEXTSTREAM_WORKSPACE_ID", named.to_string());
            let mismatched = resolve_hook_scope(&input, cwd);
            std::env::set_var(
                "CONTEXTSTREAM_WORKSPACE_ID",
                other.to_string().to_uppercase(),
            );
            let matched = resolve_hook_scope(&input, cwd);
            let explicit = Uuid::new_v4().to_string();
            std::env::set_var("CONTEXTSTREAM_PROJECT_ID", &explicit);
            let pinned = resolve_hook_scope(&input, cwd);
            std::env::remove_var("CONTEXTSTREAM_PROJECT_ID");
            std::env::remove_var("CONTEXTSTREAM_WORKSPACE_ID");

            for (key, value) in saved {
                if let Some(value) = value {
                    std::env::set_var(key, value);
                }
            }
            assert_eq!(named_scope.workspace_id, Some(named.to_string()));
            assert_eq!(named_scope.project_id, None);
            assert_eq!(mismatched.config.workspace_id, Some(named.to_string()));
            assert_eq!(mismatched.config.project_id, None);
            assert_eq!(mismatched.effective_folder_path, cwd);
            assert_eq!(matched.config.project_id, Some(project.to_string()));
            assert_eq!(matched.effective_folder_path, "/example/repo");
            assert_eq!(pinned.config.project_id, Some(explicit));
            assert_eq!(pinned.effective_folder_path, cwd);
        });
    }

    #[test]
    fn session_files_are_named_only_by_hex_keys() {
        assert!(session_path(&"a".repeat(64)).is_some());
        assert!(session_path("../../etc/passwd").is_none());
        assert!(session_path(&"g".repeat(64)).is_none());
    }

    // --- Prompt hook: standing text once per window ---

    const REPEAT: StandingRepeat = StandingRepeat {
        standing_ms: 600_000,
        notice_ms: 1_800_000,
    };
    const T0: u64 = 1_800_000_000_000;

    /// A prompt hook answer of the shape the API sends, with synthetic text:
    /// workflow header and six numbered steps, a blank line, then the tagged
    /// lines, a coaching block and the coordination notices.
    struct HookText {
        preferences: Vec<String>,
        decisions: Vec<String>,
        coaching: Vec<String>,
        notices: Vec<String>,
    }

    impl HookText {
        fn new() -> Self {
            Self {
                preferences: (1..=5)
                    .map(|n| format!("[PREFERENCE] style: rule_{n}: {{\"value\":\"choice {n}\"}}"))
                    .collect(),
                decisions: (1..=3)
                    .map(|n| format!("[DECISION] (today old) Decision number {n}"))
                    .collect(),
                coaching: (1..=5).map(|n| format!("- Coached rule {n}")).collect(),
                notices: Vec::new(),
            }
        }

        fn render(&self) -> String {
            let mut lines: Vec<String> =
                vec!["[CONTEXTSTREAM WORKFLOW harness_teaching_v4]".to_string()];
            lines.extend((1..=6).map(|n| format!("{n}) Step {n} — `tool_{n}(...)`")));
            lines.push(String::new());
            lines.push("[CONTEXTSTREAM] Default: call context(user_message=\"...\") first.".into());
            lines.extend(self.preferences.iter().cloned());
            lines.extend((1..=5).map(|n| format!("[LESSONS_WARNING] Lesson {n} — what to do")));
            lines.extend(self.decisions.iter().cloned());
            lines.push("[HOOK CONTEXT] Reuse the same session_id across turns.".into());
            if !self.coaching.is_empty() {
                lines.push(COACHING_HEADER.to_string());
                lines.extend(self.coaching.iter().cloned());
            }
            lines.extend(self.notices.iter().cloned());
            lines.join("\n")
        }
    }

    const COACHING_HEADER: &str =
        "[COACHING] You have corrected the agent on these before — do NOT repeat them:";
    const ITEM_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const NOTICE_A1: &str = "10101010-1010-4010-8010-101010101010";
    const NOTICE_A2: &str = "20202020-2020-4020-8020-202020202020";
    const ITEM_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const NOTICE_B1: &str = "30303030-3030-4030-8030-303030303030";

    fn notice(item: &str, notice_id: &str, text: &str) -> String {
        format!(
            "[COORDINATION] (info) from Acme/widgets: item={item} {text} — ack via coordination(action=\"ack\", notice_id=\"{notice_id}\") or reply via coordination(action=\"reply\", notice_id=\"{notice_id}\", message=\"...\")"
        )
    }

    fn note(lines: usize, ago: &str) -> String {
        format!(
            "[CONTEXTSTREAM] Standing guidance ({lines} lines) was shown {ago} and still applies."
        )
    }

    fn line_count(text: &str) -> usize {
        text.lines().filter(|line| !line.trim().is_empty()).count()
    }

    #[test]
    fn the_first_prompt_is_full_and_the_next_in_the_window_is_one_line() {
        let mut state = MidRunSessionState::default();
        let text = HookText::new().render();
        assert_eq!(filter_standing_text(&mut state, &text, T0, REPEAT), text);
        assert_eq!(state.standing_window_started_unix_ms, T0);

        let second = filter_standing_text(&mut state, &text, T0 + 20_000, REPEAT);
        assert_eq!(second, note(line_count(&text), "under a minute ago"));
        let later = filter_standing_text(&mut state, &text, T0 + 599_999, REPEAT);
        assert_eq!(later, note(line_count(&text), "9 min ago"));
        // The window counts from the full delivery, not from the last prompt.
        assert_eq!(state.standing_window_started_unix_ms, T0);
    }

    #[test]
    fn after_the_window_the_prompt_is_full_again_and_a_new_window_starts() {
        let mut state = MidRunSessionState::default();
        let text = HookText::new().render();
        assert_eq!(filter_standing_text(&mut state, &text, T0, REPEAT), text);
        assert_ne!(
            filter_standing_text(&mut state, &text, T0 + 1, REPEAT),
            text
        );

        let expired = T0 + REPEAT.standing_ms;
        assert_eq!(
            filter_standing_text(&mut state, &text, expired, REPEAT),
            text
        );
        assert_eq!(state.standing_window_started_unix_ms, expired);
        assert_ne!(
            filter_standing_text(&mut state, &text, expired + 1, REPEAT),
            text
        );

        // A clock that went backwards never keeps guidance from a session.
        assert_eq!(
            filter_standing_text(&mut state, &text, T0 - 5, REPEAT),
            text
        );
    }

    #[test]
    fn a_new_line_in_the_window_is_delivered_alone_with_the_note() {
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        let first = text.render();
        filter_standing_text(&mut state, &first, T0, REPEAT);

        // A new decision pushes the oldest of the three out.
        text.decisions.remove(2);
        text.decisions
            .insert(0, "[DECISION] (today old) A decision made just now".into());
        let second = filter_standing_text(&mut state, &text.render(), T0 + 120_000, REPEAT);
        assert_eq!(
            second,
            format!(
                "{}\n[DECISION] (today old) A decision made just now",
                note(line_count(&first) - 1, "2 min ago")
            )
        );

        // A preference set that changed: only the preference that is new.
        text.preferences[1] = "[PREFERENCE] style: rule_2: {\"value\":\"changed\"}".into();
        let third = filter_standing_text(&mut state, &text.render(), T0 + 180_000, REPEAT);
        assert_eq!(
            third,
            format!(
                "{}\n[PREFERENCE] style: rule_2: {{\"value\":\"changed\"}}",
                note(line_count(&first) - 1, "3 min ago")
            )
        );

        // The decision that was pushed out and comes back was shown already.
        let fourth = filter_standing_text(&mut state, &first, T0 + 240_000, REPEAT);
        assert_eq!(fourth, note(line_count(&first), "4 min ago"));
    }

    #[test]
    fn a_line_without_a_tag_of_its_own_comes_with_its_header() {
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        let bullets = std::mem::take(&mut text.coaching);
        let without_coaching = text.render();
        filter_standing_text(&mut state, &without_coaching, T0, REPEAT);

        // The coaching block appears inside the window: header and bullets.
        text.coaching = bullets.clone();
        let appeared = filter_standing_text(&mut state, &text.render(), T0 + 60_000, REPEAT);
        assert_eq!(
            appeared,
            format!(
                "{}\n{COACHING_HEADER}\n{}",
                note(line_count(&without_coaching), "1 min ago"),
                bullets.join("\n")
            )
        );

        // A new bullet under the header that was shown brings the header.
        text.coaching.push("- A rule learned a moment ago".into());
        let grown = filter_standing_text(&mut state, &text.render(), T0 + 61_000, REPEAT);
        assert_eq!(
            grown,
            format!(
                "{}\n{COACHING_HEADER}\n- A rule learned a moment ago",
                note(line_count(&without_coaching) + bullets.len(), "1 min ago")
            )
        );

        // The same words under another header are another line.
        let moved = format!("{}\n[OTHER RULES] Also:\n- Coached rule 1", text.render());
        let moved = filter_standing_text(&mut state, &moved, T0 + 62_000, REPEAT);
        assert!(moved.ends_with("\n[OTHER RULES] Also:\n- Coached rule 1"));
    }

    #[test]
    fn a_coordination_notice_is_printed_once_then_counted_with_its_id() {
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        let standing = line_count(&text.render());
        let notice_a = notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed.");
        text.notices.push(notice_a.clone());
        let first = filter_standing_text(&mut state, &text.render(), T0, REPEAT);
        assert!(first.ends_with(&notice_a));

        // Still unacknowledged on the next prompt: counted, with the id to ack.
        let second = filter_standing_text(&mut state, &text.render(), T0 + 1_000, REPEAT);
        assert_eq!(
            second,
            format!(
                "{}\n[COORDINATION] 1 notice shown earlier is still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{NOTICE_A1}\"), or read coordination(action=\"inbox\").",
                note(standing, "under a minute ago")
            )
        );
        assert!(!second.contains("Migration 12"));

        // A second notice arrives: printed in full, the first one counted.
        let notice_b = notice(ITEM_B, NOTICE_B1, "Both sessions edit the importer.");
        text.notices.push(notice_b.clone());
        let third = filter_standing_text(&mut state, &text.render(), T0 + 2_000, REPEAT);
        assert_eq!(
            third,
            format!(
                "{}\n{notice_b}\n[COORDINATION] 1 notice shown earlier is still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{NOTICE_A1}\"), or read coordination(action=\"inbox\").",
                note(standing, "under a minute ago")
            )
        );

        // The same item under a new notice id is not printed again, and the
        // count names the id that acknowledges it now.
        text.notices[0] = notice(ITEM_A, NOTICE_A2, "Migration 12 is claimed.");
        let fourth = filter_standing_text(&mut state, &text.render(), T0 + 3_000, REPEAT);
        assert_eq!(
            fourth,
            format!(
                "{}\n[COORDINATION] 2 notices shown earlier are still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{NOTICE_A2}\") / \"{NOTICE_B1}\", or read coordination(action=\"inbox\").",
                note(standing, "under a minute ago")
            )
        );

        // Acknowledged: the API stops sending them and the count goes.
        text.notices.clear();
        let fifth = filter_standing_text(&mut state, &text.render(), T0 + 4_000, REPEAT);
        assert_eq!(fifth, note(standing, "under a minute ago"));
    }

    fn counted(ids: &[&str]) -> String {
        let (noun, verb) = if ids.len() == 1 {
            ("notice", "is")
        } else {
            ("notices", "are")
        };
        let rest: String = ids[1..].iter().map(|id| format!(" / \"{id}\"")).collect();
        format!(
            "[COORDINATION] {} {noun} shown earlier {verb} still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{}\"){rest}, or read coordination(action=\"inbox\").",
            ids.len(),
            ids[0]
        )
    }

    #[test]
    fn a_notice_is_not_brought_back_by_a_full_delivery_of_the_standing_text() {
        const MINUTE: u64 = 60_000;
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        let standing = text.render();
        let notice_a = notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed.");
        text.notices.push(notice_a.clone());
        let first = filter_standing_text(&mut state, &text.render(), T0, REPEAT);
        assert_eq!(first, format!("{standing}\n{notice_a}"));

        // Ten and twenty minutes later the standing text is due in full. The
        // notice was shown: it is counted, not printed.
        for minutes in [10, 20] {
            let full =
                filter_standing_text(&mut state, &text.render(), T0 + minutes * MINUTE, REPEAT);
            assert_eq!(
                full,
                format!("{standing}\n{}", counted(&[NOTICE_A1])),
                "{minutes} min"
            );
        }

        // A different notice arrives meanwhile: in full, once.
        let notice_b = notice(ITEM_B, NOTICE_B1, "Both sessions edit the importer.");
        text.notices.push(notice_b.clone());
        let arrived = filter_standing_text(&mut state, &text.render(), T0 + 25 * MINUTE, REPEAT);
        assert_eq!(
            arrived,
            format!(
                "{}\n{notice_b}\n{}",
                note(line_count(&standing), "5 min ago"),
                counted(&[NOTICE_A1])
            )
        );
        let both = filter_standing_text(&mut state, &text.render(), T0 + 26 * MINUTE, REPEAT);
        assert!(both.ends_with(&counted(&[NOTICE_A1, NOTICE_B1])), "{both}");
        assert!(!both.contains("Migration 12") && !both.contains("importer"));

        // Just short of thirty minutes after its full copy: counted.
        let short = filter_standing_text(&mut state, &text.render(), T0 + 30 * MINUTE - 1, REPEAT);
        assert!(
            short.ends_with(&counted(&[NOTICE_A1, NOTICE_B1])),
            "{short}"
        );

        // Still pending thirty minutes after its full copy: in full again.
        // The other notice, five minutes younger, stays counted.
        let again = filter_standing_text(&mut state, &text.render(), T0 + 30 * MINUTE, REPEAT);
        assert_eq!(
            again,
            format!("{standing}\n{notice_a}\n{}", counted(&[NOTICE_B1]))
        );
        let after = filter_standing_text(&mut state, &text.render(), T0 + 31 * MINUTE, REPEAT);
        assert!(
            after.ends_with(&counted(&[NOTICE_A1, NOTICE_B1])),
            "{after}"
        );

        // The item under a new notice id keeps the item's clock.
        text.notices[0] = notice(ITEM_A, NOTICE_A2, "Migration 12 is claimed.");
        let renamed = filter_standing_text(&mut state, &text.render(), T0 + 32 * MINUTE, REPEAT);
        assert!(
            renamed.ends_with(&counted(&[NOTICE_A2, NOTICE_B1])),
            "{renamed}"
        );
        let due = filter_standing_text(&mut state, &text.render(), T0 + 60 * MINUTE, REPEAT);
        assert!(
            due.contains("Migration 12") && due.contains("importer"),
            "{due}"
        );
        assert!(!due.contains("still unacknowledged"));
    }

    #[test]
    fn a_notice_window_of_zero_prints_every_pending_notice_with_every_prompt() {
        let every_prompt = StandingRepeat {
            notice_ms: 0,
            ..REPEAT
        };
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        let standing = line_count(&text.render());
        let notice_a = notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed.");
        text.notices.push(notice_a.clone());
        let text = text.render();
        assert_eq!(
            filter_standing_text(&mut state, &text, T0, every_prompt),
            text
        );
        for second in 1..=2 {
            assert_eq!(
                filter_standing_text(&mut state, &text, T0 + second * 1_000, every_prompt),
                format!("{}\n{notice_a}", note(standing, "under a minute ago"))
            );
        }
        assert!(state.standing_notice_copies.is_empty());
    }

    #[test]
    fn a_notice_without_an_id_or_an_item_is_printed_once_by_its_text() {
        let mut state = MidRunSessionState::default();
        let text = "[CONTEXTSTREAM] Default.\n[COORDINATION] (info) from Acme: the staging box is\nbeing rebuilt until noon.";
        assert_eq!(filter_standing_text(&mut state, text, T0, REPEAT), text);
        assert_eq!(
            filter_standing_text(&mut state, text, T0 + 1, REPEAT),
            "[CONTEXTSTREAM] Standing guidance (1 line) was shown under a minute ago and still applies.\n[COORDINATION] 1 notice shown earlier is still unacknowledged: read coordination(action=\"inbox\")."
        );
    }

    #[test]
    fn instruct_entries_and_the_credit_notice_are_delivered_with_every_prompt() {
        let mut state = MidRunSessionState::default();
        let text = format!(
            "{}\n[INSTRUCT] Answer in French\nuntil told otherwise.\n[CONTEXTSTREAM_NOTICE] Indexing is paused.",
            HookText::new().render()
        );
        filter_standing_text(&mut state, &text, T0, REPEAT);
        let second = filter_standing_text(&mut state, &text, T0 + 1_000, REPEAT);
        assert_eq!(
            second,
            format!(
                "{}\n[INSTRUCT] Answer in French\nuntil told otherwise.\n[CONTEXTSTREAM_NOTICE] Indexing is paused.",
                note(line_count(&text) - 3, "under a minute ago")
            )
        );
        assert!(state.standing_line_hashes.len() == line_count(&text) - 3);
    }

    #[test]
    fn a_block_that_is_new_in_the_window_is_delivered_whole_then_left_out() {
        let mut state = MidRunSessionState::default();
        let api_text = HookText::new().render();
        filter_standing_text(&mut state, &api_text, T0, REPEAT);

        // The API stops answering: the static reminder takes the hook
        // context's place. Its first delivery is whole.
        let workflow: String = api_text.lines().take(7).collect::<Vec<_>>().join("\n");
        let reminder = "[CONTEXTSTREAM EXTENDED GUIDANCE]\nAUTO-GROUNDING: read `[GROUNDING]` first.\nRESUME: call session(action=\"resume\").\n[END]";
        let offline = format!("{workflow}\n\n{reminder}");
        let first = filter_standing_text(&mut state, &offline, T0 + 1_000, REPEAT);
        assert_eq!(
            first,
            format!("{}\n{reminder}", note(7, "under a minute ago"))
        );
        let second = filter_standing_text(&mut state, &offline, T0 + 2_000, REPEAT);
        assert_eq!(second, note(11, "under a minute ago"));
    }

    #[test]
    fn a_wrapped_alert_block_goes_out_whole_or_not_at_all() {
        let mut state = MidRunSessionState::default();
        let wrap = |alerts: &str| {
            format!("[CONTEXTSTREAM] Default.\n<system-reminder>\n{alerts}\n</system-reminder>\n[PREFERENCE] tabs")
        };
        filter_standing_text(
            &mut state,
            "[CONTEXTSTREAM] Default.\n[PREFERENCE] tabs",
            T0,
            REPEAT,
        );

        // The alerts appear inside the window: the whole wrapped block.
        let one = wrap("[GRAPH_ALERT] cycle in module a");
        assert_eq!(
            filter_standing_text(&mut state, &one, T0 + 1, REPEAT),
            format!(
                "{}\n<system-reminder>\n[GRAPH_ALERT] cycle in module a\n</system-reminder>",
                note(2, "under a minute ago")
            )
        );
        assert_eq!(
            filter_standing_text(&mut state, &one, T0 + 2, REPEAT),
            note(5, "under a minute ago")
        );

        // A second alert: the block again, both tags with it.
        let two = wrap("[GRAPH_ALERT] cycle in module a\n[GRAPH_ALERT] cycle in module b");
        assert_eq!(
            filter_standing_text(&mut state, &two, T0 + 3, REPEAT),
            format!(
                "{}\n<system-reminder>\n[GRAPH_ALERT] cycle in module a\n[GRAPH_ALERT] cycle in module b\n</system-reminder>",
                note(2, "under a minute ago")
            )
        );
    }

    #[test]
    fn the_standing_memory_is_bounded_and_absent_from_a_state_that_never_used_it() {
        let untouched = serde_json::to_string(&MidRunSessionState::default()).unwrap();
        assert!(!untouched.contains("standing_"));

        let mut state = MidRunSessionState::default();
        let long: String = (0..400)
            .map(|n| format!("[RULE] number {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(filter_standing_text(&mut state, &long, T0, REPEAT), long);
        assert_eq!(state.standing_line_hashes.len(), MAX_STANDING_LINE_HASHES);
        // The lines that fell out of the memory are shown again.
        let again = filter_standing_text(&mut state, &long, T0 + 1, REPEAT);
        assert_eq!(line_count(&again), 1 + 400 - MAX_STANDING_LINE_HASHES);

        // A state file written before these fields existed reads as no window.
        let old: MidRunSessionState =
            serde_json::from_str(r#"{"last_poll_unix_ms":5,"delivered_notice_ids":["x"]}"#)
                .unwrap();
        assert_eq!(old.standing_window_started_unix_ms, 0);
    }

    // The two tests below are the reader's (review-prompt-hook-standing-1);
    // both failed on 5cb65cda.
    #[test]
    fn a_reply_on_an_item_already_shown_is_printed_in_full() {
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        text.notices
            .push(notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed."));
        filter_standing_text(&mut state, &text.render(), T0, REPEAT);

        // The API's reply notice keeps the item of the notice it answers and
        // carries words this session has never seen.
        let reply = notice(
            ITEM_A,
            NOTICE_A2,
            "Reply from session lane-y: STOP, I am rewriting migration 12 now; do not push it",
        );
        text.notices.push(reply.clone());
        let second = filter_standing_text(&mut state, &text.render(), T0 + 60_000, REPEAT);
        assert!(
            second.lines().any(|line| line == reply),
            "the reply was never shown, yet it is counted as 'shown earlier':\n{second}"
        );
        assert!(second.ends_with(&format!(
            "[COORDINATION] 1 notice shown earlier is still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{NOTICE_A1}\"), or read coordination(action=\"inbox\")."
        )), "{second}");
    }

    #[test]
    fn a_notice_that_quotes_an_item_in_its_words_is_printed_in_full() {
        let mut state = MidRunSessionState::default();
        let mut text = HookText::new();
        text.notices
            .push(notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed."));
        filter_standing_text(&mut state, &text.render(), T0, REPEAT);

        // A notice with no item of its own whose reason mentions an item.
        let lease = format!(
            "[COORDINATION] (important) from Acme/widgets: deploy is held by lane z (it follows item={ITEM_A}); wait for it — ack via coordination(action=\"ack\", notice_id=\"{NOTICE_B1}\")"
        );
        text.notices.push(lease.clone());
        let second = filter_standing_text(&mut state, &text.render(), T0 + 60_000, REPEAT);
        assert!(
            second.lines().any(|line| line == lease),
            "a notice never shown is counted as 'shown earlier':\n{second}"
        );
    }

    #[test]
    fn a_notice_item_is_read_only_where_the_api_writes_it() {
        let api = notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed.");
        assert_eq!(notice_item_from_header(&api).as_deref(), Some(ITEM_A));
        let blocking = format!(
            "[COORDINATION] (blocking) from Acme/widgets: item={ITEM_B} READ BEFORE CONTINUING — x"
        );
        assert_eq!(notice_item_from_header(&blocking).as_deref(), Some(ITEM_B));
        let no_urgency = format!("[COORDINATION] from another scope: item={ITEM_B} x");
        assert_eq!(
            notice_item_from_header(&no_urgency).as_deref(),
            Some(ITEM_B)
        );
        for quoted in [
            format!("[COORDINATION] (info) from Acme/widgets: see item={ITEM_A} first"),
            format!("[COORDINATION] (info) from Acme/widgets: lease: item={ITEM_A}"),
            format!("[COORDINATION] (info) item={ITEM_A}"),
            format!("[PREFERENCE] from Acme/widgets: item={ITEM_A}"),
            "[COORDINATION] (info) from Acme/widgets: item=not-a-uuid".to_string(),
        ] {
            assert_eq!(notice_item_from_header(&quoted), None, "{quoted}");
        }

        // The words are compared without the notice ids, and only without them.
        let again = notice(ITEM_A, NOTICE_A2, "Migration 12 is claimed.");
        let other = notice(ITEM_A, NOTICE_A1, "Migration 12 is free.");
        assert_eq!(notice_words_hash(&api), notice_words_hash(&again));
        assert_ne!(notice_words_hash(&api), notice_words_hash(&other));
        assert_eq!(
            notice_words_hash("a notice_id=\"x"),
            notice_words_hash("a notice_id=\"x")
        );
    }

    #[test]
    fn a_held_session_lock_costs_at_most_the_wait_and_changes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("session.json");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .expect("lock file");
        fs2::FileExt::lock_exclusive(&held).expect("hold the lock");
        let started = std::time::Instant::now();
        let result = with_locked_json_within(
            &path,
            Duration::from_millis(200),
            |entry: &mut MidRunSessionState| entry.standing_window_started_unix_ms = 1,
        );
        assert!(result.is_none());
        // The lock is held until after the call, so its returning at all shows
        // it did not wait for the release. The bound, a hundred times the
        // wait, catches a call that waited many times over, not a busy host.
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!path.exists(), "nothing is written without the lock");

        fs2::FileExt::unlock(&held).expect("release the lock");
        let result = with_locked_json_within(
            &path,
            Duration::from_millis(200),
            |entry: &mut MidRunSessionState| entry.standing_window_started_unix_ms = 1,
        );
        assert!(result.is_some());
        assert!(read_session_entry(&path).is_some_and(|e| e.standing_window_started_unix_ms == 1));
    }

    #[test]
    fn block_headers_are_told_from_ordinary_lines() {
        for header in [
            "[CONTEXTSTREAM WORKFLOW harness_teaching_v4]",
            "[PREFERENCE] style: tabs",
            "[DECISION] (today old) Ship it",
            "[END]",
        ] {
            assert!(opens_standing_block(header), "{header}");
        }
        for line in [
            "1) Initialize once — `init(...)`",
            "- A coached rule",
            "[] empty",
            "[lowercase] words",
            "If ContextStream surfaces `[LESSONS_WARNING]`, follow it.",
            "<system-reminder>",
        ] {
            assert!(!opens_standing_block(line), "{line}");
        }
        assert_eq!(
            notice_item_from_header(&notice(ITEM_A, NOTICE_A1, "x")).as_deref(),
            Some(ITEM_A)
        );
        assert_eq!(
            notice_item_from_header(
                "[COORDINATION] (info) from a/b: item=not-a-uuid and more text here, long enough"
            ),
            None
        );
        assert_eq!(
            notice_item_from_header("[COORDINATION] (info) from a/b: item=é"),
            None
        );
    }

    // -- What a person sends a run: the poll's pointers ------------------------

    fn answered<'a>(
        json: Option<&'a Value>,
        text: Option<&'a str>,
    ) -> super::super::run_progress::Answer<'a> {
        super::super::run_progress::Answer {
            succeeded: true,
            json,
            text,
        }
    }

    const RUN_A: &str = "66666666-6666-4666-8666-666666666666";
    const RUN_B: &str = "77777777-7777-4777-8777-777777777777";
    const WORKSPACE_A: &str = "11111111-1111-4111-8111-111111111111";
    const DELIVERY_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    #[test]
    fn a_progress_report_names_the_run_the_poll_asks_about() {
        // A local server answers in words.
        let words = format!("[PROGRESS] Recorded: step. state=working run_id={RUN_A}");
        let finding = progress_finding(
            &serde_json::json!({"step": "Running the tests"}),
            &answered(None, Some(&words)),
            &words,
        );
        assert_eq!(
            finding.reported,
            Some(ReportedRun {
                run_id: RUN_A.to_string(),
                workspace_id: None,
                reported_by: None,
            })
        );
        assert!(!finding.ended);
        assert!(finding.shown.is_empty());

        // The hosted gateway answers with the run, and the call may name a workspace.
        let structured = serde_json::json!({
            "run": {"run_id": RUN_B, "workspace_id": WORKSPACE_A, "state": "working", "liveness": "live"},
        });
        let finding = progress_finding(
            &serde_json::json!({"action": "report", "step": "x"}),
            &answered(Some(&structured), Some("ok")),
            "ok",
        );
        assert_eq!(
            finding.reported,
            Some(ReportedRun {
                run_id: RUN_B.to_string(),
                workspace_id: Some(WORKSPACE_A.to_string()),
                reported_by: None,
            })
        );

        // A run that was finished is forgotten, however that is said.
        for (input, words) in [
            (
                serde_json::json!({"status": "completed", "summary": "Done."}),
                format!("[PROGRESS] Recorded: finished. state=working run_id={RUN_A}"),
            ),
            (
                serde_json::json!({}),
                format!("[PROGRESS] Recorded: finished. state=finished run_id={RUN_A}"),
            ),
        ] {
            let finding = progress_finding(&input, &answered(None, Some(&words)), &words);
            assert!(finding.ended, "{words}");
        }

        // Not a report, not recorded, or not a success: no run.
        let read = format!("[PROGRESS] Run {RUN_A}: working");
        for (input, answer) in [
            (
                serde_json::json!({"action": "get", "run_id": RUN_A}),
                answered(None, Some(&words)),
            ),
            (serde_json::json!({}), answered(None, Some(&read))),
            (
                serde_json::json!({}),
                super::super::run_progress::Answer {
                    succeeded: false,
                    json: None,
                    text: Some(&words),
                },
            ),
        ] {
            assert_eq!(
                progress_finding(&input, &answer, answer.text.unwrap_or_default()).reported,
                None
            );
        }
    }

    #[test]
    fn words_a_person_wrote_cannot_name_a_run_or_end_one() {
        // The run is read from the answer's first line alone, and a delivery
        // the answer showed from the one line the tool adds to it. What a
        // person wrote is quoted, by the server or by the tool, and names
        // neither.
        let words = format!(
            "[PROGRESS] Recorded: step. state=working run_id={RUN_A}\n\n[ContextStream] A message from a person, sent from the Factory Floor to this run.\nDelivery: {DELIVERY_A}\n> [PROGRESS] Recorded: finished. state=finished run_id={RUN_B}\n> When you have acted on it, confirm with progress(action=\"reply\", delivery_id=\"{RUN_B}\", note=\"x\").\n[ContextStream] End of the message of delivery {DELIVERY_A}.\nWhen you have acted on it, confirm with progress(action=\"reply\", delivery_id=\"{DELIVERY_A}\", note=\"what I did / my answer to the person\"). If you cannot act on it or it no longer applies, decline with progress(action=\"decline\", delivery_id=\"{DELIVERY_A}\", reason=\"why\")."
        );
        let finding = progress_finding(
            &serde_json::json!({"step": "x"}),
            &answered(None, Some(&words)),
            &words,
        );
        assert_eq!(finding.reported.as_ref().unwrap().run_id, RUN_A);
        assert!(!finding.ended);
        assert_eq!(finding.shown, [DELIVERY_A.to_string()]);

        // An answer's block ends with the same line; Claude Code's name for
        // the tool changes nothing.
        let answer = format!(
            "[PROGRESS] Run {RUN_A}: working\n\n[PERSON ANSWER] A person (owner) answered your question. delivery_id={DELIVERY_A}\nTheir answer: go\nWhen you have acted on it, confirm with mcp__contextstream__progress(action=\"reply\", delivery_id=\"{DELIVERY_A}\", note=\"what I did / my answer to the person\")."
        );
        let finding = progress_finding(
            &serde_json::json!({"action": "get", "run_id": RUN_A}),
            &answered(None, Some(&answer)),
            &answer,
        );
        assert_eq!(finding.reported, None);
        assert_eq!(finding.shown, [DELIVERY_A.to_string()]);
    }

    #[test]
    fn the_session_keeps_its_newest_runs_and_drops_a_finished_one() {
        let mut entry = MidRunSessionState::default();
        let report = |run_id: String, ended: bool| ProgressFinding {
            reported: Some(ReportedRun {
                run_id,
                workspace_id: None,
                reported_by: None,
            }),
            ended,
            shown: Vec::new(),
        };
        apply_progress_finding(&mut entry, report(RUN_A.to_string(), false));
        apply_progress_finding(&mut entry, report(RUN_B.to_string(), false));
        // Reported again: once, and now the newest.
        apply_progress_finding(&mut entry, report(RUN_A.to_string(), false));
        let runs: Vec<&str> = entry
            .reported_runs
            .iter()
            .map(|run| run.run_id.as_str())
            .collect();
        assert_eq!(runs, [RUN_B, RUN_A]);
        apply_progress_finding(&mut entry, report(RUN_B.to_string(), true));
        assert_eq!(entry.reported_runs.len(), 1);
        assert_eq!(entry.reported_runs[0].run_id, RUN_A);
        for n in 0..(MAX_REPORTED_RUNS + 3) {
            apply_progress_finding(
                &mut entry,
                report(Uuid::from_u128(n as u128 + 1).to_string(), false),
            );
        }
        assert_eq!(entry.reported_runs.len(), MAX_REPORTED_RUNS);
        assert!(entry.reported_runs.iter().all(|run| run.run_id != RUN_A));
    }

    fn waiting(id: &str, previous_claims: usize) -> Waiting {
        Waiting {
            id: id.to_string(),
            previous_claims,
            pointer: format!("[CONTEXTSTREAM LIVE NOTICE] something waits (delivery_id={id})."),
        }
    }

    #[test]
    fn a_delivery_is_pointed_at_once_per_offer_and_not_after_the_tool_showed_it() {
        let mut entry = MidRunSessionState::default();
        queue_delivery_pointers(&mut entry, vec![waiting(DELIVERY_A, 0), waiting(RUN_B, 0)]);
        assert_eq!(
            entry.pending,
            [waiting(DELIVERY_A, 0).pointer, waiting(RUN_B, 0).pointer]
        );
        // Still waiting at the next poll: not said again.
        let before = entry.pending.clone();
        queue_delivery_pointers(&mut entry, vec![waiting(DELIVERY_A, 0)]);
        assert_eq!(entry.pending, before);
        // The agent read one of them with `progress`: its pointer is taken back.
        entry.pending.push("unrelated notice".into());
        apply_progress_finding(
            &mut entry,
            ProgressFinding {
                reported: None,
                ended: false,
                shown: vec![DELIVERY_A.to_string()],
            },
        );
        assert_eq!(
            entry.pending,
            [waiting(RUN_B, 0).pointer, "unrelated notice".to_string()]
        );
        // Its claim ran out and the API offers it again: pointed at once more.
        entry.pending.clear();
        queue_delivery_pointers(&mut entry, vec![waiting(DELIVERY_A, 1)]);
        assert_eq!(entry.pending.len(), 1);
        queue_delivery_pointers(&mut entry, vec![waiting(DELIVERY_A, 1)]);
        assert_eq!(entry.pending.len(), 1);

        // A read that crossed the tool's own claim: the tool showed it first.
        let mut entry = MidRunSessionState::default();
        apply_progress_finding(
            &mut entry,
            ProgressFinding {
                reported: None,
                ended: false,
                shown: vec![DELIVERY_A.to_string()],
            },
        );
        queue_delivery_pointers(&mut entry, vec![waiting(DELIVERY_A, 0)]);
        assert!(entry.pending.is_empty());
    }

    #[test]
    fn a_state_that_never_heard_of_deliveries_reads_and_writes_as_before() {
        let old = r#"{"last_poll_unix_ms":5,"pending":["x"],"updated_at":"t"}"#;
        let entry: MidRunSessionState = serde_json::from_str(old).unwrap();
        assert!(entry.reported_runs.is_empty());
        assert!(entry.noticed_deliveries.is_empty());
        assert_eq!(entry.deliveries_not_there_until_unix_ms, 0);
        let written = serde_json::to_string(&entry).unwrap();
        for field in [
            "reported_runs",
            "noticed_deliveries",
            "deliveries_not_there",
        ] {
            assert!(!written.contains(field), "{written}");
        }
    }

    /// Run `body` with `HOME` (where session state lives) in a fresh folder.
    fn with_temp_home(body: impl FnOnce()) {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("temp home");
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        body();
        match previous {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
    }

    /// The prompt hook plans its standing text, prints it, and only then
    /// records it: a plan whose answer was never printed leaves the next
    /// prompt with the whole text, and a record over a window a session
    /// start replaced in the meantime is not made.
    #[test]
    fn standing_text_counts_as_shown_only_once_its_record_is_made() {
        with_temp_home(|| {
            let input = serde_json::json!({"session_id": "planned-session"});
            let text = "[CONTEXTSTREAM] Standing line one\n[PREFERENCE] Use tabs".to_string();
            let wait = Duration::from_millis(200);

            let (first, record) = plan_prompt_standing_text(&input, "/repo", text.clone());
            assert_eq!(first, text);
            let record = record.expect("a session's text has a record");
            // Never printed: nothing recorded, the next prompt gets it all.
            let (again, _) = plan_prompt_standing_text(&input, "/repo", text.clone());
            assert_eq!(again, text, "a plan alone counted the text as shown");

            assert!(record.make(Some(wait)));
            let (after, _) = plan_prompt_standing_text(&input, "/repo", text.clone());
            assert!(
                after.contains("Standing guidance (2 lines) was shown"),
                "{after}"
            );

            // A session start replaces the window between a plan and its
            // record: the record is not made over it.
            let (_, late) = plan_prompt_standing_text(&input, "/repo", text.clone());
            assert!(restart_prompt_standing_window(&input, "/repo", ""));
            assert!(!late.expect("a record").make(Some(wait)));
            let (fresh, _) = plan_prompt_standing_text(&input, "/repo", text.clone());
            assert_eq!(fresh, text);
        });
    }

    #[test]
    fn a_once_per_session_reminder_is_claimed_once_per_session_and_token() {
        with_temp_home(|| {
            let input = serde_json::json!({"session_id": "once-session-a"});
            let token = "post-tool-nudge:entity:ticket";
            assert!(claim_once_per_session(&input, "/repo", token));
            assert!(!claim_once_per_session(&input, "/repo", token));
            assert!(claim_once_per_session(
                &input,
                "/repo",
                "post-tool-nudge:entity:other"
            ));
            // Another session has its own record.
            let other = serde_json::json!({"session_id": "once-session-b"});
            assert!(claim_once_per_session(&other, "/repo", token));
        });
    }

    /// A hook that prints later gets the claim to make once it has printed
    /// the reminder; until it is made the reminder is still unclaimed. A
    /// session whose state cannot be written is not shown the reminder (it
    /// would come back with every call), as the released claim did.
    #[test]
    fn a_once_per_session_claim_is_made_only_by_its_record() {
        with_temp_home(|| {
            let input = serde_json::json!({"session_id": "once-later"});
            let token = "pre-tool-nudge:skill:share";
            let claim = once_per_session_claim(&input, "/repo", token).expect("unclaimed");
            assert!(once_per_session_claim(&input, "/repo", token).is_some());
            claim();
            assert!(once_per_session_claim(&input, "/repo", token).is_none());

            let state = dirs::home_dir().unwrap().join(".contextstream");
            std::fs::remove_dir_all(&state).unwrap();
            std::fs::write(&state, "not a folder").unwrap();
            assert!(once_per_session_claim(&input, "/repo", token).is_none());
        });
    }

    #[test]
    fn once_per_session_tokens_are_bounded_and_survive_older_state_files() {
        let mut entry = MidRunSessionState::default();
        for n in 0..(MAX_SHOWN_ONCE + 5) {
            assert!(claim_once(&mut entry, &format!("token-{n}")));
        }
        assert_eq!(entry.shown_once.len(), MAX_SHOWN_ONCE);
        assert!(!claim_once(
            &mut entry,
            &format!("token-{}", MAX_SHOWN_ONCE + 4)
        ));

        let old = r#"{"last_poll_unix_ms":5,"updated_at":"t"}"#;
        let entry: MidRunSessionState = serde_json::from_str(old).unwrap();
        assert!(entry.shown_once.is_empty());
        assert!(!serde_json::to_string(&entry)
            .unwrap()
            .contains("shown_once"));
    }

    #[test]
    fn what_the_session_saved_itself_is_not_played_back_as_news() {
        let mut state = MidRunSessionState::default();
        let baseline = "[PREFERENCE] Prefer concise diffs\n[LESSONS_WARNING] Old lesson";
        assert!(filter_and_record_polled_context(&mut state, baseline, true)
            .0
            .is_none());

        remember_self_authored_title(&mut state, "Prefer X");
        remember_self_authored_title(&mut state, "Check  the LOCK first");
        let echo = "[PREFERENCE] Prefer concise diffs\n[PREFERENCE] Prefer X: use X over Y\n[LESSONS_WARNING] Check the lock first — before writing";
        let (msg, _) = filter_and_record_polled_context(&mut state, echo, true);
        assert!(msg.is_none(), "own saves are not news: {msg:?}");
        assert!(state
            .seen_preference_lines
            .iter()
            .any(|line| line.contains("Prefer X")));

        let (msg, _) = filter_and_record_polled_context(
            &mut state,
            "[PREFERENCE] Prefer X: use X over Y\n[PREFERENCE] Prefer small commits",
            true,
        );
        let msg = msg.expect("an unrelated new preference still emits");
        assert!(msg.contains("Prefer small commits"));
        assert!(!msg.contains("Prefer X"));
    }

    #[test]
    fn self_authored_titles_are_bounded_and_skip_ones_too_short_to_match() {
        let mut state = MidRunSessionState::default();
        remember_self_authored_title(&mut state, "  X ");
        assert!(state.self_authored_titles.is_empty());
        for n in 0..(MAX_SELF_AUTHORED_TITLES + 3) {
            remember_self_authored_title(&mut state, &format!("Saved title {n}"));
        }
        assert_eq!(state.self_authored_titles.len(), MAX_SELF_AUTHORED_TITLES);
        assert_eq!(state.self_authored_titles[0], "saved title 3");

        let old = r#"{"last_poll_unix_ms":5,"updated_at":"t"}"#;
        let entry: MidRunSessionState = serde_json::from_str(old).unwrap();
        assert!(entry.self_authored_titles.is_empty());
        assert!(!serde_json::to_string(&entry)
            .unwrap()
            .contains("self_authored_titles"));
    }

    #[test]
    fn a_recorded_title_reaches_the_session_state_the_poll_reads() {
        with_temp_home(|| {
            let input = serde_json::json!({"session_id": "self-authored-session"});
            record_self_authored_title(&input, "/repo", "Prefer X");
            let key = session_state_key(&input, "/repo");
            let entry = read_session_entry_fast(&key).expect("state written");
            assert_eq!(entry.self_authored_titles, vec!["prefer x".to_string()]);
        });
    }

    /// Seeding waits a bounded time for the session's state and gives up: a
    /// lock another process holds never delays the hook past that wait, and
    /// nothing is then marked as delivered.
    #[test]
    fn startup_delivers_standing_rules_when_seed_lock_is_busy() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.json");
        let holder = path.clone();
        let (locked, is_locked) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        // The holder keeps the lock until told, or for a minute, which only
        // ends a seed that waited for it: that seed then takes the minute, and
        // the bound, far below it, tells it from one that gave up after its
        // 100 ms, however busy the host.
        let thread = std::thread::spawn(move || {
            with_locked_json(&holder, |_: &mut MidRunSessionState| {
                locked.send(()).unwrap();
                let _ = released.recv_timeout(Duration::from_secs(60));
            });
        });
        is_locked.recv().unwrap();
        let started = std::time::Instant::now();
        let seeded = seed_standing_window_at(
            &path,
            "[PREFERENCE] style: plain",
            Duration::from_millis(100),
        );
        assert!(!seeded, "nothing is recorded while the state is locked");
        assert!(started.elapsed() < Duration::from_secs(30));
        release.send(()).unwrap();
        thread.join().unwrap();
        // Nothing was marked: the next prompt is delivered in full.
        let mut entry: MidRunSessionState =
            serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|_| b"{}".to_vec()))
                .unwrap();
        assert!(entry.standing_line_hashes.is_empty());
        let text = "[PREFERENCE] style: plain";
        assert_eq!(
            filter_standing_text(
                &mut entry,
                text,
                1_000,
                StandingRepeat {
                    standing_ms: 600_000,
                    notice_ms: 1_800_000
                }
            ),
            text
        );
        // With the lock free the same call records the line, and the first
        // prompt leaves it out without a count.
        assert!(seed_standing_window_at(
            &path,
            text,
            Duration::from_millis(100)
        ));
        let mut entry: MidRunSessionState =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let now = entry.standing_window_started_unix_ms + 1;
        assert_eq!(
            filter_standing_text(
                &mut entry,
                text,
                now,
                StandingRepeat {
                    standing_ms: 600_000,
                    notice_ms: 1_800_000
                }
            ),
            ""
        );
    }

    #[test]
    fn poll_request_body_is_non_destructive_and_carries_device_and_title_metadata() {
        let input = serde_json::json!({
            "session_id": "host-sess-1",
            "tool_name": "Edit",
            "cwd": "/repo/mcp-server"
        });
        let resolved = ResolvedHookScope {
            config: ApiConfig {
                api_url: "https://api.example.com".into(),
                api_key: "key".into(),
                workspace_id: Some("11111111-1111-4111-8111-111111111111".into()),
                project_id: None,
            },
            effective_folder_path: "/repo/mcp-server".into(),
            host_session_id: Some("host-sess-1".into()),
            coordination_session_id: Some("api-sess-1".into()),
            agent_name: Some("lead-architect".into()),
            agent_title: Some("Lead Architect".into()),
        };
        let body = poll_request_body(
            &input,
            "/repo/mcp-server",
            "0123456789abcdef0123456789abcdef",
            "claude",
            &resolved,
            false,
            Some("42"),
        );
        assert_eq!(body["consume_notices"], false);
        assert_eq!(body["coordination_session_id"], "api-sess-1");
        assert_eq!(body["agent_title"], "Lead Architect");
        assert_eq!(body["agent_role"], "architect");
        assert_eq!(body["role"], "architect");
        assert_eq!(
            json_cursor_string(&serde_json::json!(1234567)).as_deref(),
            Some("1234567")
        );
        assert_eq!(
            json_cursor_string(&serde_json::json!(" 99 ")).as_deref(),
            Some("99")
        );
        assert_eq!(body["transport"], "hook");
        assert_eq!(body["harness"], "claude");
        assert_eq!(body["repo_name"], "mcp-server");
        assert_eq!(body["tool_name"], "Edit");
        assert_eq!(body["after"], "42");
        assert!(body.get("device_os").and_then(Value::as_str).is_some());
    }

    #[test]
    fn two_phase_notice_to_show_lends_and_confirms_delivered_without_auto_ack() {
        with_temp_home(|| {
            let input = serde_json::json!({"session_id": "two-phase-sess"});
            let cwd = "/repo/two-phase";
            let key = session_state_key(&input, cwd);
            let notice_id = "88888888-8888-4888-8888-888888888888";
            let notice_text = format!(
                "[COORDINATION] Update API — ack via coordination(action=\"ack\", notice_id=\"{notice_id}\")"
            );
            let _ = update_session_entry(&key, |entry| {
                entry.last_poll_unix_ms = now_unix_ms();
                entry.pending.push(notice_text.clone());
            });

            // Phase 1: lend to hook (notice is held in `lent`, not lost if hook dies).
            let lent = notice_to_show(&input, cwd, "claude").expect("lent notice");
            assert!(lent.text.contains(notice_id));
            let mid = read_session_entry_fast(&key).expect("state");
            assert!(mid.pending.is_empty());
            assert_eq!(mid.lent.len(), 1);
            assert!(mid.pending_delivered_confirm.is_empty());

            // Simulate hook dying before printing (expired timestamp -> reclaimed).
            let _ = update_session_entry(&key, |entry| {
                entry.lent[0].at_unix_ms = 0;
            });
            let reclaimed = notice_to_show(&input, cwd, "claude").expect("reclaimed");
            assert!(reclaimed.text.contains(notice_id));

            // Phase 2: confirm after stdout write -> clears `lent` & queues `delivered` confirm.
            reclaimed.confirm_printed(&input, cwd, "claude");
            let after = read_session_entry_fast(&key).expect("state");
            assert!(after.lent.is_empty());
            assert!(after
                .pending_delivered_confirm
                .contains(&notice_id.to_string()));
        });
    }

    /// The session's notices are its main agent's. A subagent's tool call took
    /// them, whoever it was that ran next, and the agent they were sent to
    /// never read them.
    #[test]
    fn a_subagent_leaves_the_sessions_notices_to_its_main_agent() {
        with_temp_home(|| {
            let cwd = "/repo/subagents";
            let main = serde_json::json!({"session_id": "with-subagents"});
            let sub = |id: &str| serde_json::json!({"session_id": "with-subagents", "agent_id": id, "agent_type": "Explore"});
            let key = session_state_key(&main, cwd);
            assert_eq!(key, session_state_key(&sub("sub-1"), cwd));
            let (info, blocking) = (
                "22222222-2222-4222-8222-222222222222",
                "33333333-3333-4333-8333-333333333333",
            );
            let (run_of_main, run_of_sub) = (
                "44444444-4444-4444-8444-444444444444",
                "55555555-5555-4555-8555-555555555555",
            );
            let pointer = |run: &str| {
                format!("[CONTEXTSTREAM LIVE NOTICE] A person sent this run a message (delivery_id=d). Read it now with progress(action=\"get\", run_id=\"{run}\"): it comes with how to confirm it.")
            };
            let _ = update_session_entry(&key, |entry| {
                entry.last_poll_unix_ms = now_unix_ms();
                queue_polled_context(
                    entry,
                    &format!(
                        "[COORDINATION] (info) from Engineering/shop: The cart was renamed. — ack via coordination(action=\"ack\", notice_id=\"{info}\")\n[COORDINATION] (blocking) from Engineering/shop: Stop editing the checkout. — ack via coordination(action=\"ack\", notice_id=\"{blocking}\")"
                    ),
                    false,
                );
                entry.pending.push(pointer(run_of_main));
                entry.pending.push(pointer(run_of_sub));
                entry.reported_runs = vec![
                    ReportedRun {
                        run_id: run_of_main.into(),
                        ..Default::default()
                    },
                    ReportedRun {
                        run_id: run_of_sub.into(),
                        reported_by: Some("sub-1".into()),
                        ..Default::default()
                    },
                ];
            });

            // Its own run's message, and a copy of what stops the work.
            let shown = notice_to_show(&sub("sub-1"), cwd, "claude").expect("for sub-1");
            assert!(shown.text.contains(run_of_sub), "{}", shown.text);
            assert!(shown.text.contains("Stop editing the checkout"));
            assert!(shown.text.contains("For the agent that started you"));
            assert!(!shown.text.contains("The cart was renamed"));
            assert!(!shown.text.contains(run_of_main));
            shown.confirm_printed(&sub("sub-1"), cwd, "claude");
            assert!(notice_to_show(&sub("sub-1"), cwd, "claude").is_none());

            // Each subagent is shown the copy once, and only that.
            let other = notice_to_show(&sub("sub-2"), cwd, "claude").expect("for sub-2");
            assert!(other.text.contains("Stop editing the checkout"));
            assert!(!other.text.contains("run_id="));
            other.confirm_printed(&sub("sub-2"), cwd, "claude");
            assert!(notice_to_show(&sub("sub-2"), cwd, "claude").is_none());

            // Nothing of it counts as delivered, and all the rest still waits.
            let state = read_session_entry_fast(&key).expect("state");
            assert!(state.pending_delivered_confirm.is_empty());
            assert!(state.lent.is_empty());
            let read = notice_to_show(&main, cwd, "claude").expect("for the main agent");
            for text in [
                "The cart was renamed",
                "Stop editing the checkout",
                run_of_main,
            ] {
                assert!(read.text.contains(text), "{text} in {}", read.text);
            }
            assert!(!read.text.contains(run_of_sub));
            assert!(!read.text.contains("For the agent that started you"));
            read.confirm_printed(&main, cwd, "claude");
            let state = read_session_entry_fast(&key).expect("state");
            assert_eq!(state.pending_delivered_confirm, [info, blocking]);
            assert!(notice_to_show(&main, cwd, "claude").is_none());
        });
    }

    /// A notice a subagent took and never printed comes back, as any does.
    #[test]
    fn a_subagent_that_printed_nothing_leaves_its_own_runs_message_too() {
        with_temp_home(|| {
            let cwd = "/repo/subagents";
            let sub = serde_json::json!({"session_id": "unprinted", "agent_id": "sub-1"});
            let key = session_state_key(&sub, cwd);
            let run = "55555555-5555-4555-8555-555555555555";
            let _ = update_session_entry(&key, |entry| {
                entry.last_poll_unix_ms = now_unix_ms();
                entry
                    .pending
                    .push(format!("[CONTEXTSTREAM LIVE NOTICE] run_id=\"{run}\""));
                entry.reported_runs = vec![ReportedRun {
                    run_id: run.into(),
                    reported_by: Some("sub-1".into()),
                    ..Default::default()
                }];
            });
            assert!(notice_to_show(&sub, cwd, "claude").is_some());
            assert!(notice_to_show(&sub, cwd, "claude").is_none());
            let _ = update_session_entry(&key, |entry| entry.lent[0].at_unix_ms = 0);
            assert!(notice_to_show(&sub, cwd, "claude").is_some());
        });
    }

    /// The API counts what `context` showed as delivered to the session. When
    /// a subagent made the call, the main agent has not read it.
    #[test]
    fn what_context_showed_a_subagent_waits_for_the_main_agent() {
        with_temp_home(|| {
            let cwd = "/repo/subagents";
            let main = serde_json::json!({"session_id": "context-in-a-subagent"});
            let sub =
                serde_json::json!({"session_id": "context-in-a-subagent", "agent_id": "sub-1"});
            let key = session_state_key(&main, cwd);
            let notice = |id: &str| {
                format!("[COORDINATION] (info) from Engineering/shop: News {id}. — ack via coordination(action=\"ack\", notice_id=\"{id}\")")
            };
            let answer = |id: &str| serde_json::json!({"content": [{"type": "text", "text": format!("[CONTEXTSTREAM] ok\n{}", notice(id))}]});
            let (first, second, third) = (
                "66666666-6666-4666-8666-666666666666",
                "77777777-7777-4777-8777-777777777777",
                "88888888-8888-4888-8888-888888888888",
            );
            let _ = update_session_entry(&key, |entry| {
                entry.last_poll_unix_ms = now_unix_ms();
                entry.baselined_static = true;
            });

            // What another tool's answer quotes to a subagent is no notice.
            record_tool_result_delivery(&sub, cwd, "memory", &answer(first));
            assert!(notice_to_show(&main, cwd, "claude").is_none());

            record_tool_result_delivery(&sub, cwd, "context", &answer(second));
            // The next poll returns it once more: it still waits once.
            let _ = update_session_entry(&key, |entry| {
                queue_polled_context(entry, &notice(second), false)
            });
            let read = notice_to_show(&main, cwd, "claude").expect("for the main agent");
            assert_eq!(read.text.matches(&format!("News {second}")).count(), 1);
            read.confirm_printed(&main, cwd, "claude");

            // The main agent read its own call's answer: nothing waits.
            record_tool_result_delivery(&main, cwd, "context", &answer(third));
            let _ = update_session_entry(&key, |entry| {
                queue_polled_context(entry, &notice(third), false)
            });
            assert!(notice_to_show(&main, cwd, "claude").is_none());
        });
    }

    /// `init` gives the session its id: the API hears at once whose it is,
    /// and again after a compaction, which gives it another.
    #[test]
    fn a_session_says_both_its_ids_as_soon_as_init_gives_it_one() {
        with_temp_home(|| {
            let cwd = "/repo/named";
            let input = serde_json::json!({"session_id": "client-id"});
            let key = session_state_key(&input, cwd);
            let state = || read_session_entry_fast(&key).expect("state");
            let polled_at = |at: u64| {
                let _ = update_session_entry(&key, |entry| entry.last_poll_unix_ms = at);
            };
            session_was_named(&input, cwd, "api-1");
            assert_eq!(state().api_session_id.as_deref(), Some("api-1"));
            assert!(state().last_poll_unix_ms > 0 && state().checked_in_summary);
            // The same id again asks nothing.
            polled_at(7);
            session_was_named(&input, cwd, "api-1");
            assert_eq!(state().last_poll_unix_ms, 7);
            // Another one asks at once, however lately the last poll was.
            polled_at(now_unix_ms() - 1_000);
            let before = state().last_poll_unix_ms;
            session_was_named(&input, cwd, "api-2");
            assert_eq!(state().api_session_id.as_deref(), Some("api-2"));
            assert!(state().last_poll_unix_ms > before);
            // `context` may go on under the first one, and a caller may pass
            // the client's own: the API knows both.
            polled_at(9);
            session_was_named(&input, cwd, "api-1");
            session_was_named(&input, cwd, "client-id");
            assert_eq!(state().last_poll_unix_ms, 9);
            assert_eq!(state().told_session_ids, ["api-1", "api-2"]);
        });
    }

    /// The poll after `context` says the id that call worked under. The one
    /// recorded for the session, which a resume asks for, may be another.
    #[test]
    fn a_poll_names_the_session_it_was_started_for() {
        with_temp_home(|| {
            let cwd = "/repo/named";
            let mut input = serde_json::json!({"session_id": "client-id"});
            super::super::durable_capture::record_session_scope(
                "client-id",
                cwd,
                Uuid::from_u128(1),
                None,
                Some("from-init"),
            );
            let named = |input: &Value| resolve_hook_scope(input, cwd).coordination_session_id;
            assert_eq!(named(&input).as_deref(), Some("from-init"));
            input[NAMED_SESSION_KEY] = Value::String("from-context".into());
            assert_eq!(named(&input).as_deref(), Some("from-context"));
            assert!(
                POLL_JOB_INPUT_KEYS.contains(&NAMED_SESSION_KEY),
                "the poll's own process is told it"
            );
            input[NAMED_SESSION_KEY] = Value::String("no plain token".into());
            assert_eq!(named(&input).as_deref(), Some("from-init"));
        });
    }

    /// The prompt hook and `context` print what the API has for the session,
    /// and so does the next poll: what the agent has read of it came again
    /// with its next tool call.
    #[test]
    fn a_notice_the_agent_has_read_does_not_come_again() {
        with_temp_home(|| {
            let cwd = "/repo/read";
            let input = serde_json::json!({"session_id": "reads-once"});
            let key = session_state_key(&input, cwd);
            let (first, second, third) = (
                "11111111-1111-4111-8111-111111111111",
                "22222222-2222-4222-8222-222222222222",
                "33333333-3333-4333-8333-333333333333",
            );
            let notice = |id: &str| {
                format!("[COORDINATION] (info) from Engineering/shop: News {id}. — ack via coordination(action=\"ack\", notice_id=\"{id}\")")
            };
            let state = || read_session_entry_fast(&key).expect("state");
            let _ = update_session_entry(&key, |entry| {
                entry.last_poll_unix_ms = now_unix_ms();
                entry.baselined_static = true;
                queue_polled_context(entry, &notice(first), false);
                queue_polled_context(
                    entry,
                    &format!("{}\n{}", notice(second), notice(third)),
                    false,
                );
            });
            assert_eq!(state().pending.len(), 2);

            // The prompt hook printed the first and the second.
            record_prompt_delivery(
                &input,
                cwd,
                &format!("[CONTEXTSTREAM] ok\n{}\n{}", notice(first), notice(second)),
                None,
            );
            assert_eq!(state().pending.len(), 1);
            let lent = notice_to_show(&input, cwd, "claude").expect("the third");
            assert!(lent.text.contains(third), "{}", lent.text);
            for read in [first, second] {
                assert!(!lent.text.contains(read), "{}", lent.text);
            }

            // Its hook ended without printing it, and `context` showed it.
            let answer = serde_json::json!({"content": [{"type": "text", "text": notice(third)}]});
            record_tool_result_delivery(&input, cwd, "context", &answer);
            assert!(state().lent.is_empty());
            let _ = update_session_entry(&key, |entry| {
                queue_polled_context(entry, &notice(third), false)
            });
            assert!(notice_to_show(&input, cwd, "claude").is_none());
        });
    }

    /// What a run is asked, and a notice that wasn't shown, stay.
    #[test]
    fn only_what_was_shown_goes_out_of_a_waiting_notice() {
        let line = |id: &str| {
            format!("[COORDINATION] News {id}. — ack via coordination(action=\"ack\", notice_id=\"{id}\")")
        };
        let (read, unread) = (
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
        );
        let shown = [read.to_string()];
        let both = format!(
            "[CONTEXTSTREAM LIVE NOTICE]\n{}\n{}",
            line(read),
            line(unread)
        );
        let left = without_shown(&both, &shown).expect("the unread one");
        assert!(left.contains(unread) && !left.contains(read), "{left}");
        assert!(left.starts_with("[CONTEXTSTREAM LIVE NOTICE]"), "{left}");
        assert_eq!(
            without_shown(
                &format!("[CONTEXTSTREAM LIVE NOTICE]\n{}", line(read)),
                &shown
            ),
            None
        );
        let for_a_run = "[CONTEXTSTREAM LIVE NOTICE] A person sent this run a message.";
        assert_eq!(without_shown(for_a_run, &shown).as_deref(), Some(for_a_run));
        // A rule has no id: it is known by its own line.
        let rule = "[PREFERENCE] Answer in short sentences";
        let by_line = [block_token(rule)];
        assert_eq!(without_shown(rule, &by_line), None);
        assert_eq!(without_shown(rule, &shown).as_deref(), Some(rule));
    }

    /// A poll of a hook is what tells the API that the session is at work.
    /// It waited its turn whenever the watcher had just asked, and a session
    /// at work looked quiet.
    #[test]
    fn the_watcher_never_puts_off_a_poll_of_the_sessions_hooks() {
        let now = 1_000_000_000_000u64;
        let asked = |by_a_hook: u64, by_the_watcher: u64| MidRunSessionState {
            last_poll_unix_ms: now - by_a_hook * 1_000,
            last_catch_up_unix_ms: now - by_the_watcher * 1_000,
            ..Default::default()
        };
        assert!(poll_is_due(&asked(40, 1), now, 35_000));
        assert!(!catch_up_is_due(&asked(40, 1), now, 35_000));
        // The watcher asks for nobody whose hooks have just asked.
        assert!(!catch_up_is_due(&asked(1, 90), now, 35_000));
        assert!(catch_up_is_due(&asked(40, 45), now, 35_000));
    }

    /// The watcher's own write kept the state's file young, so it asked for
    /// a closed session for as long as the machine was on.
    #[test]
    fn the_watcher_leaves_a_session_whose_hooks_stopped() {
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let now = 1_000_000_000_000u64;
        let since = |n: u64| MidRunSessionState {
            last_hook_unix_ms: now - n * 60_000,
            ..Default::default()
        };
        assert!(watcher_asks_for(&since(14), Some(minutes(0)), now));
        assert!(!watcher_asks_for(&since(16), Some(minutes(0)), now));
        // A state an earlier version wrote: by the file, once.
        let unknown = MidRunSessionState::default();
        assert!(watcher_asks_for(&unknown, Some(minutes(14)), now));
        assert!(!watcher_asks_for(&unknown, Some(minutes(16)), now));
        assert!(!watcher_asks_for(&unknown, None, now));

        with_temp_home(|| {
            let key = "0123456789abcdef".repeat(4);
            let key = key.as_str();
            let _ = write_session_entry(Writer::Watcher, key, None, |_| ());
            let started = read_session_entry_fast(key)
                .expect("state")
                .last_hook_unix_ms;
            assert!(started > 0, "an unknown time starts with the first write");
            let _ = write_session_entry(Writer::Session, key, None, |_| ());
            let _ = update_session_entry(key, |_| ());
            std::thread::sleep(Duration::from_millis(5));
            let by_a_hook = read_session_entry_fast(key)
                .expect("state")
                .last_hook_unix_ms;
            let _ = write_session_entry(Writer::Watcher, key, None, |entry| {
                entry.last_poll_unix_ms = 1
            });
            let after = read_session_entry_fast(key).expect("state");
            assert_eq!(after.last_poll_unix_ms, 1);
            assert_eq!(after.last_hook_unix_ms, by_a_hook);
        });
    }

    /// What the watcher asks for a session says that it is the watcher's, and
    /// a session whose hooks stopped is asked for no more.
    #[test]
    fn the_watcher_says_who_it_is_and_asks_for_open_sessions_only() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sent, bodies) = std::sync::mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let mut buffer = [0u8; 8192];
                while let Ok(read) = stream.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    let Some((_, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let Ok(body) = serde_json::from_str::<Value>(body) else {
                        continue;
                    };
                    let _ = sent.send(body);
                    let answer = r#"{"data": {"context": "[CONTEXTSTREAM] ok"}}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    break;
                }
            }
        });
        with_temp_home(|| {
            let names = [
                "CONTEXTSTREAM_API_URL",
                "CONTEXTSTREAM_API_KEY",
                "CONTEXTSTREAM_WORKSPACE_ID",
            ];
            let before: Vec<_> = names.iter().map(std::env::var_os).collect();
            std::env::set_var(names[0], &url);
            std::env::set_var(names[1], "loopback-test-key");
            std::env::set_var(names[2], "11111111-1111-4111-8111-111111111111");

            let cwd = tempfile::tempdir().expect("a folder");
            let cwd = cwd.path().to_str().unwrap();
            let session = |id: &str, last_hook: u64| {
                let input = serde_json::json!({"session_id": id});
                let key = session_state_key(&input, cwd);
                let _ = write_session_entry(Writer::Watcher, &key, None, |entry| {
                    entry.host_session_id = Some(id.to_string());
                    entry.cwd = Some(cwd.to_string());
                    entry.last_hook_unix_ms = last_hook;
                });
                key
            };
            let now = now_unix_ms();
            let open = session("open", now - 60_000);
            let closed = session("closed", now - 20 * 60_000);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(poll_active_sessions_for_watch());

            for (name, value) in names.iter().zip(before) {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
            let asked: Vec<Value> = bodies.try_iter().collect();
            assert_eq!(asked.len(), 1, "{asked:?}");
            assert_eq!(asked[0]["session_id"], "open");
            assert_eq!(asked[0]["hook_type"], "mid_run_poll");
            assert_eq!(asked[0]["catch_up"], true);
            let state = |key: &str| read_session_entry_fast(key).expect("state");
            assert!(state(&open).last_catch_up_unix_ms >= now);
            assert_eq!(state(&open).last_poll_unix_ms, 0, "no hook of it asked");
            assert_eq!(state(&open).last_hook_unix_ms, now - 60_000);
            assert_eq!(state(&closed).last_catch_up_unix_ms, 0);
        });
    }

    /// Off for transcripts is off for the title the API makes of a request.
    #[test]
    fn the_first_poll_says_that_transcripts_are_off() {
        let resolved = ResolvedHookScope {
            config: ApiConfig {
                api_url: "https://api.example.com".into(),
                api_key: "key".into(),
                workspace_id: None,
                project_id: None,
            },
            effective_folder_path: "/repo".into(),
            host_session_id: Some("client-id".into()),
            coordination_session_id: None,
            agent_name: None,
            agent_title: None,
        };
        let key = "0123456789abcdef0123456789abcdef";
        let body = |input: Value, first: bool| {
            poll_request_body(&input, "/repo", key, "claude", &resolved, first, None)
        };
        let off = body(
            serde_json::json!({"prompt": "Rename the cart", "transcripts_enabled": false}),
            true,
        );
        assert_eq!(off["task_summary"], "Rename the cart");
        assert_eq!(off["transcripts_off"], true);
        let on = body(
            serde_json::json!({"prompt": "Rename the cart", "transcripts_enabled": true}),
            true,
        );
        assert!(on.get("transcripts_off").is_none());
        // Without the request there is nothing to say.
        let later = body(
            serde_json::json!({"prompt": "Rename the cart", "transcripts_enabled": false}),
            false,
        );
        assert!(later.get("task_summary").is_none() && later.get("transcripts_off").is_none());
    }

    #[test]
    fn hooks_deliver_notices_for_session_isolates_sessions_in_same_repo() {
        with_temp_home(|| {
            let cwd = "/repo/shared-dir";
            let sess_a = serde_json::json!({"session_id": "session-alpha"});
            let key_a = session_state_key(&sess_a, cwd);
            let _ = update_session_entry(&key_a, |entry| {
                entry.cwd = Some(cwd.to_string());
                entry.host_session_id = Some("session-alpha".into());
                entry.api_session_id = Some("api-alpha".into());
                entry.last_poll_unix_ms = now_unix_ms();
            });
            let window = Duration::from_secs(60);
            let cwd_path = Path::new(cwd);
            assert!(hooks_deliver_notices_for_session(
                cwd_path,
                Some("session-alpha"),
                window
            ));
            assert!(hooks_deliver_notices_for_session(
                cwd_path,
                Some("api-alpha"),
                window
            ));
            assert!(
                !hooks_deliver_notices_for_session(cwd_path, Some("session-beta"), window),
                "Session A hooks in /repo must not silence Session B in /repo"
            );
            assert!(hooks_deliver_notices_for_session(cwd_path, None, window));

            // The session went on in another folder than its server's.
            let elsewhere = Path::new("/repo/another-dir");
            for own in ["session-alpha", "api-alpha"] {
                assert!(hooks_deliver_notices_for_session(
                    elsewhere,
                    Some(own),
                    window
                ));
            }
            for other in [Some("session-beta"), None] {
                assert!(!hooks_deliver_notices_for_session(elsewhere, other, window));
            }
        });
    }
}
