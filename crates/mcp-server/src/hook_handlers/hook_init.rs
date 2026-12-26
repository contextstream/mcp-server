//! Opt-in prototype (ticket f2ef22bd): `init` runs for a session's first
//! message before the model is called, so the model does not write the call.
//!
//! In the measured sessions (Claude Code 2.1.337) the model wrote `init`'s
//! arguments in its first call: about 176 output tokens a session (two UUIDs,
//! the folder and the whole prompt again as `context_hint`), about 1.5 s at
//! the model's 8.4 ms a token, and the 2,048-byte answer then went back to the
//! model in every later call (about 2,900 tokens a session). The call ran
//! beside the first search, so no model call is saved.
//!
//! With `CONTEXTSTREAM_HOOK_INIT=on` where both the hooks and the MCP server
//! read it, the stdio server of a Claude Code session listens on a socket
//! named for that session ([`serve`]): Claude Code gives its servers the
//! session's id as `CLAUDE_CODE_SESSION_ID` and its hooks the same id as
//! `session_id`. For the session's first message the prompt hook asks that
//! server to run `init` with the message as `context_hint` (no indexing, no
//! update, no new project). The server runs it as its own `init`, so the
//! session the note names is the one its later calls use, and no other `init`
//! runs. The hook then clears the session's init gate and prints
//! [`note_from_answer`]: the ids, the resume hint and what the answer gives
//! to act on.
//!
//! When there is no such server (a hosted server, an older binary, one not up
//! yet), or the call fails or is not done within [`BUDGET`], nothing is
//! printed and the model calls init as before: the session-start text still
//! names the call. A session that sends no prompt keeps today's path. With no
//! socket the prompt hook waits up to 250 ms for one before it steps aside:
//! a session whose ContextStream server is hosted, or whose id changed (after
//! `/clear` the hooks get a new id while the server keeps the one it started
//! with), pays that on its first prompt and gets no note. A measurement of
//! this prototype therefore runs the local stdio server.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::common::ApiConfig;

/// The setting that turns the prototype on (off as shipped).
pub(super) const ENV: &str = "CONTEXTSTREAM_HOOK_INIT";

/// How long the prompt hook waits for `init` before it leaves the call to the
/// model.
pub(super) const BUDGET: Duration = Duration::from_millis(2_500);

/// How long the prompt hook waits for the server's socket to appear: the
/// server binds it as it starts, which can be a moment after the hook starts.
#[cfg(unix)]
const SOCKET_WAIT: Duration = Duration::from_millis(250);

/// The largest request the server reads (the message is in it).
#[cfg(unix)]
const MAX_REQUEST_BYTES: u64 = 512 * 1024;

/// The largest answer the hook reads.
#[cfg(unix)]
const MAX_ANSWER_BYTES: u64 = 1024 * 1024;

/// How old a socket nobody listens on must be before a starting server
/// removes it: one that old was left by a server killed by a signal, never one
/// still starting.
#[cfg(unix)]
const DEAD_SOCKET_AGE: Duration = Duration::from_secs(60);

/// The most entries of the socket folder a starting server looks at.
#[cfg(unix)]
const MAX_SOCKETS_LOOKED_AT: usize = 256;

/// The environment variable that names the Claude Code session a server runs
/// for.
#[cfg(unix)]
const HOST_SESSION_ENV: &str = "CLAUDE_CODE_SESSION_ID";

/// How a note opens; the session-start text names it.
pub(super) const NOTE_TAG: &str = "[CONTEXTSTREAM INIT]";

/// The opening line of the prompt hook's text when its note is printed, in
/// place of the API's (which says to call context first, or init on a
/// session's first message): see [`with_note_opening`].
pub(super) const NOTE_OPENING: &str = "[CONTEXTSTREAM] This message's grounding is the [CONTEXTSTREAM INIT] note: call neither init nor context for it. Code search: search(mode=\"auto\").";

/// Lessons, decisions and rows of the answer a note carries, at most.
const MAX_ITEMS: usize = 3;
/// Characters of one item a note carries, at most.
const ITEM_CHARS: usize = 240;

/// Whether `value` turns the prototype on.
pub(super) fn enabled_from(value: Option<&str>) -> bool {
    matches!(
        value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("on" | "1" | "true" | "yes")
    )
}

/// Whether the prototype is on for this process.
pub(super) fn enabled() -> bool {
    enabled_from(std::env::var(ENV).ok().as_deref())
}

fn uuid_of(value: Option<&str>) -> Option<uuid::Uuid> {
    value.and_then(|value| uuid::Uuid::parse_str(value.trim()).ok())
}

/// The socket the stdio server of the editor session `host_session` listens
/// on, under `home`: named by a digest of the session's id, never the id.
fn socket_path_in(home: &Path, host_session: &str) -> Option<PathBuf> {
    let host_session = host_session.trim();
    if host_session.is_empty() {
        return None;
    }
    let digest = hex::encode(Sha256::digest(host_session.as_bytes()));
    Some(
        home.join(".contextstream")
            .join("run")
            .join(format!("hook-init-{}.sock", &digest[..16])),
    )
}

fn socket_path(host_session: &str) -> Option<PathBuf> {
    socket_path_in(&dirs::home_dir()?, host_session)
}

/// `init`'s arguments for the session's first message: the folder, the ids
/// its config names, the message, and nothing that indexes, updates or
/// creates a project from a hook.
pub(super) fn init_arguments(config: &ApiConfig, cwd: &str, prompt: &str) -> Value {
    let mut args = json!({
        "folder_path": cwd,
        "context_hint": super::common::scrub_credential_tokens(prompt),
        "auto_index": false,
        "auto_update": false,
        "skip_project_creation": true,
    });
    if let Some(id) = uuid_of(config.workspace_id.as_deref()) {
        args["workspace_id"] = json!(id.to_string());
    }
    if let Some(id) = uuid_of(config.project_id.as_deref()) {
        args["project_id"] = json!(id.to_string());
    }
    args
}

/// The arguments a server runs `init` with for a hook's request: the folder,
/// the message and the ids it names, and never indexing, an update or a new
/// project, whatever the request says. None without a folder and a message.
#[cfg(any(unix, test))]
fn hook_arguments(request: &Value) -> Option<Value> {
    let folder = request.get("folder_path")?.as_str()?;
    let hint = request.get("context_hint")?.as_str()?;
    if folder.trim().is_empty() || hint.trim().is_empty() {
        return None;
    }
    let mut args = json!({
        "folder_path": folder,
        "context_hint": hint,
        "auto_index": false,
        "auto_update": false,
        "skip_project_creation": true,
    });
    for key in ["workspace_id", "project_id"] {
        if let Some(id) = uuid_of(request.get(key).and_then(Value::as_str)) {
            args[key] = json!(id.to_string());
        }
    }
    Some(args)
}

/// Have the MCP server of the editor session `host_session` run `init` for
/// its first message, and the note for the model; none when there is no such
/// server, or the call fails, answers an error or is not done within
/// [`BUDGET`].
pub(super) async fn run(
    host_session: &str,
    config: &ApiConfig,
    cwd: &str,
    prompt: &str,
) -> Option<String> {
    if prompt.trim().is_empty() {
        return None;
    }
    let path = socket_path(host_session)?;
    let answer = ask_server(&path, &init_arguments(config, cwd, prompt), BUDGET).await?;
    note_from_answer(&answer)
}

/// Send `arguments` to the server listening on `path` and read its answer:
/// `init`'s structured answer, or none.
#[cfg(unix)]
async fn ask_server(path: &Path, arguments: &Value, budget: Duration) -> Option<Value> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let started = tokio::time::Instant::now();
    while !path.exists() {
        if started.elapsed() >= SOCKET_WAIT {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::timeout_at(started + budget, async {
        let mut stream = tokio::net::UnixStream::connect(path).await.ok()?;
        let mut request = serde_json::to_vec(arguments).ok()?;
        request.push(b'\n');
        stream.write_all(&request).await.ok()?;
        stream.shutdown().await.ok()?;
        let mut reply = Vec::new();
        stream
            .take(MAX_ANSWER_BYTES)
            .read_to_end(&mut reply)
            .await
            .ok()?;
        let reply: Value = serde_json::from_slice(&reply).ok()?;
        reply
            .get("answer")
            .filter(|answer| answer.is_object())
            .cloned()
    })
    .await
    .ok()
    .flatten()
}

#[cfg(not(unix))]
async fn ask_server(_path: &Path, _arguments: &Value, _budget: Duration) -> Option<Value> {
    None
}

/// The listening side, run by the stdio server: it removes its socket when
/// the server ends, if the file is still the one it bound. A newer server of
/// the same session (started again, or configured twice) replaces the file,
/// and keeps it when the older one ends.
#[cfg(unix)]
pub(crate) struct Listener {
    path: PathBuf,
    /// The bound socket file's device, inode and change time: an inode number
    /// a filesystem gives again to a newer file does not make it this one.
    bound: Option<(u64, u64, i64, i64)>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;

    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        if self.bound.is_some() && file_identity(&self.path) == self.bound {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Remove the hook-init sockets in `directory` that servers killed by a
/// signal left: a socket at least `age` old that refuses a connection. A
/// socket someone listens on, any other file, and `keep` stay.
#[cfg(unix)]
fn prune_dead_sockets(directory: &Path, keep: &Path, age: Duration) {
    use std::os::unix::fs::FileTypeExt;

    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten().take(MAX_SOCKETS_LOOKED_AT) {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path == keep || !name.starts_with("hook-init-") || !name.ends_with(".sock") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old_enough = meta
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed >= age);
        if !meta.file_type().is_socket() || !old_enough {
            continue;
        }
        if matches!(
            std::os::unix::net::UnixStream::connect(&path),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused
        ) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Listen for the prompt hook of the Claude Code session this stdio server
/// runs for, when the prototype is on: `run_init` runs the server's own
/// `init` with the hook's arguments and gives its structured answer (none
/// when the session is initialized already or the call fails). None when the
/// prototype is off, the server runs for no Claude Code session, or the
/// socket cannot be made.
#[cfg(unix)]
pub(crate) fn serve<F, Fut>(run_init: F) -> Option<Listener>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<Value>> + Send + 'static,
{
    if !enabled() {
        return None;
    }
    let host_session = std::env::var(HOST_SESSION_ENV).ok()?;
    serve_at(socket_path(&host_session)?, run_init)
}

#[cfg(unix)]
fn serve_at<F, Fut>(path: PathBuf, run_init: F) -> Option<Listener>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<Value>> + Send + 'static,
{
    use std::os::unix::fs::PermissionsExt;

    let directory = path.parent()?;
    std::fs::create_dir_all(directory).ok()?;
    let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
    // Sockets of other sessions whose servers were killed by a signal.
    prune_dead_sockets(directory, &path, DEAD_SOCKET_AGE);
    // A socket left by an earlier server of this session: this one answers now.
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path).ok()?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let bound = file_identity(&path);
    let task = tokio::spawn(async move {
        // One request at a time: the session's first message asks once.
        while let Ok((stream, _)) = listener.accept().await {
            answer_request(stream, &run_init).await;
        }
    });
    Some(Listener { path, bound, task })
}

#[cfg(unix)]
async fn answer_request<F, Fut>(mut stream: tokio::net::UnixStream, run_init: &F)
where
    F: Fn(Value) -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut request = Vec::new();
    let read = tokio::time::timeout(
        BUDGET,
        (&mut stream)
            .take(MAX_REQUEST_BYTES + 1)
            .read_to_end(&mut request),
    )
    .await;
    if !matches!(read, Ok(Ok(_))) || request.len() as u64 > MAX_REQUEST_BYTES {
        return;
    }
    let Some(arguments) = serde_json::from_slice::<Value>(&request)
        .ok()
        .as_ref()
        .and_then(hook_arguments)
    else {
        return;
    };
    let answer = run_init(arguments).await;
    let mut reply = serde_json::to_vec(&json!({ "answer": answer })).unwrap_or_default();
    reply.push(b'\n');
    let _ = stream.write_all(&reply).await;
    let _ = stream.shutdown().await;
}

/// The prompt hook's text with the API's opening line, which tells the model
/// to call context first (or init on a session's first message), replaced by
/// [`NOTE_OPENING`]: printed with the hook's note, whose `init` is the
/// message's grounding.
pub(super) fn with_note_opening(text: &str) -> String {
    let mut replaced = false;
    text.split('\n')
        .map(|line| {
            let opening = line.trim_start();
            if !replaced
                && ["[CONTEXTSTREAM] Call ", "[CONTEXTSTREAM] Default: call "]
                    .iter()
                    .any(|start| opening.starts_with(start))
            {
                replaced = true;
                NOTE_OPENING
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A value of the answer in a note: text as it is, an object as its fields
/// (`key=value`; a list or an object by the names it gives), never raw JSON.
fn compact(value: &Value) -> String {
    fn named(value: &Value) -> Option<String> {
        match value {
            Value::String(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
            Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
            Value::Object(_) => {
                text_of(value, &["name", "project_name", "title", "id"]).map(str::to_string)
            }
            Value::Array(items) => {
                let names: Vec<String> = items.iter().filter_map(named).collect();
                (!names.is_empty()).then(|| names.join(","))
            }
            Value::Null => None,
        }
    }
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter_map(|(key, value)| named(value).map(|value| format!("{key}={value}")))
            .collect::<Vec<_>>()
            .join(" "),
        other => named(other).unwrap_or_default(),
    }
}

fn short(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= ITEM_CHARS {
        return text;
    }
    let cut: String = text.chars().take(ITEM_CHARS - 1).collect();
    format!("{cut}…")
}

fn text_of<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn items(answer: &Value, key: &str) -> Vec<Value> {
    answer
        .get(key)
        .and_then(Value::as_array)
        .map(|list| list.iter().take(MAX_ITEMS).cloned().collect())
        .unwrap_or_default()
}

/// What a note says of one notice: its first line, and the lines that say
/// what may not be shared.
fn notice_lines(notice: &str) -> Vec<String> {
    let mut lines = notice
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let mut kept: Vec<String> = lines.next().map(short).into_iter().collect();
    kept.extend(
        lines
            .filter(|line| line.contains("never share") || line.starts_with("transcript_content"))
            .map(short),
    );
    kept
}

/// The note the prompt hook prints after its `init`: the session's ids, the
/// resume hint, and what the answer gives to act on (preferences, matched
/// skills, lessons with their prevention, decisions, the rows that answer
/// the message, a scope or routing that is not settled, a version notice,
/// the answer's notices). None without a session id.
pub(super) fn note_from_answer(answer: &Value) -> Option<String> {
    let id = |key: &str| text_of(answer, &[key]);
    let session_id = id("session_id")?;
    let mut head = format!(
        "{NOTE_TAG} ContextStream ran init for this message, with it as context_hint: this note is its grounding, so call neither init nor context for it. session_id={session_id}"
    );
    for key in ["workspace_id", "project_id"] {
        if let Some(value) = id(key) {
            head.push_str(&format!(" {key}={value}"));
        }
    }
    let mut lines = vec![head];
    if let Some(hint) = id("resume_hint") {
        lines.push(short(hint));
    }
    for key in [
        "project_routing",
        "resolved_scope",
        "scope_resolution",
        "scope_alerts",
        "version_notice",
        "post_compact_restore_error",
    ] {
        let Some(value) = answer.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        // A routing that is settled says nothing to act on.
        if key == "project_routing"
            && value.is_object()
            && !super::user_prompt_submit::hook_project_routing_needs_attention(value)
        {
            continue;
        }
        let text = compact(value);
        if !text.is_empty() {
            lines.push(format!("{key}: {}", short(&text)));
        }
    }
    for preference in items(answer, "user_preferences") {
        if let Some(text) = text_of(&preference, &["title", "content", "summary"])
            .map(str::to_string)
            .or_else(|| preference.as_str().map(str::to_string))
        {
            lines.push(format!("[PREFERENCE] {}", short(&text)));
        }
    }
    let skills: Vec<String> = items(answer, "matched_skills")
        .iter()
        .filter_map(|skill| {
            text_of(skill, &["name", "title"])
                .map(str::to_string)
                .or_else(|| skill.as_str().map(str::to_string))
        })
        .collect();
    if !skills.is_empty() {
        lines.push(format!("[MATCHED_SKILLS] {}", skills.join(", ")));
    }
    for lesson in items(answer, "lessons") {
        if let Some(title) = text_of(&lesson, &["title"]) {
            let prevention = text_of(&lesson, &["prevention"]).unwrap_or("");
            lines.push(format!(
                "[LESSONS_WARNING] {}",
                short(&format!("{title}: {prevention}"))
            ));
        }
    }
    for decision in items(answer, "recent_decisions") {
        if let Some(title) = text_of(&decision, &["title", "summary"]) {
            lines.push(format!("[DECISION] {}", short(title)));
        }
    }
    for row in items(answer, "relevant_context") {
        if let Some(text) = text_of(&row, &["excerpt", "content", "summary", "title"]) {
            lines.push(format!("- {}", short(text)));
        }
    }
    if let Some(notices) = answer.get("notices").and_then(Value::as_array) {
        for notice in notices.iter().filter_map(Value::as_str) {
            lines.extend(notice_lines(notice));
        }
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `init` answer shaped like the 2,048-byte one of the measured
    /// sessions; every value in it is made up.
    fn measured_answer() -> Value {
        json!({
            "account_learning": {"enabled": false, "status_only": true},
            "canonical_index_ready": true,
            "checkout_scope_confirmed": false,
            "more": "init(detail=\"full\") initializes again and returns everything; pass context_hint and include_* again for the same grounding, and folder_path or the ids too on a connection without a session. Left out or shortened: acceleration_layer, activation_telemetry, atlas_remote_layer, connected_integrations, initialized_at, overdue_reminders_count, project, project_brief, project_routing, resolved_scope, rules_reminder, stale_reminders_count, workspace, workspace_resolution",
            "notices": [
                "Project index is ready (1200 files indexed, last committed generation 10h old). Canonical semantic search is available. The hosted service did not confirm this exact checkout overlay, so uncommitted or very recent worktree changes may not yet be included. This is not a missing-index condition. Keep hosted MCP configured and run `project(action=\"index\")` to request a managed sync-bridge refresh, then verify with `project(action=\"index_status\")`.",
                "[ACCOUNT_CONTEXT]\nactive_mode=team preference=auto\naccount_type=team selected_context=team team_membership=true\neffective_plan=team\nteam_capabilities=team_tasks, team_todos, team_docs, team_discussions\ntranscript_content=owner_only (topic metadata may be team-visible; never share transcript bodies)\ncontext_source=Heuristic"
            ],
            "project": {"id": "22222222-2222-4222-8222-222222222222", "name": "example-app"},
            "project_id": "22222222-2222-4222-8222-222222222222",
            "resume_hint": "Session id: 33333333-3333-4333-8333-333333333333. To resume the previous session, call session(action=\"resume\", session_id=\"33333333-3333-4333-8333-333333333333\").",
            "run_progress": {"agent": {"client": "claude-code", "id": "claude-code:00000000", "name": "Claude Code 0000", "runtime": "mcp"}, "session": "s-0000000000000000"},
            "session_id": "33333333-3333-4333-8333-333333333333",
            "workspace": {"id": "11111111-1111-4111-8111-111111111111", "name": "Example Team"},
            "workspace_id": "11111111-1111-4111-8111-111111111111"
        })
    }

    #[test]
    fn the_prototype_is_off_unless_turned_on() {
        assert!(!enabled_from(None));
        assert!(!enabled_from(Some("off")));
        assert!(!enabled_from(Some("")));
        assert!(enabled_from(Some(" On ")));
        assert!(enabled_from(Some("1")));
    }

    #[test]
    fn the_hook_init_call_carries_the_message_and_never_indexes_or_creates() {
        let config = ApiConfig {
            api_key: "key".to_string(),
            api_url: "https://api.example.invalid".to_string(),
            workspace_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
            project_id: Some("not-an-id".to_string()),
        };
        let args = init_arguments(
            &config,
            "/work/example-app",
            "Where is the retry policy configured?",
        );
        assert_eq!(args["folder_path"], "/work/example-app");
        assert_eq!(
            args["context_hint"],
            "Where is the retry policy configured?"
        );
        let token = format!("{}{}", "ghp_", "a7Kq2Zr9".repeat(5));
        assert_eq!(
            init_arguments(&config, "/work", &format!("push with {token}"))["context_hint"],
            "push with [redacted-credential]"
        );
        assert_eq!(args["workspace_id"], "11111111-1111-4111-8111-111111111111");
        assert!(args.get("project_id").is_none(), "{args}");
        assert_eq!(args["auto_index"], false);
        assert_eq!(args["auto_update"], false);
        assert_eq!(args["skip_project_creation"], true);
    }

    /// The note keeps what the model uses of the answer and is a third of its
    /// size: the ids, the resume hint, the index state and the line on what
    /// may not be shared.
    #[test]
    fn the_note_keeps_the_ids_the_resume_hint_and_what_to_act_on() {
        let answer = measured_answer();
        let note = note_from_answer(&answer).expect("a note");
        assert!(note.starts_with(NOTE_TAG), "{note}");
        assert!(
            note.contains("call neither init nor context for it"),
            "{note}"
        );
        for kept in [
            "session_id=33333333-3333-4333-8333-333333333333",
            "workspace_id=11111111-1111-4111-8111-111111111111",
            "project_id=22222222-2222-4222-8222-222222222222",
            "session(action=\"resume\", session_id=\"33333333-3333-4333-8333-333333333333\")",
            "Project index is ready (1200 files indexed",
            "never share transcript bodies",
        ] {
            assert!(note.contains(kept), "the note lost {kept}: {note}");
        }
        assert!(!note.contains("Left out or shortened"), "{note}");
        let answer_bytes = answer.to_string().len();
        assert!(
            note.len() * 2 < answer_bytes,
            "note {} bytes, answer {answer_bytes}",
            note.len()
        );

        // What the answer gives to act on comes through.
        let mut answer = answer;
        answer["lessons"] = json!([{"title": "Run the migration tests first", "prevention": "Run them before any schema change", "severity": "high"}]);
        answer["recent_decisions"] =
            json!([{"id": "d1", "title": "Retries back off exponentially"}]);
        answer["relevant_context"] =
            json!([{"excerpt": "The retry policy is in the queue settings", "source": "decision"}]);
        answer["project_routing"] = json!({"status": "ambiguous", "candidates": ["a", "b"]});
        let note = note_from_answer(&answer).expect("a note");
        for kept in [
            "[LESSONS_WARNING] Run the migration tests first: Run them before any schema change",
            "[DECISION] Retries back off exponentially",
            "- The retry policy is in the queue settings",
            // A scope to settle is said in its fields, not as JSON.
            "project_routing: candidates=a,b status=ambiguous",
        ] {
            assert!(note.contains(kept), "the note lost {kept}: {note}");
        }
        assert!(!note.contains("{\""), "{note}");
        // A settled routing says nothing to act on.
        answer["project_routing"] = json!({"status": "confirmed", "current_project_id": "p"});
        let note = note_from_answer(&answer).expect("a note");
        assert!(!note.contains("project_routing"), "{note}");
        // No session id: no note, and the model calls init itself.
        assert!(note_from_answer(&json!({"workspace_id": "w"})).is_none());
    }

    /// The server's socket is named for the editor session, by a digest:
    /// never the session's id itself.
    #[test]
    fn the_socket_is_named_for_the_session_by_a_digest() {
        let home = Path::new("/home/someone");
        let one = socket_path_in(home, "session-one").expect("a path");
        assert!(
            one.starts_with("/home/someone/.contextstream/run"),
            "{one:?}"
        );
        let name = one.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("hook-init-") && name.ends_with(".sock"),
            "{name}"
        );
        assert!(!name.contains("session-one"), "{name}");
        assert_eq!(socket_path_in(home, " session-one\n"), Some(one.clone()));
        assert_ne!(socket_path_in(home, "session-two"), Some(one));
        assert_eq!(socket_path_in(home, "  "), None);
    }

    /// Whatever a request to the server says, its `init` never indexes,
    /// updates or creates a project, and it carries only ids that are ids.
    #[test]
    fn a_hook_request_never_indexes_updates_or_creates() {
        let project = "22222222-2222-4222-8222-222222222222";
        let args = hook_arguments(&json!({
            "folder_path": "/work/example-app",
            "context_hint": "Where is the retry policy configured?",
            "auto_index": true,
            "auto_update": true,
            "skip_project_creation": false,
            "force": true,
            "workspace_id": "not-an-id",
            "project_id": project,
        }))
        .expect("arguments");
        assert_eq!(
            args,
            json!({
                "folder_path": "/work/example-app",
                "context_hint": "Where is the retry policy configured?",
                "auto_index": false,
                "auto_update": false,
                "skip_project_creation": true,
                "project_id": project,
            })
        );
        assert!(hook_arguments(&json!({"folder_path": "/w"})).is_none());
        assert!(hook_arguments(&json!({"folder_path": " ", "context_hint": "q"})).is_none());
        assert!(hook_arguments(&json!(["/w", "q"])).is_none());
    }

    /// With the note printed, the API's opening line no longer tells the
    /// model to call context first, or init on the first message.
    #[test]
    fn the_note_replaces_the_apis_opening_line() {
        let lesson = "[LESSONS_WARNING] Run the migration tests first";
        for opening in [
            "[CONTEXTSTREAM] Call mcp__contextstream__context(user_message=\"...\") first (a session's first message: init with context_hint instead). Code search: search(mode=\"auto\").",
            "[CONTEXTSTREAM] Default: call mcp__contextstream__context(user_message=\"...\") first. For quick read-only turns with fresh context and no state-changing actions, direct read-only calls are allowed.",
        ] {
            let text = with_note_opening(&format!("{opening}\n{lesson}\n{opening}"));
            assert_eq!(text, format!("{NOTE_OPENING}\n{lesson}\n{opening}"));
            assert!(!NOTE_OPENING.contains("first message"), "{NOTE_OPENING}");
        }
        assert_eq!(with_note_opening(lesson), lesson);
    }

    /// The prompt hook asks the session's server to run `init` and reads its
    /// answer; with no server, or a server that runs none, it gets nothing,
    /// and soon.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_hook_asks_its_sessions_server_for_init_and_reads_the_answer() {
        use std::sync::{Arc, Mutex};

        let home = tempfile::tempdir().expect("a home");
        let path = socket_path_in(home.path(), "session-one").expect("a path");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let listener = serve_at(path.clone(), move |arguments: Value| {
            seen.lock().unwrap().push(arguments);
            async { Some(json!({"session_id": "33333333-3333-4333-8333-333333333333"})) }
        })
        .expect("the server listens");
        let config = ApiConfig {
            api_key: String::new(),
            api_url: String::new(),
            workspace_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
            project_id: None,
        };
        let request = init_arguments(&config, "/work/example-app", "Where is it?");
        let answer = ask_server(&path, &request, BUDGET).await;
        assert_eq!(
            answer,
            Some(json!({"session_id": "33333333-3333-4333-8333-333333333333"}))
        );
        assert_eq!(
            *asked.lock().unwrap(),
            vec![hook_arguments(&request).unwrap()]
        );
        // The server ends: its socket goes with it, and the hook gets nothing.
        drop(listener);
        assert!(!path.exists(), "{path:?}");
        let started = std::time::Instant::now();
        assert_eq!(ask_server(&path, &request, BUDGET).await, None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );

        // A server whose session is initialized already runs no init.
        let _listener =
            serve_at(path.clone(), |_arguments: Value| async { None }).expect("the server listens");
        assert_eq!(ask_server(&path, &request, BUDGET).await, None);
    }

    /// Two servers of one session: the newer one replaces the socket, and the
    /// older one, when it ends, leaves the newer one's socket where it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_that_ends_leaves_a_newer_servers_socket() {
        let home = tempfile::tempdir().expect("a home");
        let path = socket_path_in(home.path(), "session-one").expect("a path");
        let older = serve_at(path.clone(), |_arguments: Value| async { None }).expect("older");
        let older_socket = file_identity(&path);
        let newer = serve_at(path.clone(), |_arguments: Value| async { None }).expect("newer");
        let newer_socket = file_identity(&path);
        assert_ne!(older_socket, newer_socket);
        drop(older);
        assert_eq!(file_identity(&path), newer_socket, "{path:?}");
        drop(newer);
        assert!(!path.exists(), "{path:?}");
    }

    /// A socket file at `path` that nobody listens on, as a server killed by a
    /// signal leaves one: bound, never listened on, and closed. (A listener
    /// bound and dropped here would not do: a process another test forks at
    /// that moment holds a copy of it until it runs its program, and the
    /// socket answers connections meanwhile.)
    #[cfg(unix)]
    fn dead_socket(path: &Path) {
        use std::os::unix::ffi::OsStrExt;

        let bytes = path.as_os_str().as_bytes();
        // SAFETY: a plain socket, bound to an address that holds the whole
        // path and its terminating zero, and closed.
        unsafe {
            let socket = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(socket >= 0, "{}", std::io::Error::last_os_error());
            let mut address: libc::sockaddr_un = std::mem::zeroed();
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            assert!(bytes.len() < address.sun_path.len(), "{path:?}");
            for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
                *slot = *byte as libc::c_char;
            }
            let length = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
            let bound = libc::bind(
                socket,
                (&address as *const libc::sockaddr_un).cast(),
                length as libc::socklen_t,
            );
            let error = std::io::Error::last_os_error();
            libc::close(socket);
            assert_eq!(bound, 0, "{path:?}: {error}");
        }
    }

    /// Set `path`'s modification time `age` in the past, without opening the
    /// file (a socket file cannot be opened).
    #[cfg(unix)]
    fn backdate(path: &Path, age: Duration) {
        use std::os::unix::ffi::OsStrExt;

        let since = (std::time::SystemTime::now() - age)
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970");
        let time = libc::timespec {
            tv_sec: since.as_secs() as libc::time_t,
            tv_nsec: since.subsec_nanos() as _,
        };
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("a path");
        // SAFETY: a NUL-terminated path and two timespecs that outlive the call.
        let set =
            unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), [time, time].as_ptr(), 0) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    }

    /// A starting server removes the sockets servers killed by a signal left,
    /// at least a minute old, and nothing else. Each file's age and state are
    /// set, never left to the timing of the test or of the tests beside it.
    #[cfg(unix)]
    #[test]
    fn a_starting_server_removes_only_the_sockets_nobody_listens_on() {
        let home = tempfile::tempdir().expect("a home");
        let directory = home.path().join(".contextstream").join("run");
        std::fs::create_dir_all(&directory).unwrap();
        let at = |name: &str| directory.join(name);
        let old = DEAD_SOCKET_AGE * 2;
        // A server killed by a signal two minutes ago: its socket refuses
        // connections, and it is old enough.
        dead_socket(&at("hook-init-dead.sock"));
        backdate(&at("hook-init-dead.sock"), old);
        // One killed a moment ago, or still starting: too young.
        dead_socket(&at("hook-init-young.sock"));
        // A server still running, started two minutes ago.
        let _live = std::os::unix::net::UnixListener::bind(at("hook-init-live.sock")).unwrap();
        backdate(&at("hook-init-live.sock"), old);
        // The starting server's own, another program's socket, and a file.
        for other in ["hook-init-own.sock", "other.sock"] {
            dead_socket(&at(other));
            backdate(&at(other), old);
        }
        std::fs::write(at("hook-init-file.sock"), "").unwrap();
        backdate(&at("hook-init-file.sock"), old);

        prune_dead_sockets(&directory, &at("hook-init-own.sock"), DEAD_SOCKET_AGE);
        assert!(!at("hook-init-dead.sock").exists());
        for kept in [
            "hook-init-young.sock",
            "hook-init-live.sock",
            "hook-init-own.sock",
            "other.sock",
            "hook-init-file.sock",
        ] {
            assert!(at(kept).exists(), "{kept} was removed");
        }
    }
}
