//! Antigravity (desktop app and `agy`) lifecycle hooks, installed as the
//! `contextstream` entry of the ContextStream plugin's `hooks.json`
//! (`~/.gemini/config/plugins/contextstream/hooks.json`).
//!
//! Antigravity runs hook commands in the plugin's folder, so the session's
//! folder comes from `workspacePaths[0]`, and its session from
//! `conversationId`. Antigravity reaches MCP tools only through one generic
//! `call_mcp_tool`, so an agent nobody reminds falls back to its own grep and
//! find. These hooks bring the ContextStream workflow to it outside the rules
//! budget:
//! - `SessionStart` (`agy-session-start`): records the repository and agent
//!   handle the first message names, and adds a system message with the
//!   workflow for this workspace. Its `init` call names the folder, and in a
//!   folder linked to a project the workspace and project too
//!   ([`LinkedProject`]).
//! - `PreInvocation` (`agy-pre-invocation`): runs before each model call.
//!   Shows notices a background poll fetched as a system message, which stays
//!   in the conversation, and starts the next poll when one is due. Then, as
//!   an ephemeral message: until a ContextStream call grounds the request, a
//!   reminder to call `init` (once, with the same arguments) and `context` (at most
//!   [`MAX_GROUNDING_REMINDERS`] per request); after a local code search in an
//!   indexed folder before any ContextStream `search` for the request, the
//!   `search` call to make instead (at most [`MAX_SEARCH_NUDGES`]).
//! - `PostToolUse` (`agy-post-tool-use`, matcher `*`): records ContextStream
//!   calls and local code searches for the next `PreInvocation`, and reads
//!   tool arguments (`CommandLine`, `TargetFile`, ...) so a scratch-folder
//!   session is scoped to the repository it works in. Outputs `{}`.
//! - `PreToolUse` (`agy-pre-tool-use`, matcher `*`): in a folder where
//!   ContextStream is off, denies a ContextStream call with the line the
//!   local server and the hosted gateway refuse with
//!   ([`pre_tool_use_answer`]); every other call, and every call in a folder
//!   where it is on, gets `{}`. Antigravity lets a call go on when a
//!   `PreToolUse` hook answers `{}` (its own permission settings then apply
//!   as before), and stops it when the hook answers
//!   `{"decision": "deny", "reason": ...}`, showing the model the reason.
//!   The hook never answers `"allow"`, which would skip those settings.
//!
//! Per-conversation state lives in `~/.contextstream/agy-sessions/`.

use anyhow::Result;
use chrono::Utc;
use mcp_session::active::ActiveDecision;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::common;
use super::durable_capture::{sha256_hex, state_dir, with_locked_json};
use super::mid_run_notices;
use super::pre_tool_use;
use super::read_stdin_json;

/// Reminders to ground one request before the hooks stop asking.
const MAX_GROUNDING_REMINDERS: u32 = 3;
/// Search-first nudges for one request.
const MAX_SEARCH_NUDGES: u32 = 2;
/// Conversation state untouched this long goes at the next session start.
const MAX_STATE_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Antigravity's own code-search tools, by hook and by model-facing name.
const LOCAL_SEARCH_TOOLS: &[&str] = &[
    "grep_search",
    "find_by_name",
    "find",
    "codebase_search",
    "code_search",
];
const SHELL_TOOLS: &[&str] = &["run_command", "shell_exec"];
const MCP_TOOL: &str = "call_mcp_tool";

/// What the hooks know about one conversation.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Conversation {
    /// Hash of the request (`lastUserInput`) the fields below describe.
    #[serde(default)]
    request: String,
    /// `init` or `context` ran in this conversation.
    #[serde(default)]
    initialized: bool,
    /// A ContextStream call ran for this request.
    #[serde(default)]
    grounded: bool,
    /// ContextStream `search` ran for this request.
    #[serde(default)]
    searched: bool,
    #[serde(default)]
    grounding_reminders: u32,
    #[serde(default)]
    search_nudges: u32,
    /// The latest local code search, for the next model call's nudge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_search: Option<LocalSearch>,
    #[serde(default)]
    updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LocalSearch {
    tool: String,
    query: String,
}

/// A tool call, as far as these hooks care.
#[derive(Debug, PartialEq)]
enum ToolCall {
    ContextStream(String),
    LocalSearch(LocalSearch),
    Other,
}

impl Conversation {
    /// Start a new request's counts on the first model call of a request, or
    /// when the request text changed without one.
    fn begin_request(&mut self, request: &str, first_invocation: bool) {
        if first_invocation || self.request != request {
            *self = Conversation {
                request: request.to_string(),
                initialized: self.initialized,
                ..Conversation::default()
            };
        }
    }

    fn observe(&mut self, call: ToolCall) {
        match call {
            ToolCall::ContextStream(tool) => {
                self.grounded = true;
                if matches!(tool.as_str(), "init" | "context") {
                    self.initialized = true;
                }
                if tool == "search" {
                    self.searched = true;
                    self.local_search = None;
                }
            }
            ToolCall::LocalSearch(search) if !self.searched => self.local_search = Some(search),
            ToolCall::LocalSearch(_) | ToolCall::Other => {}
        }
    }

    /// The ephemeral message for the next model call, if one is due. The
    /// folder's link is read only for a reminder that names `init`.
    fn next_guidance(
        &mut self,
        workspace: &str,
        linked: impl FnOnce() -> Option<LinkedProject>,
    ) -> Option<String> {
        if !self.grounded && self.grounding_reminders < MAX_GROUNDING_REMINDERS {
            self.grounding_reminders += 1;
            let init = (!self.initialized).then(|| init_arguments(workspace, linked().as_ref()));
            return Some(grounding_reminder(init.as_deref()));
        }
        let search = self.local_search.take()?;
        if self.searched || self.search_nudges >= MAX_SEARCH_NUDGES {
            return None;
        }
        self.search_nudges += 1;
        Some(search_nudge(&search))
    }
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// The workspace and project a session's folder is linked to: both ids, as
/// the environment or the folder's `.contextstream/config.json` names them
/// (`common::folder_scope`), which are the ids the session-start text of
/// Claude Code and Codex puts in its `init` call
/// (`session_start::linked_init_line`). The hosted gateway and the relay
/// cannot read the folder, and an `init` that names only `folder_path` finds
/// no project that has no path and no repository, as `contextstream-mcp on`
/// makes for a plain folder. The machine's workspace is never one of them: a
/// folder linked to no project is not given one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkedProject {
    workspace_id: String,
    project_id: String,
}

impl LinkedProject {
    /// The link a scope names: both ids, each a UUID.
    fn of(scope: (Option<String>, Option<String>)) -> Option<Self> {
        let id = |value: Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| uuid::Uuid::parse_str(value).is_ok())
                .map(str::to_string)
        };
        let (workspace_id, project_id) = scope;
        Some(Self {
            workspace_id: id(workspace_id)?,
            project_id: id(project_id)?,
        })
    }

    /// The link of the session's folder `folder`. Local files only.
    fn of_folder(folder: &str) -> Option<Self> {
        if folder.trim().is_empty() {
            return None;
        }
        Self::of(common::folder_scope(folder))
    }
}

/// The `Arguments` of the `init` call the hooks name for the session's
/// folder: its path, and the workspace and project it is linked to. Each
/// value is a JSON string, so any path keeps the object valid.
fn init_arguments(folder: &str, linked: Option<&LinkedProject>) -> String {
    let folder = json_string(folder);
    match linked {
        Some(linked) => format!(
            "{{\"folder_path\": {folder}, \"workspace_id\": {}, \"project_id\": {}}}",
            json_string(&linked.workspace_id),
            json_string(&linked.project_id)
        ),
        None => format!("{{\"folder_path\": {folder}}}"),
    }
}

fn session_guidance(workspace: &str, linked: Option<&LinkedProject>) -> String {
    let init = init_arguments(workspace, linked);
    format!(
        "ContextStream is connected for this workspace as the `contextstream` MCP server. Call its tools with `call_mcp_tool` (`ServerName` \"contextstream\"):\n\
         - First, `init` with {init}. Then, at the start of each request and before other tools, `context` with {{\"user_message\": \"<the request>\", \"session_id\": \"<from init>\"}}, and act on the lessons, preferences and prior work it returns.\n\
         - Find code with `search` ({{\"query\": \"...\", \"mode\": \"auto\"}}) before `grep_search`, `find_by_name`, or grep/rg/find in `run_command`; open the files it returns with `view_file`.\n\
         - Keep decisions, lessons and plans in ContextStream (`session`, `memory`), not in local files. The `contextstream` skill is the full reference."
    )
}

/// The reminder to ground a request; with `init`'s arguments
/// ([`init_arguments`]) while the conversation has not called it.
fn grounding_reminder(init_arguments: Option<&str>) -> String {
    let init = match init_arguments {
        Some(arguments) => format!(
            "`call_mcp_tool(ServerName=\"contextstream\", ToolName=\"init\", Arguments={arguments})`, then "
        ),
        None => String::new(),
    };
    format!(
        "[ContextStream] Ground this request before other tools: {init}`call_mcp_tool(ServerName=\"contextstream\", ToolName=\"context\", Arguments={{\"user_message\": \"<this request>\", \"session_id\": \"<from init>\"}})`. Then find code with ContextStream `search` before `grep_search`, `find_by_name`, or grep/rg/find in `run_command`."
    )
}

fn search_nudge(search: &LocalSearch) -> String {
    let query = search.query.trim();
    let (shown, arguments) = if query.is_empty() {
        (
            String::new(),
            "{\"query\": \"<what you are looking for>\", \"mode\": \"auto\"}".to_string(),
        )
    } else {
        (
            format!(" for {}", json_string(query)),
            format!(
                "{{\"query\": {}, \"mode\": \"{}\"}}",
                json_string(query),
                pre_tool_use::search_mode_for(query)
            ),
        )
    };
    format!(
        "[ContextStream] You searched with `{tool}`{shown}. ContextStream has an index of this folder: search it first with `call_mcp_tool(ServerName=\"contextstream\", ToolName=\"search\", Arguments={arguments})`. Its results are file paths with line numbers. Keep local search for files created in this conversation, logs and command output, or for when ContextStream finds nothing relevant.",
        tool = search.tool
    )
}

fn is_contextstream_server(name: &str) -> bool {
    name.to_ascii_lowercase().contains("contextstream")
}

/// The first non-empty string among `keys` in `args`.
fn string_arg(args: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            args.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_default()
        .to_string()
}

fn classify(name: &str, args: &Value, folder_is_indexed: impl FnOnce() -> bool) -> ToolCall {
    if name == MCP_TOOL {
        let server = string_arg(args, &["ServerName", "serverName", "server_name"]);
        if is_contextstream_server(&server) {
            let tool = string_arg(args, &["ToolName", "toolName", "tool_name"]);
            return ToolCall::ContextStream(tool.to_ascii_lowercase());
        }
        return ToolCall::Other;
    }
    let search = if LOCAL_SEARCH_TOOLS.contains(&name) {
        Some(LocalSearch {
            tool: name.to_string(),
            query: string_arg(
                args,
                &["Query", "SearchQuery", "Pattern", "query", "pattern"],
            ),
        })
    } else if SHELL_TOOLS.contains(&name) {
        pre_tool_use::shell_code_search(&string_arg(args, &["CommandLine", "command"])).map(
            |(tool, query)| LocalSearch {
                tool: tool.to_string(),
                query,
            },
        )
    } else {
        None
    };
    match search {
        Some(search) if folder_is_indexed() => ToolCall::LocalSearch(search),
        _ => ToolCall::Other,
    }
}

fn sessions_dir() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("agy-sessions"))
}

fn state_path(input: &Value, cwd: &str) -> Option<PathBuf> {
    let key = mid_run_notices::session_state_key(input, cwd);
    sessions_dir().map(|dir| dir.join(format!("{key}.json")))
}

fn request_key(input: &Value) -> String {
    let request = input
        .get("lastUserInput")
        .and_then(Value::as_str)
        .unwrap_or_default();
    sha256_hex(request.as_bytes())
}

fn update_conversation<T>(
    input: &Value,
    cwd: &str,
    update: impl FnOnce(&mut Conversation) -> T,
) -> Option<T> {
    let path = state_path(input, cwd)?;
    with_locked_json(&path, |conversation: &mut Conversation| {
        let result = update(conversation);
        conversation.updated_at = Utc::now().to_rfc3339();
        result
    })
}

/// Remove conversation state nobody touched for a day.
fn remove_stale_state() {
    let Some(dir) = sessions_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > MAX_STATE_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn session_init_enabled() -> bool {
    std::env::var("CONTEXTSTREAM_SESSION_INIT_ENABLED")
        .map(|value| value != "false")
        .unwrap_or(true)
}

fn write_agy_steps(steps: Vec<Value>) -> Result<()> {
    let out = if steps.is_empty() {
        json!({})
    } else {
        json!({ "injectSteps": steps })
    };
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}

/// Whether this machine has a ContextStream key. The plugin's hooks also run
/// where it was installed from its repository and `setup` never ran: with no
/// key they would tell the model ContextStream is connected, and its first
/// call would fail, so they stay silent.
fn has_key() -> bool {
    crate::setup::get_api_key().is_some()
}

pub async fn handle_session_start() -> Result<()> {
    let input = read_stdin_json()?;
    let cwd = common::extract_cwd(&input);
    mid_run_notices::observe_session_context(&input, &cwd);
    remove_stale_state();
    let mut steps = Vec::new();
    if session_init_enabled() && has_key() && !cwd.trim().is_empty() {
        let guidance = session_guidance(&cwd, LinkedProject::of_folder(&cwd).as_ref());
        steps.push(json!({"systemMessage": {"systemMessage": guidance}}));
    }
    write_agy_steps(steps)
}

pub async fn handle_pre_invocation() -> Result<()> {
    let input = read_stdin_json()?;
    if !has_key() {
        return write_agy_steps(Vec::new());
    }
    let cwd = common::extract_cwd(&input);
    let mut steps = Vec::new();
    let lent_notice = mid_run_notices::notice_to_show(&input, &cwd, "antigravity");
    if let Some(ref notice) = lent_notice {
        steps.push(json!({"systemMessage": {"systemMessage": notice.text}}));
    }
    let first_invocation = input.get("invocationNum").and_then(Value::as_u64) == Some(0);
    let request = request_key(&input);
    let guidance = update_conversation(&input, &cwd, |conversation| {
        conversation.begin_request(&request, first_invocation);
        conversation.next_guidance(&cwd, || LinkedProject::of_folder(&cwd))
    })
    .flatten();
    if let Some(guidance) = guidance {
        steps.push(json!({ "ephemeralMessage": guidance }));
    }
    write_agy_steps(steps)?;
    if let Some(notice) = lent_notice {
        notice.confirm_printed(&input, &cwd, "antigravity");
    }
    Ok(())
}

/// Whether the hook's tool call is a call of a ContextStream tool
/// (`call_mcp_tool` to a server whose name says ContextStream).
fn is_contextstream_call(input: &Value) -> bool {
    let Some(call) = input.get("toolCall") else {
        return false;
    };
    let args = call.get("args").unwrap_or(&Value::Null);
    call.get("name").and_then(Value::as_str) == Some(MCP_TOOL)
        && is_contextstream_server(&string_arg(
            args,
            &["ServerName", "serverName", "server_name"],
        ))
}

/// The folder of the session a hook runs for: the input's `cwd`, unless that
/// is the home folder or the filesystem root (`agy` started there, with
/// `--add-dir`); then the one other folder of `workspacePaths`, as the local
/// server takes its client's one root (`active_gate`). None when no folder
/// says where the session is.
fn session_folder(input: &Value, home: Option<&Path>) -> Option<PathBuf> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(PathBuf::from)
    };
    if let Some(cwd) = input.get("cwd").and_then(text) {
        if crate::active_gate::names_a_session_folder(&cwd, home) {
            return Some(cwd);
        }
    }
    let workspace = input
        .get("workspacePaths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(text);
    crate::active_gate::the_one_session_folder(workspace, home)
}

/// The `PreToolUse` answer: `{"decision": "deny", "reason": <the line>}` for
/// a ContextStream call from a session whose folder is off, `{}` for
/// everything else. `decide` is `folder::decide_in_time`: a folder that
/// cannot be decided in time is not refused, as before folders could be off.
fn pre_tool_use_answer(
    input: &Value,
    home: Option<&Path>,
    decide: impl FnOnce(&Path) -> Option<ActiveDecision>,
) -> Value {
    if !is_contextstream_call(input) {
        return json!({});
    }
    let Some(folder) = session_folder(input, home) else {
        return json!({});
    };
    match decide(&folder) {
        Some(decision) if !decision.is_on() => json!({
            "decision": "deny",
            "reason": super::folder::tool_refusal(&decision),
        }),
        _ => json!({}),
    }
}

fn write_pre_tool_use_answer(input: &Value) -> Result<()> {
    let home = dirs::home_dir();
    let answer = pre_tool_use_answer(input, home.as_deref(), super::folder::decide_in_time);
    println!("{}", serde_json::to_string(&answer)?);
    Ok(())
}

/// `agy-pre-tool-use` where the dispatcher found the hook's folder on. The
/// session's folder may still be off: `agy` started in the home folder, which
/// is on, for a workspace folder that is off.
pub async fn handle_pre_tool_use() -> Result<()> {
    let input = read_stdin_json()?;
    write_pre_tool_use_answer(&input)
}

/// `agy-pre-tool-use` where the dispatcher found the hook's folder off. The
/// session's folder may still be on: `agy` started in the home folder, off
/// under the setting `projects`, for a linked workspace folder. Either way
/// the hook only decides: nothing is recorded or sent.
pub(super) fn answer_pre_tool_use_in_off_folder(input: &Value) -> Result<()> {
    write_pre_tool_use_answer(input)
}

pub async fn handle_post_tool_use() -> Result<()> {
    let input = read_stdin_json()?;
    let cwd = common::extract_cwd(&input);
    if let Some(call) = input.get("toolCall") {
        let args = call.get("args").cloned().unwrap_or(Value::Null);
        if !args.is_null() {
            mid_run_notices::observe_tool_args(&input, &cwd, &args);
        }
        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        let observed = classify(name, &args, || pre_tool_use::folder_is_indexed(&cwd));
        if let ToolCall::ContextStream(ref cs_tool) = observed {
            // Link Antigravity's `conversationId` to the API `session_id` and
            // resolved scope whenever `init` or `context` runs, so hooks and
            // MCP calls share one coordination identity.
            if let Some(response) = input
                .get("toolResponse")
                .or_else(|| input.get("tool_response"))
                .or_else(|| call.get("result"))
                .or_else(|| call.get("response"))
            {
                mid_run_notices::record_tool_result_delivery(&input, &cwd, response);
                if matches!(cs_tool.as_str(), "init" | "context") {
                    record_antigravity_session_scope(&input, &cwd, cs_tool, response);
                }
            }
        }
        if observed != ToolCall::Other {
            let request = request_key(&input);
            update_conversation(&input, &cwd, |conversation| {
                conversation.begin_request(&request, false);
                conversation.observe(observed);
            });
        }
    }
    write_agy_steps(Vec::new())
}

/// Extract `(workspace_id, project_id, api_session_id)` from an Antigravity
/// MCP tool response and persist the link in `durable_capture::record_session_scope`.
fn record_antigravity_session_scope(input: &Value, cwd: &str, cs_tool: &str, response: &Value) {
    let Some(host_session) = common::host_session_key(input) else {
        return;
    };
    let parsed_obj: Option<Value> = if response.is_object()
        && (response.get("workspace_id").is_some()
            || response.get("session_id").is_some()
            || response.get("structuredContent").is_some())
    {
        Some(
            response
                .get("structuredContent")
                .cloned()
                .unwrap_or_else(|| response.clone()),
        )
    } else {
        let text = response.as_str().map(str::to_string).or_else(|| {
            response
                .get("content")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find_map(|b| b.get("text").and_then(Value::as_str))
                })
                .map(str::to_string)
        });
        text.and_then(|t| {
            serde_json::from_str::<Value>(&t).ok().or_else(|| {
                if cs_tool == "init" {
                    mcp_tools::domains::scope_line::ScopeLine::parse(&t).map(|l| l.to_value())
                } else {
                    None
                }
            })
        })
    };
    let Some(obj) = parsed_obj else {
        return;
    };
    let pick_uuid = |key: &str| {
        obj.get(key)
            .or_else(|| obj.get("resolved_scope").and_then(|s| s.get(key)))
            .and_then(Value::as_str)
            .and_then(|raw| uuid::Uuid::parse_str(raw.trim()).ok())
    };
    let Some(workspace_id) = pick_uuid("workspace_id") else {
        return;
    };
    let project_id = pick_uuid("project_id");
    let api_session_id = obj
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(super::durable_capture::plain_session_id);
    super::durable_capture::record_session_scope(
        &host_session,
        cwd,
        workspace_id,
        project_id,
        api_session_id.as_deref(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_payloads_resolve_folder_and_session() {
        let input = json!({
            "conversationId": "550e8400-e29b-41d4-a716-446655440000",
            "workspacePaths": ["/home/dev/work/agent-proof.a1b2"],
            "invocationNum": 3,
        });
        assert_eq!(
            common::extract_cwd(&input),
            "/home/dev/work/agent-proof.a1b2"
        );
        assert_eq!(
            common::host_session_key(&input).as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
    }

    fn mcp(server: &str, tool: &str) -> Value {
        json!({"ServerName": server, "ToolName": tool, "Arguments": {}})
    }

    #[test]
    fn tool_calls_are_classified_from_antigravity_payloads() {
        assert_eq!(
            classify("call_mcp_tool", &mcp("contextstream", "Search"), || true),
            ToolCall::ContextStream("search".into())
        );
        assert_eq!(
            classify("call_mcp_tool", &mcp("github", "search"), || true),
            ToolCall::Other
        );
        assert_eq!(
            classify(
                "run_command",
                &json!({"CommandLine": "grep -rn \"mcpServers\" crates"}),
                || true
            ),
            ToolCall::LocalSearch(LocalSearch {
                tool: "grep".into(),
                query: "mcpServers".into()
            })
        );
        // Filtering command output is not code search.
        assert_eq!(
            classify(
                "run_command",
                &json!({"CommandLine": "ps aux | grep agy"}),
                || true
            ),
            ToolCall::Other
        );
        assert_eq!(
            classify("grep_search", &json!({"Query": "fn install_hooks"}), || {
                true
            }),
            ToolCall::LocalSearch(LocalSearch {
                tool: "grep_search".into(),
                query: "fn install_hooks".into()
            })
        );
        // Without an index there is nothing better to point at.
        assert_eq!(
            classify("grep_search", &json!({"Query": "x"}), || false),
            ToolCall::Other
        );
        assert_eq!(
            classify("read_file", &json!({"Path": "/x"}), || true),
            ToolCall::Other
        );
    }

    /// A folder linked to no project, for the reminders.
    fn unlinked() -> Option<LinkedProject> {
        None
    }

    #[test]
    fn a_request_is_reminded_until_contextstream_grounds_it() {
        let mut conversation = Conversation::default();
        conversation.begin_request("r1", true);
        let first = conversation
            .next_guidance("/repo", unlinked)
            .expect("first reminder");
        assert!(first.contains("ToolName=\"init\""), "{first}");
        assert!(first.contains("\"folder_path\": \"/repo\""), "{first}");
        assert!(first.contains("ToolName=\"context\""), "{first}");

        // Ignored: asked again, up to the cap.
        assert!(conversation.next_guidance("/repo", unlinked).is_some());
        assert!(conversation.next_guidance("/repo", unlinked).is_some());
        assert_eq!(conversation.next_guidance("/repo", unlinked), None);

        // The next request starts over, and no longer asks for init once it
        // ran: the folder's link is not even read then.
        conversation.observe(ToolCall::ContextStream("init".into()));
        conversation.begin_request("r2", true);
        let next = conversation
            .next_guidance("/repo", || panic!("the link is read only for init"))
            .expect("reminder for r2");
        assert!(!next.contains("ToolName=\"init\""), "{next}");
        conversation.observe(ToolCall::ContextStream("context".into()));
        assert_eq!(conversation.next_guidance("/repo", unlinked), None);
    }

    #[test]
    fn a_local_search_before_contextstream_search_is_nudged_once_each() {
        let mut conversation = Conversation::default();
        conversation.begin_request("r1", true);
        conversation.observe(ToolCall::ContextStream("context".into()));
        assert_eq!(conversation.next_guidance("/repo", unlinked), None);

        let grep = LocalSearch {
            tool: "grep".into(),
            query: "mcp_config_path".into(),
        };
        conversation.observe(ToolCall::LocalSearch(grep.clone()));
        let nudge = conversation
            .next_guidance("/repo", unlinked)
            .expect("nudge");
        assert!(nudge.contains("ToolName=\"search\""), "{nudge}");
        assert!(nudge.contains("\"query\": \"mcp_config_path\""), "{nudge}");
        assert_eq!(
            conversation.next_guidance("/repo", unlinked),
            None,
            "shown once"
        );

        conversation.observe(ToolCall::LocalSearch(grep.clone()));
        assert!(conversation.next_guidance("/repo", unlinked).is_some());
        conversation.observe(ToolCall::LocalSearch(grep.clone()));
        assert_eq!(
            conversation.next_guidance("/repo", unlinked),
            None,
            "capped"
        );

        // After a ContextStream search, local search is the agent's call.
        conversation.begin_request("r2", true);
        conversation.observe(ToolCall::ContextStream("search".into()));
        conversation.observe(ToolCall::LocalSearch(grep));
        assert_eq!(conversation.next_guidance("/repo", unlinked), None);
    }

    const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
    const PROJECT: &str = "22222222-2222-4222-8222-222222222222";

    /// `folder`, with a `.contextstream/config.json` of `config` when given.
    fn folder_with(folder: &Path, config: Option<Value>) -> String {
        std::fs::create_dir_all(folder).unwrap();
        if let Some(config) = config {
            std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
            std::fs::write(
                folder.join(".contextstream").join("config.json"),
                config.to_string(),
            )
            .unwrap();
        }
        folder.to_string_lossy().into_owned()
    }

    /// The link the hooks read for `folder`: its own config's ids, as
    /// [`LinkedProject::of_folder`] reads them with no ids in the
    /// environment.
    fn link_of(folder: &str) -> Option<LinkedProject> {
        LinkedProject::of(common::scope_ids(
            None,
            None,
            common::nearest_folder_scope(Path::new(folder)),
        ))
    }

    /// The `Arguments` object a text gives `init`, parsed.
    fn init_arguments_in(text: &str, opening: &str) -> Value {
        let start = text.find(opening).expect("the init call") + opening.len();
        let mut stream =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        stream
            .next()
            .expect("an arguments object")
            .expect("valid JSON")
    }

    #[test]
    fn a_linked_folder_is_initialized_with_its_workspace_and_project() {
        let base = tempfile::tempdir().unwrap();
        // A path that would end the quoting if it were written as it is.
        let folder = folder_with(
            &base.path().join("a \"quoted\" dir"),
            Some(
                json!({"workspace_id": WORKSPACE, "project_id": PROJECT, "project_name": "notes"}),
            ),
        );
        let linked = link_of(&folder).expect("a linked folder");
        assert_eq!(
            linked,
            LinkedProject {
                workspace_id: WORKSPACE.to_string(),
                project_id: PROJECT.to_string(),
            }
        );
        let expected =
            json!({"folder_path": folder, "workspace_id": WORKSPACE, "project_id": PROJECT});

        let guidance = session_guidance(&folder, Some(&linked));
        assert_eq!(
            init_arguments_in(&guidance, "First, `init` with "),
            expected,
            "{guidance}"
        );

        let mut conversation = Conversation::default();
        conversation.begin_request("r1", true);
        let reminder = conversation
            .next_guidance(&folder, || Some(linked.clone()))
            .expect("a reminder");
        assert_eq!(
            init_arguments_in(&reminder, "ToolName=\"init\", Arguments="),
            expected,
            "{reminder}"
        );

        // A folder inside it is in the same project, as for Claude Code.
        let inner = folder_with(&Path::new(&folder).join("src"), None);
        assert_eq!(link_of(&inner), Some(linked));
    }

    #[test]
    fn an_unlinked_folder_is_initialized_with_its_path_alone() {
        let base = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(base.path()).unwrap();
        // No config; a config that names only a workspace (a project of a
        // parent folder is not the folder's, and the machine's workspace
        // names no project); ids that are not ids.
        for (name, config) in [
            ("plain", None),
            ("workspace-only", Some(json!({"workspace_id": WORKSPACE}))),
            ("project-only", Some(json!({"project_id": PROJECT}))),
            (
                "not-ids",
                Some(json!({"workspace_id": "<workspace>", "project_id": PROJECT})),
            ),
        ] {
            let folder = folder_with(&canonical.join(name), config);
            assert_eq!(link_of(&folder), None, "{name}");
        }
        assert_eq!(LinkedProject::of((Some(WORKSPACE.into()), None)), None);
        assert_eq!(LinkedProject::of((None, Some(PROJECT.into()))), None);
        assert_eq!(LinkedProject::of_folder(" "), None);

        // The texts are the ones the hooks gave before folders were linked.
        assert_eq!(
            session_guidance("/repo", None),
            "ContextStream is connected for this workspace as the `contextstream` MCP server. Call its tools with `call_mcp_tool` (`ServerName` \"contextstream\"):\n\
             - First, `init` with {\"folder_path\": \"/repo\"}. Then, at the start of each request and before other tools, `context` with {\"user_message\": \"<the request>\", \"session_id\": \"<from init>\"}, and act on the lessons, preferences and prior work it returns.\n\
             - Find code with `search` ({\"query\": \"...\", \"mode\": \"auto\"}) before `grep_search`, `find_by_name`, or grep/rg/find in `run_command`; open the files it returns with `view_file`.\n\
             - Keep decisions, lessons and plans in ContextStream (`session`, `memory`), not in local files. The `contextstream` skill is the full reference."
        );
        let mut conversation = Conversation::default();
        conversation.begin_request("r1", true);
        assert_eq!(
            conversation.next_guidance("/repo", unlinked).as_deref(),
            Some(
                "[ContextStream] Ground this request before other tools: `call_mcp_tool(ServerName=\"contextstream\", ToolName=\"init\", Arguments={\"folder_path\": \"/repo\"})`, then `call_mcp_tool(ServerName=\"contextstream\", ToolName=\"context\", Arguments={\"user_message\": \"<this request>\", \"session_id\": \"<from init>\"})`. Then find code with ContextStream `search` before `grep_search`, `find_by_name`, or grep/rg/find in `run_command`."
            )
        );
    }

    #[test]
    fn a_changed_request_resets_counts_without_a_first_invocation() {
        let mut conversation = Conversation::default();
        conversation.begin_request("r1", true);
        conversation.observe(ToolCall::ContextStream("search".into()));
        conversation.begin_request("r1", false);
        assert!(conversation.searched);
        conversation.begin_request("r2", false);
        assert!(!conversation.searched);
        assert!(!conversation.initialized);
    }

    /// A temporary home under the setting `projects`, with a folder its list
    /// turns on and one it turns off.
    struct Machine {
        _base: tempfile::TempDir,
        home: PathBuf,
        on: PathBuf,
        off: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let base = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(base.path()).unwrap();
            let (home, on, off) = (root.join("home"), root.join("app"), root.join("notes"));
            for folder in [&home.join(".contextstream"), &on, &off] {
                std::fs::create_dir_all(folder).unwrap();
            }
            std::fs::write(
                home.join(".contextstream/active.json"),
                json!({"version": 1, "active": "projects", "folders": [
                    {"path": on, "state": "on"}, {"path": off, "state": "off"}
                ]})
                .to_string(),
            )
            .unwrap();
            Self {
                _base: base,
                home,
                on,
                off,
            }
        }

        fn answer(&self, input: &Value) -> Value {
            let context = mcp_session::active::ActiveContext {
                env_value: None,
                home: Some(self.home.clone()),
            };
            pre_tool_use_answer(input, Some(&self.home), |folder| {
                Some(mcp_session::active::resolve_active_in(folder, &context))
            })
        }
    }

    /// What `agy` gives its `PreToolUse` hook for a call of `server`'s `tool`.
    fn agy_call(cwd: &Path, workspace: &[&Path], server: &str, arguments: Value) -> Value {
        json!({
            "hookEventName": "PreToolUse",
            "cwd": cwd,
            "workspacePaths": workspace,
            "toolCall": {
                "name": "call_mcp_tool",
                "args": {"ServerName": server, "ToolName": "init", "Arguments": arguments},
            },
        })
    }

    fn denied(answer: &Value) -> bool {
        answer
            == &json!({
                "decision": "deny",
                "reason": mcp_client::folder_active::OFF_FOLDER_REFUSAL,
            })
    }

    #[test]
    fn a_contextstream_call_is_denied_in_an_off_folder_and_nothing_else_is() {
        let machine = Machine::new();
        let (on, off) = (machine.on.as_path(), machine.off.as_path());
        let empty = json!({});

        // In the off folder: ContextStream's calls are denied with the line
        // the servers refuse with, whatever they name.
        for arguments in [
            json!({}),
            json!({"folder_path": off}),
            json!({"folder_path": on}),
        ] {
            let answer = machine.answer(&agy_call(off, &[off], "contextstream", arguments));
            assert!(denied(&answer), "{answer}");
        }
        assert!(denied(&machine.answer(&agy_call(
            off,
            &[off],
            "ContextStream",
            json!({})
        ))));
        // Another server's tool, and Antigravity's own tools, are not
        // ContextStream's business.
        assert_eq!(
            machine.answer(&agy_call(off, &[off], "github", json!({}))),
            empty
        );
        let edit = json!({
            "cwd": off, "workspacePaths": [off],
            "toolCall": {"name": "write_to_file", "args": {"TargetFile": off.join("a.txt")}},
        });
        assert_eq!(machine.answer(&edit), empty);

        // In the on folder nothing that could deny is answered: a call that
        // names the off folder is the local server's to refuse.
        for arguments in [json!({}), json!({"folder_path": off})] {
            assert_eq!(
                machine.answer(&agy_call(on, &[on], "contextstream", arguments)),
                empty
            );
        }
    }

    #[test]
    fn started_in_the_home_folder_the_one_workspace_folder_decides() {
        let machine = Machine::new();
        let (home, on, off) = (
            machine.home.as_path(),
            machine.on.as_path(),
            machine.off.as_path(),
        );
        let call = |cwd: &Path, workspace: &[&Path]| {
            machine.answer(&agy_call(cwd, workspace, "contextstream", json!({})))
        };
        // `agy --add-dir` from the home folder, which is off under `projects`
        // and on under `everywhere` alike: the added folder decides.
        assert!(denied(&call(home, &[home, off])));
        assert_eq!(call(home, &[home, on]), json!({}));
        // No folder, or more than one: nothing says where the session is.
        assert_eq!(call(home, &[home]), json!({}));
        assert_eq!(call(home, &[home, on, off]), json!({}));
        assert_eq!(call(Path::new("/"), &[Path::new("/")]), json!({}));
        assert!(denied(&call(Path::new("/"), &[Path::new("/"), off])));
        // A payload without `cwd`.
        let mut input = agy_call(off, &[off], "contextstream", json!({}));
        input.as_object_mut().unwrap().remove("cwd");
        assert!(denied(&machine.answer(&input)));
        // A folder that cannot be decided in time is not refused.
        let undecided = pre_tool_use_answer(
            &agy_call(off, &[off], "contextstream", json!({})),
            Some(home),
            |_| None,
        );
        assert_eq!(undecided, json!({}));
    }

    #[test]
    fn messages_are_valid_for_any_workspace_path() {
        let guidance = session_guidance("/tmp/a \"quoted\" dir", None);
        assert!(
            guidance.contains(r#"{"folder_path": "/tmp/a \"quoted\" dir"}"#),
            "{guidance}"
        );
        let nudge = search_nudge(&LocalSearch {
            tool: "find".into(),
            query: String::new(),
        });
        assert!(nudge.contains("<what you are looking for>"), "{nudge}");
    }

    #[test]
    fn post_tool_use_records_antigravity_conversation_to_api_session_scope() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("temp home");
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());

        let conv_id = "conv-agy-1234";
        let ws = "11111111-1111-4111-8111-111111111111";
        let proj = "22222222-2222-4222-8222-222222222222";
        let api_sid = "33333333-3333-4333-8333-333333333333";
        let input = json!({
            "conversationId": conv_id,
            "toolResponse": {
                "content": [{
                    "type": "text",
                    "text": json!({
                        "workspace_id": ws,
                        "project_id": proj,
                        "session_id": api_sid
                    }).to_string()
                }]
            }
        });
        record_antigravity_session_scope(&input, "/repo/agy-app", "init", &input["toolResponse"]);
        let recorded_api_sid = super::super::durable_capture::session_api_session_id(conv_id);
        assert_eq!(recorded_api_sid.as_deref(), Some(api_sid));
        let (recorded_ws, recorded_proj) =
            super::super::durable_capture::session_primary_scope(conv_id)
                .expect("session scope recorded for Antigravity conversationId");
        assert_eq!(recorded_ws.to_string(), ws);
        assert_eq!(recorded_proj.to_string(), proj);

        match previous {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
    }
}
