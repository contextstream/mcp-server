//! Coordinated, race-safe session transcript capture for lifecycle hooks
//! (`UserPromptSubmit` and `Stop`).
//!
//! Each user prompt and assistant reply is prepared verbatim (trimmed,
//! secret-scrubbed, capped at 16 KiB on a UTF-8 boundary, never enriched with
//! derived parenthetical context), durably enqueued under a fast per-session
//! file lock, and drained to `/api/v1/transcripts` in strict FIFO order under a
//! separate per-session drain lock.
//!
//! Keeping enqueue and drain separate guarantees:
//! - Concurrent `UserPromptSubmit` and `Stop` processes never race to create
//!   duplicate transcripts or drop each other's messages.
//! - Transient API errors and timeouts retry within the sender's budget, and any
//!   still-undelivered message stays queued with its error in local state
//!   so the next hook drains it in order before later turns.
//! - Idempotency keys deduplicate replayed events and retries without ever
//!   collapsing two distinct prompts that happen to share identical text or
//!   arrive in the same second.
//! - A conversation the API refuses to save for this account stays in the
//!   queue, and the person is told ([`Unsaved`]).

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::common::{
    extract_id, extract_items, host_session_key, prefix_within_bytes, scrub_credential_tokens,
    scrub_setup_secrets, TranscriptHookConfig,
};
use super::durable_capture::{
    plain_session_id, sha256_hex, state_dir, with_locked_json, with_locked_json_then,
};
use super::transcript_scan::{has_account_setup, read_from_end};

/// Maximum UTF-8 byte length kept for a transcript message appended from hooks.
pub(crate) const MAX_TRANSCRIPT_MESSAGE_BYTES: usize = 16 * 1024;
const TRUNCATION_SUFFIX: &str = "...";

/// Hook budgets: `UserPromptSubmit` has a 5 s Claude Code timeout; `Stop` has
/// a 15 s timeout. Each stays comfortably inside its ceiling even under retry.
pub(crate) const PROMPT_CAPTURE_BUDGET: Duration = Duration::from_millis(3_800);
pub(crate) const STOP_CAPTURE_BUDGET: Duration = Duration::from_millis(8_000);

const PER_REQUEST_TIMEOUT_CAP: Duration = Duration::from_secs(3);
/// The least time a request to the transcript API is given: with less left,
/// a message waits in its queue for the next hook.
pub(crate) const MIN_REQUEST_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_ATTEMPTS_PER_HOOK: u32 = 3;
const MAX_PERSISTENT_ATTEMPTS: u32 = 12;
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(120);
const STATE_LOCK_WAIT: Duration = Duration::from_millis(1_000);
const DRAIN_LOCK_WAIT_CAP: Duration = Duration::from_millis(3_200);
/// A try that ends this close to a send's time, when that time is the
/// prompt hook's own deadline, was cut by the hook: its request's timeout
/// was what was left of the hook's time.
const HOOK_CUT_SLACK: Duration = Duration::from_millis(20);

const MAX_PENDING_PER_SESSION: usize = 64;
const MAX_DELIVERED_KEYS_PER_SESSION: usize = 512;
const MAX_FAILURES_PER_SESSION: usize = 32;
const SESSION_STATE_MAX_AGE_HOURS: i64 = 24;
/// How long the person is not told again, in any session, that messages for
/// the same place are refused. Some have a workspace they may only read.
const TELL_AGAIN_AFTER: chrono::Duration = chrono::Duration::days(7);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionTranscriptState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_session_id: Option<String>,
    #[serde(default)]
    next_seq: u64,
    #[serde(default)]
    pending: Vec<PendingTranscriptMessage>,
    #[serde(default)]
    delivered_keys: Vec<String>,
    #[serde(default)]
    failures: Vec<RecordedFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<RefusedSaves>,
    #[serde(default)]
    updated_at: String,
}

/// The API refused this account the workspace or project the session's
/// messages are for ([`ApiAttemptError::Refused`]). The messages for it wait
/// in the queue: they are sent if the account is let in, and never to
/// another place. [`Unsaved`] says whether the person has yet to be told.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RefusedSaves {
    destination: String,
    /// The last refusal.
    at: DateTime<Utc>,
    /// Whether the session's messages go to another place since.
    #[serde(default)]
    moved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingTranscriptMessage {
    #[serde(default)]
    destination: String,
    seq: u64,
    idempotency_key: String,
    role: String,
    content: String,
    timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_name: Option<String>,
    /// The turn's file edits, by tool name only (see [`turn_file_edits`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Value>,
    #[serde(default)]
    attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedFailure {
    idempotency_key: String,
    role: String,
    attempts: u32,
    error: String,
    failed_at: String,
}

#[derive(Debug)]
enum ApiAttemptError {
    NotFound,
    Retryable(String),
    /// The API was not reached: no connection, a gateway without a server
    /// behind it, or a web page in the API's place. It says nothing about the
    /// message, which waits for as long as that lasts.
    Unreached(String),
    /// The API's own answer that this account may not save here: it is not in
    /// the workspace, may only read it, or the workspace or project is gone.
    /// Every message of the session would be answered the same.
    Refused(String),
    Permanent(String),
}

impl ApiAttemptError {
    fn message(&self) -> &str {
        match self {
            ApiAttemptError::NotFound => "HTTP 404 Not Found",
            ApiAttemptError::Retryable(msg)
            | ApiAttemptError::Unreached(msg)
            | ApiAttemptError::Refused(msg)
            | ApiAttemptError::Permanent(msg) => msg.as_str(),
        }
    }

    fn is_retryable(&self) -> bool {
        matches!(
            self,
            ApiAttemptError::Retryable(_) | ApiAttemptError::Unreached(_)
        )
    }
}

/// Whether `prompt` is a harness-generated task notification rather than words
/// typed by the user.
pub(crate) fn is_harness_notification(prompt: &str) -> bool {
    prompt.contains("<task-notification>")
        || prompt.contains("SYSTEM NOTIFICATION - NOT USER INPUT")
}

/// Extract the user's verbatim prompt from a `UserPromptSubmit` hook payload.
/// Never enriches or rewrites the text; skips blank inputs and harness
/// notifications.
pub(crate) fn extract_verbatim_user_prompt(input: &Value) -> Option<String> {
    let raw = input
        .get("prompt")
        .or_else(|| input.get("user_prompt"))
        .or_else(|| input.get("user_message"))
        .or_else(|| input.get("message"))
        .and_then(Value::as_str)?;
    if is_harness_notification(raw) {
        return None;
    }
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Scrub secrets and cap a transcript message (prompt or assistant reply) at
/// 16 KiB on a UTF-8 character boundary. Preserves `b41b705` behaviour.
pub(crate) fn prepare_transcript_message(text: &str, input: &Value) -> Option<String> {
    mask_message(text, input)
        .map(|text| cap_transcript_message(&text, MAX_TRANSCRIPT_MESSAGE_BYTES))
}

/// `text` as it may be stored: its credentials masked and, where the session
/// `input` names set an account up, its codes and phone numbers too. `None`
/// for blank text.
pub(crate) fn mask_message(text: &str, input: &Value) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let setup_flow = input
        .get("transcript_path")
        .or_else(|| input.get("transcriptPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .is_some_and(|path| has_account_setup(Path::new(path)));

    let scrubbed = if setup_flow {
        scrub_setup_secrets(trimmed)
    } else {
        scrub_credential_tokens(trimmed)
    };
    let scrubbed = scrubbed.trim();
    (!scrubbed.is_empty()).then(|| scrubbed.to_string())
}

/// Bound `text` to at most `max_bytes` UTF-8 bytes, cutting on a character
/// boundary and appending `...` when truncated.
pub(crate) fn cap_transcript_message(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= TRUNCATION_SUFFIX.len() {
        return prefix_within_bytes(text, max_bytes).to_string();
    }
    let prefix = prefix_within_bytes(text, max_bytes - TRUNCATION_SUFFIX.len());
    format!("{prefix}{TRUNCATION_SUFFIX}")
}

/// Session IDs to query for this conversation's transcript, preferring the
/// ContextStream API session ID recorded when `init` ran over the host's own
/// session ID.
pub(crate) fn candidate_session_ids(input: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(host_session) = host_session_key(input) {
        if let Some(api_session) = super::durable_capture::session_api_session_id(&host_session) {
            if api_session != "unknown" {
                ids.push(api_session);
            }
        }
        if host_session != "unknown" && !ids.iter().any(|existing| existing == &host_session) {
            ids.push(host_session);
        }
    }
    ids
}

/// Build an idempotency key that deduplicates replayed deliveries of the same
/// hook event and internal retries, while never collapsing two distinct
/// prompts (even identical short prompts like `"continue"` typed on separate
/// turns, or prompts submitted within the same second).
fn message_idempotency_key(input: &Value, role: &str, content: &str) -> String {
    let explicit_id = [
        "idempotency_key",
        "event_id",
        "hook_invocation_id",
        "message_id",
        "turn_id",
        "request_id",
    ]
    .iter()
    .find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    });

    let content_hash = sha256_hex(content.as_bytes());
    match explicit_id {
        Some(id) => format!("explicit:{role}:{id}:{content_hash}"),
        None => format!(
            "invoke:{role}:{}:{}",
            uuid::Uuid::new_v4(),
            &content_hash[..16]
        ),
    }
}

/// An append names only a transcript id. Keep cached ids and pending
/// messages local to the API, account and scope that produced them. Never
/// persist the key or include the local digest in an API request.
fn destination(config: &TranscriptHookConfig) -> String {
    let bytes = serde_json::to_vec(&(
        &config.api_url,
        &config.api_key,
        &config.workspace_id,
        &config.project_id,
    ))
    .expect("strings serialize as JSON");
    sha256_hex(&bytes)
}

fn session_state_path(host_session: &str) -> Option<PathBuf> {
    let dir = state_dir()?.join("transcript-hook-state");
    Some(dir.join(format!("{}.json", sha256_hex(host_session.as_bytes()))))
}

fn drain_lock_path(state_path: &Path) -> PathBuf {
    state_path.with_extension("drain.lock")
}

fn acquire_drain_lock(lock_path: &Path, wait: Duration) -> Option<File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    let deadline = Instant::now() + wait;
    while fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Some(lock)
}

fn prune_session_state(state: &mut SessionTranscriptState, now: DateTime<Utc>) {
    let stale = !state.updated_at.is_empty()
        && DateTime::parse_from_rfc3339(&state.updated_at).is_ok_and(|ts| {
            now.signed_duration_since(ts.with_timezone(&Utc))
                > chrono::Duration::hours(SESSION_STATE_MAX_AGE_HOURS)
        });
    if stale {
        *state = SessionTranscriptState::default();
    }
    if state.delivered_keys.len() > MAX_DELIVERED_KEYS_PER_SESSION {
        let excess = state.delivered_keys.len() - MAX_DELIVERED_KEYS_PER_SESSION;
        state.delivered_keys.drain(..excess);
    }
    if state.failures.len() > MAX_FAILURES_PER_SESSION {
        let excess = state.failures.len() - MAX_FAILURES_PER_SESSION;
        state.failures.drain(..excess);
    }
}

/// Put a message at the end of the queue at `state_path`, waiting for the
/// queue's lock at most `lock_wait` (`None`: as long as another process holds
/// it). Whether it was added: not when it was there already, or the lock was
/// not had.
#[allow(clippy::too_many_arguments)]
fn enqueue_message(
    state_path: &Path,
    destination: String,
    role: &str,
    content: String,
    idempotency_key: String,
    timestamp: String,
    client_name: Option<String>,
    tool_calls: Option<Value>,
    lock_wait: Option<Duration>,
) -> bool {
    let now = Utc::now();
    with_locked_json_then(
        state_path,
        lock_wait,
        |state: &mut SessionTranscriptState| {
            prune_session_state(state, now);
            // Under the queue's lock no writer is between its copy and its
            // rename: a copy an hour old was left by one that was ended.
            super::durable_capture::remove_leftover_copies(
                state_path,
                super::durable_capture::LEFTOVER_COPY_AGE,
            );
            if state
                .delivered_keys
                .iter()
                .any(|key| key == &idempotency_key)
                || state
                    .pending
                    .iter()
                    .any(|item| item.idempotency_key == idempotency_key)
            {
                return false;
            }
            if let Some(refused) = state.refused.as_mut() {
                refused.moved = refused.destination != destination;
            }
            let seq = state.next_seq;
            state.next_seq = state.next_seq.saturating_add(1);
            state.pending.push(PendingTranscriptMessage {
                destination,
                seq,
                idempotency_key,
                role: role.to_string(),
                content,
                timestamp,
                client_name,
                tool_calls,
                attempts: 0,
                last_error: None,
            });
            while state.pending.len() > MAX_PENDING_PER_SESSION {
                let evicted = state.pending.remove(0);
                let msg = "evicted oldest pending transcript message: queue full";
                eprintln!(
                    "contextstream transcript hook: {msg} (role={}, seq={})",
                    evicted.role, evicted.seq
                );
                state.failures.push(RecordedFailure {
                    idempotency_key: evicted.idempotency_key,
                    role: evicted.role,
                    attempts: evicted.attempts,
                    error: msg.to_string(),
                    failed_at: now.to_rfc3339(),
                });
            }
            state.updated_at = now.to_rfc3339();
            true
        },
        |_| {},
    )
    .unwrap_or(false)
}

/// Put a verbatim user prompt from `UserPromptSubmit` in the session's
/// transcript queue, for [`send_user_prompt`]. The prompt hook does this on
/// a thread of its own from its start, and its process does not end before
/// it is done (`answer::hold_the_end`). The queue's lock is waited for as
/// long as another hook holds it: each holds it for one read and write of
/// the file, and lets go of it when it ends. `None` when there is nothing to
/// send: a blank prompt or a harness notification, no session, no key.
pub(crate) fn queue_user_prompt(
    config: &TranscriptHookConfig,
    input: &Value,
    client_name: Option<&str>,
) -> Option<Recorded> {
    let raw_prompt = extract_verbatim_user_prompt(input)?;
    let prepared = prepare_transcript_message(&raw_prompt, input)?;
    record(
        config,
        input,
        "user",
        prepared,
        client_name.map(str::to_string),
        None,
        None,
    )
}

/// Hand the queued prompt to a separate sender. The budget and deadline
/// apply to the inline fallback if the worker could not be started.
pub(crate) async fn send_user_prompt(
    config: &TranscriptHookConfig,
    queued: Recorded,
    budget: Duration,
    budget_is_a_deadline: bool,
) {
    send_recorded(
        config,
        queued,
        SendTime {
            budget,
            is_a_deadline: budget_is_a_deadline,
        },
    )
    .await;
}

/// How long a capture may spend sending, and whether that time is the
/// prompt hook's own deadline.
#[derive(Clone, Copy)]
struct SendTime {
    budget: Duration,
    is_a_deadline: bool,
}

/// Append a final assistant reply from `Stop` to the session transcript, with
/// the turn's file edits (see [`turn_file_edits`]).
pub(crate) async fn append_assistant_reply(
    config: &TranscriptHookConfig,
    input: &Value,
    prepared_reply: &str,
) {
    let Some(recorded) = record(
        config,
        input,
        "assistant",
        prepared_reply.to_string(),
        None,
        turn_file_edits(input),
        Some(STATE_LOCK_WAIT),
    ) else {
        return;
    };
    send_recorded(
        config,
        recorded,
        SendTime {
            budget: STOP_CAPTURE_BUDGET,
            is_a_deadline: false,
        },
    )
    .await;
}

/// Tools that change files. A turn that called one did work: it did not only
/// answer a question.
const FILE_EDIT_TOOLS: [&str; 4] = ["Edit", "MultiEdit", "Write", "NotebookEdit"];
/// Most file edits named on one reply.
const MAX_TURN_FILE_EDITS: usize = 64;
/// The end of the session file read first for the last turn: it grows until
/// it holds the turn's prompt ([`read_from_end`]).
const TURN_WINDOW_BYTES: u64 = 256 * 1024;

/// The file edits the agent made in the turn that just ended, read from the
/// host's session file (`transcript_path`), as `[{"name": "Edit"}, ...]`: the
/// tool names only, never their inputs or results. `None` when the turn edited
/// nothing or the file cannot be read.
///
/// Claude Code's live capture otherwise stores a turn as a prompt and a reply,
/// so a session that edited files looked like a question to resume until a
/// session-end row arrived, which may never happen (ticket c218ccdd).
pub(crate) fn turn_file_edits(input: &Value) -> Option<Value> {
    let path = input
        .get("transcript_path")
        .or_else(|| input.get("transcriptPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let edits = read_from_end(Path::new(path), TURN_WINDOW_BYTES, |lines, whole_file| {
        let (edits, prompt_seen) = last_turn_edits(lines);
        (prompt_seen || whole_file).then_some(edits)
    })?;
    (!edits.is_empty()).then(|| {
        Value::Array(
            edits
                .into_iter()
                .map(|name| serde_json::json!({ "name": name }))
                .collect(),
        )
    })
}

/// File-edit tool names called after the last prompt the person typed, oldest
/// first.
#[cfg(test)]
fn file_edits_in_last_turn(raw: &str) -> Vec<&'static str> {
    last_turn_edits(raw).0
}

/// File-edit tool names called after the last prompt the person typed in
/// `raw`, oldest first, and whether that prompt is in `raw`: without it, the
/// turn may have begun before the first line. The lines are read from the
/// last back, so a long session costs only its last turn.
fn last_turn_edits(raw: &str) -> (Vec<&'static str>, bool) {
    let mut edits = Vec::new();
    let mut prompt_seen = false;
    for line in raw.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let content = entry.get("message").and_then(|m| m.get("content"));
        match entry.get("type").and_then(Value::as_str) {
            // A meta line (a command's output, a caveat) is not a prompt:
            // reading past it can only add edits, never hide them.
            Some("user")
                if is_typed_prompt(content)
                    && entry.get("isMeta").and_then(Value::as_bool) != Some(true) =>
            {
                prompt_seen = true;
                break;
            }
            Some("assistant") => {
                let blocks = content.and_then(Value::as_array);
                for block in blocks.into_iter().flatten().rev() {
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let name = block.get("name").and_then(Value::as_str);
                    if let Some(tool) = FILE_EDIT_TOOLS.iter().find(|tool| Some(**tool) == name) {
                        edits.push(*tool);
                    }
                }
            }
            _ => {}
        }
    }
    edits.reverse();
    edits.truncate(MAX_TURN_FILE_EDITS);
    (edits, prompt_seen)
}

/// A user line holding words the person typed, not tool results.
fn is_typed_prompt(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(blocks)) => {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                && !blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        }
        _ => false,
    }
}

/// A message [`record`] made ready to send ([`send_recorded`]): in its
/// session's transcript queue, or, with no home folder to keep a queue in,
/// to be sent as it is.
pub(crate) struct Recorded {
    candidates: Vec<String>,
    place: Place,
}

enum Place {
    /// The session's queue, at this path: what it holds is sent in order.
    Queue {
        path: PathBuf,
        host_session: String,
        cwd: String,
    },
    /// No queue (HOME is unavailable): this message alone, sent once.
    Unqueued(PendingTranscriptMessage),
}

/// Put a message in its session's transcript queue, waiting for the queue's
/// lock at most `lock_wait` (`None`: as long as another process holds it).
/// `None` when there is nothing to send it with: no session, no key.
#[allow(clippy::too_many_arguments)]
fn record(
    config: &TranscriptHookConfig,
    input: &Value,
    role: &str,
    content: String,
    client_name: Option<String>,
    tool_calls: Option<Value>,
    lock_wait: Option<Duration>,
) -> Option<Recorded> {
    let candidates = candidate_session_ids(input);
    let host_session = host_session_key(input)?;
    if candidates.is_empty() || config.api_key.is_empty() {
        return None;
    }

    let idempotency_key = message_idempotency_key(input, role, &content);
    let timestamp = Utc::now().to_rfc3339();

    let Some(path) = session_state_path(&host_session) else {
        // Fallback when HOME is unavailable: direct best-effort attempt with
        // retry. There is no queue to wait for.
        return Some(Recorded {
            candidates,
            place: Place::Unqueued(PendingTranscriptMessage {
                destination: destination(config),
                seq: 0,
                idempotency_key,
                role: role.to_string(),
                content,
                timestamp,
                client_name,
                tool_calls,
                attempts: 0,
                last_error: None,
            }),
        });
    };

    enqueue_message(
        &path,
        destination(config),
        role,
        content,
        idempotency_key,
        timestamp,
        client_name,
        tool_calls,
        lock_wait,
    );
    Some(Recorded {
        candidates,
        place: Place::Queue {
            path,
            host_session,
            cwd: super::common::extract_cwd(input),
        },
    })
}

pub(crate) const DRAIN_HOOK: &str = "transcript-drain";

/// The worker reads the queued messages from the session's own state file.
/// It resolves the account again locally. Neither message content nor the API
/// key is part of the job, and a changed account cannot redirect the send.
#[derive(Serialize, Deserialize)]
struct DrainJob {
    cwd: String,
    host_session: String,
    candidates: Vec<String>,
    workspace_id: Option<String>,
    project_id: Option<String>,
    destination: String,
}

pub(crate) async fn run_drain() -> anyhow::Result<()> {
    let Ok(job) = serde_json::from_value::<DrainJob>(super::read_stdin_json()?) else {
        return Ok(());
    };
    if job.candidates.is_empty() || job.host_session.trim().is_empty() {
        return Ok(());
    }
    let Some(path) = session_state_path(&job.host_session) else {
        return Ok(());
    };
    let (api_key, api_url) = super::common::prompt_hook_credentials(&job.cwd);
    let config = TranscriptHookConfig {
        api_key,
        api_url: api_url.trim_end_matches('/').to_owned(),
        workspace_id: job.workspace_id.clone(),
        project_id: job.project_id.clone(),
        save_transcript_default: true,
    };
    if config.api_key.is_empty() || destination(&config) != job.destination {
        return Ok(());
    }
    let refused = drain_queue(
        &config,
        &path,
        &job.candidates,
        SendTime {
            budget: STOP_CAPTURE_BUDGET,
            is_a_deadline: false,
        },
    )
    .await;
    if refused {
        forget_refused_scope(&job);
    }
    Ok(())
}

/// A workspace the session remembers (from an `init`, or a checkout it was
/// seen in) that refused the account is not used again: the session's next
/// hook takes its scope from the folder. One the folder or the environment
/// names itself stays as the person set it.
fn forget_refused_scope(job: &DrainJob) {
    let Some(refused) = job.workspace_id.as_deref() else {
        return;
    };
    let (named, _) = super::common::folder_scope(&job.cwd);
    if named.is_some() && super::common::scope_id_matches(named.as_deref(), refused) {
        return;
    }
    if super::durable_capture::forget_session_workspace(&job.host_session, refused) {
        super::working_set::forget_scope(&job.host_session);
    }
    super::mid_run_notices::forget_observed_workspace(&job.host_session, &job.cwd, refused);
}

/// Only detach after the local write. Without a queue or a working child
/// process, retain the hook's existing inline send and its original deadline.
async fn send_recorded(config: &TranscriptHookConfig, recorded: Recorded, time: SendTime) {
    let Recorded { candidates, place } = recorded;
    match place {
        Place::Unqueued(message) => {
            let deadline = Instant::now() + time.budget;
            let _ = direct_send_without_state(config, &candidates, &message, deadline).await;
        }
        Place::Queue {
            path,
            host_session,
            cwd,
        } => {
            let started = Instant::now();
            let job = DrainJob {
                cwd,
                host_session,
                candidates,
                workspace_id: config.workspace_id.clone(),
                project_id: config.project_id.clone(),
                destination: destination(config),
            };
            if !super::spawn_detached_job(DRAIN_HOOK, &serde_json::json!(job)) {
                let left = SendTime {
                    budget: time.budget.saturating_sub(started.elapsed()),
                    ..time
                };
                if drain_queue(config, &path, &job.candidates, left).await {
                    forget_refused_scope(&job);
                }
            }
        }
    }
}

/// Send what the queue holds, within `time`. Whether the API refused the
/// account ([`ApiAttemptError::Refused`]).
async fn drain_queue(
    config: &TranscriptHookConfig,
    path: &Path,
    candidates: &[String],
    time: SendTime,
) -> bool {
    let budget = time.budget;
    // Too little time for one request (the prompt hook's deadline is near):
    // the message waits in the queue for the next hook, rather than counting
    // a try that was never made toward the tries after which it is dropped.
    if budget < MIN_REQUEST_TIMEOUT {
        return false;
    }
    let deadline = Instant::now() + budget;
    let lock_wait = budget.min(DRAIN_LOCK_WAIT_CAP);
    let lock_path = drain_lock_path(path);
    let Some(_drain_lock) = acquire_drain_lock(&lock_path, lock_wait) else {
        // Another hook process for this session is currently draining; our
        // message is already durably in `state.pending` and will be picked up
        // before that drainer finishes or by the next hook.
        return false;
    };

    drain_pending_messages(config, path, candidates, deadline, time.is_a_deadline).await
}

fn read_state_snapshot(state_path: &Path) -> SessionTranscriptState {
    std::fs::read(state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Messages of a session the API refused to save, for its next prompt to
/// tell the person.
pub(crate) struct Unsaved {
    state_path: PathBuf,
    refused: RefusedSaves,
}

/// The last word on refusals on this machine, by destination (a digest, see
/// [`destination`]).
#[derive(Debug, Default, Serialize, Deserialize)]
struct Refusals {
    #[serde(default)]
    last_words: BTreeMap<String, LastWord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LastWord {
    at: DateTime<Utc>,
    /// The account was let in: a session that was refused saved its messages
    /// then. Else the person was told of the refusal then.
    #[serde(default)]
    let_in: bool,
}

fn refusals_path() -> Option<PathBuf> {
    Some(state_dir()?.join("transcript-refusals.json"))
}

fn record_last_word(destination: &str, let_in: bool) {
    let Some(path) = refusals_path() else {
        return;
    };
    let at = Utc::now();
    let _ = with_locked_json(&path, |refusals: &mut Refusals| {
        refusals
            .last_words
            .retain(|_, last| at.signed_duration_since(last.at) < TELL_AGAIN_AFTER);
        refusals
            .last_words
            .insert(destination.to_string(), LastWord { at, let_in });
    });
}

/// Whether the person has yet to hear of this refusal: not when they were
/// told of one lately, nor when the account was let in after it (the
/// session's messages go out with its next prompt).
fn is_news(refused: &RefusedSaves) -> bool {
    let refusals: Refusals = refusals_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    refusals
        .last_words
        .get(&refused.destination)
        .is_none_or(|last| {
            if last.let_in {
                refused.at > last.at
            } else {
                Utc::now().signed_duration_since(last.at) >= TELL_AGAIN_AFTER
            }
        })
}

/// What this session's prompt has to tell the person about messages that
/// were not saved: `None` as a rule.
pub(crate) fn unsaved(input: &Value) -> Option<Unsaved> {
    let state_path = session_state_path(&host_session_key(input)?)?;
    let refused = read_state_snapshot(&state_path).refused?;
    (refused.moved || is_news(&refused)).then_some(Unsaved {
        state_path,
        refused,
    })
}

impl Unsaved {
    /// What the person reads (a hook's `systemMessage`).
    pub(crate) fn user_message(&self) -> String {
        format!("ContextStream: {}", self.text())
    }

    /// What the assistant is told, so the person hears it in the conversation
    /// even where an editor shows no hook messages.
    pub(crate) fn assistant_context(&self) -> String {
        format!(
            "[CONTEXTSTREAM_NOTICE] {}\n\
             Tell the user this in your next reply, once, in plain words.",
            self.text()
        )
    }

    fn text(&self) -> &'static str {
        if self.refused.moved {
            "The earlier messages of this conversation were not saved: this account can't save \
             to the workspace or project they belong to. New messages go to the workspace this \
             folder uses now."
        } else {
            "This conversation is not being saved: this account can't save to the workspace or \
             project this folder uses. Ask its owner for access, or link the folder to one of \
             your own projects with `contextstream-mcp on --project-id <project id>`."
        }
    }

    /// Once the answer that carries it has been printed.
    pub(crate) fn mark_told(&self) {
        if !self.refused.moved {
            record_last_word(&self.refused.destination, false);
            return;
        }
        let _ = with_locked_json(&self.state_path, |state: &mut SessionTranscriptState| {
            state
                .refused
                .take_if(|refused| refused.destination == self.refused.destination);
        });
    }
}

fn mark_delivered(
    state_path: &Path,
    idempotency_key: &str,
    resolved_transcript: Option<(String, String, String)>,
) {
    let now = Utc::now();
    let let_in = with_locked_json(state_path, |state: &mut SessionTranscriptState| {
        if let Some((tid, sid, destination)) = resolved_transcript {
            state.transcript_destination = Some(destination);
            state.transcript_id = Some(tid);
            state.transcript_session_id = Some(sid);
        }
        let delivered = state
            .pending
            .iter()
            .position(|item| item.idempotency_key == idempotency_key)
            .map(|pos| state.pending.remove(pos));
        let let_in = delivered.and_then(|delivered| {
            state
                .refused
                .take_if(|refused| refused.destination == delivered.destination)
        });
        if !state
            .delivered_keys
            .iter()
            .any(|key| key == idempotency_key)
        {
            state.delivered_keys.push(idempotency_key.to_string());
        }
        state.updated_at = now.to_rfc3339();
        prune_session_state(state, now);
        let_in
    });
    if let Some(refused) = let_in.flatten() {
        record_last_word(&refused.destination, true);
    }
}

fn cache_transcript_id(
    state_path: &Path,
    transcript_id: String,
    session_id: String,
    destination: String,
) {
    let now = Utc::now();
    let _ = with_locked_json(state_path, |state: &mut SessionTranscriptState| {
        state.transcript_destination = Some(destination);
        state.transcript_id = Some(transcript_id);
        state.transcript_session_id = Some(session_id);
        state.updated_at = now.to_rfc3339();
    });
}

fn invalidate_cached_transcript_id(state_path: &Path) {
    let now = Utc::now();
    let _ = with_locked_json(state_path, |state: &mut SessionTranscriptState| {
        state.transcript_destination = None;
        state.transcript_id = None;
        state.transcript_session_id = None;
        state.updated_at = now.to_rfc3339();
    });
}

fn record_delivery_failure(state_path: &Path, idempotency_key: &str, error: &str, permanent: bool) {
    let now = Utc::now();
    let _ = with_locked_json(state_path, |state: &mut SessionTranscriptState| {
        if let Some(pos) = state
            .pending
            .iter()
            .position(|item| item.idempotency_key == idempotency_key)
        {
            state.pending[pos].attempts = state.pending[pos].attempts.saturating_add(1);
            state.pending[pos].last_error = Some(error.to_string());
            let attempts = state.pending[pos].attempts;
            let role = state.pending[pos].role.clone();
            let seq = state.pending[pos].seq;
            eprintln!(
                "contextstream transcript hook: failed to persist {role} message (seq={seq}, attempts={attempts}): {error}"
            );
            state.failures.push(RecordedFailure {
                idempotency_key: idempotency_key.to_string(),
                role,
                attempts,
                error: error.to_string(),
                failed_at: now.to_rfc3339(),
            });
            if permanent || attempts >= MAX_PERSISTENT_ATTEMPTS {
                state.pending.remove(pos);
            }
            state.updated_at = now.to_rfc3339();
            prune_session_state(state, now);
        }
    });
}

/// Note why a message still waits. The try is not counted against it.
fn record_unreached(state_path: &Path, idempotency_key: &str, error: &str) {
    eprintln!("contextstream transcript hook: messages wait to be saved: {error}");
    let _ = with_locked_json(state_path, |state: &mut SessionTranscriptState| {
        if let Some(item) = state
            .pending
            .iter_mut()
            .find(|item| item.idempotency_key == idempotency_key)
        {
            item.last_error = Some(error.to_string());
        }
    });
}

/// Keep word of a refusal for the session's next prompt. The message stays in
/// the queue and the try is not counted against it.
fn record_refusal(state_path: &Path, destination: &str, error: &str) {
    eprintln!("contextstream transcript hook: this conversation is not saved: {error}");
    let now = Utc::now();
    let _ = with_locked_json(state_path, |state: &mut SessionTranscriptState| {
        state.refused = Some(RefusedSaves {
            destination: destination.to_string(),
            at: now,
            moved: false,
        });
        state.updated_at = now.to_rfc3339();
    });
}

/// Send the messages for `config`'s destination in order until one fails.
/// Whether the API refused the account.
async fn drain_pending_messages(
    config: &TranscriptHookConfig,
    state_path: &Path,
    candidates: &[String],
    deadline: Instant,
    deadline_is_the_hooks: bool,
) -> bool {
    let mut refreshed_after_404 = false;
    let mut refused = false;
    let destination = destination(config);
    // A try that ran into the prompt hook's own deadline was cut by the
    // hook, not refused by the API: it is not counted against the message
    // (dropped after MAX_PERSISTENT_ATTEMPTS) nor reported, and the message
    // waits in the queue for the next hook.
    let mut failed = |idempotency_key: &str, err: &ApiAttemptError| {
        if let ApiAttemptError::Refused(msg) = err {
            refused = true;
            record_refusal(state_path, &destination, msg);
            return;
        }
        if let ApiAttemptError::Unreached(msg) = err {
            record_unreached(state_path, idempotency_key, msg);
            return;
        }
        if deadline_is_the_hooks && Instant::now() + HOOK_CUT_SLACK >= deadline {
            return;
        }
        record_delivery_failure(
            state_path,
            idempotency_key,
            err.message(),
            !err.is_retryable(),
        );
    };

    loop {
        if Instant::now() >= deadline {
            break;
        }

        let mut snapshot = read_state_snapshot(state_path);
        // Filter the in-memory copy only. Switching accounts must never
        // forward a queued prompt to the new account. A legacy queue has
        // no proof of its destination, so its old messages stay local.
        snapshot
            .pending
            .retain(|item| item.destination == destination);
        if snapshot.pending.is_empty() {
            break;
        }

        let mut transcript_id = snapshot.transcript_id.filter(|_| {
            snapshot.transcript_destination.as_deref() == Some(destination.as_str())
                && snapshot
                    .transcript_session_id
                    .as_ref()
                    .is_some_and(|id| candidates.contains(id))
        });

        if transcript_id.is_none() {
            match lookup_existing_transcript(config, candidates, deadline).await {
                Ok(Some((tid, sid))) => {
                    cache_transcript_id(state_path, tid.clone(), sid, destination.clone());
                    transcript_id = Some(tid);
                }
                Ok(None) => {
                    // No transcript exists on the server yet. If there is a
                    // pending user prompt (even if a racing Stop reply arrived
                    // milliseconds earlier), create the transcript with the
                    // earliest user prompt first so user precedes assistant.
                    let Some(user_msg) = snapshot
                        .pending
                        .iter()
                        .find(|item| item.role == "user")
                        .cloned()
                    else {
                        // Only assistant message(s) pending and no transcript
                        // exists yet (preserve b41b705: never create an orphan
                        // assistant-only transcript; keep pending in case a
                        // concurrent UserPromptSubmit is right behind).
                        break;
                    };

                    let create_session = candidates[0].as_str();
                    match create_transcript_with_retries(
                        config,
                        create_session,
                        &user_msg,
                        deadline,
                    )
                    .await
                    {
                        Ok(created_id) => {
                            let resolved = created_id
                                .map(|id| (id, create_session.to_string(), destination.clone()));
                            mark_delivered(state_path, &user_msg.idempotency_key, resolved);
                            refreshed_after_404 = false;
                            continue;
                        }
                        Err(err) => {
                            failed(&user_msg.idempotency_key, &err);
                            break;
                        }
                    }
                }
                Err(err) => {
                    if let Some(first) = snapshot.pending.first() {
                        failed(&first.idempotency_key, &err);
                    }
                    break;
                }
            }
        }

        let Some(tid) = transcript_id else {
            break;
        };

        let next = snapshot.pending[0].clone();
        match append_message_with_retries(config, &tid, &next, deadline).await {
            Ok(()) => {
                mark_delivered(state_path, &next.idempotency_key, None);
                refreshed_after_404 = false;
            }
            Err(ApiAttemptError::NotFound) if !refreshed_after_404 => {
                invalidate_cached_transcript_id(state_path);
                refreshed_after_404 = true;
            }
            Err(err) => {
                failed(&next.idempotency_key, &err);
                break;
            }
        }
    }
    refused
}

async fn direct_send_without_state(
    config: &TranscriptHookConfig,
    candidates: &[String],
    msg: &PendingTranscriptMessage,
    deadline: Instant,
) -> Result<(), ApiAttemptError> {
    match lookup_existing_transcript(config, candidates, deadline).await? {
        Some((tid, _)) => append_message_with_retries(config, &tid, msg, deadline).await,
        None if msg.role == "user" => {
            create_transcript_with_retries(config, &candidates[0], msg, deadline)
                .await
                .map(|_| ())
        }
        None => Ok(()),
    }
}

fn remaining_request_timeout(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    if remaining < MIN_REQUEST_TIMEOUT {
        return None;
    }
    Some(remaining.min(PER_REQUEST_TIMEOUT_CAP))
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// The error for an answer that is not a success. Only the API's own
/// `FORBIDDEN` refuses the account: a firewall on the way answers 403 to one
/// message for its text, and that message alone is given up after its tries.
async fn failed_answer(what: &str, response: reqwest::Response) -> ApiAttemptError {
    let status = response.status();
    let msg = format!("{what} returned HTTP {}", status.as_u16());
    // A firewall's page about one message is a 403, but a moment of trouble on
    // the way can answer the same for all: such a page counts as a try.
    let page = mcp_client::http::is_web_page(&response);
    if matches!(status.as_u16(), 502..=504 | 521..=523 | 530)
        || page && (status.is_success() || status == StatusCode::NOT_FOUND)
    {
        return ApiAttemptError::Unreached(msg);
    }
    if is_retryable_status(status) || page && status == StatusCode::FORBIDDEN {
        return ApiAttemptError::Retryable(msg);
    }
    if status == StatusCode::FORBIDDEN {
        let answer = response.json::<Value>().await.unwrap_or_default();
        if answer["error"]["code"] == "FORBIDDEN" {
            return ApiAttemptError::Refused(msg);
        }
    }
    ApiAttemptError::Permanent(msg)
}

/// The error for a request that got no answer.
fn failed_request(what: &str, err: &reqwest::Error) -> ApiAttemptError {
    let msg = format!("{what} failed: {err}");
    if err.is_connect() {
        ApiAttemptError::Unreached(msg)
    } else {
        ApiAttemptError::Retryable(msg)
    }
}

async fn run_with_retries<T, F, Fut>(deadline: Instant, mut op: F) -> Result<T, ApiAttemptError>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = Result<T, ApiAttemptError>>,
{
    let mut backoff = INITIAL_RETRY_BACKOFF;
    let mut last_err = ApiAttemptError::Retryable("transcript hook budget exhausted".to_string());

    for attempt in 0..MAX_ATTEMPTS_PER_HOOK {
        let Some(timeout) = remaining_request_timeout(deadline) else {
            return Err(last_err);
        };
        match op(timeout).await {
            Ok(val) => return Ok(val),
            Err(err) => {
                let retryable = err.is_retryable();
                last_err = err;
                if !retryable || attempt + 1 >= MAX_ATTEMPTS_PER_HOOK {
                    return Err(last_err);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(last_err);
                };
                if remaining <= backoff + MIN_REQUEST_TIMEOUT {
                    return Err(last_err);
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_millis(600));
            }
        }
    }

    Err(last_err)
}

async fn lookup_existing_transcript(
    config: &TranscriptHookConfig,
    candidates: &[String],
    deadline: Instant,
) -> Result<Option<(String, String)>, ApiAttemptError> {
    for session_id in candidates {
        if let Some(tid) = find_session_transcript_id(config, session_id, deadline).await? {
            return Ok(Some((tid, session_id.clone())));
        }
    }
    Ok(None)
}

async fn find_session_transcript_id(
    config: &TranscriptHookConfig,
    session_id: &str,
    deadline: Instant,
) -> Result<Option<String>, ApiAttemptError> {
    run_with_retries(deadline, |timeout| async move {
        let mut query = vec![("session_id", session_id), ("per_page", "1")];
        if let Some(ref ws_id) = config.workspace_id {
            query.push(("workspace_id", ws_id.as_str()));
        }
        if let Some(ref proj_id) = config.project_id {
            query.push(("project_id", proj_id.as_str()));
        }

        let response = super::api_http_client()
            .get(format!("{}/api/v1/transcripts", config.api_url))
            .header("X-API-Key", &config.api_key)
            .query(&query)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| failed_request("GET /transcripts", &err))?;

        if !mcp_client::http::taken(&response) {
            return Err(failed_answer("GET /transcripts", response).await);
        }

        let value: Value = response.json().await.map_err(|err| {
            ApiAttemptError::Retryable(format!("GET /transcripts invalid JSON: {err}"))
        })?;
        let items = extract_items(&value);
        Ok(items
            .first()
            .and_then(extract_id)
            .and_then(|id| plain_session_id(&id)))
    })
    .await
}

async fn create_transcript_with_retries(
    config: &TranscriptHookConfig,
    session_id: &str,
    first_message: &PendingTranscriptMessage,
    deadline: Instant,
) -> Result<Option<String>, ApiAttemptError> {
    let mut payload = serde_json::json!({
        "session_id": session_id,
        "source_type": "hook",
        "started_at": first_message.timestamp,
        "messages": [message_payload(first_message)],
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(ref ws_id) = config.workspace_id {
            obj.insert("workspace_id".to_string(), Value::String(ws_id.clone()));
        }
        if let Some(ref proj_id) = config.project_id {
            obj.insert("project_id".to_string(), Value::String(proj_id.clone()));
        }
        if let Some(ref client_name) = first_message.client_name {
            obj.insert(
                "client_name".to_string(),
                Value::String(client_name.clone()),
            );
        }
    }

    run_with_retries(deadline, |timeout| {
        let payload = payload.clone();
        let idempotency_key = first_message.idempotency_key.clone();
        async move {
            let response = super::api_http_client()
                .post(format!("{}/api/v1/transcripts", config.api_url))
                .header("X-API-Key", &config.api_key)
                .header("Content-Type", "application/json")
                .header("X-Idempotency-Key", &idempotency_key)
                .json(&payload)
                .timeout(timeout)
                .send()
                .await
                .map_err(|err| failed_request("POST /transcripts", &err))?;

            if !mcp_client::http::taken(&response) {
                return Err(failed_answer("POST /transcripts", response).await);
            }

            let created_id = response
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| extract_id(&v))
                .and_then(|id| plain_session_id(&id));
            Ok(created_id)
        }
    })
    .await
}

/// One message as the transcript API takes it; `tool_calls` only when the
/// turn edited files.
fn message_payload(message: &PendingTranscriptMessage) -> Value {
    let mut payload = serde_json::json!({
        "role": message.role,
        // Again: a message may have waited since an older version queued it.
        "content": scrub_credential_tokens(&message.content),
        "timestamp": message.timestamp,
    });
    if let Some(tool_calls) = &message.tool_calls {
        payload["tool_calls"] = tool_calls.clone();
    }
    payload
}

async fn append_message_with_retries(
    config: &TranscriptHookConfig,
    transcript_id: &str,
    message: &PendingTranscriptMessage,
    deadline: Instant,
) -> Result<(), ApiAttemptError> {
    let payload = message_payload(message);

    run_with_retries(deadline, |timeout| {
        let payload = payload.clone();
        let idempotency_key = message.idempotency_key.clone();
        async move {
            let what = format!("POST /transcripts/{transcript_id}/messages");
            let response = super::api_http_client()
                .post(format!(
                    "{}/api/v1/transcripts/{}/messages",
                    config.api_url, transcript_id
                ))
                .header("X-API-Key", &config.api_key)
                .header("Content-Type", "application/json")
                .header("X-Idempotency-Key", &idempotency_key)
                .header("Prefer", "return=minimal")
                .json(&payload)
                .timeout(timeout)
                .send()
                .await
                .map_err(|err| failed_request(&what, &err))?;

            if mcp_client::http::taken(&response) {
                return Ok(());
            }
            if response.status() == StatusCode::NOT_FOUND
                && !mcp_client::http::is_web_page(&response)
            {
                return Err(ApiAttemptError::NotFound);
            }
            Err(failed_answer(&what, response).await)
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const MULTI_BYTE_CHARS: [&str; 3] = ["\u{1F600}", "\u{4E16}", "\u{E9}"];

    #[test]
    fn cap_transcript_message_keeps_short_text_and_bounds_long_utf8() {
        assert_eq!(cap_transcript_message("short reply", 100), "short reply");
        assert_eq!(cap_transcript_message("exact", 5), "exact");

        for ch in MULTI_BYTE_CHARS {
            let repeated = ch.repeat(20);
            for limit in 4..20 {
                let capped = cap_transcript_message(&repeated, limit);
                assert!(capped.len() <= limit, "limit {limit} for {ch:?}");
                assert!(capped.ends_with("..."), "limit {limit} for {ch:?}");
            }
        }
    }

    #[test]
    fn extract_verbatim_user_prompt_preserves_exact_text_and_skips_notifications() {
        let input = serde_json::json!({ "prompt": "  What does it tell us?  " });
        assert_eq!(
            extract_verbatim_user_prompt(&input).as_deref(),
            Some("What does it tell us?")
        );
        assert_eq!(
            extract_verbatim_user_prompt(&serde_json::json!({
                "prompt": "<task-notification><status>completed</status></task-notification>"
            })),
            None
        );
        assert_eq!(
            extract_verbatim_user_prompt(&serde_json::json!({ "prompt": "   \n " })),
            None
        );
    }

    #[test]
    fn idempotency_key_dedupes_explicit_replay_without_collapsing_distinct_prompts() {
        let replay = serde_json::json!({ "event_id": "evt-1" });
        assert_eq!(
            message_idempotency_key(&replay, "user", "check logs"),
            message_idempotency_key(&replay, "user", "check logs")
        );
        assert_ne!(
            message_idempotency_key(&replay, "user", "check logs"),
            message_idempotency_key(&replay, "assistant", "check logs")
        );
        assert_ne!(
            message_idempotency_key(&serde_json::json!({ "event_id": "evt-1" }), "user", "ok"),
            message_idempotency_key(&serde_json::json!({ "event_id": "evt-2" }), "user", "ok")
        );
        // Without an explicit event id, two identical prompts must never collapse.
        let bare = serde_json::json!({ "session_id": "s1" });
        assert_ne!(
            message_idempotency_key(&bare, "user", "continue"),
            message_idempotency_key(&bare, "user", "continue")
        );
    }

    // A unit test binary cannot start another hook. The inline fallback
    // should attempt delivery and keep a refused message for the next hook.
    #[tokio::test]
    async fn failed_spawn_tries_inline_and_keeps_an_unsent_prompt() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let config = TranscriptHookConfig {
            api_url: format!("http://{}", socket.local_addr().unwrap()),
            api_key: "loopback-test-key".into(),
            workspace_id: None,
            project_id: None,
            save_transcript_default: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        assert!(enqueue_message(
            &path,
            destination(&config),
            "user",
            "A queued prompt".into(),
            "first".into(),
            Utc::now().to_rfc3339(),
            None,
            None,
            None,
        ));
        let recorded = Recorded {
            candidates: vec!["local-session".into()],
            place: Place::Queue {
                path: path.clone(),
                host_session: "local-session".into(),
                cwd: dir.path().to_string_lossy().into_owned(),
            },
        };
        send_user_prompt(&config, recorded, PROMPT_CAPTURE_BUDGET, false).await;
        let state = read_state_snapshot(&path);
        assert_eq!(state.pending.len(), 1);
        assert!(state.pending[0].last_error.is_some(), "it was tried");
        assert_eq!(state.pending[0].attempts, 0, "no server was reached");
        assert_eq!(state.pending[0].idempotency_key, "first");
        assert!(state.delivered_keys.is_empty());
    }

    #[test]
    fn enqueue_and_failure_recording_keep_fifo_order_and_dedupe_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");

        assert!(enqueue_message(
            &path,
            "local".into(),
            "user",
            "Prompt 1".to_string(),
            "k1".to_string(),
            "2026-11-27T08:00:00Z".to_string(),
            Some("claude".to_string()),
            None,
            Some(STATE_LOCK_WAIT),
        ));
        assert!(!enqueue_message(
            &path,
            "local".into(),
            "user",
            "Prompt 1".to_string(),
            "k1".to_string(),
            "2026-11-27T08:00:00Z".to_string(),
            Some("claude".to_string()),
            None,
            Some(STATE_LOCK_WAIT),
        ));
        assert!(enqueue_message(
            &path,
            "local".into(),
            "assistant",
            "Reply 1".to_string(),
            "k2".to_string(),
            "2026-11-27T08:00:01Z".to_string(),
            None,
            None,
            Some(STATE_LOCK_WAIT),
        ));

        record_delivery_failure(&path, "k1", "HTTP 503", false);
        let state = read_state_snapshot(&path);
        assert_eq!(state.pending.len(), 2);
        assert_eq!(state.pending[0].idempotency_key, "k1");
        assert_eq!(state.pending[0].attempts, 1);
        assert_eq!(state.pending[0].last_error.as_deref(), Some("HTTP 503"));
        assert_eq!(state.failures.len(), 1);

        mark_delivered(
            &path,
            "k1",
            Some(("tid-1".into(), "sid-1".into(), "local".into())),
        );
        let state = read_state_snapshot(&path);
        assert_eq!(state.transcript_id.as_deref(), Some("tid-1"));
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].idempotency_key, "k2");
        assert!(!enqueue_message(
            &path,
            "local".into(),
            "user",
            "Prompt 1".to_string(),
            "k1".to_string(),
            "2026-11-27T08:00:00Z".to_string(),
            Some("claude".to_string()),
            None,
            Some(STATE_LOCK_WAIT),
        ));
    }

    /// Another hook holds the queue's lock past a reply's wait. The reply
    /// gives up at its wait; the prompt (`queue_user_prompt`) waits for the
    /// lock with no limit, and is queued once the lock is let go of.
    #[test]
    fn a_prompt_waits_for_the_queues_lock_as_long_as_another_hook_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&held).unwrap();
        let queue = |role: &'static str, key: &'static str, wait: Option<Duration>| {
            let path = path.clone();
            std::thread::spawn(move || {
                enqueue_message(
                    &path,
                    "local".into(),
                    role,
                    format!("{role} words"),
                    key.to_string(),
                    "2026-12-19T08:00:00Z".to_string(),
                    None,
                    None,
                    wait,
                )
            })
        };
        let reply = queue("assistant", "k-reply", Some(Duration::from_millis(50)));
        let prompt = queue("user", "k-prompt", None);
        assert!(
            !reply.join().unwrap(),
            "the reply was queued under a held lock"
        );
        std::thread::sleep(STATE_LOCK_WAIT + Duration::from_millis(200));
        drop(held);
        assert!(prompt.join().unwrap(), "the prompt was not queued");
        let state = read_state_snapshot(&path);
        assert_eq!(state.pending.len(), 1, "{:?}", state.pending);
        assert_eq!(state.pending[0].content, "user words");
    }

    #[test]
    fn a_queued_reply_keeps_its_file_edits_for_the_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let edits = serde_json::json!([{"name": "Edit"}, {"name": "Write"}]);
        assert!(enqueue_message(
            &path,
            "local".into(),
            "assistant",
            "Done.".to_string(),
            "k-edit".to_string(),
            "2026-11-30T17:23:54Z".to_string(),
            None,
            Some(edits.clone()),
            Some(STATE_LOCK_WAIT),
        ));
        record_delivery_failure(&path, "k-edit", "HTTP 503", false);
        let state = read_state_snapshot(&path);
        let payload = message_payload(&state.pending[0]);
        assert_eq!(payload["tool_calls"], edits);
        assert_eq!(payload["content"], "Done.");
    }

    #[test]
    fn only_the_last_turns_file_edits_are_named() {
        let line = |kind: &str, content: Value| {
            serde_json::json!({"type": kind, "message": {"content": content}}).to_string()
        };
        let tool = |name: &str| {
            line(
                "assistant",
                serde_json::json!([{"type": "tool_use", "name": name, "input": {"file_path": "a"}}]),
            )
        };
        let result = || {
            line(
                "user",
                serde_json::json!([{"type": "tool_result", "content": "ok"}]),
            )
        };
        let raw = [
            line("user", serde_json::json!("first")),
            tool("Write"),
            result(),
            line(
                "user",
                serde_json::json!([{"type": "text", "text": "second"}]),
            ),
            serde_json::json!({"type": "user", "isMeta": true, "message": {"content": "caveat"}})
                .to_string(),
            tool("Read"),
            result(),
            tool("MultiEdit"),
            "not json".to_string(),
            tool("mcp__contextstream__context"),
            tool("NotebookEdit"),
            line(
                "assistant",
                serde_json::json!([{"type": "text", "text": "done"}]),
            ),
        ]
        .join("\n");
        assert_eq!(
            file_edits_in_last_turn(&raw),
            vec!["MultiEdit", "NotebookEdit"]
        );
        assert!(file_edits_in_last_turn(&line("user", serde_json::json!("hi"))).is_empty());
        assert_eq!(turn_file_edits(&serde_json::json!({})), None);
        assert_eq!(
            turn_file_edits(&serde_json::json!({"transcript_path": "/nonexistent/x.jsonl"})),
            None
        );
    }

    #[test]
    fn a_byte_that_is_not_utf8_early_in_the_file_hides_no_later_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut bytes = b"{\"type\":\"user\",\"message\":{\"content\":\"caf\xe9\"}}\n".to_vec();
        for entry in [
            serde_json::json!({"type": "user", "message": {"content": "edit it"}}),
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "Edit", "input": {"file_path": "a"}}
            ]}}),
        ] {
            bytes.extend(format!("{entry}\n").bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            turn_file_edits(&serde_json::json!({"transcript_path": path})),
            Some(serde_json::json!([{"name": "Edit"}]))
        );
    }

    #[test]
    fn the_last_turn_read_from_the_end_matches_reading_the_whole_file() {
        let entry = |value: Value| format!("{value}\n");
        let tool = |name: &str| {
            entry(
                serde_json::json!({"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "name": name, "input": {"file_path": "a"}}
                ]}}),
            )
        };
        let kinds = [
            entry(serde_json::json!({"type": "user", "message": {"content": "typed"}})),
            entry(serde_json::json!({"type": "user", "message": {"content": [
                {"type": "text", "text": "typed ☕"}
            ]}})),
            entry(
                serde_json::json!({"type": "user", "isMeta": true, "message": {"content": "meta"}}),
            ),
            entry(serde_json::json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "content": "ok"}
            ]}})),
            tool("Edit"),
            tool("Write"),
            tool("Read"),
            tool("MultiEdit"),
            tool("NotebookEdit"),
            entry(
                serde_json::json!({"type": "assistant", "message": {"content": [
                    {"type": "text", "text": "café"}
                ]}}),
            ),
            "not json\n".to_string(),
            "\n".to_string(),
            tool("Edit").replace('\n', "\r\n"),
        ];
        let mut seed = 0xD1B5_4A32_D192_ED03_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        for round in 0..80 {
            let mut text: String = (0..next() % 40)
                .map(|_| {
                    // Tool calls are more common than prompts, as in a session.
                    let pick = (next() % (kinds.len() as u64 + 6)) as usize;
                    kinds[if pick < kinds.len() {
                        pick
                    } else {
                        4 + pick % 5
                    }]
                    .clone()
                })
                .collect();
            if round % 3 == 0 {
                text.pop();
            }
            std::fs::write(&path, &text).unwrap();
            let whole = file_edits_in_last_turn(&text);
            for window in [1, 2, 3, 5, 17, 64, 1000, TURN_WINDOW_BYTES] {
                let edits = read_from_end(&path, window, |lines, whole_file| {
                    let (edits, prompt_seen) = last_turn_edits(lines);
                    (prompt_seen || whole_file).then_some(edits)
                });
                assert_eq!(
                    edits.as_ref(),
                    Some(&whole),
                    "round {round}, window {window}"
                );
            }
        }
    }
}
