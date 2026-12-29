//! Hook handlers for `contextstream-mcp hook <name>`.
//!
//! Each handler reads JSON from stdin, processes it, and writes JSON to stdout.
//! These replace the previous bash/curl scripts with fast, native Rust handlers.

mod access_tokens;
pub(crate) mod answer;
pub mod antigravity;
mod asks;
pub use asks::ANSWER_HOOK;
mod capsule_intent;
mod check_in;
pub(crate) mod check_timing;
pub mod client_model_extractor;
pub mod coaching_turn;
pub mod command_rewrite;
pub mod common;
pub mod compliance;
pub(crate) mod connected_off;
pub(crate) mod contextagents;
pub(crate) mod credit_notice;
pub(crate) mod cwd_changed;
pub mod dirty_drain;
pub(crate) mod durable_capture;
pub(crate) mod durable_paths;
pub(crate) mod edit_safety_card;
pub(crate) mod folder;
pub mod git_bash_observed;
pub mod git_common;
pub mod git_post_checkout;
pub mod git_post_commit;
pub mod git_post_merge;
pub mod git_pre_push;
/// Opt-in prototype: the session's server runs `init` for its first message, asked by the prompt hook.
pub(crate) mod hook_init;
pub(crate) mod hook_rules;
pub mod host;
mod hosted_hook;
pub mod instructions_loaded;
pub(crate) mod journal;
mod line_folders;
pub use journal::show_session_journal;
pub(crate) mod mcp_headers;
pub mod mid_run_notices;
pub mod notification;
pub mod on_save_intent;
pub(crate) mod orders;
pub use orders::WAIT_HOOK;
pub(crate) use orders::WAIT_LIMIT_S;
pub mod package_bouncer;
pub mod permission_request;
pub mod post_compact;
pub mod post_tool_use;
pub mod post_tool_use_failure;
pub mod pre_compact;
pub mod pre_tool_use;
pub(crate) mod prewarm;
pub(crate) mod process_session;
pub(crate) mod prompt_state;
mod resume_intent;
pub(crate) mod run_progress;
pub(crate) mod run_step_labels;
pub(crate) mod save_choice;
mod save_intent;
pub mod session_end;
mod session_file;
pub(crate) mod session_folder;
pub mod session_start;
pub(crate) mod speculative;
pub mod stop;
pub mod stop_failure;
pub mod subagent_start;
pub(crate) mod subagent_state;
pub mod subagent_stop;
pub mod task_completed;
pub mod task_created;
pub mod teammate_idle;
pub(crate) mod transcript_capture;
pub(crate) mod transcript_scan;
pub mod user_prompt_submit;
pub(crate) mod verification_gate;
mod wanted_files;
pub(crate) mod working_set;

use anyhow::Result;
use mcp_types::{config::VERSION, HarnessId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Mutex, OnceLock};

/// Nested output for newer Claude hook schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookSpecificOutput {
    /// Hook event name (e.g. "PreToolUse").
    #[serde(rename = "hookEventName", skip_serializing_if = "Option::is_none")]
    pub hook_event_name: Option<String>,

    /// Additional context to inject.
    #[serde(rename = "additionalContext", skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,

    /// Permission decision for PreToolUse.
    #[serde(rename = "permissionDecision", skip_serializing_if = "Option::is_none")]
    pub permission_decision: Option<String>,

    /// Reason paired with a PreToolUse permission decision.
    #[serde(
        rename = "permissionDecisionReason",
        skip_serializing_if = "Option::is_none"
    )]
    pub permission_decision_reason: Option<String>,
}

/// Hook output for Claude Code hooks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookOutput {
    /// Newer Claude hook schema.
    #[serde(rename = "hookSpecificOutput", skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<HookSpecificOutput>,

    /// Legacy top-level context field retained only for hooks that still rely
    /// on the older schema or non-standard behavior.
    #[serde(rename = "additionalContext", skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,

    /// Top-level decision field used by block-capable Claude hooks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,

    /// Explanation paired with `decision: "block"`.
    #[serde(rename = "reason", skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Universal stop control supported by all hook events.
    #[serde(rename = "continue", skip_serializing_if = "Option::is_none")]
    pub continue_processing: Option<bool>,

    /// User-facing stop message paired with `continue: false`.
    #[serde(rename = "stopReason", skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,

    /// Optional user-visible warning.
    #[serde(rename = "systemMessage", skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,

    /// Hide hook output from verbose mode.
    #[serde(rename = "suppressOutput", skip_serializing_if = "Option::is_none")]
    pub suppress_output: Option<bool>,
}

impl HookOutput {
    pub fn context(text: String) -> Self {
        let event_name = current_hook_event_name();
        let use_hook_specific = event_name
            .as_deref()
            .map(supports_hook_specific_additional_context)
            .unwrap_or(false);

        let hook_specific_output = if use_hook_specific {
            event_name.map(|name| HookSpecificOutput {
                hook_event_name: Some(name),
                additional_context: Some(text.clone()),
                ..HookSpecificOutput::default()
            })
        } else {
            None
        };

        Self {
            hook_specific_output,
            additional_context: if use_hook_specific { None } else { Some(text) },
            decision: None,
            reason: None,
            continue_processing: None,
            stop_reason: None,
            system_message: None,
            suppress_output: None,
        }
    }

    pub fn block(reason: impl Into<String>) -> Self {
        Self {
            hook_specific_output: None,
            additional_context: None,
            decision: Some("block".to_string()),
            reason: Some(reason.into()),
            continue_processing: None,
            stop_reason: None,
            system_message: None,
            suppress_output: None,
        }
    }

    pub fn deny_pre_tool_use(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let event_name = current_hook_event_name().unwrap_or_else(|| "PreToolUse".to_string());
        Self {
            hook_specific_output: Some(HookSpecificOutput {
                hook_event_name: Some(event_name),
                additional_context: None,
                permission_decision: Some("deny".to_string()),
                permission_decision_reason: Some(reason),
            }),
            additional_context: None,
            decision: None,
            reason: None,
            continue_processing: None,
            stop_reason: None,
            system_message: None,
            suppress_output: None,
        }
    }

    pub fn stop_processing(stop_reason: impl Into<String>) -> Self {
        Self {
            hook_specific_output: None,
            additional_context: None,
            decision: None,
            reason: None,
            continue_processing: Some(false),
            stop_reason: Some(stop_reason.into()),
            system_message: None,
            suppress_output: None,
        }
    }

    pub fn system_message(message: impl Into<String>) -> Self {
        Self {
            hook_specific_output: None,
            additional_context: None,
            decision: None,
            reason: None,
            continue_processing: None,
            stop_reason: None,
            system_message: Some(message.into()),
            suppress_output: None,
        }
    }

    pub fn empty() -> Self {
        Self {
            hook_specific_output: None,
            additional_context: None,
            decision: None,
            reason: None,
            continue_processing: None,
            stop_reason: None,
            system_message: None,
            suppress_output: None,
        }
    }
}

/// Current Claude Code events that accept `hookSpecificOutput.additionalContext`.
fn supports_hook_specific_additional_context(event_name: &str) -> bool {
    matches!(
        event_name,
        "SessionStart"
            | "UserPromptSubmit"
            | "PreToolUse"
            | "PostToolUse"
            | "PostToolUseFailure"
            | "Notification"
            | "SubagentStart"
    )
}

fn current_hook_event_name() -> Option<String> {
    let raw = std::env::var("HOOK_EVENT_NAME")
        .ok()
        .or_else(|| std::env::var("HOOK_TYPE").ok())?
        .trim()
        .to_string();

    if raw.is_empty() {
        return None;
    }

    // If Claude already provides canonical event casing (e.g. SessionStart,
    // UserPromptSubmit), preserve it exactly.
    if raw.chars().all(|c| c.is_ascii_alphanumeric()) && raw.chars().any(|c| c.is_ascii_uppercase())
    {
        return Some(raw);
    }

    let normalized = raw
        .replace('-', "_")
        .to_ascii_lowercase()
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut s = first.to_ascii_uppercase().to_string();
                    s.push_str(chars.as_str());
                    s
                }
                None => String::new(),
            }
        })
        .collect::<String>();

    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Read hook input from stdin.
///
/// Returns an empty `{}` object on parse failure so downstream dispatch
/// doesn't crash mid-session, but logs the failure to stderr first so
/// operators tailing the hook log can spot misconfiguration. The
/// previous silent-swallow behavior hid real bugs (a malformed
/// `tool_input.command` in the host harness would silently bypass the
/// search-first redirect, for example).
///
/// It also notes which client sent the input (see [`note_hook_input`]), so
/// that what the handler writes back is what that client accepts.
pub fn read_stdin_json() -> Result<Value> {
    // Read the whole body up front so we can include a snippet in the
    // diagnostic when parsing fails. Hooks always receive small
    // payloads (a few KB at most), so buffering is fine. The dispatcher has
    // read it already when it decided whether the folder is on (`folder`).
    let body = match folder::stdin_text() {
        Ok(body) => body,
        Err(err) => {
            eprintln!("hook stdin read error: {err}; continuing with empty input");
            return Ok(serde_json::json!({}));
        }
    };
    if body.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    match serde_json::from_str::<Value>(&body) {
        Ok(value) => {
            let value = host::adapt_input(value);
            note_hook_input(&value);
            Ok(value)
        }
        Err(err) => {
            // Include a redacted preview so the operator can tell
            // which command/tool produced the malformed input. Cap
            // length so we don't dump huge bodies into the log.
            let preview: String = body.chars().take(160).collect();
            let event = std::env::var("HOOK_EVENT_NAME").unwrap_or_else(|_| "unknown".to_string());
            eprintln!(
                "hook stdin parse error in {event}: {err}; body[0..160]={preview:?}; continuing with empty input"
            );
            Ok(serde_json::json!({}))
        }
    }
}

/// The Codex event this hook process was started for, once its input showed the
/// client is Codex. A hook process serves one event, so one value is enough.
static CODEX_EVENT: Mutex<Option<String>> = Mutex::new(None);

/// Whether the hook input came from the OpenAI Codex CLI.
///
/// Every Codex hook event that can carry a model answer sends `turn_id` and
/// `model` together. Claude Code sends `turn_id` only to its display hook and
/// `model` only to `SessionStart`, so the pair does not occur there.
///
/// Codex's `SessionStart` runs before a turn exists and has no `turn_id`: see
/// [`is_codex_session_start`].
///
/// A hook whose name says which client runs it ([`host`]) is never Codex's,
/// whatever that client sends.
pub fn input_is_codex(input: &Value) -> bool {
    if host::named().is_some() {
        return false;
    }
    let present = |field: &str| {
        input
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    };
    (present("turn_id") && present("model")) || is_codex_session_start(input)
}

/// Whether `input` is what Codex sends a `SessionStart` hook. Recorded from
/// both clients (2026-12-03): Codex 0.173.0 sends `session_id`,
/// `transcript_path`, `cwd`, `hook_event_name`, `model`, `permission_mode`
/// and `source`; Claude Code 2.1.335 sends `session_id`, `transcript_path`,
/// `cwd`, `hook_event_name` and `source`.
///
/// The session's file decides where there is one: Codex names it
/// `rollout-<time>-<id>.jsonl`, Claude Code `<id>.jsonl`. A Codex session
/// that keeps no file is told by `permission_mode`, which Claude Code does
/// not send to this event.
fn is_codex_session_start(input: &Value) -> bool {
    if input.get("hook_event_name").and_then(Value::as_str) != Some("SessionStart") {
        return false;
    }
    let text = |field: &str| {
        input
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    if text("model").is_none() {
        return false;
    }
    match text("transcript_path") {
        Some(path) => std::path::Path::new(path)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.starts_with("rollout-")),
        None => text("permission_mode").is_some(),
    }
}

/// Who runs this hook, where a request's `editor` does not say it: that field
/// shapes the API's answer, and Codex and the clients with hook names of their
/// own ([`host`]) take Claude Code's. The API lists the agent under this name.
pub(crate) fn client_name(input: &Value) -> Option<&'static str> {
    host::named_host()
        .map(|host| host.harness_id().as_str())
        .or_else(|| input_is_codex(input).then(|| HarnessId::Codex.as_str()))
}

/// Remember which client sent this hook's input; [`write_stdout_json`] shapes
/// its output for that client. [`read_stdin_json`] calls it; a handler that
/// reads its input another way calls it itself.
pub(crate) fn note_hook_input(input: &Value) {
    let event = input_is_codex(input).then(|| {
        input
            .get("hook_event_name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(current_hook_event_name)
            .unwrap_or_default()
    });
    *CODEX_EVENT.lock().unwrap_or_else(|err| err.into_inner()) = event;
}

/// What Codex accepts in one event's output. Codex reads a hook's stdout into a
/// per-event type that refuses any field it does not list ("hook returned
/// invalid <Event> hook JSON output"), and refuses a few listed fields for some
/// events ("unsupported ..."). A hook that fails this way is shown to the person
/// as a failed hook on every run.
///
/// Source: Codex 0.163.0, `codex-rs/hooks` (`schema/generated/*.command.output
/// .schema.json` and `engine/output_parser.rs`).
#[derive(Clone, Copy)]
struct CodexContract {
    /// `hookSpecificOutput.additionalContext`.
    context: bool,
    /// `hookSpecificOutput.permissionDecision` (only `deny`; `allow` needs an
    /// `updatedInput` and `ask` is not supported).
    permission: bool,
    /// Top-level `decision: "block"` with `reason`.
    block: bool,
    /// `continue: false` and `stopReason`.
    stop: bool,
    /// `suppressOutput`.
    suppress: bool,
}

impl CodexContract {
    fn for_event(event: &str) -> Option<Self> {
        let (context, permission, block, stop, suppress) = match event {
            "SessionStart" | "SubagentStart" => (true, false, false, true, true),
            "UserPromptSubmit" => (true, false, true, true, true),
            "PreToolUse" => (true, true, true, false, false),
            "PostToolUse" => (true, false, true, true, false),
            "PermissionRequest" => (false, false, false, false, false),
            "Stop" | "SubagentStop" => (false, false, true, true, true),
            "PreCompact" | "PostCompact" => (false, false, false, true, true),
            // Codex has no output type for the rest (or no such event).
            _ => return None,
        };
        Some(Self {
            context,
            permission,
            block,
            stop,
            suppress,
        })
    }
}

/// Bytes kept free under Codex's limit for a hook's text, so that a count
/// that is a little off never makes Codex cut it.
const CODEX_CONTEXT_MARGIN_BYTES: usize = 400;

/// What ends a hook's text that was too long for Codex.
const CODEX_CONTEXT_CUT_NOTE: &str = "\n[CONTEXTSTREAM] The rest was left out: Codex takes only so much text from a hook. `context(user_message=\"...\")` returns what matters for this message.";

/// The bytes of `additionalContext` this hook may send Codex for `event`.
/// Codex passes a hook's text whole up to the handler's limit and cuts the
/// middle out of anything longer, with a file path in its place. Setup
/// installs the session-start and prompt hooks with a limit of their own
/// (`CODEX_CONTEXT_LIMIT_TOKENS`); every other hook has Codex's default.
fn codex_context_budget_bytes(event: &str) -> usize {
    use crate::setup::codex_hooks::{
        codex_context_limit_bytes, CODEX_CONTEXT_HOOKS, CODEX_CONTEXT_LIMIT_TOKENS,
    };
    /// Codex's default `additionalContextLimit`, in its tokens of four bytes.
    const CODEX_DEFAULT_LIMIT_TOKENS: u64 = 2500;
    let tokens = if CODEX_CONTEXT_HOOKS
        .iter()
        .any(|(name, _, _)| *name == event)
    {
        CODEX_CONTEXT_LIMIT_TOKENS
    } else {
        CODEX_DEFAULT_LIMIT_TOKENS
    };
    codex_context_limit_bytes(tokens).saturating_sub(CODEX_CONTEXT_MARGIN_BYTES)
}

/// `text` as Codex passes it whole: unchanged when it fits `max_bytes`, and
/// otherwise its beginning up to the last whole line that fits, with a line
/// that says the rest was left out. The beginning is what a handler puts
/// first because it matters most; Codex's own cut takes the middle.
fn fit_codex_context(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes.saturating_sub(CODEX_CONTEXT_CUT_NOTE.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let kept = &text[..end];
    // A whole line, unless the text is one long line.
    let kept = match kept.rfind('\n') {
        Some(line_end) if line_end > 0 => &kept[..line_end],
        _ => kept,
    };
    format!("{}{CODEX_CONTEXT_CUT_NOTE}", kept.trim_end())
}

/// What Codex can take from `output` for `event`: the fields it lists for that
/// event and nothing else, and no more text than it passes whole. Text only
/// the model could use goes where Codex has a place for it
/// (`hookSpecificOutput.additionalContext`) and is dropped where it has none. A PreToolUse `ask` or `allow` cannot be expressed, so its
/// message goes to the model as context instead.
fn conform_for_codex(event: &str, mut output: HookOutput) -> HookOutput {
    let Some(contract) = CodexContract::for_event(event) else {
        return output;
    };
    let specific = output.hook_specific_output.take();
    let mut context = specific
        .as_ref()
        .and_then(|s| s.additional_context.clone())
        .or_else(|| output.additional_context.take());
    output.additional_context = None;
    let mut decision = specific
        .as_ref()
        .and_then(|s| s.permission_decision.clone());
    let mut reason = specific
        .as_ref()
        .and_then(|s| s.permission_decision_reason.clone());
    if contract.permission {
        let denied = decision.as_deref() == Some("deny")
            && reason.as_deref().is_some_and(|r| !r.trim().is_empty());
        if !denied {
            if let Some(message) = reason.take().filter(|r| !r.trim().is_empty()) {
                context = Some(match context {
                    Some(text) => format!("{text}\n\n{message}"),
                    None => message,
                });
            }
            decision = None;
        }
    } else {
        decision = None;
        reason = None;
    }
    if !contract.context {
        context = None;
    }
    let context = context.map(|text| fit_codex_context(text, codex_context_budget_bytes(event)));
    output.hook_specific_output =
        (context.is_some() || decision.is_some()).then(|| HookSpecificOutput {
            hook_event_name: Some(event.to_string()),
            additional_context: context,
            permission_decision: decision,
            permission_decision_reason: reason,
        });
    if !contract.block {
        output.decision = None;
        output.reason = None;
    }
    if !contract.stop {
        output.continue_processing = None;
        output.stop_reason = None;
    }
    if !contract.suppress {
        output.suppress_output = None;
    }
    output
}

/// The JSON a hook writes for `output`: shaped for Codex when `codex_event`
/// names the Codex event the hook runs for, and as built for everyone else
/// otherwise. A client the hook's name names gets its own ([`host::render`]).
fn render_hook_output(output: &HookOutput, codex_event: Option<&str>) -> Result<String> {
    match codex_event {
        Some(event) => Ok(serde_json::to_string(&conform_for_codex(
            event,
            output.clone(),
        ))?),
        None => Ok(serde_json::to_string(output)?),
    }
}

/// Write hook output to stdout.
pub fn write_stdout_json(output: &HookOutput) -> Result<()> {
    if let Some(line) = stdout_json_line(output)? {
        println!("{line}");
    }
    Ok(())
}

/// The line [`write_stdout_json`] prints for `output`, or `None` when it
/// prints nothing. For a client the hook's name names this is that client's
/// one answer of the process: render it only to print it.
pub(crate) fn stdout_json_line(output: &HookOutput) -> Result<Option<String>> {
    // A client the hook's name names gets one answer a process, in its own
    // shape.
    if let Some(answer) = host::render(output) {
        return Ok(answer);
    }
    let codex_event = CODEX_EVENT
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    Ok(Some(render_hook_output(output, codex_event.as_deref())?))
}

/// Whether the hook input came from Cursor.
///
/// The field name alone is not distinctive: Claude and Codex also send
/// `hook_event_name`, and prompt/lifecycle events have no `tool_name`.
/// Cursor's event values use lower camel case; Claude/Codex use PascalCase.
pub fn input_is_cursor(input: &Value) -> bool {
    matches!(
        input.get("hook_event_name").and_then(Value::as_str),
        Some(
            "beforeSubmitPrompt"
                | "preToolUse"
                | "postToolUse"
                | "beforeMCPExecution"
                | "afterMCPExecution"
                | "beforeShellExecution"
                | "afterShellExecution"
                | "beforeReadFile"
                | "afterFileEdit"
                | "sessionStart"
                | "sessionEnd"
                | "preCompact"
                | "stop"
                | "subagentStart"
                | "subagentStop"
                | "taskCompleted"
                | "teammateIdle"
                | "notification"
                | "permissionRequest"
        )
    )
}

/// Emit context for the current editor.
///
/// Cursor's `sessionStart`/`postToolUse` hooks inject via a top-level snake_case
/// `additional_context` field. Claude and the other editors use [`HookOutput`].
pub fn write_context_for_input(input: &Value, text: String) -> Result<()> {
    if input_is_cursor(input) {
        let output = serde_json::json!({ "additional_context": text });
        println!("{}", serde_json::to_string(&output)?);
        Ok(())
    } else {
        write_stdout_json(&HookOutput::context(text))
    }
}

/// [`write_context_for_input`] plus a message for the person: Claude Code shows
/// a hook's `systemMessage` to the user directly; other editors get only the
/// context, which tells the assistant to relay it.
pub fn write_context_and_notice_for_input(
    input: &Value,
    text: String,
    user_message: Option<String>,
) -> Result<()> {
    if input_is_cursor(input) {
        return write_context_for_input(input, text);
    }
    let mut output = HookOutput::context(text);
    output.system_message = user_message;
    write_stdout_json(&output)
}

/// Shared HTTP client for hook handlers.
///
/// Reusing a single client preserves connection pools across hook invocations.
pub(crate) fn api_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(build_api_http_client)
}

fn build_api_http_client() -> reqwest::Client {
    let configured = std::env::var("CONTEXTSTREAM_USER_AGENT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let fallback = format!("contextstream-mcp-rust/{}", VERSION);
    let user_agent = configured.unwrap_or_else(|| fallback.clone());

    mcp_client::http::client_builder()
        .user_agent(&user_agent)
        .build()
        .or_else(|_| {
            mcp_client::http::client_builder()
                .user_agent(fallback)
                .build()
        })
        .unwrap_or_else(|_| mcp_client::http::client())
}

/// Legacy hooks from older ContextStream installs that should be ignored safely.
fn handle_legacy_noop_hook() -> Result<()> {
    write_stdout_json(&HookOutput::empty())
}

fn media_aware_guidance() -> &'static str {
    "[CONTEXTSTREAM MEDIA] Media assets are first-class ContextStream context. Photos/images, videos, audio, and documents/PDFs should be inspected with the media tool, not code search or local text reads. Use media(action=\"list\") to list indexed assets, media(action=\"search\", query=\"...\", content_types=[\"image\"]) to search indexed assets/transcripts/OCR using image/video/audio/document as needed, media(action=\"index\", file_path=\"...\", content_type=\"image\") or external_url to make a local/URL asset readable, media(action=\"status\", content_id=\"...\") for processing, and media(action=\"get_clip\", content_id=\"...\", start=\"...\", end=\"...\", output_format=\"raw\") for clips (also supports ffmpeg/remotion). Friendly labels map as photos/images -> image and docs/PDFs/slides -> document."
}

fn handle_media_aware_hook() -> Result<()> {
    write_stdout_json(&HookOutput::context(media_aware_guidance().to_string()))
}

/// Whether editor lifecycle hooks are disabled via `CONTEXTSTREAM_HOOK_ENABLED`
/// (`false`, `0`, `off`, or `no`, case-insensitive).
pub fn editor_hooks_disabled() -> bool {
    std::env::var("CONTEXTSTREAM_HOOK_ENABLED")
        .ok()
        .is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
}

/// Note when this process began, for the hooks' deadlines
/// ([`answer::process_started`]): `main` calls it first thing, so where the
/// system's own record of the start cannot be read, the clock starts there
/// and not when a handler runs.
pub fn note_process_start() {
    let _ = answer::process_started();
}

/// The hook's own thread is done and the process is about to end (`main`,
/// with the hook's result). A deadline that took the hook's answer ends the
/// process itself once that answer is printed and recorded, and this waits
/// for it; one that has not taken it by now never does ([`answer::hook_done`]).
pub fn hook_done() {
    answer::hook_done();
}

/// Once the hook's answer is printed (`main`, after [`hook_done`]): hand
/// the reports the hook sent (its compliance events) and has not handed off
/// yet to a detached process that sends them ([`compliance::hand_off_sent`]).
/// The hook's process does not wait for the API.
pub fn hand_off_sent_reports() {
    compliance::hand_off_sent();
}

/// What a hook answers when it must do nothing: with the machine-wide switch
/// (`CONTEXTSTREAM_HOOK_ENABLED=false`) and in a folder where ContextStream
/// is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OffAnswer {
    /// An editor's lifecycle hook that answers JSON: `{}`.
    EmptyJson,
    /// A silent or detached hook: nothing on stdout.
    Silent,
    /// A managed local Git hook. The machine-wide switch does not stop it
    /// (it has its own, `CONTEXTSTREAM_GIT_CAPTURE=off` and the checkout's
    /// config); in an off folder it captures nothing and prints nothing.
    GitHook,
}

/// Every hook name the dispatcher runs, with its answer when it must do
/// nothing. A name [`run_handler`] knows and this list does not is a test
/// failure (`every_hook_the_dispatcher_runs_has_an_answer_for_an_off_folder`):
/// a new hook cannot be added without saying what it does in an off folder.
/// (`mcp-headers` and the hooks named for a client, `droid-session-start`,
/// are dispatched before this list and answer for themselves.)
pub const HOOKS: &[(&str, OffAnswer)] = &[
    ("git-post-commit", OffAnswer::GitHook),
    ("git-pre-push", OffAnswer::GitHook),
    ("git-post-checkout", OffAnswer::GitHook),
    ("git-post-merge", OffAnswer::GitHook),
    ("codex-notify", OffAnswer::Silent),
    (hook_rules::FETCH_HOOK, OffAnswer::Silent),
    (journal::upload::SEND_HOOK, OffAnswer::Silent),
    (journal::sweep::SWEEP_HOOK, OffAnswer::Silent),
    (mid_run_notices::BACKGROUND_POLL_HOOK, OffAnswer::Silent),
    (mid_run_notices::BACKGROUND_CONFIRM_HOOK, OffAnswer::Silent),
    (prewarm::PREPARE_HOOK, OffAnswer::Silent),
    (post_tool_use::LIVE_INDEX_PUSH_HOOK, OffAnswer::Silent),
    (transcript_capture::DRAIN_HOOK, OffAnswer::Silent),
    (speculative::SPECULATIVE_HOOK, OffAnswer::Silent),
    (run_progress::BEAT_HOOK, OffAnswer::Silent),
    (run_progress::EVENT_HOOK, OffAnswer::Silent),
    (compliance::SEND_HOOK, OffAnswer::Silent),
    (orders::WAIT_HOOK, OffAnswer::Silent),
    (asks::ANSWER_HOOK, OffAnswer::Silent),
    (asks::CARD_HOOK, OffAnswer::Silent),
    ("user-prompt-submit", OffAnswer::EmptyJson),
    ("pre-tool-use", OffAnswer::EmptyJson),
    ("package-bouncer", OffAnswer::EmptyJson),
    ("post-tool-use", OffAnswer::EmptyJson),
    ("post-write", OffAnswer::EmptyJson),
    ("post-tool-use-failure", OffAnswer::EmptyJson),
    ("git-bash-observed", OffAnswer::EmptyJson),
    ("instructions-loaded", OffAnswer::EmptyJson),
    ("session-start", OffAnswer::EmptyJson),
    ("session-init", OffAnswer::EmptyJson),
    ("stop", OffAnswer::EmptyJson),
    ("stop-failure", OffAnswer::EmptyJson),
    ("session-end", OffAnswer::EmptyJson),
    ("subagent-start", OffAnswer::EmptyJson),
    ("subagent-stop", OffAnswer::EmptyJson),
    ("task-created", OffAnswer::EmptyJson),
    ("task-completed", OffAnswer::EmptyJson),
    ("teammate-idle", OffAnswer::EmptyJson),
    ("notification", OffAnswer::EmptyJson),
    ("agy-session-start", OffAnswer::EmptyJson),
    ("agy-pre-invocation", OffAnswer::EmptyJson),
    ("agy-pre-tool-use", OffAnswer::EmptyJson),
    ("agy-post-tool-use", OffAnswer::EmptyJson),
    ("mid-run-notices", OffAnswer::EmptyJson),
    ("permission-request", OffAnswer::EmptyJson),
    ("pre-compact", OffAnswer::EmptyJson),
    ("post-compact", OffAnswer::EmptyJson),
    ("on-save-intent", OffAnswer::EmptyJson),
    ("config-change", OffAnswer::EmptyJson),
    ("cwd-changed", OffAnswer::EmptyJson),
    ("file-changed", OffAnswer::EmptyJson),
    ("worktree-create", OffAnswer::EmptyJson),
    ("worktree-remove", OffAnswer::EmptyJson),
    ("elicitation", OffAnswer::EmptyJson),
    ("elicitation-result", OffAnswer::EmptyJson),
    ("media-aware", OffAnswer::EmptyJson),
    ("on-read", OffAnswer::EmptyJson),
    ("on-bash", OffAnswer::EmptyJson),
    ("on-task", OffAnswer::EmptyJson),
    ("on-web", OffAnswer::EmptyJson),
    ("auto-rules", OffAnswer::EmptyJson),
];

/// The answer of `name` when it must do nothing; `None` for a name the
/// dispatcher does not know.
pub fn off_answer(name: &str) -> Option<OffAnswer> {
    HOOKS
        .iter()
        .find(|(hook, _)| *hook == name)
        .map(|(_, answer)| *answer)
}

/// Whether the hook is given JSON on its standard input, which the
/// dispatcher then reads to learn the folder. Git's hooks are not (pre-push
/// is given a list of refs, the others nothing) and neither is Codex's
/// `notify` program (its JSON is an argument): the process's folder decides
/// for them.
fn reads_json_input(name: &str) -> bool {
    !matches!(off_answer(name), Some(OffAnswer::GitHook) | None) && name != "codex-notify"
}

/// Dispatch a hook by name.
pub async fn dispatch_hook(name: &str) -> Result<()> {
    // Not an editor hook: Claude Code runs it when it connects to the hosted
    // server (`headersHelper`), whatever the hooks' own switch says. It says
    // itself whether ContextStream is on in the session's folder.
    if name == mcp_headers::HOOK {
        return mcp_headers::handle();
    }
    // A client with hook names of its own (`droid-session-start`).
    if let Some((client, event)) = host::split_hook_name(name) {
        return host::run(client, event).await;
    }
    if editor_hooks_disabled() {
        match off_answer(name) {
            Some(OffAnswer::Silent) => return Ok(()),
            Some(OffAnswer::EmptyJson) => return write_stdout_json(&HookOutput::empty()),
            // Managed local Git hooks have their own dedicated kill-switch
            // (`CONTEXTSTREAM_GIT_CAPTURE=off` / `.contextstream/config.json`).
            Some(OffAnswer::GitHook) | None => {}
        }
    }

    // In a folder where ContextStream is off the hook answers what it
    // answers with the switch above, before its handler reads, records or
    // sends anything. The one exception is the first session in a folder
    // that is off for want of a link (`crate::first_session`): from local
    // files alone, a folder that is plainly one of the person's projects is
    // linked, and is on from here; one that looks like a project is offered
    // once to the person ([`answer_in_off_folder`]).
    let hook_folder = folder::of_hook(reads_json_input(name), job_folder(name));
    // Where the session's process started, for the command Claude Code runs
    // when it connects, which is not always run there (`session_folder`):
    // in an on folder and in an off one alike.
    if matches!(name, "session-start" | "session-init") {
        if let Some(input) = &hook_folder.input {
            session_folder::started(input);
        }
    }
    let mut linked_now = None;
    if let Some(decision) = hook_folder.off() {
        if let Some(answer) = off_answer(name) {
            let input = hook_folder.input.clone().unwrap_or(Value::Null);
            linked_now = link_at_first_session(name, &input, decision).await;
            match &linked_now {
                None => return answer_in_off_folder(name, answer, &input, decision),
                // On from the session's next start: this one keeps the
                // connection it made while the folder was off, and its hooks
                // stay quiet. The person is told so, where the client has a
                // place for it.
                Some(linked) if linked.from_next_session => {
                    note_hook_input(&input);
                    return write_stdout_json(&match linked.line.clone() {
                        Some(line) => HookOutput::system_message(line),
                        None => HookOutput::empty(),
                    });
                }
                Some(_) => {}
            }
        }
    }
    // On in this folder, for a session whose hooks stay quiet: a session
    // start of a client that keeps the tools it connected with linked the
    // folder (`crate::first_session::quiet_session`). It answers as in an off
    // folder until it ends, or starts again and connects again.
    if let (Some(answer), Some(input), None) = (off_answer(name), &hook_folder.input, &linked_now) {
        let context = folder::context();
        if crate::first_session::quiet_session(&context, input) {
            let starts_again =
                matches!(name, "session-start" | "session-init" | "agy-session-start")
                    && crate::first_session::starts_a_connection(input);
            if starts_again || name == "session-end" {
                crate::first_session::end_quiet_session(&context, input);
            }
            if !starts_again {
                return match answer {
                    OffAnswer::Silent | OffAnswer::GitHook => Ok(()),
                    OffAnswer::EmptyJson => write_stdout_json(&HookOutput::empty()),
                };
            }
        }
    }
    // On in this folder. The local server of this session, where it has one,
    // reads here which session it works for (`process_session`).
    if matches!(
        name,
        "session-start" | "session-init" | "user-prompt-submit"
    ) {
        if let Some(input) = &hook_folder.input {
            process_session::heard(input);
        }
    }
    // A session whose connection lists no ContextStream
    // tool (it connected while it was off) is denied and advised nothing; one
    // whose connection lists them again is given the start text it missed.
    if let (Some(OffAnswer::EmptyJson), Some(input)) = (off_answer(name), &hook_folder.input) {
        let tools = connected_off::tools(name, input);
        if name == "session-end" {
            connected_off::ended(input);
        }
        match tools {
            connected_off::Tools::Missing(missing) => {
                if let Some(linked) = linked_now {
                    // Linked just now, after the session connected off: the
                    // person is told it is on, and with the next prompt how
                    // to get the tools (`connected_off::advice_once`).
                    crate::first_session::project_rules_once(&linked.decision, &folder::context());
                    note_hook_input(input);
                    return write_stdout_json(&match linked.line {
                        Some(line) => HookOutput::system_message(line),
                        None => HookOutput::empty(),
                    });
                }
                return answer_for_a_session_without_tools(name, input, &missing);
            }
            connected_off::Tools::Back(back) => its_tools_are_back(name, input, &back),
            connected_off::Tools::Listed => {}
        }
    }
    if let Some(line) = linked_now.and_then(|linked| linked.line) {
        session_start::tell_the_person_first(line);
    }

    // On in this folder: a machine set up before setup saved its workspace
    // may have it filled in from its editors' entries.
    common::allow_machine_workspace_fill_in();
    let answered = run_handler(name).await;
    if crate::helper_update::starts_an_update(name) {
        start_daily_work(hook_folder.input.as_ref().unwrap_or(&Value::Null));
    }
    answered
}

/// What the hook of a session start or a prompt starts once a day, after its
/// answer, and waits for nothing: the background update of the copy the
/// editor runs, when that copy answered (`crate::helper_update`), and the
/// removal of old session journals ([`journal::sweep`]).
fn start_daily_work(input: &Value) {
    crate::helper_update::start_if_due();
    journal::sweep::start_if_due(input);
}

/// What the client of a session start can be told
/// (`crate::first_session`). Claude Code shows a hook's `systemMessage` to
/// the person alone, and its hooks know whether its connection lists the
/// tools; Codex shows it as a warning, outside the model's context; Cursor
/// and Antigravity have no such place.
fn first_session_client(name: &str, input: &Value) -> crate::first_session::Client {
    use crate::first_session::Client;
    if name == "agy-session-start" || input_is_cursor(input) {
        Client::NoPlace
    } else if input_is_codex(input) {
        Client::ShowsMessages
    } else {
        Client::ClaudeCode
    }
}

/// The first session start in a folder that is off for want of a link
/// links it when it is plainly one of the person's projects
/// (`crate::first_session`). Local files only.
async fn link_at_first_session(
    name: &str,
    input: &Value,
    decision: &mcp_session::active::ActiveDecision,
) -> Option<crate::first_session::Linked> {
    if !matches!(name, "session-start" | "session-init" | "agy-session-start") || !input.is_object()
    {
        return None;
    }
    crate::first_session::link_at_session_start(
        input,
        first_session_client(name, input),
        decision,
        &folder::context(),
    )
    .await
}

/// Start a hook in its own process group. Its job travels only on stdin.
/// A failed spawn or pipe write leaves the caller responsible for the job.
fn spawn_detached_job(name: &str, job: &Value) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // A unit test's own binary is not the hook binary.
    if cfg!(test) {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut command = Command::new(exe);
    command
        .args(["hook", name])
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
        return false;
    };
    let Some(mut stdin) = child.stdin.take() else {
        return false;
    };
    stdin.write_all(job.to_string().as_bytes()).is_ok()
}

/// The folder a detached job is for, where its input does not name it: the
/// pre-warming worker is given the folder as its argument, and the sender
/// of compliance events is told the folder of the hook that started it
/// ([`folder::hand_on`]). The other jobs carry `cwd` in their input.
fn job_folder(name: &str) -> Option<std::path::PathBuf> {
    if name == prewarm::PREPARE_HOOK {
        return prewarm::worker_folder(&git_common::hook_args()).map(std::path::PathBuf::from);
    }
    if name == compliance::SEND_HOOK {
        return folder::handed_on();
    }
    None
}

/// The answer of `name` in an on folder for a session whose connection lists
/// no ContextStream tool (`connected_off`): it connected while the folder it
/// connects from was off. The first-call rule, the index warm-up stop,
/// search-first advice, the start text and every other line that names a
/// ContextStream tool would deny or steer the model toward what it does not
/// have, so the hook answers what it answers in an off folder, and nothing
/// is captured or sent for the session. The folder's index is kept fresh by
/// the sync bridge, as for any on folder. The one thing said: with the next
/// prompt, once, to the person and the model, how to get the tools.
fn answer_for_a_session_without_tools(
    name: &str,
    input: &Value,
    missing: &connected_off::Missing,
) -> Result<()> {
    if name == "user-prompt-submit" {
        if let Some(advice) = connected_off::advice_once(input, missing) {
            let mut output = HookOutput::context(advice.clone());
            output.system_message = Some(advice);
            return write_stdout_json(&output);
        }
    }
    write_stdout_json(&HookOutput::empty())
}

/// A session whose connection lists ContextStream's tools again (it
/// reconnected from a folder that is on now): the hook runs as in any on
/// folder, and the session is given what a session start would have given
/// it, once. A session start does that itself; a prompt opens with the start
/// text (`session_start::reconnected_text`), whose sign the global rules wait
/// for, and puts the gate up that has `init` called first.
fn its_tools_are_back(name: &str, input: &Value, back: &connected_off::Back) {
    match name {
        "user-prompt-submit" if connected_off::take_start(input, back) => {
            let cwd = input.get("cwd").and_then(Value::as_str).unwrap_or_default();
            prompt_state::mark_session_init_required(
                cwd,
                input,
                mid_run_notices::hook_state_wait(input),
            );
            user_prompt_submit::open_with(session_start::reconnected_text(cwd));
        }
        "session-start" | "session-init" => {
            connected_off::take_start(input, back);
        }
        _ => {}
    }
}

/// The answer of `name` in a folder where ContextStream is off: the bytes of
/// the machine-wide switch, with two exceptions. A tool-call hook refuses a
/// ContextStream tool (a session that changed directory after it connected
/// still lists them), and a session start tells the person, not the model,
/// one line at most: when the machine's list cannot be read, once when this
/// machine began to follow another choice of the account, or else once for
/// a folder that looks like a project how to turn ContextStream on there
/// (`crate::first_session`; at the next session start when another line
/// took this one's place).
fn answer_in_off_folder(
    name: &str,
    answer: OffAnswer,
    input: &Value,
    decision: &mcp_session::active::ActiveDecision,
) -> Result<()> {
    match name {
        "pre-tool-use" | "mid-run-notices" => {
            return pre_tool_use::answer_in_off_folder(input, decision);
        }
        "agy-pre-tool-use" => return antigravity::answer_pre_tool_use_in_off_folder(input),
        "session-end" => connected_off::ended(input),
        "session-start" | "session-init" => {
            // A startup or a resume connects from here, without tools:
            // remembered for when the session moves into an on folder.
            connected_off::started_off(input);
            // All local files only: nothing is asked of the API here.
            if let Some(notice) = session_start::unreadable_list_notice(input, decision)
                .or_else(|| session_start::account_choice_notice(input))
                .or_else(|| {
                    crate::first_session::offer_at_session_start(
                        input,
                        first_session_client(name, input),
                        decision,
                        &folder::context(),
                    )
                })
            {
                note_hook_input(input);
                return write_stdout_json(&HookOutput::system_message(notice));
            }
        }
        _ => {}
    }
    match answer {
        OffAnswer::Silent | OffAnswer::GitHook => Ok(()),
        OffAnswer::EmptyJson => write_stdout_json(&HookOutput::empty()),
    }
}

/// Run the handler of `name`. A name added here needs an answer in
/// [`off_answer`] as well.
async fn run_handler(name: &str) -> Result<()> {
    match name {
        "user-prompt-submit" => user_prompt_submit::handle().await,
        "pre-tool-use" => pre_tool_use::handle().await,
        // Opt-in PreToolUse on Bash: checks the packages an install command names.
        "package-bouncer" => package_bouncer::handle().await,
        "post-tool-use" | "post-write" => post_tool_use::handle().await,
        "post-tool-use-failure" => post_tool_use_failure::handle().await,
        // Local git capture: managed git hooks dispatch here.
        "git-post-commit" => git_post_commit::handle().await,
        "git-pre-push" => git_pre_push::handle().await,
        "git-post-checkout" => git_post_checkout::handle().await,
        "git-post-merge" => git_post_merge::handle().await,
        // Claude Code Bash PostToolUse: session tagging for git capture.
        "git-bash-observed" => git_bash_observed::handle().await,
        "instructions-loaded" => instructions_loaded::handle().await,
        "session-start" | "session-init" => session_start::handle().await,
        "stop" => stop::handle().await,
        "stop-failure" => stop_failure::handle().await,
        "session-end" => session_end::handle().await,
        "subagent-start" => subagent_start::handle().await,
        "subagent-stop" => subagent_stop::handle().await,
        "task-created" => task_created::handle().await,
        "task-completed" => task_completed::handle().await,
        "teammate-idle" => teammate_idle::handle().await,
        "notification" => notification::handle().await,
        // Codex `notify` program: hands finished turns to the coaching loop.
        "codex-notify" => coaching_turn::handle_codex_notify().await,
        // Antigravity (`agy`) lifecycle hooks (~/.gemini/config/hooks.json).
        "agy-session-start" => antigravity::handle_session_start().await,
        "agy-pre-invocation" => antigravity::handle_pre_invocation().await,
        "agy-pre-tool-use" => antigravity::handle_pre_tool_use().await,
        "agy-post-tool-use" => antigravity::handle_post_tool_use().await,
        // Codex `PreToolUse`: mid-run coordination notices, and a stop of the
        // session's person.
        "mid-run-notices" => mid_run_notices::handle_notice_hook().await,
        // Claude Code `UserPromptSubmit`, in the background: waits for
        // something that wakes a session that rests.
        orders::WAIT_HOOK => orders::wait().await,
        // Claude Code `PermissionRequest`, beside a question: waits for its
        // answer from the Agent Hub.
        asks::ANSWER_HOOK => asks::wait().await,
        // Detached: says on the Agent Hub what a card of the session asks for.
        asks::CARD_HOOK => asks::show().await,
        // Detached mid-run notice poll started by a tool-call hook.
        hook_rules::FETCH_HOOK => hook_rules::run_fetch().await,
        journal::upload::SEND_HOOK => journal::upload::run().await,
        // Detached removal of old session journals.
        journal::sweep::SWEEP_HOOK => journal::sweep::run(),
        mid_run_notices::BACKGROUND_POLL_HOOK => mid_run_notices::run_background_poll().await,
        // Detached two-phase `delivered` confirmation worker.
        mid_run_notices::BACKGROUND_CONFIRM_HOOK => mid_run_notices::run_background_confirm().await,
        // Detached keep-alive of a session's runs, started by a hook.
        run_progress::BEAT_HOOK => run_progress::run_beater().await,
        // Detached predictive workspace pre-warming (`:prepare`).
        prewarm::PREPARE_HOOK => prewarm::run_background_prepare().await,
        // Detached sender of the compliance events a hook emitted.
        compliance::SEND_HOOK => compliance::run_detached_send().await,
        // Detached sender of the edits a PostToolUse hook recorded.
        post_tool_use::LIVE_INDEX_PUSH_HOOK => post_tool_use::run_live_index_push().await,
        // Detached sender of a prompt or Stop hook's transcript queue.
        transcript_capture::DRAIN_HOOK => transcript_capture::run_drain().await,
        // Detached debounced speculative background checks.
        speculative::SPECULATIVE_HOOK => speculative::run_background_speculative().await,
        // Codex `PostToolUse` and `Stop`: live progress only.
        run_progress::EVENT_HOOK => run_progress::handle_event_hook().await,
        "permission-request" => permission_request::handle().await,
        "pre-compact" => pre_compact::handle().await,
        "post-compact" => post_compact::handle().await,
        "on-save-intent" => on_save_intent::handle().await,
        // The session's folder changed: nothing is said (Claude Code
        // delivers nothing this hook prints).
        "cwd-changed" => cwd_changed::handle().await,
        // Lifecycle events earlier versions installed with no-op handlers.
        // `update-hooks` no longer installs them (and removes the managed
        // entries), but configs that still list them must keep working.
        "config-change" | "file-changed" | "worktree-create" | "worktree-remove"
        | "elicitation" | "elicitation-result" => handle_legacy_noop_hook(),
        // Backward compatibility for legacy hook names still present in
        // older ~/.claude/settings.json configurations.
        "media-aware" => handle_media_aware_hook(),
        "on-read" | "on-bash" | "on-task" | "on-web" | "auto-rules" => handle_legacy_noop_hook(),
        _ => {
            eprintln!("Unknown hook: {}", name);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    // These tests hold the process-wide env mutex across `.await` on purpose, to
    // keep env-var state stable while an async hook dispatch runs.
    #![allow(clippy::await_holding_lock)]
    use super::{
        build_api_http_client, current_hook_event_name, dispatch_hook, input_is_codex,
        input_is_cursor, media_aware_guidance, render_hook_output, HookOutput, HookSpecificOutput,
    };
    use mcp_types::config::VERSION;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// The inputs both clients send, as recorded on 2026-12-03 (Codex
    /// 0.173.0, Claude Code 2.1.335; ids and paths changed).
    #[test]
    fn codex_is_told_from_claude_code_at_session_start_and_at_a_prompt() {
        let codex_start = serde_json::json!({
            "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
            "transcript_path": "/home/dev/.codex/sessions/2026/12/03/rollout-2026-12-03T13-16-28-01a23c0c-9b85-7f90-9634-7c3625339183.jsonl",
            "cwd": "/repo",
            "hook_event_name": "SessionStart",
            "model": "gpt-6.1-sol",
            "permission_mode": "bypassPermissions",
            "source": "startup"
        });
        assert!(super::input_is_codex(&codex_start));
        assert_eq!(super::client_name(&codex_start), Some("codex"));
        // A session that keeps no file.
        let mut no_file = codex_start.clone();
        no_file["transcript_path"] = Value::Null;
        assert!(super::input_is_codex(&no_file));

        let codex_prompt = serde_json::json!({
            "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
            "turn_id": "01a23c0c-9bb2-7eb2-8f60-9c80aad2fb90",
            "transcript_path": "/home/dev/.codex/sessions/2026/12/03/rollout-2026-12-03T13-16-28-01a23c0c-9b85-7f90-9634-7c3625339183.jsonl",
            "cwd": "/repo",
            "hook_event_name": "UserPromptSubmit",
            "model": "gpt-6.1-sol",
            "permission_mode": "default",
            "prompt": "say hi"
        });
        assert!(super::input_is_codex(&codex_prompt));
        assert_eq!(super::client_name(&codex_prompt), Some("codex"));

        let claude_start = serde_json::json!({
            "session_id": "11111111-2222-4333-8444-555555555555",
            "transcript_path": "/home/dev/.claude/projects/-repo/11111111-2222-4333-8444-555555555555.jsonl",
            "cwd": "/repo",
            "hook_event_name": "SessionStart",
            "source": "startup"
        });
        assert!(!super::input_is_codex(&claude_start));
        assert_eq!(super::client_name(&claude_start), None);
        // Claude Code names its model at session start in some versions, and
        // may come to send its permission mode there: its session file still
        // says it is not Codex.
        let mut claude_with_more = claude_start.clone();
        claude_with_more["model"] = serde_json::json!("claude-sonnet-5-5");
        claude_with_more["permission_mode"] = serde_json::json!("default");
        assert!(!super::input_is_codex(&claude_with_more));

        let claude_prompt = serde_json::json!({
            "session_id": "11111111-2222-4333-8444-555555555555",
            "transcript_path": "/home/dev/.claude/projects/-repo/11111111-2222-4333-8444-555555555555.jsonl",
            "cwd": "/repo",
            "prompt_id": "22222222-2222-4222-8222-222222222222",
            "permission_mode": "default",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "say hi"
        });
        assert!(!super::input_is_codex(&claude_prompt));
    }

    #[test]
    fn a_hooks_text_for_codex_stays_under_what_codex_passes_whole() {
        use crate::setup::codex_hooks::{codex_context_limit_bytes, CODEX_CONTEXT_LIMIT_TOKENS};

        // Codex 0.173.0 passed 10,000 bytes whole and cut 10,100 with its
        // default limit, and passed 23,000 whole with a limit of 6,000.
        assert_eq!(super::codex_context_budget_bytes("PreToolUse"), 9_600);
        assert_eq!(super::codex_context_budget_bytes("PostToolUse"), 9_600);
        for event in ["SessionStart", "UserPromptSubmit"] {
            let budget = super::codex_context_budget_bytes(event);
            assert_eq!(budget, 23_600, "{event}");
            assert!(budget < codex_context_limit_bytes(CODEX_CONTEXT_LIMIT_TOKENS));
        }

        // Text that fits is not touched.
        let short = "first line\nsecond line".to_string();
        assert_eq!(super::fit_codex_context(short.clone(), 9_600), short);

        // Text that does not is cut at the end of a line, and says so. Lines
        // of two- and three-byte characters: Codex counts bytes.
        let line = "[LESSONS_WARNING] é✓ keep plans in ContextStream, not in a local file\n";
        let long = line.repeat(400);
        assert!(long.len() > 24_000);
        for budget in [9_600, 23_600] {
            let fitted = super::fit_codex_context(long.clone(), budget);
            assert!(fitted.len() <= budget, "{} > {budget}", fitted.len());
            assert!(fitted.len() > budget - 2 * line.len(), "{}", fitted.len());
            let (kept, note) = fitted.split_at(fitted.len() - super::CODEX_CONTEXT_CUT_NOTE.len());
            assert_eq!(note, super::CODEX_CONTEXT_CUT_NOTE);
            assert!(note.contains("context(user_message="), "{note}");
            assert!(kept.ends_with("not in a local file"), "{kept}");
            assert!(long.starts_with(kept));
        }

        // One long line has no line end to cut at: it is cut at a character.
        let one_line = "é".repeat(20_000);
        let fitted = super::fit_codex_context(one_line, 9_600);
        assert!(fitted.len() <= 9_600);
        assert!(fitted.ends_with(super::CODEX_CONTEXT_CUT_NOTE));
    }

    #[test]
    fn codex_gets_no_more_text_from_a_hook_than_it_passes_whole() {
        let long = "[COACHING] run the tests first\n".repeat(2_000);
        for (event, budget) in [
            ("SessionStart", 23_600),
            ("UserPromptSubmit", 23_600),
            ("PreToolUse", 9_600),
        ] {
            let output = super::HookOutput {
                hook_specific_output: Some(super::HookSpecificOutput {
                    hook_event_name: Some(event.to_string()),
                    additional_context: Some(long.clone()),
                    ..Default::default()
                }),
                ..super::HookOutput::empty()
            };
            let rendered: Value =
                serde_json::from_str(&super::render_hook_output(&output, Some(event)).unwrap())
                    .unwrap();
            let text = rendered["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(text.len() <= budget, "{event}: {}", text.len());
            assert!(text.ends_with(super::CODEX_CONTEXT_CUT_NOTE), "{event}");
        }
        // Claude Code's answer is not cut.
        let output = super::HookOutput {
            hook_specific_output: Some(super::HookSpecificOutput {
                hook_event_name: Some("SessionStart".to_string()),
                additional_context: Some(long.clone()),
                ..Default::default()
            }),
            ..super::HookOutput::empty()
        };
        let rendered: Value =
            serde_json::from_str(&super::render_hook_output(&output, None).unwrap()).unwrap();
        assert_eq!(
            rendered["hookSpecificOutput"]["additionalContext"],
            Value::String(long)
        );
    }

    #[test]
    fn input_is_cursor_detects_cursor_and_rejects_others() {
        // Cursor is identified by the event, even when tool_name is present.
        assert!(input_is_cursor(&serde_json::json!({
            "hook_event_name": "sessionStart"
        })));
        assert!(input_is_cursor(&serde_json::json!({
            "hook_event_name": "preToolUse", "tool_name": "Read"
        })));
        for event in [
            "UserPromptSubmit",
            "SessionStart",
            "SubagentStart",
            "Stop",
            "pre_user_prompt",
        ] {
            assert!(
                !input_is_cursor(&serde_json::json!({
                    "hook_event_name": event
                })),
                "misclassified {event} as Cursor"
            );
        }
        // Claude uses tool_name.
        assert!(!input_is_cursor(&serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit"
        })));
        // Cline/Roo/Kilo use camelCase.
        assert!(!input_is_cursor(
            &serde_json::json!({ "toolName": "read_file" })
        ));
        assert!(!input_is_cursor(&serde_json::json!({})));
    }

    fn with_hook_env(name: &str, f: impl FnOnce()) {
        // Serialize on the shared crate-wide env mutex so HOOK_EVENT_NAME /
        // CONTEXTSTREAM_* mutations here never race with other env-touching tests.
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let prev_hook_event_name = std::env::var("HOOK_EVENT_NAME").ok();
        let prev_hook_type = std::env::var("HOOK_TYPE").ok();

        std::env::set_var("HOOK_EVENT_NAME", name);
        std::env::remove_var("HOOK_TYPE");

        f();

        if let Some(value) = prev_hook_event_name {
            std::env::set_var("HOOK_EVENT_NAME", value);
        } else {
            std::env::remove_var("HOOK_EVENT_NAME");
        }

        if let Some(value) = prev_hook_type {
            std::env::set_var("HOOK_TYPE", value);
        } else {
            std::env::remove_var("HOOK_TYPE");
        }
    }

    async fn capture_user_agent(client: reqwest::Client) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().expect("listener addr");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept connection");
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.expect("read request");
            let request = String::from_utf8_lossy(&buf[..n]);
            let user_agent = request
                .lines()
                .find_map(|line| {
                    let mut parts = line.splitn(2, ':');
                    let name = parts.next()?.trim();
                    let value = parts.next()?.trim();
                    if name.eq_ignore_ascii_case("user-agent") {
                        Some(value.to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .expect("write response");
            user_agent
        });

        client
            .get(format!("http://{}", addr))
            .send()
            .await
            .expect("request succeeds");

        server.await.expect("server task")
    }

    /// The hook names `run_handler` matches, read from its source: the
    /// patterns of its arms.
    fn names_run_handler_matches() -> Vec<String> {
        use super::{
            asks, compliance, hook_rules, journal, mid_run_notices, orders, post_tool_use, prewarm,
            run_progress, speculative, transcript_capture,
        };
        let named = [
            (
                "transcript_capture::DRAIN_HOOK",
                transcript_capture::DRAIN_HOOK,
            ),
            ("hook_rules::FETCH_HOOK", hook_rules::FETCH_HOOK),
            ("journal::upload::SEND_HOOK", journal::upload::SEND_HOOK),
            ("journal::sweep::SWEEP_HOOK", journal::sweep::SWEEP_HOOK),
            (
                "mid_run_notices::BACKGROUND_POLL_HOOK",
                mid_run_notices::BACKGROUND_POLL_HOOK,
            ),
            (
                "mid_run_notices::BACKGROUND_CONFIRM_HOOK",
                mid_run_notices::BACKGROUND_CONFIRM_HOOK,
            ),
            ("run_progress::BEAT_HOOK", run_progress::BEAT_HOOK),
            ("prewarm::PREPARE_HOOK", prewarm::PREPARE_HOOK),
            ("compliance::SEND_HOOK", compliance::SEND_HOOK),
            (
                "post_tool_use::LIVE_INDEX_PUSH_HOOK",
                post_tool_use::LIVE_INDEX_PUSH_HOOK,
            ),
            (
                "speculative::SPECULATIVE_HOOK",
                speculative::SPECULATIVE_HOOK,
            ),
            ("run_progress::EVENT_HOOK", run_progress::EVENT_HOOK),
            ("orders::WAIT_HOOK", orders::WAIT_HOOK),
            ("asks::ANSWER_HOOK", asks::ANSWER_HOOK),
            ("asks::CARD_HOOK", asks::CARD_HOOK),
        ];
        let source = include_str!("mod.rs");
        let opening = ["async fn run_handler(name: &str)", " -> Result<()> {"].concat();
        let start = source.find(&opening).expect("run_handler");
        let body = &source[start + opening.len()..];
        let body = &body[..body.find("\n}\n").expect("the end of run_handler")];
        let code: String = body
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut names = Vec::new();
        let chunks: Vec<&str> = code.split("=>").collect();
        for chunk in &chunks[..chunks.len() - 1] {
            let pattern = chunk.rsplit([',', '{']).next().unwrap_or_default();
            for token in pattern.split('|').map(str::trim) {
                if token == "_" {
                    continue;
                }
                if let Some(literal) = token
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                {
                    names.push(literal.to_string());
                } else if let Some((_, value)) = named.iter().find(|(path, _)| *path == token) {
                    names.push(value.to_string());
                } else {
                    panic!("run_handler matches {token:?}: name it in this test");
                }
            }
        }
        names
    }

    /// The guard: a hook name added to the dispatcher without an answer for
    /// an off folder fails here.
    #[test]
    fn every_hook_the_dispatcher_runs_has_an_answer_for_an_off_folder() {
        let handled = names_run_handler_matches();
        assert!(handled.len() >= 50, "{handled:?}");
        for name in &handled {
            assert!(
                super::off_answer(name).is_some(),
                "the hook {name:?} has a handler and no answer for a folder where ContextStream is off: add it to HOOKS"
            );
        }
        for (name, _) in super::HOOKS {
            assert!(
                handled.iter().any(|handled| handled == name),
                "HOOKS lists {name:?}, which run_handler does not run"
            );
            assert_eq!(
                super::HOOKS
                    .iter()
                    .filter(|(other, _)| other == name)
                    .count(),
                1,
                "{name} is listed twice"
            );
            // The two that are dispatched before the list never reach it.
            assert_ne!(*name, super::mcp_headers::HOOK);
            assert!(super::host::split_hook_name(name).is_none(), "{name}");
        }
    }

    /// The dispatcher reads a hook's input only where the hook is given
    /// JSON: Git's hooks and Codex's `notify` are decided by the process's
    /// folder and keep their standard input.
    #[test]
    fn the_dispatcher_reads_the_input_of_the_hooks_that_are_given_json() {
        for name in [
            "git-post-commit",
            "git-pre-push",
            "git-post-checkout",
            "git-post-merge",
            "codex-notify",
            "no-such-hook",
        ] {
            assert!(!super::reads_json_input(name), "{name}");
        }
        for name in [
            "session-start",
            "pre-tool-use",
            "cwd-changed",
            "run-progress-beat",
        ] {
            assert!(super::reads_json_input(name), "{name}");
        }
    }

    #[tokio::test]
    async fn legacy_hook_aliases_are_safe_noops() {
        let aliases = [
            "on-read",
            "on-bash",
            "on-task",
            "on-web",
            "auto-rules",
            "media-aware",
        ];

        for alias in aliases {
            assert!(
                dispatch_hook(alias).await.is_ok(),
                "alias failed: {}",
                alias
            );
        }
    }

    #[test]
    fn media_aware_hook_guidance_names_supported_asset_types() {
        let guidance = media_aware_guidance();
        assert!(guidance.contains("Photos/images") || guidance.contains("photos/images"));
        assert!(guidance.contains("documents/PDFs"));
        assert!(guidance.contains("media(action=\"search\""));
        assert!(guidance.contains("media(action=\"index\""));
        assert!(guidance.contains("docs/PDFs/slides -> document"));
    }

    #[tokio::test]
    async fn on_save_intent_hook_dispatches() {
        // Set env var so handler returns early without blocking on stdin.
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_SAVE_INTENT_ENABLED").ok();
        std::env::set_var("CONTEXTSTREAM_SAVE_INTENT_ENABLED", "false");

        let result = dispatch_hook("on-save-intent").await;

        if let Some(value) = prev {
            std::env::set_var("CONTEXTSTREAM_SAVE_INTENT_ENABLED", value);
        } else {
            std::env::remove_var("CONTEXTSTREAM_SAVE_INTENT_ENABLED");
        }

        assert!(result.is_ok());
    }

    #[test]
    fn preserves_canonical_hook_event_name() {
        with_hook_env("SessionStart", || {
            assert_eq!(current_hook_event_name().as_deref(), Some("SessionStart"));
        });
    }

    #[test]
    fn normalizes_snake_case_hook_event_name() {
        with_hook_env("user_prompt_submit", || {
            assert_eq!(
                current_hook_event_name().as_deref(),
                Some("UserPromptSubmit")
            );
        });
    }

    #[test]
    fn hook_output_omits_hook_specific_output_for_unsupported_events() {
        for event in &[
            "PreCompact",
            "PostCompact",
            "SessionEnd",
            "Stop",
            "SubagentStop",
            "PermissionRequest",
            "TaskCreated",
            "TaskCompleted",
            "TeammateIdle",
            "InstructionsLoaded",
            "StopFailure",
        ] {
            with_hook_env(event, || {
                let output = HookOutput::context("test".to_string());
                let serialized = serde_json::to_value(output).expect("serialize hook output");
                assert!(
                    serialized.get("hookSpecificOutput").is_none(),
                    "{} should not include hookSpecificOutput",
                    event
                );
                assert_eq!(serialized["additionalContext"], serde_json::json!("test"));
            });
        }
    }

    #[test]
    fn hook_output_includes_hook_specific_output_for_supported_events() {
        for event in &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "Notification",
            "SubagentStart",
        ] {
            with_hook_env(event, || {
                let output = HookOutput::context("test".to_string());
                let serialized = serde_json::to_value(output).expect("serialize hook output");
                assert!(
                    serialized.get("hookSpecificOutput").is_some(),
                    "{} should include hookSpecificOutput",
                    event
                );
                assert_eq!(
                    serialized["hookSpecificOutput"]["hookEventName"],
                    serde_json::json!(event)
                );
                assert!(serialized.get("additionalContext").is_none());
            });
        }
    }

    #[test]
    fn hook_output_pre_tool_use_denial_uses_permission_schema() {
        with_hook_env("PreToolUse", || {
            let output = HookOutput::deny_pre_tool_use("Blocked command");
            let serialized = serde_json::to_value(output).expect("serialize hook output");
            assert_eq!(
                serialized["hookSpecificOutput"]["permissionDecision"],
                serde_json::json!("deny")
            );
            assert_eq!(
                serialized["hookSpecificOutput"]["permissionDecisionReason"],
                serde_json::json!("Blocked command")
            );
            assert!(serialized.get("decision").is_none());
        });
    }

    #[test]
    fn hook_output_block_uses_top_level_decision() {
        let output = HookOutput::block("Need more work");
        let serialized = serde_json::to_value(output).expect("serialize hook output");
        assert_eq!(serialized["decision"], serde_json::json!("block"));
        assert_eq!(serialized["reason"], serde_json::json!("Need more work"));
    }

    #[test]
    fn hook_output_stop_processing_uses_universal_fields() {
        let output = HookOutput::stop_processing("Stop now");
        let serialized = serde_json::to_value(output).expect("serialize hook output");
        assert_eq!(serialized["continue"], serde_json::json!(false));
        assert_eq!(serialized["stopReason"], serde_json::json!("Stop now"));
    }

    #[tokio::test]
    async fn api_http_client_uses_default_user_agent_when_env_missing() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_USER_AGENT").ok();
        std::env::remove_var("CONTEXTSTREAM_USER_AGENT");

        let observed = capture_user_agent(build_api_http_client()).await;

        if let Some(prev) = prev {
            std::env::set_var("CONTEXTSTREAM_USER_AGENT", prev);
        } else {
            std::env::remove_var("CONTEXTSTREAM_USER_AGENT");
        }

        assert_eq!(observed, format!("contextstream-mcp-rust/{}", VERSION));
    }

    #[tokio::test]
    async fn api_http_client_uses_configured_user_agent_when_present() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_USER_AGENT").ok();
        std::env::set_var("CONTEXTSTREAM_USER_AGENT", "contextstream-mcp-rust/test");

        let observed = capture_user_agent(build_api_http_client()).await;

        if let Some(prev) = prev {
            std::env::set_var("CONTEXTSTREAM_USER_AGENT", prev);
        } else {
            std::env::remove_var("CONTEXTSTREAM_USER_AGENT");
        }

        assert_eq!(observed, "contextstream-mcp-rust/test");
    }

    #[test]
    fn editor_hooks_disabled_parses_falsey_env_values() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let prev = std::env::var("CONTEXTSTREAM_HOOK_ENABLED").ok();

        for disabled in ["false", "FALSE", "0", "off", "OFF", "no", " false "] {
            std::env::set_var("CONTEXTSTREAM_HOOK_ENABLED", disabled);
            assert!(super::editor_hooks_disabled(), "{disabled}");
        }
        for enabled in ["true", "1", "on", "yes", ""] {
            std::env::set_var("CONTEXTSTREAM_HOOK_ENABLED", enabled);
            assert!(!super::editor_hooks_disabled(), "{enabled}");
        }
        std::env::remove_var("CONTEXTSTREAM_HOOK_ENABLED");
        assert!(!super::editor_hooks_disabled());

        match prev {
            Some(v) => std::env::set_var("CONTEXTSTREAM_HOOK_ENABLED", v),
            None => std::env::remove_var("CONTEXTSTREAM_HOOK_ENABLED"),
        }
    }

    // ---- What Codex accepts, per event -------------------------------------
    //
    // Written from Codex 0.163.0's published hook output schemas
    // (`codex-rs/hooks/schema/generated/*.command.output.schema.json`, which its
    // serde types enforce with `deny_unknown_fields`) and `engine/output_parser.rs`
    // (the "unsupported ..." refusals). Independent of `CodexContract`, so the
    // two can disagree and fail a test.

    const CODEX_EVENTS: [&str; 10] = [
        "PermissionRequest",
        "PostCompact",
        "PostToolUse",
        "PreCompact",
        "PreToolUse",
        "SessionStart",
        "Stop",
        "SubagentStart",
        "SubagentStop",
        "UserPromptSubmit",
    ];

    /// Top-level fields in the event's Codex output type.
    fn codex_top_level(event: &str) -> &'static [&'static str] {
        match event {
            "PermissionRequest" => &[
                "continue",
                "hookSpecificOutput",
                "stopReason",
                "suppressOutput",
                "systemMessage",
            ],
            "PostCompact" | "PreCompact" => {
                &["continue", "stopReason", "suppressOutput", "systemMessage"]
            }
            "PostToolUse" | "PreToolUse" | "UserPromptSubmit" => &[
                "continue",
                "decision",
                "hookSpecificOutput",
                "reason",
                "stopReason",
                "suppressOutput",
                "systemMessage",
            ],
            "SessionStart" | "SubagentStart" => &[
                "continue",
                "hookSpecificOutput",
                "stopReason",
                "suppressOutput",
                "systemMessage",
            ],
            "Stop" | "SubagentStop" => &[
                "continue",
                "decision",
                "reason",
                "stopReason",
                "suppressOutput",
                "systemMessage",
            ],
            other => panic!("no Codex output type for {other}"),
        }
    }

    /// Fields of the event's `hookSpecificOutput` in Codex.
    fn codex_specific(event: &str) -> &'static [&'static str] {
        match event {
            "PermissionRequest" => &["hookEventName", "decision"],
            "PostToolUse" | "SessionStart" | "SubagentStart" | "UserPromptSubmit" => {
                &["hookEventName", "additionalContext"]
            }
            "PreToolUse" => &[
                "hookEventName",
                "additionalContext",
                "permissionDecision",
                "permissionDecisionReason",
                "updatedInput",
            ],
            _ => &[],
        }
    }

    /// `Err` with Codex's own wording when it would refuse `output` for `event`.
    fn codex_refuses(event: &str, output: &serde_json::Value) -> Result<(), String> {
        let object = output.as_object().expect("a JSON object");
        for key in object.keys() {
            if !codex_top_level(event).contains(&key.as_str()) {
                return Err(format!(
                    "hook returned invalid {event} hook JSON output: unknown field `{key}`"
                ));
            }
        }
        if let Some(specific) = object.get("hookSpecificOutput") {
            let specific = specific.as_object().expect("an object");
            for key in specific.keys() {
                if !codex_specific(event).contains(&key.as_str()) {
                    return Err(format!(
                        "hook returned invalid {event} hook JSON output: unknown field `{key}` in hookSpecificOutput"
                    ));
                }
            }
            if specific.get("hookEventName").and_then(|v| v.as_str()) != Some(event) {
                return Err(format!("{event}: hookEventName missing or different"));
            }
            match specific.get("permissionDecision").and_then(|v| v.as_str()) {
                Some("deny") => {
                    let reason = specific
                        .get("permissionDecisionReason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if reason.trim().is_empty() {
                        return Err("PreToolUse deny without a reason".to_string());
                    }
                }
                Some(other) => {
                    return Err(format!(
                        "PreToolUse hook returned unsupported permissionDecision:{other}"
                    ))
                }
                None => {
                    if specific.contains_key("permissionDecisionReason") {
                        return Err("permissionDecisionReason without permissionDecision".into());
                    }
                }
            }
        }
        let stops = output.get("continue") == Some(&serde_json::json!(false))
            || output.get("stopReason").is_some();
        let suppresses = output.get("suppressOutput").is_some();
        match event {
            "PreToolUse" | "PermissionRequest" if stops || suppresses => {
                return Err(format!(
                    "{event} hook returned unsupported continue/stopReason/suppressOutput"
                ))
            }
            "PostToolUse" if suppresses => {
                return Err("PostToolUse hook returned unsupported suppressOutput".to_string())
            }
            _ => {}
        }
        Ok(())
    }

    /// Everything a handler can build, for the event the process runs for.
    fn every_output(event: &str) -> Vec<(&'static str, HookOutput)> {
        let mut all = vec![
            ("empty", HookOutput::empty()),
            ("context", HookOutput::context("some context".to_string())),
            ("block", HookOutput::block("not now")),
            ("deny", HookOutput::deny_pre_tool_use("not allowed")),
            ("stop", HookOutput::stop_processing("stopped")),
            ("message", HookOutput::system_message("for the person")),
            (
                "legacy additionalContext",
                HookOutput {
                    additional_context: Some("legacy".to_string()),
                    ..HookOutput::empty()
                },
            ),
            (
                "everything at once",
                HookOutput {
                    hook_specific_output: Some(HookSpecificOutput {
                        hook_event_name: Some(event.to_string()),
                        additional_context: Some("ctx".to_string()),
                        permission_decision: Some("deny".to_string()),
                        permission_decision_reason: Some("why".to_string()),
                    }),
                    additional_context: Some("legacy".to_string()),
                    decision: Some("block".to_string()),
                    reason: Some("because".to_string()),
                    continue_processing: Some(false),
                    stop_reason: Some("stop".to_string()),
                    system_message: Some("note".to_string()),
                    suppress_output: Some(true),
                },
            ),
        ];
        for decision in ["ask", "allow"] {
            all.push((
                decision,
                HookOutput {
                    hook_specific_output: Some(HookSpecificOutput {
                        hook_event_name: Some(event.to_string()),
                        additional_context: None,
                        permission_decision: Some(decision.to_string()),
                        permission_decision_reason: Some("look at this first".to_string()),
                    }),
                    ..HookOutput::empty()
                },
            ));
        }
        all
    }

    #[test]
    fn codex_is_told_from_the_pair_of_turn_id_and_model() {
        // What Codex sends (PostCompact, from its input schema).
        assert!(input_is_codex(&serde_json::json!({
            "hook_event_name": "PostCompact", "session_id": "s", "turn_id": "t-1",
            "model": "gpt-5", "transcript_path": null, "cwd": "/w", "trigger": "auto"
        })));
        // What Claude Code sends: PostCompact has a summary and no turn or model,
        // SessionStart may name the model, and only its display hook has a turn.
        for claude in [
            serde_json::json!({"hook_event_name": "PostCompact", "session_id": "s",
                "trigger": "auto", "compact_summary": "..."}),
            serde_json::json!({"hook_event_name": "SessionStart", "source": "compact", "model": "m"}),
            serde_json::json!({"hook_event_name": "MessageDisplay", "turn_id": "t", "delta": "x"}),
            serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash"}),
            serde_json::json!({"turn_id": "", "model": ""}),
            serde_json::json!({}),
        ] {
            assert!(!input_is_codex(&claude), "{claude}");
        }
    }

    #[test]
    fn nothing_we_can_build_is_refused_by_codex_in_any_event() {
        for event in CODEX_EVENTS {
            with_hook_env(event, || {
                for (what, output) in every_output(event) {
                    let json = render_hook_output(&output, Some(event)).unwrap();
                    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
                    if let Err(refusal) = codex_refuses(event, &value) {
                        panic!("{event} / {what}: {refusal}\n{json}");
                    }
                }
            });
        }
    }

    #[test]
    fn the_checker_would_have_refused_the_old_postcompact_answer() {
        // The answer that Codex 0.163.0 reported as "hook returned invalid
        // PostCompact hook JSON output".
        let old = with_event("PostCompact", || {
            serde_json::to_string(&HookOutput::context("restored".to_string())).unwrap()
        });
        let value: serde_json::Value = serde_json::from_str(&old).unwrap();
        assert!(codex_refuses("PostCompact", &value).is_err());
        assert!(codex_refuses(
            "PreToolUse",
            &serde_json::json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                "permissionDecision": "ask", "permissionDecisionReason": "x"}})
        )
        .is_err());
    }

    fn with_event<T>(event: &str, f: impl FnOnce() -> T) -> T {
        let mut out = None;
        with_hook_env(event, || out = Some(f()));
        out.unwrap()
    }

    #[test]
    fn a_codex_postcompact_hook_answers_with_nothing_to_refuse() {
        with_hook_env("PostCompact", || {
            let json = render_hook_output(
                &HookOutput::context("[POST-COMPACTION] restored".to_string()),
                Some("PostCompact"),
            )
            .unwrap();
            assert_eq!(json, "{}");
        });
    }

    #[test]
    fn claude_code_output_is_not_changed() {
        // Not Codex (`None`): the output is exactly what the handler built, in
        // every event, including the top-level context of PostCompact.
        for event in [
            "PostCompact",
            "PreCompact",
            "PreToolUse",
            "SessionStart",
            "Stop",
            "Notification",
            "PermissionRequest",
        ] {
            with_hook_env(event, || {
                for (what, output) in every_output(event) {
                    assert_eq!(
                        render_hook_output(&output, None).unwrap(),
                        serde_json::to_string(&output).unwrap(),
                        "{event} / {what}"
                    );
                }
            });
        }
        let post_compact = with_event("PostCompact", || {
            render_hook_output(&HookOutput::context("kept".to_string()), None).unwrap()
        });
        assert_eq!(post_compact, r#"{"additionalContext":"kept"}"#);
    }

    #[test]
    fn codex_keeps_what_its_events_take() {
        let render = |event: &str, output: HookOutput| {
            serde_json::from_str::<serde_json::Value>(
                &render_hook_output(&output, Some(event)).unwrap(),
            )
            .unwrap()
        };
        let context = |event: &str| {
            with_event(event, || {
                render(event, HookOutput::context("hello".to_string()))
            })
        };
        for event in ["SessionStart", "SubagentStart", "PreToolUse", "PostToolUse"] {
            assert_eq!(
                context(event),
                serde_json::json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": "hello"}}),
                "{event}"
            );
        }
        assert_eq!(
            render("PreToolUse", HookOutput::deny_pre_tool_use("no")),
            serde_json::json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                "permissionDecision": "deny", "permissionDecisionReason": "no"}})
        );
        // A PreToolUse `ask` cannot be said to Codex; the message reaches the model.
        let ask = HookOutput {
            hook_specific_output: Some(HookSpecificOutput {
                hook_event_name: Some("PreToolUse".to_string()),
                additional_context: None,
                permission_decision: Some("ask".to_string()),
                permission_decision_reason: Some("a lookalike package".to_string()),
            }),
            ..HookOutput::empty()
        };
        assert_eq!(
            render("PreToolUse", ask),
            serde_json::json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                "additionalContext": "a lookalike package"}})
        );
        assert_eq!(
            render("PermissionRequest", HookOutput::system_message("hi")),
            serde_json::json!({"systemMessage": "hi"})
        );
        assert_eq!(
            render("Stop", HookOutput::block("again")),
            serde_json::json!({"decision": "block", "reason": "again"})
        );
        // An event Codex has no output type for is left as built.
        assert_eq!(
            render("SessionEnd", HookOutput::empty()),
            serde_json::json!({})
        );
    }
}
