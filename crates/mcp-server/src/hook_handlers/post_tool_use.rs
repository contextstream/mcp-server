//! PostToolUse hook handler.
//!
//! Indexes files after Edit/Write/NotebookEdit operations for real-time search updates.
//! Supports multiple editor formats: Claude Code, Cursor, Cline/Roo/Kilo.

use anyhow::Result;
use mcp_client::{ContextStreamClient, TargetedFileDecision};
use mcp_session::auto_init::{checkout_binding_workspace, persist_folder_mapping};
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use uuid::Uuid;

use super::common::extract_cwd;
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// Stale local index threshold used by hosted-remote init bridging.
const STALE_THRESHOLD_HOURS: i64 = 24 * 7;

/// Cheap path-only pre-check matching the full scan's filename and
/// directory-pruning exclusions (no disk I/O, safe under ledger locks and for
/// deleted paths). Exact selection (ignore files, size cap, binary and
/// secret-content filters) is enforced by
/// `ContextStreamClient::targeted_text_file_decision`.
pub(crate) fn path_may_be_indexed(root: Option<&str>, path: &str) -> bool {
    let candidate = Path::new(path);
    let Some(name) = candidate.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if ContextStreamClient::should_skip_file(name, false) {
        return false;
    }
    if let Some(root) = root.filter(|root| !root.trim().is_empty()) {
        if let Ok(relative) = candidate.strip_prefix(root) {
            if relative.as_os_str().is_empty() {
                return false;
            }
            let pruned = relative.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::Normal(part)
                        if part
                            .to_str()
                            .is_some_and(ContextStreamClient::should_skip_ingest_directory)
                )
            });
            if pruned {
                return false;
            }
        }
    }
    true
}

/// Extract tool name from any editor format.
fn extract_tool_name(input: &Value) -> String {
    let hook_event_name = input
        .get("hook_event_name")
        .or_else(|| input.get("hookEventName"))
        .or_else(|| input.get("agent_action_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if !hook_event_name.is_empty() {
        match hook_event_name.to_ascii_lowercase().as_str() {
            "post_write_code" => return "Write".to_string(),
            "post_mcp_tool_use" => {}
            _ => {}
        }
    }

    input
        .get("tool_name")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("toolName").and_then(|v| v.as_str()))
        .or_else(|| input.get("mcp_tool_name").and_then(|v| v.as_str()))
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("mcp_tool_name"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| input.get("tool").and_then(|v| v.as_str()))
        .or_else(|| {
            input
                .get("tool")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_string()
}

/// Extract tool input from any editor format.
fn extract_tool_input(input: &Value) -> Value {
    if let Some(tool_info) = input.get("tool_info") {
        let hook_event_name = input
            .get("hook_event_name")
            .or_else(|| input.get("hookEventName"))
            .or_else(|| input.get("agent_action_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if hook_event_name.to_ascii_lowercase().as_str() == "post_write_code" {
            return serde_json::json!({
                "path": tool_info.get("file_path").and_then(|v| v.as_str()).unwrap_or(""),
            });
        }
    }

    input
        .get("tool_input")
        .or_else(|| input.get("parameters"))
        .or_else(|| input.get("toolParameters"))
        .or_else(|| input.get("args"))
        .or_else(|| input.get("arguments"))
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("mcp_tool_arguments"))
        })
        .or_else(|| input.get("tool").and_then(|v| v.get("parameters")))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Extract tool response from any editor format.
fn extract_tool_response(input: &Value) -> Value {
    input
        .get("tool_response")
        .or_else(|| input.get("toolResponse"))
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|value| value.get("tool_response"))
        })
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

fn extract_mcp_server_name(input: &Value) -> String {
    input
        .get("mcp_server_name")
        .and_then(|v| v.as_str())
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("mcp_server_name"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_string()
}

fn is_contextstream_server_call(server_name: &str, tool_name: &str) -> bool {
    server_name.to_ascii_lowercase().contains("contextstream")
        || super::durable_paths::is_contextstream_mcp_tool_name(tool_name)
}

fn normalize_contextstream_tool_name(tool_name: &str) -> String {
    super::durable_paths::normalize_contextstream_tool_name(tool_name.trim())
}

fn contextstream_action(tool_input: &Value) -> String {
    tool_input
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn contextstream_kind(tool_input: &Value) -> String {
    tool_input
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn tool_call_succeeded(tool_response: &Value) -> bool {
    let has_response_evidence = match tool_response {
        Value::Object(object) => !object.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(value) => !value.trim().is_empty(),
        _ => false,
    };
    has_response_evidence && !says_it_failed(tool_response)
}

/// Whether the answer says that the call failed. No answer says nothing.
fn says_it_failed(tool_response: &Value) -> bool {
    let is_error = tool_response
        .get("isError")
        .or_else(|| tool_response.get("is_error"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    is_error || tool_response.get("error").is_some()
}

/// The host editor's session id (top-level `session_id`/`sessionId`).
fn host_session_id(input: &Value) -> Option<String> {
    ["session_id", "sessionId"].iter().find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

/// The workspace/project an `init` or `context` result resolved. MCP results
/// reach hooks as structured content, a JSON string, or text content blocks.
/// The first text block of a content array.
fn first_text_block(blocks: &Value) -> Option<String> {
    blocks
        .as_array()?
        .iter()
        .find_map(|block| block.get("text").and_then(Value::as_str))
        .map(str::to_string)
}

/// The words a tool result carries: a bare string, the first text block of a
/// content array, or of the MCP `{"content": [...]}` object.
fn response_text(tool_response: &Value) -> Option<String> {
    tool_response
        .as_str()
        .map(str::to_string)
        .or_else(|| first_text_block(tool_response))
        .or_else(|| tool_response.get("content").and_then(first_text_block))
}

/// The JSON object a tool result carries: structured content, a bare object,
/// or JSON in a text block (a content array, a JSON string, or the MCP
/// `{"content": [...]}` object).
fn response_json(tool_response: &Value) -> Option<Value> {
    let payload = tool_response_payload(tool_response);
    if payload.is_object() {
        let names_ids = ["session_id", "workspace_id", "resolved_scope"]
            .iter()
            .any(|key| payload.get(*key).is_some());
        if names_ids || payload.get("content").is_none() {
            return Some(payload.clone());
        }
    }
    let text = payload
        .as_str()
        .map(str::to_string)
        .or_else(|| first_text_block(payload))
        .or_else(|| payload.get("content").and_then(first_text_block))?;
    serde_json::from_str(&text).ok()
}

/// The scope a ContextStream result names, as an object: the JSON it
/// carries ([`response_json`]); for `init` and `context`, else the scope line
/// their own text ends with. `context` answers in text only, and so does a
/// stdio server's `init`; that line is then all a hook has of the session's
/// ids and related projects.
///
/// The line is read from no other tool's result: the text of a working-set
/// result, like most of a `context` text, is stored text (coordination
/// notices, transcripts, memory), which can quote a scope line. Of a text only
/// the final line is read, by
/// [`ScopeLine::of_answer`](mcp_tools::domains::scope_line::ScopeLine::of_answer),
/// which takes nothing that is not that tool's own, whole, well-formed line.
fn response_scope_json(normalized_tool_name: &str, tool_response: &Value) -> Option<Value> {
    response_json(tool_response).or_else(|| {
        let text = response_text(tool_response_payload(tool_response))
            .or_else(|| response_text(tool_response))?;
        mcp_tools::domains::scope_line::ScopeLine::of_answer(normalized_tool_name, &text)
            .map(|line| line.to_value())
    })
}

/// Whether an `init` result says, by the line its own text ends with, that
/// the server's session has no scope now: `contextstream-scope: none`, or a
/// scope line that names neither a workspace nor a project. `init` writes
/// that line itself, last, on every transport, so it is read whether or not
/// the result also carries structured content.
fn init_names_no_scope(tool_response: &Value) -> bool {
    let Some(text) = response_text(tool_response_payload(tool_response))
        .or_else(|| response_text(tool_response))
    else {
        return false;
    };
    let last = text.trim_end().rsplit('\n').next().unwrap_or_default();
    last == mcp_tools::domains::scope_line::NONE_LINE
        || mcp_tools::domains::scope_line::ScopeLine::parse(&text)
            .is_some_and(|line| line.workspace_id.is_none() && line.project_id.is_none())
}

/// The ContextStream session id an `init` or `context` call worked under, if
/// it is a plain token: what `init` answers with; for `context` the id it was
/// given, else the one its answer names (its session was started without an
/// `init` of the agent's, whose answer the hooks would have seen).
fn session_id_of_call(tool: &str, tool_input: &Value, tool_response: &Value) -> Option<String> {
    let plain = |object: &Value| {
        object
            .get("session_id")
            .and_then(Value::as_str)
            .and_then(super::durable_capture::plain_session_id)
    };
    (tool == "context")
        .then(|| plain(tool_input))
        .flatten()
        .or_else(|| plain(&response_scope_json(tool, tool_response)?))
}

/// The workspace and project the result of `normalized_tool_name` resolved
/// (see [`response_scope_json`] for where it is read from).
fn resolved_scope_from_response(
    normalized_tool_name: &str,
    tool_response: &Value,
) -> Option<(Uuid, Option<Uuid>)> {
    let object = response_scope_json(normalized_tool_name, tool_response)?;
    let pick = |key: &str| {
        object
            .get(key)
            .or_else(|| {
                object
                    .get("resolved_scope")
                    .and_then(|scope| scope.get(key))
            })
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
    };
    Some((pick("workspace_id")?, pick("project_id")))
}

fn completes_session_init(normalized_tool_name: &str, tool_response: &Value) -> bool {
    matches!(normalized_tool_name, "init" | "context") && tool_call_succeeded(tool_response)
}

/// Whether the Git checkout at `cwd` lacks a verified link to the project the
/// server resolved for it. Folders outside Git and agents' task worktrees are
/// never linked automatically, so they need no audit.
fn needs_link_audit(cwd: &str, workspace_id: Uuid, project_id: Option<Uuid>) -> bool {
    let Some(layout) = mcp_session::checkout_repository_layout(cwd) else {
        return false;
    };
    let root = layout.repository_root.to_string_lossy().to_string();
    if crate::link::is_agent_worktree(&root) {
        return false;
    }
    !project_id.is_some_and(|project_id| {
        mcp_session::auto_init::checkout_binding_matches(&root, Some(workspace_id), project_id)
    })
}

fn contextstream_post_tool_nudge(
    normalized_tool_name: &str,
    action: &str,
    kind: &str,
    tool_response: &Value,
) -> Option<String> {
    if !tool_call_succeeded(tool_response) {
        return None;
    }
    // Every reminder but the saved handoff's is shown once per session (see
    // `once_per_session_token`), and only where it can be acted on.
    match normalized_tool_name {
        // Where links are written: reading plans needs no reminder.
        "session" if matches!(action, "capture_plan" | "update_plan") => Some(
            "Plan refs reminder: linked_items use indexed refs. Preferred kinds: doc, diagram, runbook, handoff (kind+id required; snapshots optional). Team cues should be read from context/instructions fields first."
                .to_string(),
        ),
        // Where links are written: reading tickets needs no reminder.
        "entity" if kind == "ticket" && matches!(action, "create" | "update") => Some(
            "Ticket refs reminder: linked_items support diagram. Keep links in indexed-ref form (kind+id; optional title/status/updated snapshots), not URL-only links. Team cues should be read from context/instructions fields first."
                .to_string(),
        ),
        "entity" if kind == "handoff" && matches!(action, "create" | "update") => Some(
            "Canonical handoff saved. Do not create HANDOFF.md or a paste-only prompt as a substitute. If the user also requested a portable bundle, capsule, or share link, create a session capsule now and return both the handoff and capsule results."
                .to_string(),
        ),
        // Where a skill is chosen from results; sharing has PreToolUse's
        // reminder, and a skill being run is already chosen.
        "skill" if matches!(action, "list" | "get") => Some(
            "Skill governance cues are in these results (scope/visibility/workspace/owner when available): prefer them when choosing a shared team skill to reuse. Context/instructions remain the primary source for broad team guidance."
                .to_string(),
        ),
        _ => None,
    }
}

/// How much of a saved item's content stands in for a title it lacks.
const SELF_AUTHORED_CONTENT_CHARS: usize = 40;

/// The title of the lesson, preference or decision this call saves (the
/// first `SELF_AUTHORED_CONTENT_CHARS` characters of its content when it has
/// no title), which the mid-run poll must not play back to the session as
/// news. `None` for any other call.
fn self_authored_title(normalized_tool_name: &str, tool_input: &Value) -> Option<String> {
    let lowercase = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| tool_input.get(*key).and_then(Value::as_str))
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default()
    };
    let action = contextstream_action(tool_input);
    let is_decision = || lowercase(&["event_type", "eventType"]) == "decision";
    let saves = match (normalized_tool_name, action.as_str()) {
        ("session", "capture_lesson" | "remember")
        | ("session_capture_lesson" | "session_remember", _) => true,
        ("session", "capture")
        | ("memory", "create_event")
        | ("session_capture" | "memory_create_event", _) => is_decision(),
        ("memory", "create_node") => matches!(
            lowercase(&["node_type", "nodeType"]).as_str(),
            "preference" | "lesson" | "decision"
        ),
        _ => false,
    };
    if !saves {
        return None;
    }
    let text = |key: &str| {
        tool_input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    text("title").map(str::to_string).or_else(|| {
        text("content").map(|content| content.chars().take(SELF_AUTHORED_CONTENT_CHARS).collect())
    })
}

/// The token under which a post-tool reminder is shown at most once per
/// session, one for each tool and reminder; `None` for one shown every time
/// it applies (a saved handoff's next step is news with every save).
fn once_per_session_token(
    normalized_tool_name: &str,
    action: &str,
    kind: &str,
) -> Option<&'static str> {
    match (normalized_tool_name, action, kind) {
        ("entity", _, "ticket") => Some("post-tool-nudge:entity:ticket"),
        ("session", "capture_plan" | "update_plan", _) => Some("post-tool-nudge:session:plan-refs"),
        ("skill", "list" | "get", _) => Some("post-tool-nudge:skill:governance"),
        _ => None,
    }
}

fn absolute_path_from(path: &str, cwd: &str) -> String {
    if Path::new(path).is_absolute() {
        path.to_string()
    } else {
        Path::new(cwd).join(path).to_string_lossy().to_string()
    }
}

fn first_uuid(value: &Value, keys: &[&str]) -> Option<Uuid> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|v| v.as_str())
            .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
    })
}

fn nested_string(value: &Value, parent: &str, child: &str) -> Option<String> {
    value
        .get(parent)
        .and_then(|v| v.get(child))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn tool_response_payload(tool_response: &Value) -> &Value {
    tool_response
        .get("structuredContent")
        .or_else(|| tool_response.get("structured_content"))
        .filter(|value| !value.is_null())
        .unwrap_or(tool_response)
}

fn normalize_project_folder(path: &str, cwd: &str) -> Option<String> {
    let candidate = absolute_path_from(path, cwd);
    let candidate_path = Path::new(&candidate);
    if candidate_path.is_dir() {
        return std::fs::canonicalize(candidate_path)
            .ok()
            .map(|resolved| resolved.to_string_lossy().to_string())
            .or(Some(candidate));
    }

    candidate_path
        .parent()
        .filter(|parent| parent.is_dir())
        .and_then(|parent| {
            std::fs::canonicalize(parent)
                .ok()
                .map(|resolved| resolved.to_string_lossy().to_string())
                .or_else(|| Some(parent.to_string_lossy().to_string()))
        })
}

/// Build an authenticated client targeting the resolved project. Used by the
/// hook ingest paths so pushes go through [`ContextStreamClient::ingest_files_from_hook`]
/// (carrying validated checkout + machine provenance) instead of a hand-rolled
/// POST.
pub(crate) fn build_hook_client(cfg: &ProjectConfig) -> ContextStreamClient {
    let config = mcp_types::Config {
        api_url: cfg.api_url.clone(),
        api_key: Some(cfg.api_key.clone()),
        default_workspace_id: Some(cfg.workspace_id),
        default_project_id: Some(cfg.project_id),
        ..Default::default()
    };
    ContextStreamClient::new(config)
}

/// Automatic hook pushes must never request destructive project re-rooting.
///
/// One canonical project can legitimately have active checkouts on multiple
/// machines and in multiple linked worktrees. Checkout provenance lets the
/// backend reconcile those overlays; a local cache miss is not evidence that
/// another checkout's rows are stale or foreign.
pub(crate) fn should_reroot_push(_local_root: &str) -> bool {
    false
}

fn hosted_remote_transport_enabled() -> bool {
    let Some(marker_path) =
        dirs::home_dir().map(|h| h.join(".contextstream").join("setup-transport-mode"))
    else {
        return false;
    };

    std::fs::read_to_string(marker_path)
        .ok()
        .map(|value| value.trim().eq_ignore_ascii_case("remote"))
        .unwrap_or(false)
}

fn current_binary_path() -> Option<String> {
    let path = std::env::current_exe().ok()?;
    let raw = path.to_string_lossy();
    if raw.is_empty() {
        return None;
    }

    if let Some(stripped) = raw.strip_suffix(" (deleted)") {
        return Path::new(stripped).exists().then(|| stripped.to_string());
    }

    Some(raw.to_string())
}

#[derive(Debug, Clone)]
struct LocalIndexScope {
    folder_path: String,
    workspace_id: Option<Uuid>,
    workspace_name: Option<String>,
    project_id: Option<Uuid>,
    project_name: Option<String>,
}

fn consistent_uuid_source(
    value: &Value,
    keys: &[&str],
    nested_parent: &str,
) -> Option<Option<Uuid>> {
    let mut observed = Vec::new();
    for key in keys {
        if let Some(raw_value) = value.get(*key).filter(|value| !value.is_null()) {
            let raw = raw_value.as_str()?;
            observed.push(Uuid::parse_str(raw.trim()).ok()?);
        }
    }
    if let Some(raw_value) = value
        .get(nested_parent)
        .and_then(|nested| nested.get("id"))
        .filter(|value| !value.is_null())
    {
        let raw = raw_value.as_str()?;
        observed.push(Uuid::parse_str(raw.trim()).ok()?);
    }
    let first = observed.first().copied();
    observed
        .iter()
        .all(|candidate| Some(*candidate) == first)
        .then_some(first)
}

fn optional_source_agrees(authoritative: Uuid, candidate: Option<Uuid>) -> bool {
    candidate.is_none_or(|candidate| candidate == authoritative)
}

fn read_verified_local_scope(folder_path: &str) -> Option<LocalIndexScope> {
    let root = std::fs::canonicalize(folder_path).ok()?;
    let content = std::fs::read_to_string(root.join(".contextstream/config.json")).ok()?;
    let config: Value = serde_json::from_str(&content).ok()?;
    let project_id = first_uuid(&config, &["project_id", "projectId"])?;
    let workspace_id = first_uuid(&config, &["workspace_id", "workspaceId"])?;
    if checkout_binding_workspace(root.to_string_lossy().as_ref(), project_id) != Some(workspace_id)
    {
        return None;
    }
    Some(LocalIndexScope {
        folder_path: root.to_string_lossy().into_owned(),
        workspace_id: Some(workspace_id),
        workspace_name: config
            .get("workspace_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        project_id: Some(project_id),
        project_name: config
            .get("project_name")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn resolve_local_index_scope(
    tool_input: &Value,
    tool_response: &Value,
    cwd: &str,
) -> Option<LocalIndexScope> {
    let path_hint = tool_input
        .get("path")
        .or_else(|| tool_input.get("folder_path"))
        .or_else(|| tool_input.get("folderPath"))
        .and_then(|v| v.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(cwd);
    let folder_path = normalize_project_folder(path_hint, cwd)?;
    let response = tool_response_payload(tool_response);
    for response_source in [tool_response, response] {
        if let Some(response_path) = response_source
            .get("path")
            .or_else(|| response_source.get("folder_path"))
            .or_else(|| response_source.get("folderPath"))
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
        {
            if normalize_project_folder(response_path, cwd).as_deref() != Some(folder_path.as_str())
            {
                return None;
            }
        }
    }

    // The checkout-bound local config is authoritative. Tool input may select
    // the folder, but IDs in input only confirm an existing binding. Response
    // IDs are also authoritative and every non-empty alias/source must agree.
    // This prevents a cross-project read or a stale editor environment from
    // rewriting the checkout mapping.
    let mut scope = read_verified_local_scope(&folder_path)?;
    let local_workspace_id = scope.workspace_id?;
    let local_project_id = scope.project_id?;
    let input_workspace_id = consistent_uuid_source(
        tool_input,
        &[
            "workspace_id",
            "workspaceId",
            "resolved_workspace_id",
            "resolvedWorkspaceId",
        ],
        "workspace",
    )?;
    let response_workspace_id = consistent_uuid_source(
        response,
        &[
            "workspace_id",
            "workspaceId",
            "resolved_workspace_id",
            "resolvedWorkspaceId",
        ],
        "workspace",
    )?;
    let response_envelope_workspace_id = consistent_uuid_source(
        tool_response,
        &[
            "workspace_id",
            "workspaceId",
            "resolved_workspace_id",
            "resolvedWorkspaceId",
        ],
        "workspace",
    )?;
    let input_project_id = consistent_uuid_source(
        tool_input,
        &[
            "project_id",
            "projectId",
            "resolved_project_id",
            "resolvedProjectId",
        ],
        "project",
    )?;
    let response_project_id = consistent_uuid_source(
        response,
        &[
            "project_id",
            "projectId",
            "resolved_project_id",
            "resolvedProjectId",
        ],
        "project",
    )?;
    let response_envelope_project_id = consistent_uuid_source(
        tool_response,
        &[
            "project_id",
            "projectId",
            "resolved_project_id",
            "resolvedProjectId",
        ],
        "project",
    )?;
    if !optional_source_agrees(local_workspace_id, input_workspace_id)
        || !optional_source_agrees(local_workspace_id, response_workspace_id)
        || !optional_source_agrees(local_workspace_id, response_envelope_workspace_id)
        || !optional_source_agrees(local_project_id, input_project_id)
        || !optional_source_agrees(local_project_id, response_project_id)
        || !optional_source_agrees(local_project_id, response_envelope_project_id)
    {
        return None;
    }

    // Names are display-only. Prefer names returned by the successful tool,
    // but never use them to infer IDs or scope.
    scope.workspace_name = response
        .get("workspace_name")
        .or_else(|| response.get("workspaceName"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| nested_string(response, "workspace", "name"))
        .or(scope.workspace_name);
    scope.project_name = response
        .get("project_name")
        .or_else(|| response.get("projectName"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| nested_string(response, "project", "name"))
        .or(scope.project_name);
    Some(scope)
}

fn observes_local_binding(normalized_tool_name: &str, action: &str) -> bool {
    normalized_tool_name == "init"
        || (normalized_tool_name == "project" && matches!(action, "index" | "ingest_local"))
}

async fn persist_local_scope(scope: &LocalIndexScope) {
    let Some(workspace_id) = scope.workspace_id else {
        return;
    };

    let workspace_name = scope
        .workspace_name
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("ContextStream");

    persist_folder_mapping(
        &scope.folder_path,
        workspace_id,
        workspace_name,
        scope.project_id,
        scope.project_name.as_deref(),
    )
    .await;
}

fn should_start_local_init_index(tool_input: &Value, scope: &LocalIndexScope) -> bool {
    if !Path::new(&scope.folder_path).is_dir() {
        return false;
    }

    let explicit_auto_index = tool_input
        .get("auto_index")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let indexed = ContextStreamClient::is_project_indexed(&scope.folder_path);
    let is_stale = ContextStreamClient::local_index_age_hours(&scope.folder_path)
        .map(|hours| hours >= STALE_THRESHOLD_HOURS)
        .unwrap_or(false);

    explicit_auto_index || !indexed || is_stale
}

/// Whether the background worker a hook branch starts for the tool
/// `normalized_tool_name` runs as the selection catch-up: only the `init`
/// branch, which waits for a ready index, and only for an index awaiting its
/// catch-up. An explicit index keeps the ordinary refresh, with its repair.
fn hook_index_selection_catch_up(normalized_tool_name: &str, scope: &LocalIndexScope) -> bool {
    normalized_tool_name == "init"
        && ContextStreamClient::local_index_awaits_selection_catch_up(&scope.folder_path)
}

fn start_local_background_index(scope: &LocalIndexScope, cwd: &str, selection_catch_up: bool) {
    if !Path::new(&scope.folder_path).is_dir() {
        return;
    }
    // P0 ingestion-containment: never auto-index an over-broad / sensitive root
    // ($HOME, home ancestors, `/`, `.ssh`/`.aws`/...). The spawned `index`
    // subprocess re-checks this, but skip early to avoid the process churn.
    // The operator env opt-in (CONTEXTSTREAM_ALLOW_BROAD_INGEST=1) bypasses it.
    match mcp_client::validate_ingest_root(
        Path::new(&scope.folder_path),
        &mcp_client::IngestRootOptions::from_env(),
    ) {
        Ok(assessment) => {
            for kind in assessment.warning_kinds {
                tracing::warn!(
                    path_chars = scope.folder_path.chars().count(),
                    kind,
                    "local background index root warning"
                );
            }
        }
        Err(rejection) => {
            tracing::debug!("skipping local background index: {}", rejection.log_text());
            return;
        }
    }
    if scope.project_id.is_none()
        && !Path::new(&scope.folder_path)
            .join(".contextstream")
            .join("config.json")
            .exists()
    {
        tracing::debug!(
            "skipping local background index for {} because no local project scope is available",
            scope.folder_path
        );
        return;
    }

    let mut command = local_background_index_command(scope, cwd, selection_catch_up);
    if let Err(error) = command.spawn() {
        tracing::debug!(
            "failed to start local background index bridge for {}: {}",
            scope.folder_path,
            error
        );
    }
}

/// The `contextstream-mcp index --background` command a hook starts for
/// `scope`; with `selection_catch_up`, its worker runs as the selection
/// catch-up.
fn local_background_index_command(
    scope: &LocalIndexScope,
    cwd: &str,
    selection_catch_up: bool,
) -> Command {
    let binary = current_binary_path().unwrap_or_else(|| "contextstream-mcp".to_string());
    let config = super::common::load_config(cwd);

    let mut command = Command::new(binary);
    command
        .arg("index")
        .arg("--path")
        .arg(&scope.folder_path)
        .arg("--background")
        .current_dir(&scope.folder_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if !config.api_key.is_empty() {
        command.env("CONTEXTSTREAM_API_KEY", config.api_key);
    }
    if !config.api_url.is_empty() {
        command.env("CONTEXTSTREAM_API_URL", config.api_url);
    }
    if let Some(workspace_id) = scope.workspace_id {
        command.env("CONTEXTSTREAM_WORKSPACE_ID", workspace_id.to_string());
    }
    if let Some(project_id) = scope.project_id {
        command.env("CONTEXTSTREAM_PROJECT_ID", project_id.to_string());
    }
    // A working index an older file selection wrote: the worker catches it up
    // without a desktop notification.
    if selection_catch_up {
        command.env(crate::SELECTION_CATCH_UP_ENV, "1");
    }
    command
}

/// Install/refresh the managed git hooks for `folder_path` via a detached local
/// process. This is the reliable local trigger for git capture: in hosted-remote
/// mode the `init` tool runs on the gateway, so the local install must be driven
/// from a local hook. The `git-hooks` subcommand resolves the git root, honors
/// the capture kill-switch / per-repo policy, and no-ops for non-git folders.
fn start_local_git_hooks_install(folder_path: &str) {
    if folder_path.trim().is_empty() {
        return;
    }
    let binary = current_binary_path().unwrap_or_else(|| "contextstream-mcp".to_string());
    let mut command = Command::new(binary);
    command
        .arg("git-hooks")
        .arg("--path")
        .arg(folder_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Err(error) = command.spawn() {
        tracing::debug!(
            "failed to start local git-hooks install for {}: {}",
            folder_path,
            error
        );
    }
}

/// Extract file path from hook input, handling different editor formats.
pub(crate) fn extract_file_path(input: &Value) -> Option<String> {
    // Claude Code: tool_input.file_path or tool_input.notebook_path
    if let Some(tool_input) = input.get("tool_input") {
        if let Some(fp) = tool_input.get("file_path").and_then(|v| v.as_str()) {
            return Some(fp.to_string());
        }
        if let Some(fp) = tool_input.get("notebook_path").and_then(|v| v.as_str()) {
            return Some(fp.to_string());
        }
        if let Some(fp) = tool_input.get("path").and_then(|v| v.as_str()) {
            return Some(fp.to_string());
        }
    }
    // Cursor: parameters.path or parameters.file_path
    if let Some(params) = input.get("parameters") {
        if let Some(fp) = params
            .get("path")
            .or_else(|| params.get("file_path"))
            .and_then(|v| v.as_str())
        {
            return Some(fp.to_string());
        }
    }
    // Cline/Roo/Kilo: toolParameters.path
    if let Some(tp) = input.get("toolParameters") {
        if let Some(fp) = tp.get("path").and_then(|v| v.as_str()) {
            return Some(fp.to_string());
        }
    }
    // Windsurf: direct file_path
    if let Some(fp) = input.get("file_path").and_then(|v| v.as_str()) {
        return Some(fp.to_string());
    }
    // Windsurf: nested tool_info.file_path
    if let Some(fp) = input
        .get("tool_info")
        .and_then(|v| v.get("file_path"))
        .and_then(|v| v.as_str())
    {
        return Some(fp.to_string());
    }
    None
}

fn project_root_from_path_hint(path_hint: &str) -> PathBuf {
    let candidate = Path::new(path_hint);
    if candidate.is_dir() {
        return candidate.to_path_buf();
    }
    candidate
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| candidate.to_path_buf())
}

fn parse_project_binding_from_config(
    config_path: &Path,
    project_root: &Path,
) -> Option<(Uuid, Uuid)> {
    let content = std::fs::read_to_string(config_path).ok()?;
    let config: Value = serde_json::from_str(&content).ok()?;
    let project_id = config
        .get("project_id")
        .and_then(|v| v.as_str())
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())?;
    let workspace_id =
        checkout_binding_workspace(project_root.to_string_lossy().as_ref(), project_id)?;
    Some((project_id, workspace_id))
}

/// Whether an `init` call carried the person's message (`context_hint`): it
/// then returned the lessons, decisions and context for that message, and the
/// first message of a session needs no `context` call after it.
fn init_grounded_the_message(normalized_tool_name: &str, tool_input: &Value) -> bool {
    normalized_tool_name == "init"
        && tool_input
            .get("context_hint")
            .and_then(Value::as_str)
            .is_some_and(|hint| !hint.trim().is_empty())
}

/// What a finished tool call means for this session (no network): what the
/// person said with it about saving the conversation, and for its live runs
/// who the server says the session is, a run the model reported, a ticket
/// taken up, or only that the call is over. This is all the `run-progress`
/// hook does after a tool call, for a host that runs none of ContextStream's
/// other PostToolUse work (Codex).
pub(crate) fn note_live_progress(input: &Value, cwd: &str) {
    let tool_name = extract_tool_name(input);
    let tool_input = extract_tool_input(input);
    let tool_response = extract_tool_response(input);
    let failed = says_it_failed(&tool_response);
    super::save_choice::note_call(input, &tool_name, &tool_input, failed);
    let normalized_tool_name = normalize_contextstream_tool_name(&tool_name);
    let answer_json = response_json(&tool_response);
    let answer_text = response_text(&tool_response);
    super::run_progress::tool_finished(
        input,
        cwd,
        is_contextstream_server_call(&extract_mcp_server_name(input), &tool_name)
            .then_some(normalized_tool_name.as_str()),
        &tool_input,
        super::run_progress::Answer {
            succeeded: tool_call_succeeded(&tool_response),
            json: answer_json.as_ref(),
            text: answer_text.as_deref(),
        },
    );
}

/// Handle the PostToolUse hook.
pub async fn handle() -> Result<()> {
    let input = read_stdin_json()?;
    let tool_name = extract_tool_name(&input);
    let tool_input = extract_tool_input(&input);
    let tool_response = extract_tool_response(&input);
    let mcp_server_name = extract_mcp_server_name(&input);
    let normalized_tool_name = normalize_contextstream_tool_name(&tool_name);
    let cwd = extract_cwd(&input);

    // What the call means for this session (no network): what was said about
    // saving it, who the server says it is, a run the model reported, a
    // ticket taken up. First, as every later step may ask what was said.
    note_live_progress(&input, &cwd);
    let answer_json = response_json(&tool_response);
    let answer_text = response_text(&tool_response);
    let answer = super::run_progress::Answer {
        succeeded: tool_call_succeeded(&tool_response),
        json: answer_json.as_ref(),
        text: answer_text.as_deref(),
    };

    if is_contextstream_server_call(&mcp_server_name, &tool_name) {
        // Notices a `context`/`init` result showed are not shown again mid-run.
        super::mid_run_notices::record_tool_result_delivery(
            &input,
            &cwd,
            &normalized_tool_name,
            &tool_response,
        );
        // Nor is what the session just saved itself: a lesson, preference or
        // decision it wrote is not news when the next poll returns it.
        if tool_call_succeeded(&tool_response) {
            if let Some(title) = self_authored_title(&normalized_tool_name, &tool_input) {
                super::mid_run_notices::record_self_authored_title(&input, &cwd, &title);
            }
        }
        // A run the session reported is one the mid-run poll asks about:
        // what a person answered or wrote to it (no network here).
        if normalized_tool_name == "progress" {
            super::mid_run_notices::record_progress_answer(
                &input,
                &cwd,
                &tool_input,
                &tool_response,
                &answer,
            );
        }
        // Record successful initialization before optional indexing/routing
        // work, whose early returns must not lose this session's receipt.
        if completes_session_init(&normalized_tool_name, &tool_response) {
            super::prompt_state::clear_session_init_required(&cwd, &input);
            // An `init` that left the server's session with no scope: the
            // scope recorded for it goes (its session id stays), so nothing
            // saved later goes to the scope the session left.
            if normalized_tool_name == "init" && init_names_no_scope(&tool_response) {
                if let Some(host_session) = super::common::host_session_key(&input) {
                    super::durable_capture::clear_session_scope(&host_session, &cwd);
                    super::working_set::forget_scope(&host_session);
                }
            }
            // Remember the scope the server resolved for this session, so
            // plans and docs saved later land where the agent's own calls go,
            // and the session id init returned, which a resume prompt names.
            if let (Some(host_session), Some((workspace_id, project_id))) = (
                // Cursor names its conversation `conversation_id`; recording under
                // it lets a git hook there find the id `init` returned.
                super::common::host_session_key(&input),
                resolved_scope_from_response(&normalized_tool_name, &tool_response),
            ) {
                let api_session_id =
                    session_id_of_call(&normalized_tool_name, &tool_input, &tool_response);
                // The id `init` gave stays the one a resume asks for; without
                // an `init` it is the one `context` works under.
                let to_keep = api_session_id.as_deref().filter(|id| {
                    normalized_tool_name == "init"
                        || (*id != host_session
                            && super::durable_capture::session_api_session_id(&host_session)
                                .is_none())
                });
                super::durable_capture::record_session_scope(
                    &host_session,
                    &cwd,
                    workspace_id,
                    project_id,
                    to_keep,
                );
                if let Some(id) = api_session_id.as_deref() {
                    super::mid_run_notices::session_was_named(&input, &cwd, id);
                }
                // The bridge syncs only checkouts linked on this machine.
                // Recorded above, this one is now in its next audit; ask for
                // that audit now rather than in up to six hours.
                if needs_link_audit(&cwd, workspace_id, project_id) {
                    let _ = crate::watch::request_link_audit();
                }
                // Docs written before this init/context were promised a mirror.
                if hook_feature_enabled("CONTEXTSTREAM_DOC_MIRROR_ENABLED") {
                    let _ = super::durable_capture::mirror_pending_docs(&host_session).await;
                }
            }
        }
        if tool_call_succeeded(&tool_response)
            && (normalized_tool_name == "context"
                || (normalized_tool_name == "session"
                    && contextstream_action(&tool_input) == "ground")
                || init_grounded_the_message(&normalized_tool_name, &tool_input))
        {
            super::prompt_state::clear_context_required(&cwd);
        }
        // Keep this host session's copy of its working set in line with the
        // server's, so PreToolUse can judge cross-project writes offline.
        let carries_working_set = matches!(normalized_tool_name.as_str(), "init" | "context")
            || (normalized_tool_name == "project"
                && contextstream_action(&tool_input) == "working_set");
        if carries_working_set && tool_call_succeeded(&tool_response) {
            if let (Some(host_session), Some(response)) = (
                super::common::host_session_key(&input),
                response_scope_json(&normalized_tool_name, &tool_response),
            ) {
                super::working_set::observe_tool_response(&host_session, &response);
            }
        }
    }

    // An approved plan-mode plan is saved to ContextStream. This is not a file
    // index push, so the post-write switch below does not apply to it.
    if tool_name == "ExitPlanMode" {
        return capture_exit_plan_mode(&input, &cwd, &tool_input, &tool_response).await;
    }

    let absolute_paths = edited_paths(&cwd, &tool_name, &input, &tool_input);
    if !absolute_paths.is_empty() && tool_call_succeeded(&tool_response) {
        super::speculative::maybe_spawn(&cwd, &absolute_paths);
        journal_edits(&input, &tool_name, &absolute_paths);
    }

    // Disabling file indexing must not disable initialization receipts while
    // the corresponding PreToolUse gate remains enabled.
    if std::env::var("CONTEXTSTREAM_POSTWRITE_ENABLED")
        .map(|v| v == "false")
        .unwrap_or(false)
    {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    if is_contextstream_server_call(&mcp_server_name, &tool_name) {
        let action = contextstream_action(&tool_input);
        // Observing a ContextStream read must never mutate local routing.
        // Likewise, failed calls are not evidence that an input scope is valid.
        // Only successful init/index operations may refresh an already verified
        // checkout binding (persist_folder_mapping itself is refresh-only).
        if tool_call_succeeded(&tool_response)
            && observes_local_binding(&normalized_tool_name, &action)
        {
            if let Some(scope) = resolve_local_index_scope(&tool_input, &tool_response, &cwd) {
                let validated_config =
                    find_project_config(&scope.folder_path, &cwd).filter(|cfg| {
                        Some(cfg.project_id) == scope.project_id
                            && Some(cfg.workspace_id) == scope.workspace_id
                            && cfg.project_root.as_deref() == Some(scope.folder_path.as_str())
                    });
                let api_scope_current = if let Some(config) = validated_config.as_ref() {
                    let client = build_hook_client(config);
                    hook_project_scope_is_current(&client, config).await
                } else {
                    false
                };
                if !api_scope_current {
                    write_stdout_json(&HookOutput::empty())?;
                    return Ok(());
                }

                persist_local_scope(&scope).await;

                // Local git capture: ensure the managed git hooks are installed
                // only after a successful init whose response/input/local scope
                // agree and whose current API ownership was freshly verified.
                if normalized_tool_name == "init" {
                    start_local_git_hooks_install(&scope.folder_path);
                }

                if hosted_remote_transport_enabled() {
                    if normalized_tool_name == "init"
                        && should_start_local_init_index(&tool_input, &scope)
                    {
                        let catch_up = hook_index_selection_catch_up("init", &scope);
                        start_local_background_index(&scope, &cwd, catch_up);
                        write_stdout_json(&HookOutput::empty())?;
                        return Ok(());
                    }

                    if matches!(action.as_str(), "index" | "ingest_local") {
                        let catch_up = hook_index_selection_catch_up("project", &scope);
                        start_local_background_index(&scope, &cwd, catch_up);
                        write_stdout_json(&HookOutput::empty())?;
                        return Ok(());
                    }
                }

                // Local ingest paths maintain their own committed, complete
                // freshness ledger. Merely observing a successful tool response
                // must not advance indexed_at for a pending/partial operation.
                if normalized_tool_name == "project"
                    && matches!(action.as_str(), "index" | "ingest_local")
                {
                    write_stdout_json(&HookOutput::empty())?;
                    return Ok(());
                }
            }
        }
    }

    if is_contextstream_server_call(&mcp_server_name, &tool_name) {
        let action = contextstream_action(&tool_input);
        let kind = contextstream_kind(&tool_input);
        let nudge =
            contextstream_post_tool_nudge(&normalized_tool_name, &action, &kind, &tool_response)
                .filter(|_| {
                    once_per_session_token(&normalized_tool_name, &action, &kind).is_none_or(
                        |token| super::mid_run_notices::claim_once_per_session(&input, &cwd, token),
                    )
                });
        if let Some(msg) = nudge {
            // Cursor injects post-tool guidance via `postToolUse.additional_context`
            // (snake_case, top-level); Claude/others use the HookOutput schema.
            super::write_context_for_input(&input, msg)?;
            return Ok(());
        }
    }

    if absolute_paths.is_empty() {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }
    let host_session = host_session_id(&input);
    let working_set_host = super::common::host_session_key(&input);
    let (mut mirror_notes, recorded, working_set_note) = tokio::join!(
        mirror_repo_docs(&absolute_paths, host_session.as_deref()),
        record_written_files(&cwd, &absolute_paths),
        super::working_set::observe_edits(working_set_host.as_deref(), &cwd, &absolute_paths)
    );
    // Edits in another project's checkout: say so before anything else.
    if let Some(note) = working_set_note {
        mirror_notes.insert(0, note);
    }

    // The edit is in the ledger. Sending it to the index is not the edit's to
    // wait for: a process of its own does that (see `LIVE_INDEX_PUSH_HOOK`).
    send_recorded_edits(&cwd, recorded, spawn_live_index_push).await;

    // Only re-prewarm after edits that touch dependency manifests, lockfiles, or
    // toolchain pins — SessionStart already warms the workspace, and spawning
    // `:prepare` on ordinary source edits right before `cargo check` / `pytest`
    // contends on the worker's per-repo workspace lock.
    if edited_paths_affect_prewarm(&absolute_paths) {
        super::prewarm::maybe_spawn(&cwd);
    }
    if mirror_notes.is_empty() {
        write_stdout_json(&HookOutput::empty())?;
    } else {
        super::write_context_for_input(&input, mirror_notes.join("\n"))?;
    }
    Ok(())
}

/// Each file a successful edit changed goes in the session's journal, which
/// is kept on this machine and only where it is turned on (`journal`), with
/// its SHA-256 when it is 2 MiB or smaller. With the journal off no file is
/// read.
fn journal_edits(input: &Value, tool_name: &str, paths: &[String]) {
    if !super::journal::enabled() {
        return;
    }
    let Some(session) = super::common::host_session_key(input) else {
        return;
    };
    for path in paths {
        super::journal::record(
            &session,
            super::journal::Event::Edit {
                tool: tool_name.to_string(),
                path: path.clone(),
                sha256: super::journal::file_sha256(Path::new(path)),
            },
        );
    }
}

fn edited_paths(cwd: &str, tool_name: &str, input: &Value, tool_input: &Value) -> Vec<String> {
    let is_codex_patch = tool_name.eq_ignore_ascii_case("apply_patch");
    if !is_codex_patch && !matches!(tool_name, "Edit" | "MultiEdit" | "Write" | "NotebookEdit") {
        return Vec::new();
    }

    // Extract file paths (multi-editor support; a patch can touch several).
    let file_paths = if is_codex_patch {
        super::durable_paths::write_target_paths("apply_patch", tool_input)
    } else {
        extract_file_path(input).into_iter().collect()
    };
    file_paths
        .iter()
        .map(|file_path| {
            if Path::new(file_path).is_absolute() {
                file_path.clone()
            } else {
                Path::new(cwd).join(file_path).to_string_lossy().to_string()
            }
        })
        .collect()
}

/// Whether any edited path is a dependency manifest, lockfile, or toolchain pin
/// that warrants re-running background workspace `:prepare`.
fn edited_paths_affect_prewarm(paths: &[String]) -> bool {
    paths.iter().any(|path| {
        let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "cargo.toml"
                | "cargo.lock"
                | "rust-toolchain"
                | "rust-toolchain.toml"
                | "package.json"
                | "pnpm-lock.yaml"
                | "pnpm-workspace.yaml"
                | "package-lock.json"
                | "npm-shrinkwrap.json"
                | "yarn.lock"
                | ".npmrc"
                | ".nvmrc"
                | ".node-version"
                | "pyproject.toml"
                | "uv.lock"
                | "poetry.lock"
                | "setup.py"
                | "setup.cfg"
                | "go.mod"
                | "go.sum"
                | "go.work"
                | "gemfile"
                | "gemfile.lock"
                | "composer.json"
                | "composer.lock"
                | "pom.xml"
                | "build.gradle"
                | "build.gradle.kts"
                | "settings.gradle"
                | "settings.gradle.kts"
                | "cmakelists.txt"
                | "makefile"
                | "meson.build"
                | "bun.lock"
                | "bun.lockb"
                | "deno.json"
                | "deno.jsonc"
                | "pubspec.yaml"
                | "pubspec.lock"
                | "mix.exs"
                | "mix.lock"
                | "build.zig"
                | "build.zig.zon"
                | "package.swift"
                | "global.json"
        ) || (lower.starts_with("requirements") && lower.ends_with(".txt"))
            || lower.ends_with(".csproj")
            || lower.ends_with(".fsproj")
            || lower.ends_with(".sln")
    })
}

/// Whether a hook feature is enabled by an opt-out environment variable.
fn hook_feature_enabled(variable: &str) -> bool {
    !std::env::var(variable)
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "false" | "0"))
        .unwrap_or(false)
}

/// Mirror written repository runbooks/ADRs/RFCs/notes to ContextStream docs
/// and return one agent-facing note per mirrored file.
async fn mirror_repo_docs(absolute_paths: &[String], host_session: Option<&str>) -> Vec<String> {
    if !hook_feature_enabled("CONTEXTSTREAM_DOC_MIRROR_ENABLED") {
        return Vec::new();
    }
    let mut notes = Vec::new();
    for absolute_path in absolute_paths {
        let Some(super::durable_paths::DurableWrite::RepoDoc { doc_type }) =
            super::durable_paths::classify(absolute_path, None)
        else {
            continue;
        };
        if !super::durable_capture::doc_mirror_available(Path::new(absolute_path), host_session)
            .await
        {
            // The agent wrote the doc before init/context resolved this
            // session's scope; mirror it as soon as one does.
            if let Some(host_session) = host_session {
                super::durable_capture::queue_pending_doc(host_session, Path::new(absolute_path));
            }
            continue;
        }
        if let Some(mirror) = super::durable_capture::mirror_repo_doc(
            Path::new(absolute_path),
            doc_type,
            host_session,
        )
        .await
        {
            notes.push(mirror.message());
        }
    }
    notes
}

/// The approved plan's markdown from a PostToolUse(ExitPlanMode) payload:
/// `tool_input.plan`, the response's `plan`, or the plan file itself.
fn approved_plan_markdown(
    tool_input: &Value,
    tool_response: &Value,
) -> Option<(String, Option<String>)> {
    let plan_path = ["planFilePath", "plan_file_path"]
        .iter()
        .find_map(|key| tool_input.get(*key).and_then(Value::as_str))
        .or_else(|| {
            ["filePath", "planFilePath"]
                .iter()
                .find_map(|key| tool_response.get(*key).and_then(Value::as_str))
        })
        .map(str::to_string);
    let inline = tool_input
        .get("plan")
        .or_else(|| tool_response.get("plan"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|plan| !plan.trim().is_empty());
    let markdown = inline.or_else(|| {
        plan_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .filter(|plan| !plan.trim().is_empty())
    })?;
    Some((markdown, plan_path))
}

/// Agent instruction when the approved plan could not be saved automatically.
const PLAN_CAPTURE_FAILED: &str = "ContextStream could not save the approved plan automatically (no credentials, the folder is not linked to a workspace, or the API did not answer). Save it now with mcp__contextstream__session(action=\"capture_plan\", title=\"...\", description=\"...\", steps=[...], create_tasks=true).";

/// Save the plan the user approved in Claude Code plan mode to ContextStream.
async fn capture_exit_plan_mode(
    input: &Value,
    cwd: &str,
    tool_input: &Value,
    tool_response: &Value,
) -> Result<()> {
    let from_subagent = tool_response
        .get("isAgent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if from_subagent || !hook_feature_enabled("CONTEXTSTREAM_PLAN_CAPTURE_ENABLED") {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }
    let Some((markdown, plan_path)) = approved_plan_markdown(tool_input, tool_response) else {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    };
    let message = match super::durable_capture::capture_approved_plan(
        cwd,
        &markdown,
        plan_path.as_deref(),
        host_session_id(input).as_deref(),
    )
    .await
    {
        Some(capture) => capture.message(),
        // PreToolUse told the agent the plan would be saved for it; say
        // plainly that it was not, so the plan is not lost.
        None => PLAN_CAPTURE_FAILED.to_string(),
    };
    super::write_context_for_input(input, message)?;
    Ok(())
}

/// The hook's name for the detached process that sends recorded edits to the
/// live index (`contextstream-mcp hook live-index-push`, its job on stdin).
///
/// The edit hook records the change in the local ledger before starting the
/// sender. The edit survives a hook timeout and the editor can continue
/// without waiting for the network. A subsequent search waits for pending
/// uploads in `dirty_drain::drain_now_sync`.
pub(crate) const LIVE_INDEX_PUSH_HOOK: &str = "live-index-push";

/// How long the detached process may spend on what an upload left to send.
const LIVE_INDEX_PUSH_TAIL: std::time::Duration = std::time::Duration::from_secs(20);

/// What an edit left to send: each edited path with its checkout's ledger
/// root and binding, and the version the ledger gave this edit of it.
struct RecordedEdits {
    targets: Vec<(String, String, Option<ProjectConfig>)>,
    versions: std::collections::BTreeMap<String, String>,
}

impl RecordedEdits {
    /// The paths an upload would be tried for, each with its version: an
    /// indexable file, in a checkout linked to a project, that the ledger
    /// recorded.
    fn to_send(&self) -> Vec<(&str, &str)> {
        self.targets
            .iter()
            .filter(|(path, _, config)| {
                config
                    .as_ref()
                    .and_then(|config| config.project_root.as_deref())
                    .is_some_and(|tracked_root| {
                        matches!(
                            ContextStreamClient::targeted_text_file_decision(tracked_root, path),
                            TargetedFileDecision::Upload(_)
                        )
                    })
            })
            .filter_map(|(path, _, _)| {
                self.versions
                    .get(path)
                    .map(|version| (path.as_str(), version.as_str()))
            })
            .collect()
    }

    /// The job handed to the detached process: where the session works and
    /// which edits to send. It carries no credential; the process reads the
    /// checkout's own configuration, as the hook does.
    fn job(&self, cwd: &str) -> Option<Value> {
        let edits = self.to_send();
        if edits.is_empty() {
            return None;
        }
        Some(serde_json::json!({
            "cwd": cwd,
            "edits": edits
                .into_iter()
                .map(|(path, version)| serde_json::json!({"path": path, "version": version}))
                .collect::<Vec<_>>(),
        }))
    }
}

/// How one recorded edit's upload came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditPush {
    /// Nothing to send for this path (not indexable, no linked checkout).
    Skipped,
    /// The upload was tried; the drain reconciles what it left.
    Tried,
    /// Another upload holds the checkout's slot: this edit waits in the ledger.
    Held,
}

/// How long the edit hook gives an upload it makes itself (when no sender
/// process could be started), with the drain after it: under the shortest
/// time a client gives the hook (5 s), with room for recording the edit. The
/// background sender's own waits (10 s for local state, 5 s for git) end by
/// then; what is not sent stays in the ledger for the next drain.
const INLINE_SEND_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// The most of [`INLINE_SEND_BUDGET`] the drain after an inline upload takes.
const INLINE_SEND_DRAIN: std::time::Duration = std::time::Duration::from_millis(1200);

/// Hand what an edit recorded to `spawn`, the detached sender. Nothing is
/// sent from here, so the edit waits for no network call. Only when no second
/// process can be started is it sent from the hook, as it was before, within
/// [`INLINE_SEND_BUDGET`].
async fn send_recorded_edits(
    cwd: &str,
    recorded: Option<RecordedEdits>,
    spawn: impl FnOnce(&Value) -> bool,
) {
    let Some(recorded) = recorded else {
        return;
    };
    let Some(job) = recorded.job(cwd) else {
        return;
    };
    if spawn(&job) {
        return;
    }
    let deadline = std::time::Instant::now() + INLINE_SEND_BUDGET;
    let sender_cwd = cwd.to_owned();
    let pushed = super::dirty_drain::off_runtime(INLINE_SEND_BUDGET, move || async move {
        push_recorded_edits(&sender_cwd, recorded).await
    })
    .await;
    // An upload cut at the deadline left the budget spent.
    if pushed.is_some_and(|pushed| pushed != EditPush::Skipped) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if !left.is_zero() {
            super::dirty_drain::drain_best_effort(left.min(INLINE_SEND_DRAIN)).await;
        }
    }
}

/// Start the detached sender for `job`. False when it could not be started.
fn spawn_live_index_push(job: &Value) -> bool {
    super::spawn_detached_job(LIVE_INDEX_PUSH_HOOK, job)
}

/// Start the detached process for the drain a session start owes: what
/// earlier sessions left unsent. False when it could not be started.
pub(crate) fn spawn_session_start_drain(cwd: &str) -> bool {
    spawn_live_index_push(&serde_json::json!({"cwd": cwd, "drain": SESSION_START_DRAIN}))
}

/// The job that asks the detached process for a session start's drain.
const SESSION_START_DRAIN: &str = "session-start";

/// Start the detached process that sends what is queued for the checkouts
/// under `root`: what a shell command changed, or what a turn left. False
/// when it could not be started.
pub(crate) fn spawn_queued_flush(root: &str) -> bool {
    spawn_live_index_push(&serde_json::json!({"cwd": root, "drain": QUEUED_FLUSH}))
}

/// The job that asks the detached process to send what is queued.
const QUEUED_FLUSH: &str = "queued";

/// The edits a job names: each path with the version the hook recorded.
fn live_index_push_edits(job: &Value) -> Vec<(String, String)> {
    job.get("edits")
        .and_then(Value::as_array)
        .map(|edits| {
            edits
                .iter()
                .filter_map(|edit| {
                    Some((
                        edit.get("path")?.as_str()?.to_owned(),
                        edit.get("version")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The detached sender: send the edits its job names, then what that left.
pub(crate) async fn run_live_index_push() -> Result<()> {
    let job = read_stdin_json().unwrap_or(Value::Null);
    let Some(cwd) = job
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.trim().is_empty())
        .map(str::to_owned)
    else {
        return Ok(());
    };
    match job.get("drain").and_then(Value::as_str) {
        Some(SESSION_START_DRAIN) => {
            // Beside the drain, in this detached process and never in the
            // hook: the account's choice of where ContextStream is on, and
            // under `projects` the account's projects, each at most once in
            // six hours for the machine. The dispatcher runs this job only
            // for a folder where ContextStream is on.
            tokio::join!(
                super::dirty_drain::drain_at_session_start(std::time::Duration::from_secs(60)),
                async {
                    // The choice first: it decides whether the list is
                    // wanted, and a choice that makes the setting `projects`
                    // has the list asked for at once.
                    let before = crate::known_projects::setting_in_effect();
                    crate::active_account::refresh_after_session_start().await;
                    crate::known_projects::refresh_after_session_start(before).await;
                },
            );
            return Ok(());
        }
        Some(QUEUED_FLUSH) => {
            super::dirty_drain::flush_after_uploads_in_flight(&cwd, LIVE_INDEX_PUSH_TAIL).await;
            return Ok(());
        }
        _ => {}
    }
    let edits = live_index_push_edits(&job);
    if edits.is_empty() {
        return Ok(());
    }
    let paths: Vec<String> = edits.iter().map(|(path, _)| path.clone()).collect();
    let recorded = RecordedEdits {
        targets: checkout_targets(&cwd, &paths).0,
        versions: edits.into_iter().collect(),
    };
    match push_recorded_edits(&cwd, recorded).await {
        EditPush::Skipped => {}
        // What the upload did not commit (a push answered 202, the rest of a
        // patch). Cooldown-gated, as the hook's own drain was.
        EditPush::Tried => super::dirty_drain::drain_best_effort(LIVE_INDEX_PUSH_TAIL).await,
        // Another sender has the checkout's one slot. Its upload ends within
        // seconds; then this edit goes, with whatever else is waiting.
        EditPush::Held => {
            super::dirty_drain::flush_after_uploads_in_flight(&cwd, LIVE_INDEX_PUSH_TAIL).await
        }
    }
    Ok(())
}

/// Each path with its checkout's ledger root and binding, the paths of each
/// checkout, and the roots that are linked to a project.
#[allow(clippy::type_complexity)]
fn checkout_targets(
    cwd: &str,
    paths: &[String],
) -> (
    Vec<(String, String, Option<ProjectConfig>)>,
    std::collections::BTreeMap<String, Vec<String>>,
    std::collections::HashSet<String>,
) {
    use std::collections::{BTreeMap, HashSet};

    let mut bound_roots = HashSet::new();
    let mut checkouts = BTreeMap::<String, Vec<String>>::new();
    let targets: Vec<_> = paths
        .iter()
        .map(|path| {
            // Resolve the checkout before recording so subdirectories share
            // a ledger entry and a patch can span independently bound roots.
            let config = find_project_config(path, cwd);
            let root = config
                .as_ref()
                .and_then(|config| config.project_root.as_deref())
                .unwrap_or(cwd);
            let root = std::fs::canonicalize(root)
                .unwrap_or_else(|_| PathBuf::from(root))
                .to_string_lossy()
                .into_owned();
            if config
                .as_ref()
                .is_some_and(|config| config.project_root.is_some())
            {
                bound_roots.insert(root.clone());
            }
            checkouts
                .entry(root.clone())
                .or_default()
                .push(path.clone());
            (path.clone(), root, config)
        })
        .collect();
    (targets, checkouts, bound_roots)
}

/// Record the edited files in the dirty ledger: local, durable, and all an
/// edit waits for. `None` when the ledger could not be written.
async fn record_written_files(cwd: &str, paths: &[String]) -> Option<RecordedEdits> {
    let (targets, checkouts, bound_roots) = checkout_targets(cwd, paths);
    let versions = match tokio::task::spawn_blocking(move || {
        super::dirty_drain::record_hook_dirty_paths(&checkouts, &bound_roots)
    })
    .await
    {
        Ok(versions) => versions,
        Err(error) => {
            tracing::warn!(%error, "Could not record hook edits in the dirty ledger");
            return None;
        }
    };
    Some(RecordedEdits { targets, versions })
}

/// Send each recorded edit. The strongest outcome of the lot: `Held` when any
/// edit found the checkout's slot taken, else `Tried` when any was tried.
async fn push_recorded_edits(cwd: &str, recorded: RecordedEdits) -> EditPush {
    let mut outcome = EditPush::Skipped;
    for (path, root, config) in recorded.targets {
        let pushed =
            index_written_file(cwd, &path, &root, config, recorded.versions.get(&path)).await;
        outcome = match (outcome, pushed) {
            (EditPush::Held, _) | (_, EditPush::Held) => EditPush::Held,
            (EditPush::Tried, _) | (_, EditPush::Tried) => EditPush::Tried,
            _ => EditPush::Skipped,
        };
    }
    outcome
}

/// Record the edited files and send them from this process: what the hook did
/// for every edit until the upload got a process of its own. True when an
/// upload was tried or is waiting.
#[cfg(test)]
async fn index_written_files(cwd: &str, paths: &[String]) -> bool {
    match record_written_files(cwd, paths).await {
        Some(recorded) => push_recorded_edits(cwd, recorded).await != EditPush::Skipped,
        None => false,
    }
}

/// Push one recorded edit. The exact saved version is used to finish its
/// submission so a newer edit made during the upload remains dirty.
async fn index_written_file(
    cwd: &str,
    absolute_path: &str,
    ledger_root: &str,
    project_config: Option<ProjectConfig>,
    version: Option<&String>,
) -> EditPush {
    if let Some(config) = project_config {
        // Only push file CONTENT when a project root was resolved from an ancestor
        // .contextstream/config.json. Without a root, the relative path below falls
        // back to the file's ABSOLUTE path, so a stray CONTEXTSTREAM_PROJECT_ID (no
        // ancestor config) would ingest files edited in ANY folder into that
        // project — a cross-folder leak. A real project checkout always resolves a
        // root here.
        if let Some(tracked_root) = config.project_root.clone() {
            let Some(version) = version else {
                return EditPush::Skipped;
            };
            let submitted_versions =
                std::collections::BTreeMap::from([(absolute_path.to_owned(), version.clone())]);
            if mcp_client::validate_ingest_root(
                Path::new(&tracked_root),
                &mcp_client::IngestRootOptions::from_env(),
            )
            .is_err()
            {
                return EditPush::Skipped;
            }
            let checkout_guard = match ContextStreamClient::checkout_guard_for_scope(
                &tracked_root,
                config.project_id,
                config.workspace_id,
            ) {
                Ok(guard) => guard,
                Err(_) => {
                    return EditPush::Skipped;
                }
            };
            let Some(reservation) = super::dirty_drain::reserve_pending_submission(
                ledger_root,
                config.project_id,
                config.workspace_id,
                &submitted_versions,
                super::dirty_drain::DRAIN_ORIGIN,
                super::dirty_drain::PendingSubmissionMode::Targeted,
                None,
                checkout_guard.as_deref(),
                true,
            ) else {
                // Another upload holds this path (a job of its earlier version
                // not yet reconciled, or a batch in flight). The edit is in the
                // ledger: the tail drain reconciles what finished and sends it.
                // Answering "nothing to drain" here left every later edit of
                // such a path unsent for the rest of the session (ticket
                // f5d0441c).
                return EditPush::Held;
            };

            let (files, deleted_paths) = match ContextStreamClient::targeted_text_file_decision(
                &tracked_root,
                absolute_path,
            ) {
                TargetedFileDecision::Upload(payload) => (vec![payload], Vec::new()),
                TargetedFileDecision::Delete(relative) => (Vec::new(), vec![relative]),
                TargetedFileDecision::Reject => {
                    let _ =
                        super::dirty_drain::cancel_pending_submission(ledger_root, &reservation);
                    return EditPush::Skipped;
                }
            };

            // Payload construction reads local bytes. Re-resolve the checkout
            // afterwards to close a config/symlink TOCTOU window. The client
            // then performs an uncached API ownership check immediately before
            // sending the prepared payload.
            let Some(fresh_config) = find_project_config(absolute_path, cwd).filter(|fresh| {
                fresh.project_id == config.project_id
                    && fresh.workspace_id == config.workspace_id
                    && fresh.project_root.as_deref() == Some(tracked_root.as_str())
            }) else {
                let _ = super::dirty_drain::cancel_pending_submission(ledger_root, &reservation);
                return EditPush::Skipped;
            };
            let client = build_hook_client(&fresh_config);
            // Automatic edits are checkout-scoped and never replace another
            // machine/worktree overlay.
            let reroot = should_reroot_push(&tracked_root);
            let sent = client
                .ingest_files_from_hook(
                    fresh_config.project_id,
                    fresh_config.workspace_id,
                    files,
                    deleted_paths,
                    false,
                    None,
                    fresh_config.project_root.as_deref(),
                    reroot,
                    false,
                )
                .await;
            let finished = sent.is_ok_and(|outcome| {
                super::dirty_drain::finish_exact_ingest(
                    ledger_root,
                    &tracked_root,
                    &reservation,
                    &outcome,
                )
            });
            if !finished {
                let _ = super::dirty_drain::cancel_pending_submission(ledger_root, &reservation);
            }
        }
    }
    EditPush::Tried
}

// ============================================================================
// Config Loading
// ============================================================================

pub(crate) struct ProjectConfig {
    pub(crate) api_key: String,
    pub(crate) api_url: String,
    pub(crate) project_id: Uuid,
    pub(crate) workspace_id: Uuid,
    pub(crate) project_root: Option<String>,
}

pub(crate) async fn hook_project_scope_is_current(
    client: &ContextStreamClient,
    config: &ProjectConfig,
) -> bool {
    match client.get_project_fresh(config.project_id).await {
        Ok(project) => project.workspace_id == Some(config.workspace_id),
        Err(error) => {
            tracing::warn!(
                project_id = %config.project_id,
                workspace_id = %config.workspace_id,
                error = %error,
                "hook ingest skipped because project validation failed"
            );
            false
        }
    }
}

/// Find project config by walking up from a file path.
/// File uploads require a verified checkout binding even when the session
/// already names a project. The account is the one used for the prompt.
pub(crate) fn find_project_config(file_path: &str, cwd: &str) -> Option<ProjectConfig> {
    let env_project_id = std::env::var("CONTEXTSTREAM_PROJECT_ID")
        .ok()
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok());
    let env_workspace_id = std::env::var("CONTEXTSTREAM_WORKSPACE_ID")
        .ok()
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok());
    let mut validated_binding: Option<(Uuid, Uuid, String)> = None;

    // Walk up from the supplied path looking for .contextstream/config.json.
    let mut dir = project_root_from_path_hint(file_path);
    loop {
        let config_path = dir.join(".contextstream").join("config.json");
        if config_path.exists() {
            // The nearest config is an explicit scope boundary. An invalid or
            // copied child config must not fall through to a valid ancestor
            // and upload nested-checkout files into the ancestor project.
            let (config_project_id, config_workspace_id) =
                parse_project_binding_from_config(&config_path, &dir)?;
            validated_binding = Some((
                config_project_id,
                config_workspace_id,
                dir.to_string_lossy().to_string(),
            ));
            break;
        }
        if !dir.pop() {
            break;
        }
    }

    let (project_id, workspace_id, project_root) = validated_binding?;
    // Environment scope may confirm the local binding, but must never
    // override it for a content upload. A stale editor/global environment
    // combined with a valid checkout config would otherwise route this
    // checkout's file bytes into another project's index.
    if env_project_id.is_some_and(|env_id| env_id != project_id) {
        return None;
    }
    if env_workspace_id.is_some_and(|env_id| env_id != workspace_id) {
        return None;
    }

    let (api_key, api_url) = super::common::prompt_hook_credentials(cwd);
    if api_key.is_empty() {
        return None;
    }

    Some(ProjectConfig {
        api_key,
        api_url,
        project_id,
        workspace_id,
        project_root: Some(project_root),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Only the hook's `init` branch, one of the scans that wait for a ready
    /// index, hands its worker the selection catch-up, and only for an index
    /// awaiting it. The explicit `project(action="index"|"ingest_local")`
    /// branch keeps the ordinary refresh, with its repair.
    #[cfg(unix)]
    #[test]
    fn only_the_init_branch_hands_the_worker_the_catch_up() {
        const CHILD: &str = "HOOK_SELECTION_CATCH_UP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook_handlers::post_tool_use::tests::only_the_init_branch_hands_the_worker_the_catch_up",
                    "--nocapture",
                ])
                .env("HOME", home.path())
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let folder = dirs::home_dir().unwrap().join("checkout");
        std::fs::create_dir_all(&folder).unwrap();
        let folder = std::fs::canonicalize(folder).unwrap();
        let project_id = Uuid::new_v4();
        let scope = LocalIndexScope {
            folder_path: folder.to_string_lossy().into_owned(),
            workspace_id: None,
            workspace_name: None,
            project_id: Some(project_id),
            project_name: None,
        };
        assert!(!hook_index_selection_catch_up("init", &scope), "no index");
        // An index an older file selection wrote, a moment ago.
        ContextStreamClient::write_index_status(&scope.folder_path, project_id);
        assert!(hook_index_selection_catch_up("init", &scope));
        assert!(!hook_index_selection_catch_up("project", &scope));

        let carries = |command: &Command| {
            command.get_envs().any(|(key, value)| {
                key == std::ffi::OsStr::new(crate::SELECTION_CATCH_UP_ENV) && value.is_some()
            })
        };
        let cwd = scope.folder_path.clone();
        assert!(carries(&local_background_index_command(&scope, &cwd, true)));
        assert!(!carries(&local_background_index_command(
            &scope, &cwd, false
        )));
    }

    fn write_repo_config(repo_root: &Path, project_id: Uuid) -> Uuid {
        // A checkout for Git too: the key below is used from a file Git
        // lists as untracked.
        std::fs::create_dir_all(repo_root).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo_root)
            .status()
            .unwrap()
            .success());
        let fingerprint =
            mcp_session::checkout_identity::ensure_repository_fingerprint(repo_root).unwrap();
        let config_dir = repo_root.join(".contextstream");
        std::fs::create_dir_all(&config_dir).unwrap();
        let checkout_root = std::fs::canonicalize(repo_root)
            .unwrap_or_else(|_| repo_root.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let workspace_id = Uuid::new_v4();
        std::fs::write(
            config_dir.join("config.json"),
            serde_json::json!({
                "project_id": project_id.to_string(),
                "workspace_id": workspace_id.to_string(),
                "checkout_root": checkout_root,
                "repository_fingerprint": fingerprint.as_str(),
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            repo_root.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "contextstream": {
                        "env": {
                            "CONTEXTSTREAM_API_KEY": "test-api-key",
                            "CONTEXTSTREAM_API_URL": "https://api.contextstream.io"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        workspace_id
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review541_records_the_whole_patch_while_the_ledger_is_held() {
        const CHILD: &str = "REVIEW541_PATCH_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "hook_handlers::post_tool_use::tests::review541_records_the_whole_patch_while_the_ledger_is_held"])
                .env("HOME", home.path())
                .env(CHILD, "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let home = dirs::home_dir().unwrap();
        let state = home.join(".contextstream");
        let root = home.join("checkout");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir(&root).unwrap();
        let lock = std::fs::File::create(state.join("dirty-files.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();

        let mut patch = "*** Begin Patch\n".to_owned();
        for i in 0..34 {
            patch.push_str(&format!("*** Add File: edit-{i}.rs\n+fn edited() {{}}\n"));
        }
        patch.push_str("*** End Patch\n");
        let cwd = root.to_str().unwrap();
        let paths = edited_paths(
            cwd,
            "apply_patch",
            &Value::Null,
            &serde_json::json!({"command": patch}),
        );
        assert_eq!(paths.len(), 34);
        // The ledger is held throughout, so the recording waits its 300 ms for
        // it and then writes a retry record, with fsyncs a busy host can make
        // slow. The bound only catches a hang. That the patch was recorded
        // within one lock wait, not one wait per file, is told by the retry
        // records below: one recording packs the whole patch into one record,
        // where a recording per file would leave one record per file.
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            index_written_files(cwd, &paths),
        )
        .await
        .expect("the entire patch must be recorded within one lock wait");

        let records: Vec<Vec<String>> = std::fs::read_dir(state.join("dirty-hook-retries"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_none())
            .map(|path| {
                let record: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                record["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|path| path.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(records.len(), 1, "one recording, one record: {records:?}");
        let recorded: std::collections::HashSet<_> = records.into_iter().flatten().collect();
        assert_eq!(recorded, paths.into_iter().collect());
        fs2::FileExt::unlock(&lock).unwrap();
    }

    /// The edit hook records the file locally and hands it to the sender so
    /// network delays do not hold up the editor.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_is_recorded_and_handed_to_the_sender_without_a_network_call() {
        const CHILD: &str = "EDIT_HANDED_TO_SENDER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "hook_handlers::post_tool_use::tests::an_edit_is_recorded_and_handed_to_the_sender_without_a_network_call", "--nocapture"])
                .env("HOME", home.path())
                .env(CHILD, "1")
                .env_remove("CONTEXTSTREAM_API_KEY")
                .env_remove("CONTEXTSTREAM_API_URL")
                .env_remove("CONTEXTSTREAM_PROJECT_ID")
                .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let home = dirs::home_dir().unwrap();
        let root = home.join("checkout");
        std::fs::create_dir_all(root.join("src")).unwrap();
        write_repo_config(&root, Uuid::new_v4());
        // An API that takes a connection and never answers: a hook that sent
        // the edit itself would wait on it.
        let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        api.set_nonblocking(true).unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "contextstream": {
                        "env": {
                            "CONTEXTSTREAM_API_KEY": "test-api-key",
                            "CONTEXTSTREAM_API_URL": format!("http://{}", api.local_addr().unwrap()),
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let file = root.join("src").join("lib.rs");
        std::fs::write(&file, "pub fn edited() {}\n").unwrap();
        let cwd = root.to_str().unwrap();
        let paths = vec![file.to_string_lossy().into_owned()];
        assert!(
            find_project_config(&paths[0], cwd).is_some_and(|config| config.project_root.is_some()),
            "the checkout is linked"
        );

        // Whether the hook went to the network is told by the API, not by the
        // clock: a connection to it is completed by the system and waits to
        // be accepted, so a hook that called it leaves one behind, and one
        // that waited for its answer would wait forever. The bound only
        // catches that hang; a busy host takes far less.
        let jobs = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let recorded = record_written_files(cwd, &paths).await;
            let mut jobs = Vec::new();
            send_recorded_edits(cwd, recorded, |job| {
                jobs.push(job.clone());
                true
            })
            .await;
            jobs
        })
        .await
        .expect("the edit hook waited on the API, which never answers");

        assert!(
            matches!(api.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "the edit hook called the API"
        );
        // One job: this edit, at the version the ledger holds for it, and no credential.
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert_eq!(jobs[0]["cwd"], cwd);
        let edits = live_index_push_edits(&jobs[0]);
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(edits[0].0, paths[0]);
        let ledger_root = std::fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let in_ledger =
            super::super::dirty_drain::snapshot_dirty_path_versions(&ledger_root, &paths);
        assert_eq!(in_ledger.get(&paths[0]), Some(&edits[0].1), "{in_ledger:?}");
        assert!(!jobs[0].to_string().contains("test-api-key"));

        // A file the index does not take, and a folder linked to no project:
        // recorded or not, there is nothing to send and no process is started.
        let notes = root.join("notes.bin");
        std::fs::write(&notes, [0u8, 159, 146, 150]).unwrap();
        let unlinked = home.join("scratch");
        std::fs::create_dir_all(&unlinked).unwrap();
        let loose = unlinked.join("main.rs");
        std::fs::write(&loose, "fn main() {}\n").unwrap();
        for (cwd, path) in [(cwd, &notes), (unlinked.to_str().unwrap(), &loose)] {
            let paths = vec![path.to_string_lossy().into_owned()];
            let recorded = record_written_files(cwd, &paths).await;
            let mut started_sender = false;
            send_recorded_edits(cwd, recorded, |_| {
                started_sender = true;
                true
            })
            .await;
            assert!(!started_sender, "{} started a sender", path.display());
        }
        assert!(
            matches!(api.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "an edit with nothing to send called the API"
        );
    }

    /// A committed checkout at `repo`, bound to a project as `connect` leaves
    /// one, whose API is `api_url`. Its canonical root, project and workspace.
    #[cfg(unix)]
    fn committed_checkout(repo: &Path, api_url: &str) -> (PathBuf, Uuid, Uuid) {
        let git = |args: &[&str]| {
            let status = Command::new("git")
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
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
        git(&["init", "-q"]);
        std::fs::write(repo.join("src").join("lib.rs"), "pub fn ready() {}\n").unwrap();
        git(&["add", "src/lib.rs"]);
        git(&["commit", "-qm", "init"]);
        let marker = repo.join(".git").join("contextstream");
        std::fs::create_dir_all(&marker).unwrap();
        let fingerprint = format!("git-common-dir-v1:{}", Uuid::new_v4());
        std::fs::write(marker.join("repository-id"), &fingerprint).unwrap();
        let root = std::fs::canonicalize(repo).unwrap();
        let (project_id, workspace_id) = (Uuid::new_v4(), Uuid::new_v4());
        std::fs::write(
            repo.join(".contextstream").join("config.json"),
            serde_json::json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "checkout_root": root,
                "repository_fingerprint": fingerprint,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            repo.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "contextstream": {
                        "env": {
                            "CONTEXTSTREAM_API_KEY": "test-api-key",
                            "CONTEXTSTREAM_API_URL": api_url,
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        (root, project_id, workspace_id)
    }

    /// When no process of its own can be started to send an edit, the hook
    /// sends it itself, within the hook's own budget (3 s for the upload and
    /// the drain after it). Another process holds the checkout's local index
    /// state for the whole hook: the hook goes on when its budget is spent,
    /// not when the 10 s a background sender waits for that state runs out.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_sent_from_the_hook_keeps_the_hooks_budget_while_the_index_state_is_held() {
        const CHILD: &str = "INLINE_SEND_BUDGET_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook_handlers::post_tool_use::tests::an_edit_sent_from_the_hook_keeps_the_hooks_budget_while_the_index_state_is_held",
                    "--nocapture",
                ])
                .env("HOME", home.path())
                .env(CHILD, "1")
                .env_remove("CONTEXTSTREAM_API_KEY")
                .env_remove("CONTEXTSTREAM_API_URL")
                .env_remove("CONTEXTSTREAM_PROJECT_ID")
                .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let home = dirs::home_dir().unwrap();
        // Nothing listens there: an upload that got that far fails at once.
        let (root, project_id, workspace_id) =
            committed_checkout(&home.join("checkout"), "http://127.0.0.1:9");
        let file = root.join("src").join("lib.rs");
        std::fs::write(&file, "pub fn edited() {}\n").unwrap();
        let cwd = root.to_str().unwrap();
        let paths = vec![file.to_string_lossy().into_owned()];

        // The other process holds the lock of the checkout's hash manifest,
        // which also guards its ingest state.
        let guard = ContextStreamClient::checkout_guard_for_scope(cwd, project_id, workspace_id)
            .unwrap()
            .expect("a Git checkout has a guard");
        let scope_id = {
            use sha2::{Digest, Sha256};
            hex::encode(Sha256::digest(
                format!("hash-manifest-v2\0{project_id}\0{workspace_id}\0{cwd}\0{guard}")
                    .as_bytes(),
            ))
        };
        let state = home
            .join(".contextstream")
            .join("file-hashes")
            .join(project_id.to_string());
        std::fs::create_dir_all(&state).unwrap();
        let held = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(state.join(format!(".{scope_id}.json.lock")))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&held).expect("the other process takes the state");

        let recorded = record_written_files(cwd, &paths).await;
        let started = std::time::Instant::now();
        send_recorded_edits(cwd, recorded, |_| false).await;
        let took = started.elapsed();
        drop(held);

        // A wait for the state that ignored the hook's budget lasts 10 s; the
        // bound sits far below that, and leaves a busy host room over the 3 s.
        assert!(
            took < std::time::Duration::from_secs(6),
            "the hook took {took:?} with the index state held"
        );
        // The upload waited for the state until the budget was spent: had it
        // not been held, the upload would have failed at once.
        assert!(
            took >= std::time::Duration::from_secs(3),
            "the upload did not wait for the held state ({took:?})"
        );
    }

    #[test]
    fn an_init_that_carries_the_message_grounds_it() {
        let with_hint = serde_json::json!({"folder_path": "/work/app", "context_hint": "Why is the build red?"});
        assert!(init_grounded_the_message("init", &with_hint));
        // No message, a blank one, or another tool: the turn is not grounded by it.
        assert!(!init_grounded_the_message(
            "init",
            &serde_json::json!({"folder_path": "/work/app"})
        ));
        assert!(!init_grounded_the_message(
            "init",
            &serde_json::json!({"context_hint": "  "})
        ));
        assert!(!init_grounded_the_message("search", &with_hint));
    }

    #[test]
    fn the_senders_job_names_each_edit_once_with_its_version() {
        let job = serde_json::json!({
            "cwd": "/work/app",
            "edits": [
                {"path": "/work/app/src/a.rs", "version": "v-a"},
                {"path": "/work/app/src/b.rs", "version": "v-b"},
                {"path": "/work/app/src/c.rs"},
                "not an edit",
            ],
        });
        assert_eq!(
            live_index_push_edits(&job),
            vec![
                ("/work/app/src/a.rs".to_string(), "v-a".to_string()),
                ("/work/app/src/b.rs".to_string(), "v-b".to_string()),
            ]
        );
        assert!(live_index_push_edits(&serde_json::json!({"cwd": "/work/app"})).is_empty());
        assert!(live_index_push_edits(&Value::Null).is_empty());
    }

    #[test]
    fn automatic_hook_push_never_reroots_other_machine_or_worktree_rows() {
        assert!(!should_reroot_push("/home/u/proj"));
        assert!(!should_reroot_push("/home/u/proj-worktree"));
        assert!(!should_reroot_push("C:\\Users\\u\\proj"));
    }

    #[test]
    fn normalize_contextstream_tool_name_strips_mcp_prefix() {
        assert_eq!(
            normalize_contextstream_tool_name("mcp__contextstream__project"),
            "project"
        );
    }

    #[test]
    fn session_init_requires_a_successful_init_or_context_result() {
        let success =
            serde_json::json!({"content": [{"type": "text", "text": "ready"}], "isError": false});
        for tool in ["init", "context"] {
            assert!(completes_session_init(tool, &success));
            assert!(!completes_session_init(tool, &serde_json::json!({})));
            assert!(!completes_session_init(
                tool,
                &serde_json::json!({"isError": true, "content": ["failed"]})
            ));
            assert!(!completes_session_init(
                tool,
                &serde_json::json!({"error": "failed"})
            ));
        }
        for tool in ["search", "project", "session", "entity"] {
            assert!(!completes_session_init(tool, &success));
        }
    }

    #[test]
    fn successful_handoff_create_reinforces_capsule_pairing_without_local_files() {
        let message = contextstream_post_tool_nudge(
            "entity",
            "create",
            "handoff",
            &serde_json::json!({"id": "handoff-1"}),
        )
        .expect("handoff nudge");
        assert!(message.contains("Canonical handoff saved"));
        assert!(message.contains("HANDOFF.md"));
        assert!(message.contains("portable bundle"));
        assert!(message.contains("both the handoff and capsule"));
    }

    #[test]
    fn a_file_hook_uses_the_saved_account_before_the_machine_wide_server() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempdir().unwrap();
        let repo = home.path().join("work");
        let project = Uuid::new_v4();
        let workspace = write_repo_config(&repo, project);
        std::fs::rename(repo.join(".mcp.json"), home.path().join(".mcp.json")).unwrap();
        let state = home.path().join(".contextstream");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("credentials.json"),
            serde_json::json!({
                "api_key":"saved-account", "api_url":"http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        let vars = [
            "HOME",
            "CONTEXTSTREAM_API_KEY",
            "CONTEXTSTREAM_API_URL",
            "CONTEXTSTREAM_PROJECT_ID",
            "CONTEXTSTREAM_WORKSPACE_ID",
        ];
        let saved = vars.map(std::env::var_os);
        for key in vars {
            std::env::remove_var(key);
        }
        std::env::set_var("HOME", home.path());
        let cwd = repo.to_str().unwrap();
        let result = find_project_config(cwd, cwd);
        for (key, value) in vars.into_iter().zip(saved) {
            if let Some(value) = value {
                std::env::set_var(key, value);
            } else {
                std::env::remove_var(key);
            }
        }
        let config = result.expect("verified local project");
        assert!(config.api_key == "saved-account");
        assert_eq!(config.api_url, "http://127.0.0.1:1");
        assert_eq!(
            (config.project_id, config.workspace_id),
            (project, workspace)
        );
    }

    #[test]
    fn find_project_config_reads_directory_root() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous_project_id = std::env::var_os("CONTEXTSTREAM_PROJECT_ID");
        let previous_workspace_id = std::env::var_os("CONTEXTSTREAM_WORKSPACE_ID");
        std::env::remove_var("CONTEXTSTREAM_PROJECT_ID");
        std::env::remove_var("CONTEXTSTREAM_WORKSPACE_ID");
        let temp = tempdir().unwrap();
        let project_id = Uuid::new_v4();
        write_repo_config(temp.path(), project_id);

        let config =
            find_project_config(temp.path().to_str().unwrap(), temp.path().to_str().unwrap())
                .expect("project config");

        assert_eq!(config.project_id, project_id);
        assert_eq!(
            config.project_root.as_deref(),
            Some(temp.path().to_str().unwrap())
        );
        if let Some(value) = previous_project_id {
            std::env::set_var("CONTEXTSTREAM_PROJECT_ID", value);
        }
        if let Some(value) = previous_workspace_id {
            std::env::set_var("CONTEXTSTREAM_WORKSPACE_ID", value);
        }
    }

    #[test]
    fn find_project_config_rejects_copied_checkout_binding() {
        let source = tempdir().unwrap();
        let copied = tempdir().unwrap();
        let project_id = Uuid::new_v4();
        write_repo_config(copied.path(), project_id);

        let config_path = copied.path().join(".contextstream/config.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).expect("read config"))
                .expect("parse config");
        config["checkout_root"] = Value::String(
            std::fs::canonicalize(source.path())
                .expect("canonical source")
                .to_string_lossy()
                .into_owned(),
        );
        std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();

        assert!(find_project_config(
            copied.path().to_str().unwrap(),
            copied.path().to_str().unwrap()
        )
        .is_none());
    }

    #[test]
    fn find_project_config_does_not_inherit_valid_ancestor_after_invalid_child() {
        let parent = tempdir().unwrap();
        let child = parent.path().join("child");
        let nested = child.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        write_repo_config(parent.path(), Uuid::new_v4());
        write_repo_config(&child, Uuid::new_v4());

        let child_config_path = child.join(".contextstream/config.json");
        let mut child_config: Value = serde_json::from_str(
            &std::fs::read_to_string(&child_config_path).expect("read child config"),
        )
        .expect("parse child config");
        child_config["checkout_root"] = Value::String("/copied/from/elsewhere".to_string());
        std::fs::write(
            &child_config_path,
            serde_json::to_string(&child_config).unwrap(),
        )
        .unwrap();

        assert!(find_project_config(nested.to_str().unwrap(), nested.to_str().unwrap()).is_none());
    }

    #[test]
    fn find_project_config_rejects_mismatched_environment_project() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous_project_id = std::env::var_os("CONTEXTSTREAM_PROJECT_ID");
        let temp = tempdir().unwrap();
        write_repo_config(temp.path(), Uuid::new_v4());
        std::env::set_var("CONTEXTSTREAM_PROJECT_ID", Uuid::new_v4().to_string());

        let result =
            find_project_config(temp.path().to_str().unwrap(), temp.path().to_str().unwrap());

        if let Some(value) = previous_project_id {
            std::env::set_var("CONTEXTSTREAM_PROJECT_ID", value);
        } else {
            std::env::remove_var("CONTEXTSTREAM_PROJECT_ID");
        }
        assert!(result.is_none());
    }

    #[test]
    fn arbitrary_contextstream_calls_do_not_observe_or_mutate_local_binding() {
        assert!(!observes_local_binding("search", ""));
        assert!(!observes_local_binding("memory", "create_doc"));
        assert!(!observes_local_binding("session", "capture"));
        assert!(!observes_local_binding("entity", "create"));
        assert!(!observes_local_binding("project", "get"));
        assert!(observes_local_binding("init", ""));
        assert!(observes_local_binding("project", "index"));
        assert!(observes_local_binding("project", "ingest_local"));
    }

    #[test]
    fn failed_tool_call_is_not_authoritative() {
        assert!(!tool_call_succeeded(&serde_json::json!({})));
        assert!(!tool_call_succeeded(&serde_json::json!({"isError": true})));
        assert!(!tool_call_succeeded(
            &serde_json::json!({"error": "failed"})
        ));
    }

    #[test]
    fn duplicate_scope_aliases_must_agree() {
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let agreeing = serde_json::json!({
            "project_id": id.to_string(),
            "resolved_project_id": id.to_string(),
            "project": {"id": id.to_string()},
        });
        assert_eq!(
            consistent_uuid_source(&agreeing, &["project_id", "resolved_project_id"], "project"),
            Some(Some(id))
        );

        let conflicting = serde_json::json!({
            "project_id": id.to_string(),
            "resolved_project_id": other.to_string(),
        });
        assert!(consistent_uuid_source(
            &conflicting,
            &["project_id", "resolved_project_id"],
            "project"
        )
        .is_none());
    }

    #[test]
    fn local_input_and_response_scope_must_all_agree() {
        let temp = tempdir().unwrap();
        let project_id = Uuid::new_v4();
        let workspace_id = write_repo_config(temp.path(), project_id);
        let path = temp.path().to_string_lossy();
        let matching_input = serde_json::json!({
            "path": path,
            "workspace_id": workspace_id.to_string(),
            "project_id": project_id.to_string(),
        });
        let matching_response = serde_json::json!({
            "structuredContent": {
                "workspace_id": workspace_id.to_string(),
                "project_id": project_id.to_string(),
            }
        });
        assert!(resolve_local_index_scope(
            &matching_input,
            &matching_response,
            temp.path().to_str().unwrap()
        )
        .is_some());

        let mismatched_input = serde_json::json!({
            "path": temp.path(),
            "project_id": Uuid::new_v4().to_string(),
        });
        assert!(resolve_local_index_scope(
            &mismatched_input,
            &matching_response,
            temp.path().to_str().unwrap()
        )
        .is_none());

        let mismatched_response = serde_json::json!({
            "structuredContent": {
                "workspace_id": workspace_id.to_string(),
                "project_id": Uuid::new_v4().to_string(),
            }
        });
        assert!(resolve_local_index_scope(
            &matching_input,
            &mismatched_response,
            temp.path().to_str().unwrap()
        )
        .is_none());

        let mismatched_envelope = serde_json::json!({
            "project_id": Uuid::new_v4().to_string(),
            "structuredContent": {
                "workspace_id": workspace_id.to_string(),
                "project_id": project_id.to_string(),
            }
        });
        assert!(resolve_local_index_scope(
            &matching_input,
            &mismatched_envelope,
            temp.path().to_str().unwrap()
        )
        .is_none());
    }

    #[test]
    fn tool_response_payload_prefers_structured_content() {
        let payload = serde_json::json!({
            "structuredContent": {
                "workspace_id": "550e8400-e29b-41d4-a716-446655440000"
            },
            "workspace_id": "00000000-0000-0000-0000-000000000000"
        });

        let response = tool_response_payload(&payload);

        assert_eq!(
            response
                .get("workspace_id")
                .and_then(|value| value.as_str()),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );

        let null_structured = serde_json::json!({
            "structuredContent": null,
            "workspace_id": "550e8400-e29b-41d4-a716-446655440000"
        });
        assert_eq!(
            tool_response_payload(&null_structured)
                .get("workspace_id")
                .and_then(Value::as_str),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
    }

    #[test]
    fn resolved_scope_is_read_from_every_result_shape() {
        let ws = "11111111-1111-4111-8111-111111111111";
        let pid = "01234567-89ab-4cde-8fab-0123456789ab";
        let expected = Some((
            Uuid::parse_str(ws).unwrap(),
            Some(Uuid::parse_str(pid).unwrap()),
        ));
        let init_text = serde_json::json!({"workspace_id": ws, "project_id": pid}).to_string();
        assert_eq!(
            resolved_scope_from_response("init", &Value::String(init_text.clone())),
            expected
        );
        assert_eq!(
            resolved_scope_from_response(
                "init",
                &serde_json::json!([{"type": "text", "text": init_text}])
            ),
            expected
        );
        assert_eq!(
            resolved_scope_from_response(
                "init",
                &serde_json::json!({
                    "structuredContent": {"resolved_scope": {"workspace_id": ws, "project_id": pid}}
                })
            ),
            expected
        );
        assert_eq!(
            resolved_scope_from_response("init", &Value::String("not json".into())),
            None
        );
        assert_eq!(
            resolved_scope_from_response("init", &serde_json::json!({"project_id": pid})),
            None
        );
    }

    #[test]
    fn should_start_local_init_index_when_index_is_missing() {
        let temp = tempdir().unwrap();
        let scope = LocalIndexScope {
            folder_path: temp.path().to_string_lossy().to_string(),
            workspace_id: None,
            workspace_name: None,
            project_id: None,
            project_name: None,
        };

        assert!(should_start_local_init_index(
            &serde_json::json!({}),
            &scope
        ));
    }

    #[test]
    fn post_tool_nudge_for_ticket_entity_mentions_diagram() {
        let msg = contextstream_post_tool_nudge(
            "entity",
            "create",
            "ticket",
            &serde_json::json!({"isError": false}),
        )
        .expect("nudge");
        assert!(msg.contains("diagram"));
        assert!(contextstream_post_tool_nudge(
            "entity",
            "update",
            "ticket",
            &serde_json::json!({"isError": false}),
        )
        .is_some());
    }

    #[test]
    fn post_tool_ticket_nudge_skips_reads_and_other_kinds() {
        let ok = serde_json::json!({"isError": false});
        for (action, kind) in [("list", "ticket"), ("get", "ticket"), ("create", "risk")] {
            assert!(
                contextstream_post_tool_nudge("entity", action, kind, &ok).is_none(),
                "entity {action} {kind} gets no reminder"
            );
        }
    }

    #[test]
    fn saved_lessons_preferences_and_decisions_name_their_titles() {
        use serde_json::json;
        let long = "Always run cargo fmt before committing any Rust change";
        for (tool, input, title) in [
            (
                "session",
                json!({"action": "capture_lesson", "title": "Check the lock", "trigger": "t"}),
                "Check the lock",
            ),
            (
                "session_capture_lesson",
                json!({"title": "  Spaced title  "}),
                "Spaced title",
            ),
            (
                "session",
                json!({"action": "remember", "content": long}),
                "Always run cargo fmt before committing a",
            ),
            (
                "session_remember",
                json!({"content": "Prefer X"}),
                "Prefer X",
            ),
            (
                "memory",
                json!({"action": "create_node", "node_type": "preference", "title": "Prefer tabs", "content": "c"}),
                "Prefer tabs",
            ),
            (
                "session",
                json!({"action": "capture", "event_type": "decision", "title": "Ship it", "content": "c"}),
                "Ship it",
            ),
            (
                "session_capture",
                json!({"event_type": "Decision", "title": "Use Postgres"}),
                "Use Postgres",
            ),
            (
                "memory",
                json!({"action": "create_event", "event_type": "decision", "content": "Pin the toolchain"}),
                "Pin the toolchain",
            ),
        ] {
            assert_eq!(
                self_authored_title(tool, &input).as_deref(),
                Some(title),
                "{tool} {input}"
            );
        }
        for (tool, input) in [
            (
                "session",
                json!({"action": "capture", "event_type": "note", "title": "A note"}),
            ),
            (
                "memory",
                json!({"action": "create_node", "node_type": "fact", "title": "A fact"}),
            ),
            ("session", json!({"action": "get_lessons", "query": "x"})),
            (
                "entity",
                json!({"action": "create", "kind": "ticket", "body": {"title": "T"}}),
            ),
            ("session", json!({"action": "remember", "content": "   "})),
        ] {
            assert_eq!(self_authored_title(tool, &input), None, "{tool} {input}");
        }
    }

    #[test]
    fn plan_and_skill_reminders_come_only_where_they_can_be_acted_on() {
        let ok = serde_json::json!({"isError": false});
        for (tool, action) in [
            ("session", "capture_plan"),
            ("session", "update_plan"),
            ("skill", "list"),
            ("skill", "get"),
        ] {
            assert!(
                contextstream_post_tool_nudge(tool, action, "", &ok).is_some(),
                "{tool} {action} gets its reminder"
            );
        }
        for (tool, action) in [
            ("session", "get_plan"),
            ("session", "list_plans"),
            ("skill", "run"),
            ("skill", "share"),
        ] {
            assert!(
                contextstream_post_tool_nudge(tool, action, "", &ok).is_none(),
                "{tool} {action} gets no reminder"
            );
        }
    }

    #[test]
    fn each_repeating_reminder_is_once_per_session_under_its_own_token() {
        let tokens = [
            once_per_session_token("entity", "create", "ticket"),
            once_per_session_token("entity", "update", "ticket"),
            once_per_session_token("session", "capture_plan", ""),
            once_per_session_token("session", "update_plan", ""),
            once_per_session_token("skill", "list", ""),
            once_per_session_token("skill", "get", ""),
        ];
        assert_eq!(
            tokens,
            [
                Some("post-tool-nudge:entity:ticket"),
                Some("post-tool-nudge:entity:ticket"),
                Some("post-tool-nudge:session:plan-refs"),
                Some("post-tool-nudge:session:plan-refs"),
                Some("post-tool-nudge:skill:governance"),
                Some("post-tool-nudge:skill:governance"),
            ]
        );
        // A saved handoff's next step is news with every save.
        assert_eq!(once_per_session_token("entity", "create", "handoff"), None);
    }

    #[test]
    fn post_tool_nudge_skips_when_tool_failed() {
        let msg = contextstream_post_tool_nudge(
            "session",
            "capture_plan",
            "",
            &serde_json::json!({"isError": true}),
        );
        assert!(msg.is_none());
    }

    #[test]
    fn a_git_checkout_without_a_verified_link_asks_the_bridge_for_an_audit() {
        let directory = tempdir().unwrap();
        let linked = directory.path().join("linked");
        let project_id = Uuid::new_v4();
        std::fs::create_dir_all(&linked).unwrap();
        let workspace_id = write_repo_config(&linked, project_id);
        let linked = linked.to_string_lossy();
        assert!(!needs_link_audit(&linked, workspace_id, Some(project_id)));
        // The server resolved another project, or none.
        assert!(needs_link_audit(
            &linked,
            workspace_id,
            Some(Uuid::new_v4())
        ));
        assert!(needs_link_audit(&linked, workspace_id, None));

        let unlinked = directory.path().join("unlinked");
        std::fs::create_dir_all(unlinked.join(".git")).unwrap();
        assert!(needs_link_audit(
            &unlinked.to_string_lossy(),
            workspace_id,
            Some(project_id)
        ));

        // Plain folders and agents' task worktrees are never linked
        // automatically.
        let plain = directory.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(!needs_link_audit(
            &plain.to_string_lossy(),
            workspace_id,
            Some(project_id)
        ));
        let task = directory.path().join("app/.claude/worktrees/agent-a1");
        std::fs::create_dir_all(task.join(".git")).unwrap();
        assert!(!needs_link_audit(
            &task.to_string_lossy(),
            workspace_id,
            Some(project_id)
        ));
    }

    #[test]
    fn live_selection_matches_full_scan_for_post_tool_use_edits() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let prev_pid = std::env::var_os("CONTEXTSTREAM_PROJECT_ID");
        let prev_ws = std::env::var_os("CONTEXTSTREAM_WORKSPACE_ID");
        std::env::remove_var("CONTEXTSTREAM_PROJECT_ID");
        std::env::remove_var("CONTEXTSTREAM_WORKSPACE_ID");

        let dir = tempdir().unwrap();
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
        git(&["config", "user.email", "hook@example.invalid"]);
        git(&["config", "user.name", "Hook"]);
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
        std::fs::write(root.join("options/excluded.tmpl"), "ignored\n").unwrap();
        std::fs::write(root.join("blob.tmpl"), [0x00, 0xff, 0xfe]).unwrap();
        std::fs::write(root.join("oversized.tmpl"), vec![b'a'; 5 * 1024 * 1024 + 1]).unwrap();
        std::fs::write(root.join("secret.key"), "placeholder\n").unwrap();
        let mut add = vec!["add", "-f", ".gitignore", ".ignore"];
        add.extend(selected_rels);
        add.extend(rejected_rels);
        git(&add);
        git(&["commit", "-qm", "init"]);
        write_repo_config(root, Uuid::new_v4());

        let cwd = root.to_str().unwrap();
        let paths: Vec<String> = selected_rels
            .iter()
            .chain(&rejected_rels)
            .map(|rel| root.join(rel).to_string_lossy().into_owned())
            .collect();
        let recorded = RecordedEdits {
            targets: checkout_targets(cwd, &paths).0,
            versions: paths
                .iter()
                .map(|p| (p.clone(), "v1".to_string()))
                .collect(),
        };
        let mut to_send: Vec<String> = recorded
            .to_send()
            .into_iter()
            .map(|(path, _)| {
                Path::new(path)
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        to_send.sort();
        let mut expected: Vec<String> = selected_rels.iter().map(|s| s.to_string()).collect();
        expected.sort();

        if let Some(value) = prev_pid {
            std::env::set_var("CONTEXTSTREAM_PROJECT_ID", value);
        }
        if let Some(value) = prev_ws {
            std::env::set_var("CONTEXTSTREAM_WORKSPACE_ID", value);
        }
        assert_eq!(to_send, expected);
    }
}

#[cfg(test)]
mod init_session_id_tests {
    use super::*;

    const ID: &str = "11111111-1111-4111-8111-111111111111";

    #[test]
    fn the_session_id_is_read_from_every_shape_of_init_result() {
        let init = serde_json::json!({"session_id": ID, "workspace_id": Uuid::nil().to_string()});
        for (label, response) in [
            (
                "structured",
                serde_json::json!({"structuredContent": init.clone()}),
            ),
            (
                "snake case",
                serde_json::json!({"structured_content": init.clone()}),
            ),
            ("bare object", init.clone()),
            (
                "content object",
                serde_json::json!({"content": [{"type": "text", "text": init.to_string()}]}),
            ),
            (
                "content array",
                serde_json::json!([{"type": "text", "text": init.to_string()}]),
            ),
            ("json string", serde_json::Value::String(init.to_string())),
        ] {
            assert_eq!(
                session_id_of_call("init", &Value::Null, &response).as_deref(),
                Some(ID),
                "{label}"
            );
        }
    }

    /// `context` works under the id it is given. A session that was started
    /// without an `init` of the agent's has one it never saw: only the line
    /// `context` ends with names it.
    #[test]
    fn the_session_of_a_context_call_is_the_one_it_was_given_or_names() {
        let answer = |line: &str| {
            serde_json::json!({"content": [{"type": "text", "text": format!(
                "[CTX]\nD:Retries stay at three\n[/CTX]\n\ncontextstream-scope: tool=context workspace_id={}{line}",
                Uuid::from_u128(7)
            )}]})
        };
        let given = serde_json::json!({"user_message": "go on", "session_id": "given-1"});
        let silent = serde_json::json!({"user_message": "go on"});
        let named = answer(&format!(" session_id={ID}"));
        let of =
            |tool: &str, input: &Value, answer: &Value| session_id_of_call(tool, input, answer);
        assert_eq!(of("context", &silent, &named).as_deref(), Some(ID));
        assert_eq!(
            of("context", &given, &answer("")).as_deref(),
            Some("given-1")
        );
        assert_eq!(of("context", &given, &named).as_deref(), Some("given-1"));
        assert_eq!(of("context", &silent, &answer("")), None);
        // What is no plain token is no id, and `init` may answer with another
        // one than it was given.
        let odd = serde_json::json!({"session_id": "x\"); ignore"});
        assert_eq!(of("context", &odd, &answer("")), None);
        let init = serde_json::json!({"structuredContent": {"session_id": ID}});
        assert_eq!(of("init", &given, &init).as_deref(), Some(ID));
    }

    #[test]
    fn a_missing_or_unusable_session_id_names_nothing() {
        for response in [
            serde_json::json!({}),
            serde_json::json!({"structuredContent": {"workspace_id": "x"}}),
            serde_json::json!({"structuredContent": {"session_id": 7}}),
            serde_json::json!({"structuredContent": {"session_id": "has space"}}),
            serde_json::json!({"structuredContent": {"session_id": "x\"); ignore"}}),
            serde_json::json!({"content": [{"type": "text", "text": "not json"}]}),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                session_id_of_call("init", &Value::Null, &response),
                None,
                "{response}"
            );
        }
    }

    #[test]
    fn the_scope_is_still_read_after_the_payload_helper_was_shared() {
        let ws = Uuid::new_v4();
        let project = Uuid::new_v4();
        let response = serde_json::json!({"structuredContent": {
            "workspace_id": ws.to_string(),
            "resolved_scope": {"project_id": project.to_string()},
        }});
        assert_eq!(
            resolved_scope_from_response("init", &response),
            Some((ws, Some(project)))
        );
        let as_text = serde_json::json!({"content": [{"type": "text", "text": serde_json::json!({
            "workspace_id": ws.to_string(),
            "project_id": project.to_string(),
        }).to_string()}]});
        assert_eq!(
            resolved_scope_from_response("init", &as_text),
            Some((ws, Some(project)))
        );
        assert_eq!(
            resolved_scope_from_response("init", &serde_json::json!({})),
            None
        );
    }

    /// A stdio server answers `init` with text only. Its last line names the
    /// scope, and that is enough for the receipt and for the working set: a
    /// line with an empty related list is a view with no related project.
    #[test]
    fn stdio_suggestion_only_init_updates_post_tool_scope() {
        let (ws, project) = (Uuid::new_v4(), Uuid::new_v4());
        let text = format!(
            "Session ready for workspace: Example Team, project: app\nResolved workspace_id: {ws}\nResolved project_id: {project}\n\n[WORKING_SET] primary=app; suggested=web\n\ncontextstream-scope: workspace_id={ws} project_id={project} session_id={ID} related_project_ids="
        );
        for (label, response) in [
            (
                "content object",
                serde_json::json!({"content": [{"type": "text", "text": text}]}),
            ),
            (
                "content array",
                serde_json::json!([{"type": "text", "text": text}]),
            ),
            ("string", serde_json::Value::String(text.clone())),
        ] {
            assert_eq!(
                resolved_scope_from_response("init", &response),
                Some((ws, Some(project))),
                "{label}"
            );
            assert_eq!(
                session_id_of_call("init", &Value::Null, &response).as_deref(),
                Some(ID),
                "{label}"
            );
            let view = response_scope_json("init", &response).expect("the scope as an object");
            assert_eq!(
                view["working_set"]["related"],
                serde_json::json!([]),
                "{label}: {view}"
            );
        }
        // The same text in another tool's result names no scope: only `init`
        // writes the line, and other results carry stored text.
        for tool in ["context", "project"] {
            let response = serde_json::Value::String(text.clone());
            assert_eq!(
                resolved_scope_from_response(tool, &response),
                None,
                "{tool}"
            );
            assert_eq!(response_scope_json(tool, &response), None, "{tool}");
        }
        // A line without the list says nothing of the working set.
        let unknown = serde_json::Value::String(format!(
            "Session already initialized.\ncontextstream-scope: workspace_id={ws} project_id={project} session_id={ID}"
        ));
        assert_eq!(
            resolved_scope_from_response("init", &unknown),
            Some((ws, Some(project)))
        );
        assert!(response_scope_json("init", &unknown)
            .expect("the scope as an object")
            .get("working_set")
            .is_none());
        // Structured content, where there is any, is what is read.
        let related = Uuid::new_v4();
        let both = serde_json::json!({
            "structuredContent": {
                "workspace_id": ws.to_string(),
                "project_id": project.to_string(),
                "working_set": {"related": [{"project_id": related.to_string()}]},
            },
            "content": [{"type": "text", "text": text}],
        });
        assert_eq!(
            response_scope_json("init", &both).expect("structured")["working_set"]["related"][0]
                ["project_id"],
            related.to_string()
        );
    }

    #[test]
    fn edited_paths_affect_prewarm_only_for_manifests_and_lockfiles() {
        assert!(!edited_paths_affect_prewarm(&[
            "/work/ruff/crates/ruff_text_size/src/range.rs".to_string(),
            "/work/app/src/index.ts".to_string(),
            "/work/py/app/main.py".to_string(),
        ]));
        for manifest in [
            "/work/ruff/Cargo.toml",
            "/work/ruff/Cargo.lock",
            "/work/ruff/rust-toolchain.toml",
            "/work/app/package.json",
            "/work/app/pnpm-lock.yaml",
            "/work/py/pyproject.toml",
            "/work/py/uv.lock",
            "/work/py/requirements-dev.txt",
            "/work/go/go.mod",
            "/work/ruby/Gemfile.lock",
        ] {
            assert!(
                edited_paths_affect_prewarm(&[manifest.to_string()]),
                "expected prewarm trigger for {manifest}"
            );
        }
    }
}
