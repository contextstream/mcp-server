//! Opt-in prototype (ticket f2ef22bd): the prompt hook runs `init` for a
//! session's first message, so the model does not write the call.
//!
//! In the measured sessions (Claude Code 2.1.337) the model wrote `init`'s
//! arguments in its first call: about 176 output tokens a session (two UUIDs,
//! the folder and the whole prompt again as `context_hint`), about 1.5 s at
//! the model's 8.4 ms a token, and the 2,048-byte answer then went back to the
//! model in every later call (about 2,900 tokens a session). The call ran
//! beside the first search, so no model call is saved.
//!
//! With `CONTEXTSTREAM_HOOK_INIT=on` the prompt hook makes the same `init`
//! call in this process for the session's first message, with the message as
//! `context_hint` (no indexing, no update, no new project), clears the
//! session's init gate, and prints [`note_from_answer`]: the ids, the resume
//! hint and what the answer gives to act on. When the call fails or takes
//! longer than [`BUDGET`], nothing is printed and the session goes on as
//! before: the session-start text still names the call. A session that sends
//! no prompt keeps today's path.

use std::sync::Arc;
use std::time::Duration;

use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_tools::registry::ToolHandler;
use serde_json::{json, Value};

use super::common::ApiConfig;

/// The setting that turns the prototype on (off as shipped).
pub(super) const ENV: &str = "CONTEXTSTREAM_HOOK_INIT";

/// How long the prompt hook waits for `init` before it leaves the call to the
/// model.
pub(super) const BUDGET: Duration = Duration::from_millis(2_500);

/// How a note opens; the session-start text names it.
pub(super) const NOTE_TAG: &str = "[CONTEXTSTREAM INIT]";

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

/// `init`'s arguments for the session's first message: the folder, the ids
/// its config names, the message, and nothing that indexes, updates or
/// creates a project from a hook.
pub(super) fn init_arguments(config: &ApiConfig, cwd: &str, prompt: &str) -> Value {
    let mut args = json!({
        "folder_path": cwd,
        "context_hint": prompt,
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

/// Run `init` for the session's first message and the note for the model;
/// none when it fails, answers an error or is not done within [`BUDGET`].
pub(super) async fn run(config: &ApiConfig, cwd: &str, prompt: &str) -> Option<String> {
    if config.api_key.trim().is_empty() || prompt.trim().is_empty() {
        return None;
    }
    let client_config = mcp_types::config::Config {
        api_url: config.api_url.clone(),
        api_key: Some(config.api_key.clone()),
        default_workspace_id: uuid_of(config.workspace_id.as_deref()),
        default_project_id: uuid_of(config.project_id.as_deref()),
        ..mcp_types::config::Config::default()
    };
    let client = ContextStreamClient::new(client_config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), client_config));
    let tool = mcp_tools::domains::session::InitTool::new(client, session);
    let answer = tokio::time::timeout(BUDGET, tool.execute(init_arguments(config, cwd, prompt)))
        .await
        .ok()?
        .ok()?;
    if answer.is_error {
        return None;
    }
    note_from_answer(answer.structured_content.as_ref()?)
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
        "{NOTE_TAG} ContextStream ran init for this message, with it as context_hint: do not call init. session_id={session_id}"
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
        if let Some(value) = answer.get(key).filter(|value| !value.is_null()) {
            let text = value
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| value.to_string());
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
        assert!(note.contains("do not call init"), "{note}");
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
            "project_routing: {",
        ] {
            assert!(note.contains(kept), "the note lost {kept}: {note}");
        }
        // No session id: no note, and the model calls init itself.
        assert!(note_from_answer(&json!({"workspace_id": "w"})).is_none());
    }
}
