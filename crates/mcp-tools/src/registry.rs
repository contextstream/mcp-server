//! Tool registry for managing tool registration and dispatch.

use async_trait::async_trait;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::{
    acceleration_layer::{
        noop_acceleration_layer, AccelerationLayer, AccelerationSignalEvent, AccelerationSignalKind,
    },
    atlas_layer::{noop_layer, AtlasLayer},
    config::{ToolSurfaceProfile, Toolset},
    tool::{ToolCategory, ToolMetadata, ToolResult},
    Config, Error, Result,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Drop a placeholder `workspace_id` / `project_id` (the all-zero UUID,
/// `<current_workspace_id>`, an empty string) before a handler sees it, so the
/// call runs in the session's own scope instead of failing with a 404 for a
/// workspace that never existed. `init` is left alone: it reads the same
/// placeholders itself so it can tell the agent what it ignored.
fn ignore_placeholder_scope_ids(tool: &str, input: &mut Value) {
    if tool == "init" {
        return;
    }
    let removed = crate::domains::scope_resolution::strip_placeholder_scope_ids(input);
    if !removed.is_empty() {
        tracing::debug!(tool, ?removed, "ignored placeholder scope ids");
    }
}

/// Normalize the argument shapes a client sent to the ones the tool's schema
/// describes (see [`crate::input_shape`]), counting each rewrite so the
/// clients that need it are visible. Returns the properties that still do not
/// match the schema, for a clearer error if the handler rejects them.
fn normalize_input_shape(tool: &str, schema: &Value, input: &mut Value) -> Vec<String> {
    let changes = crate::input_shape::normalize_arguments(schema, input);
    for change in &changes {
        metrics::counter!(
            "mcp_input_shape_normalized_total",
            "tool" => tool.to_string(),
            "kind" => change.kind,
        )
        .increment(1);
    }
    if !changes.is_empty() {
        let fields: Vec<String> = changes
            .iter()
            .map(|c| {
                if c.field.is_empty() {
                    c.kind.to_string()
                } else {
                    format!("{}:{}", c.field, c.kind)
                }
            })
            .collect();
        tracing::info!(tool, changes = %fields.join(","), "input_shape_normalized");
    }
    crate::input_shape::schema_type_mismatches(schema, input)
}

/// A negative `limit` (or other count) is refused before any request is sent.
fn refuse_negative_counts(tool: &str, input: &Value) -> Result<()> {
    match crate::input_shape::negative_count_argument(input) {
        Some(message) => Err(Error::refused(
            mcp_types::ValidationReason::OutOfRange,
            format!("{tool}: {message}"),
        )),
        None => Ok(()),
    }
}

/// A misspelled argument would be dropped and the call would do something
/// else than asked (a todo without its priority, the default page), so it is
/// refused before anything runs (#423).
fn refuse_mistyped_arguments(tool: &str, schema: &Value, input: &Value) -> Result<()> {
    let mistyped = crate::input_shape::mistyped_arguments(schema, input);
    if mistyped.is_empty() {
        return Ok(());
    }
    let noun = if mistyped.len() == 1 {
        "argument"
    } else {
        "arguments"
    };
    Err(Error::Validation(format!(
        "{tool}: unknown {noun} {}. Nothing was run; send the argument names tools/list gives for {tool}.",
        mistyped.join(", ")
    )))
}

/// Name the arguments the tool's schema does not have, under its answer
/// (#470): they were dropped without a word, so an agent that asked for 2 rows
/// and got 20 could not tell why.
fn note_undeclared_arguments(
    tool: &str,
    undeclared: &[String],
    outcome: Result<ToolResult>,
) -> Result<ToolResult> {
    if undeclared.is_empty() {
        return outcome;
    }
    outcome.map(|mut result| {
        let names = undeclared
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let (verb, them) = if undeclared.len() == 1 {
            ("is not an argument", "it")
        } else {
            ("are not arguments", "them")
        };
        let note = format!(
            "\n\nNot read: {names} {verb} of {tool}, so the call ran without {them} (tools/list gives its arguments)."
        );
        // The note goes before a scope line the text ends with (`init`'s),
        // which a hook reads as the text's last line.
        if let Some(mcp_types::tool::ContentItem::Text { text }) = result.content.first_mut() {
            crate::domains::scope_line::append_before_scope_line(text, &note);
        }
        result
    })
}

/// A handler's argument-parsing error, made actionable: the tool, the fields
/// whose type still differs from the schema, what each takes (its type and
/// description), and what to send instead. A missing required argument is
/// refused as missing, naming what it takes.
fn explain_input_error(
    tool: &str,
    schema: &Value,
    mismatches: &[String],
    absent: &[String],
    outcome: Result<ToolResult>,
) -> Result<ToolResult> {
    match outcome {
        Err(Error::Validation(message)) if message.starts_with("missing field") => {
            // serde: "missing field `title`". It names no path, so it is taken
            // to be about an argument only when the call left that one out.
            let field = message.split('`').nth(1).unwrap_or_default();
            let shape = absent
                .iter()
                .any(|name| name == field)
                .then(|| crate::input_shape::property_shape(schema, field))
                .flatten();
            match shape {
                Some(shape) => Err(Error::refused(
                    mcp_types::ValidationReason::MissingArgument,
                    format!("{tool}: `{field}` is required: {shape}. Nothing was run."),
                )),
                None => Err(Error::Validation(format!(
                    "{tool}: the arguments do not match the tool's input schema ({message}). Send each argument with the type tools/list advertises for {tool}."
                ))),
            }
        }
        Err(Error::Validation(message))
            if message.starts_with("invalid type")
                || message.starts_with("invalid value")
                || message.starts_with("unknown variant") =>
        {
            // Each mismatch with what the argument takes: "must be a string"
            // said the type, not what the string holds.
            let explained: Vec<String> = mismatches
                .iter()
                .map(|mismatch| {
                    let shape = mismatch
                        .split('`')
                        .nth(1)
                        .and_then(|field| crate::input_shape::property_shape(schema, field));
                    match shape {
                        Some(shape) => format!("{mismatch}; it takes {shape}"),
                        None => mismatch.clone(),
                    }
                })
                .collect();
            let detail = if explained.is_empty() {
                String::new()
            } else {
                format!(" {}.", explained.join(". "))
            };
            Err(Error::Validation(format!(
                "{tool}: the arguments do not match the tool's input schema ({message}).{detail} Send each argument with the type tools/list advertises for {tool}."
            )))
        }
        other => other,
    }
}

/// Tool handler trait.
#[async_trait]
pub trait ToolHandler: Send + Sync {
    /// Execute the tool with the given input.
    async fn execute(&self, input: Value) -> Result<ToolResult>;

    /// Get the tool metadata.
    fn metadata(&self) -> &ToolMetadata;

    /// Get the JSON schema for the tool input.
    fn input_schema(&self) -> Value;
}

/// Registered tool with handler.
pub struct RegisteredTool {
    pub metadata: ToolMetadata,
    pub handler: Arc<dyn ToolHandler>,
    pub input_schema: Value,
}

/// Return true when a nominally successful tool result is actually an access
/// gate. Runtime readiness must not promote setup/auth/upgrade instructions as
/// successful grounding or practice.
pub fn tool_result_is_access_gate(result: &ToolResult) -> bool {
    result.content.iter().any(|item| {
        let mcp_types::tool::ContentItem::Text { text } = item else {
            return false;
        };
        let normalized = text.to_ascii_lowercase();
        [
            "[setup_required]",
            "[auth_required]",
            "[access_gate]",
            "[upgrade_required]",
            "authentication required",
            "run setup first",
            "session initialized without a resolved workspace_id",
            "no usable workspace_id was returned",
        ]
        .iter()
        .any(|marker| normalized.contains(marker))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheObservation {
    hit: bool,
    layer: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct AccelerationObservationRequest {
    tool: &'static str,
    action: &'static str,
    cache_layer: Option<&'static str>,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
}

fn input_action(input: &Value) -> Option<&str> {
    input
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|action| !action.is_empty())
}

fn input_mode(input: &Value) -> Option<&str> {
    input
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
}

/// Return a bounded action label only for user-facing hot reads whose latency
/// is useful to the acceleration dashboard. Every returned value is selected
/// from a fixed allowlist: arbitrary user input can never become a metric or
/// rollup dimension.
fn acceleration_observation_action(name: &str, input: &Value) -> Option<&'static str> {
    match name {
        "context" => Some(match input_mode(input) {
            Some("fast" | "hook") => "fast",
            Some("pack") => "pack",
            Some("standard" | "smart") => "standard",
            _ => "adaptive",
        }),
        "search" => Some(match input_mode(input) {
            Some("semantic") => "semantic",
            Some("hybrid") => "hybrid",
            Some("keyword") => "keyword",
            Some("pattern") => "pattern",
            Some("exhaustive") => "exhaustive",
            Some("refactor") => "refactor",
            Some("team") => "team",
            Some("guided") => "guided",
            Some("crawl") => "crawl",
            _ => "auto",
        }),
        "search_semantic" => Some("semantic"),
        "search_hybrid" => Some("hybrid"),
        "search_keyword" => Some("keyword"),
        "answer" => Some(match input_action(input) {
            Some("recent_changes") => "recent_changes",
            Some("receipt") => "receipt",
            Some("feedback") => "feedback",
            _ => "query",
        }),
        "session_recall" => Some("recall"),
        "memory_search" => Some("search"),
        "session" => match input_action(input) {
            Some("recall") => Some("recall"),
            Some("ground") => Some("ground"),
            _ => None,
        },
        "memory" => match input_action(input) {
            Some("search") => Some("search"),
            Some("search_transcripts") => Some("search_transcripts"),
            Some("decisions") => Some("decisions"),
            Some("list_docs") => Some("list_docs"),
            Some("list_events") => Some("list_events"),
            Some("list_tasks") => Some("list_tasks"),
            Some("list_todos") => Some("list_todos"),
            Some("list_transcripts") => Some("list_transcripts"),
            Some("list_nodes") => Some("list_nodes"),
            Some("list_diagrams") => Some("list_diagrams"),
            _ => None,
        },
        "project" => match input_action(input) {
            Some("list") => Some("list"),
            Some("get") => Some("get"),
            Some("index_status") => Some("index_status"),
            _ => None,
        },
        "workspace" => match input_action(input) {
            Some("list") => Some("list"),
            Some("get") => Some("get"),
            _ => None,
        },
        "help" => match input_action(input) {
            Some("version") => Some("version"),
            Some("tools") => Some("tools"),
            Some("auth") => Some("auth"),
            _ => None,
        },
        "reminder" => match input_action(input) {
            Some("list") => Some("list"),
            Some("active") => Some("active"),
            _ => None,
        },
        "coordination" => match input_action(input) {
            Some("inbox")
            | Some("queue")
            | Some("list")
            | Some("messages")
            | Some("agents")
            | Some("route_preview")
            | Some("get")
            | Some("settings") => Some("list"),
            _ => None,
        },
        "feed" => match input_action(input) {
            Some("list") | Some("get") | Some("items") | Some("runs") | Some("sources") => {
                Some("list")
            }
            Some("ground") => Some("ground"),
            _ => None,
        },
        _ => None,
    }
}

/// Bounded `capture:<event_type>` label; unknown event types fold to
/// `capture:other`.
fn capture_action_label(input: &Value) -> &'static str {
    match input
        .get("event_type")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some("decision") => "capture:decision",
        Some("preference") => "capture:preference",
        Some("insight") => "capture:insight",
        Some("uncategorized") => "capture:uncategorized",
        Some("note") => "capture:note",
        Some("general") => "capture:general",
        Some("manual_note") => "capture:manual_note",
        Some("implementation") => "capture:implementation",
        Some("operation") => "capture:operation",
        Some("command_execution") => "capture:command_execution",
        Some("file_operation") => "capture:file_operation",
        Some("task") => "capture:task",
        Some("bug") => "capture:bug",
        Some("feature") => "capture:feature",
        Some("correction") => "capture:correction",
        Some("lesson") => "capture:lesson",
        Some("warning") => "capture:warning",
        Some("frustration") => "capture:frustration",
        Some("conversation") => "capture:conversation",
        Some("session_snapshot") => "capture:session_snapshot",
        _ => "capture:other",
    }
}

/// Bounded `<action>:<kind>` label for entity writes.
fn entity_write_action_label(input: &Value) -> Option<&'static str> {
    let kind = input
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    Some(match (input_action(input)?, kind) {
        ("create", "ticket") => "create:ticket",
        ("create", "handoff") => "create:handoff",
        ("create", "backlog_view") => "create:backlog_view",
        ("create", "incident") => "create:incident",
        ("create", "release") => "create:release",
        ("create", "experiment") => "create:experiment",
        ("create", "goal") => "create:goal",
        ("create", "key_result") => "create:key_result",
        ("create", "sprint") => "create:sprint",
        ("create", "review") => "create:review",
        ("create", "risk") => "create:risk",
        ("create", "coordination") => "create:coordination",
        ("create", _) => "create:other",
        ("update", "ticket") => "update:ticket",
        ("update", "handoff") => "update:handoff",
        ("update", "backlog_view") => "update:backlog_view",
        ("update", "incident") => "update:incident",
        ("update", "release") => "update:release",
        ("update", "experiment") => "update:experiment",
        ("update", "goal") => "update:goal",
        ("update", "key_result") => "update:key_result",
        ("update", "sprint") => "update:sprint",
        ("update", "review") => "update:review",
        ("update", "risk") => "update:risk",
        ("update", "coordination") => "update:coordination",
        ("update", _) => "update:other",
        ("delete", "ticket") => "delete:ticket",
        ("delete", "handoff") => "delete:handoff",
        ("delete", "backlog_view") => "delete:backlog_view",
        ("delete", "incident") => "delete:incident",
        ("delete", "release") => "delete:release",
        ("delete", "experiment") => "delete:experiment",
        ("delete", "goal") => "delete:goal",
        ("delete", "key_result") => "delete:key_result",
        ("delete", "sprint") => "delete:sprint",
        ("delete", "review") => "delete:review",
        ("delete", "risk") => "delete:risk",
        ("delete", "coordination") => "delete:coordination",
        ("delete", _) => "delete:other",
        _ => return None,
    })
}

/// Bounded `<action>:<kind>` label for entity reads. Every entity `list` and
/// `get` was labelled `other` (#490).
fn entity_read_action_label(input: &Value) -> Option<&'static str> {
    let kind = input
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    Some(match (input_action(input)?, kind) {
        ("list", "ticket") => "list:ticket",
        ("list", "handoff") => "list:handoff",
        ("list", "backlog_view") => "list:backlog_view",
        ("list", "incident") => "list:incident",
        ("list", "release") => "list:release",
        ("list", "experiment") => "list:experiment",
        ("list", "goal") => "list:goal",
        ("list", "key_result") => "list:key_result",
        ("list", "sprint") => "list:sprint",
        ("list", "review") => "list:review",
        ("list", "risk") => "list:risk",
        ("list", "coordination") => "list:coordination",
        ("list", _) => "list:other",
        ("get", "ticket") => "get:ticket",
        ("get", "handoff") => "get:handoff",
        ("get", "backlog_view") => "get:backlog_view",
        ("get", "incident") => "get:incident",
        ("get", "release") => "get:release",
        ("get", "experiment") => "get:experiment",
        ("get", "goal") => "get:goal",
        ("get", "key_result") => "get:key_result",
        ("get", "sprint") => "get:sprint",
        ("get", "review") => "get:review",
        ("get", "risk") => "get:risk",
        ("get", "coordination") => "get:coordination",
        ("get", _) => "get:other",
        _ => return None,
    })
}

/// `(tool, action)` metric labels for the agent-facing writes, all from
/// fixed allowlists. These feed the latency histogram only; the acceleration
/// signal stream stays limited to hot reads.
fn write_observation_labels(name: &str, input: &Value) -> Option<(&'static str, &'static str)> {
    match name {
        "session" => Some((
            "session",
            match input_action(input)? {
                "capture" => capture_action_label(input),
                "capture_lesson" => "capture_lesson",
                "capture_plan" => "capture_plan",
                "update_plan" => "update_plan",
                "start_loop" => "start_loop",
                "advance_loop" => "advance_loop",
                "resolve_gate" => "resolve_gate",
                "abort_loop" => "abort_loop",
                "resume_loop" => "resume_loop",
                "attach_ticket" => "attach_ticket",
                "detach_ticket" => "detach_ticket",
                "retro_capture" => "retro_capture",
                "remember" => "remember",
                "update_lesson" => "update_lesson",
                "delete_lesson" => "delete_lesson",
                "supersede_lesson" => "supersede_lesson",
                "add_coached_rule" => "add_coached_rule",
                _ => return None,
            },
        )),
        "memory" => Some((
            "memory",
            match input_action(input)? {
                "create_doc" => "create_doc",
                "update_doc" => "update_doc",
                "delete_doc" => "delete_doc",
                "create_task" => "create_task",
                "update_task" => "update_task",
                "delete_task" => "delete_task",
                "reorder_tasks" => "reorder_tasks",
                "create_event" => "create_event",
                "update_event" => "update_event",
                "delete_event" => "delete_event",
                "create_decision" => "create_decision",
                "decision_action" => "decision_action",
                "create_node" => "create_node",
                "update_node" => "update_node",
                "delete_node" => "delete_node",
                "supersede_node" => "supersede_node",
                "create_todo" => "create_todo",
                "update_todo" => "update_todo",
                "delete_todo" => "delete_todo",
                "complete_todo" => "complete_todo",
                "create_diagram" => "create_diagram",
                "update_diagram" => "update_diagram",
                "delete_diagram" => "delete_diagram",
                "create_roadmap" => "create_roadmap",
                "import_batch" => "import_batch",
                "distill_event" => "distill_event",
                _ => return None,
            },
        )),
        "entity" => Some(("entity", entity_write_action_label(input)?)),
        // A call without an action reports; get and list are reads.
        "progress" => match input_action(input) {
            None | Some("report") => Some(("progress", "report")),
            _ => None,
        },
        // `label` without rows reads the labeled rows; list, templates, get,
        // describe, status, results, export, watch and checks are reads, and
        // so are suggestions, ranking and rankings. `choose` without a title
        // only shows what it would save.
        "questions" => Some((
            "questions",
            match input_action(input)? {
                "create" => "create",
                "version" => "version",
                "label" if input.get("rows").is_some_and(|rows| !rows.is_null()) => "label",
                "sample" => "sample",
                "try" => "try",
                "activate" => "activate",
                "run" => "run",
                "answer" => "answer",
                "cancel" => "cancel",
                "resume" => "resume",
                "write_back" => "write_back",
                "take_check" => "take_check",
                "rank" => "rank",
                "choose" if input.get("title").is_some_and(|title| !title.is_null()) => "choose",
                "share" => "share",
                _ => return None,
            },
        )),
        "capture_plan" => Some(("capture_plan", "capture_plan")),
        "session_capture" => Some(("session_capture", capture_action_label(input))),
        "session_capture_lesson" => Some(("session_capture_lesson", "capture_lesson")),
        "session_remember" => Some(("session_remember", "remember")),
        "memory_create_doc" => Some(("memory_create_doc", "create_doc")),
        "memory_update_doc" => Some(("memory_update_doc", "update_doc")),
        "memory_delete_doc" => Some(("memory_delete_doc", "delete_doc")),
        "memory_create_task" => Some(("memory_create_task", "create_task")),
        "memory_update_task" => Some(("memory_update_task", "update_task")),
        "memory_create_event" => Some(("memory_create_event", "create_event")),
        "memory_create_todo" => Some(("memory_create_todo", "create_todo")),
        "memory_complete_todo" => Some(("memory_complete_todo", "complete_todo")),
        _ => None,
    }
}

/// Bounded action label for one tool call, for the gateway's per-call
/// timing log and telemetry: the hot-read label, else the write label, else
/// `other`. Never echoes arbitrary input.
pub fn tool_call_action_label(name: &str, input: &Value) -> &'static str {
    // A read-only twin's call is labelled as its tool's action: every
    // memory_read call was "other" (2026-10-30).
    let name = crate::domains::read_only::READ_ONLY_TWINS
        .iter()
        .find(|twin| twin.name == name)
        .map_or(name, |twin| twin.tool);
    acceleration_observation_action(name, input)
        .or_else(|| write_observation_labels(name, input).map(|(_, action)| action))
        .or_else(|| {
            (name == "entity")
                .then(|| entity_read_action_label(input))
                .flatten()
        })
        .unwrap_or("other")
}

/// The action a call asked for, as its tool's schema lists it, for telemetry
/// when [`tool_call_action_label`] has no label (`other`): the `action`
/// argument when the schema's `action` enum lists it, `none` when the call
/// sent none, `unknown` when it sent one the schema doesn't list. `None` for a
/// tool without an `action` argument. Never echoes arbitrary input: customers'
/// failed calls all read `memory/other` and `instruct/other` (2026-11-02).
pub fn declared_action_label(schema: &Value, input: &Value) -> Option<String> {
    let listed = schema.pointer("/properties/action/enum")?.as_array()?;
    let given = match input.get("action") {
        None | Some(Value::Null) => return Some("none".to_string()),
        Some(Value::String(given)) if given.trim().is_empty() => return Some("none".to_string()),
        Some(Value::String(given)) => given.trim().to_lowercase(),
        Some(_) => return Some("unknown".to_string()),
    };
    Some(
        listed
            .iter()
            .filter_map(Value::as_str)
            .find(|action| *action == given)
            .map_or_else(|| "unknown".to_string(), str::to_string),
    )
}

/// The argument a refused call's message is about, when it names one of the
/// tool's declared arguments (`session_id` in "session_id is required"), for
/// telemetry: which argument callers get wrong, without the message, which can
/// quote what they sent. A name in backticks wins over a bare word.
pub fn refused_argument(schema: &Value, message: &str) -> Option<String> {
    let declared = schema.get("properties")?.as_object()?;
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect()
    };
    let quoted = message
        .split('`')
        .skip(1)
        .step_by(2)
        .flat_map(words)
        .collect::<Vec<_>>();
    quoted
        .into_iter()
        .chain(words(message))
        .find(|word| declared.contains_key(word.as_str()))
}

/// The class of a failure a tool answered with an `isError` result instead of
/// an error, and the argument it is about when it names one, for telemetry.
/// Such answers read as a bare `tool_result` that said nothing about why (a
/// `session` decision capture whose `supersedes` named several decisions, for
/// one). `None` for an answer none of these describes.
pub fn error_result_class(result: &ToolResult) -> Option<(&'static str, Option<String>)> {
    if !result.is_error {
        return None;
    }
    let text = result.content.iter().find_map(|item| match item {
        mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
        _ => None,
    })?;
    if text.starts_with("[CANDIDATES]") {
        // A reference that named no single record: nothing was done, and the
        // answer lists the records to choose from (`lookup`).
        let argument = result
            .structured_content
            .as_ref()
            .and_then(|structured| structured.get("argument"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Some(("validation:ambiguous_reference", argument));
    }
    if text.starts_with("[PLAN_RESTRICTED]") {
        return Some(("plan_restricted", None));
    }
    if text.contains(crate::go_ahead::NOT_ASKED) {
        return Some(("go_ahead_not_asked", None));
    }
    None
}

type WriteTiming = ((&'static str, &'static str), Instant);

fn write_timing_start(name: &str, input: &Value, observed_as_read: bool) -> Option<WriteTiming> {
    if observed_as_read {
        return None;
    }
    write_observation_labels(name, input).map(|labels| (labels, Instant::now()))
}

/// Latency histogram for an agent-facing write (no acceleration signal).
fn record_write_timing(
    timing: Option<WriteTiming>,
    outcome: std::result::Result<&ToolResult, &Error>,
) {
    let Some(((tool, action), started)) = timing else {
        return;
    };
    let outcome_label = if outcome_is_degraded(outcome) {
        "degraded"
    } else {
        "ok"
    };
    let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as f64;
    metrics::histogram!(
        "mcp_tool_execution_latency_ms",
        "tool" => tool,
        "action" => action,
        "outcome" => outcome_label,
    )
    .record(latency_ms);
    metrics::counter!(
        "mcp_tool_execution_total",
        "tool" => tool,
        "action" => action,
        "outcome" => outcome_label,
    )
    .increment(1);
}

fn cache_layer_for_call(name: &str, input: &Value) -> Option<&'static str> {
    match name {
        "search" | "search_semantic" | "search_hybrid" | "search_keyword" => {
            Some("mcp_search_result_cache")
        }
        "session_recall" => Some("mcp_recall_result_cache"),
        "memory_search" => Some("mcp_memory_result_cache"),
        "session" if input_action(input) == Some("recall") => Some("mcp_recall_result_cache"),
        "memory" if input_action(input) == Some("search") => Some("mcp_memory_result_cache"),
        "memory" if input_action(input) == Some("search_transcripts") => {
            Some("mcp_transcript_result_cache")
        }
        _ => None,
    }
}

fn result_has_cache_hit_marker(result: &ToolResult) -> bool {
    const PREFIX_MARKERS: &[&str] = &[
        "[SEARCH_CACHED]",
        "[RECALL_CACHED]",
        "[MEMORY_CACHED]",
        "[TRANSCRIPTS_CACHED]",
        "[WARM_CACHE]",
    ];

    result.content.iter().any(|item| {
        let mcp_types::tool::ContentItem::Text { text } = item else {
            return false;
        };
        PREFIX_MARKERS.iter().any(|marker| text.starts_with(marker))
            || text.contains("\n[SEARCH_CACHED] Reused the previous identical guided result")
    })
}

fn normalize_structured_cache_layer(
    served_from: Option<&str>,
    fallback: Option<&'static str>,
) -> &'static str {
    match served_from {
        Some("regional_warm_cache") => "regional_warm_cache",
        Some("distributed_context_cache") => "distributed_context_cache",
        Some("process_context_cache" | "local_context_cache") => "process_context_cache",
        Some("redis" | "redis_cache") => "redis",
        Some("memory" | "memory_cache" | "l1") => "memory",
        Some("primary_server") => fallback.unwrap_or("regional_warm_cache"),
        _ => fallback.unwrap_or("mcp_warm_cache"),
    }
}

fn cache_observation(
    fallback: Option<&'static str>,
    outcome: std::result::Result<&ToolResult, &Error>,
) -> Option<CacheObservation> {
    let result = outcome.ok()?;
    if result.is_error {
        return None;
    }

    if let Some(structured) = result.structured_content.as_ref() {
        if let Some(hit) = structured.get("cache_hit").and_then(Value::as_bool) {
            let served_from = structured.get("served_from").and_then(Value::as_str);
            return Some(CacheObservation {
                hit,
                layer: normalize_structured_cache_layer(served_from, fallback),
            });
        }
    }

    if result_has_cache_hit_marker(result) {
        return Some(CacheObservation {
            hit: true,
            layer: fallback.unwrap_or("mcp_warm_cache"),
        });
    }

    fallback.map(|layer| CacheObservation { hit: false, layer })
}

fn request_scope(input: &Value) -> (Option<Uuid>, Option<Uuid>) {
    let parse = |field: &str| {
        input
            .get(field)
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value.trim()).ok())
    };
    (parse("workspace_id"), parse("project_id"))
}

fn acceleration_observation_request(
    name: &str,
    input: &Value,
) -> Option<AccelerationObservationRequest> {
    let action = acceleration_observation_action(name, input)?;
    let tool = match name {
        "context" => "context",
        "search" => "search",
        "search_semantic" => "search_semantic",
        "search_hybrid" => "search_hybrid",
        "search_keyword" => "search_keyword",
        "answer" => "answer",
        "session_recall" => "session_recall",
        "memory_search" => "memory_search",
        "session" => "session",
        "memory" => "memory",
        "project" => "project",
        "workspace" => "workspace",
        "help" => "help",
        "reminder" => "reminder",
        _ => return None,
    };
    let cache_layer = cache_layer_for_call(name, input);
    let (workspace_id, project_id) = request_scope(input);
    Some(AccelerationObservationRequest {
        tool,
        action,
        cache_layer,
        workspace_id,
        project_id,
    })
}

fn resolved_observation_scope(
    explicit_workspace_id: Option<Uuid>,
    explicit_project_id: Option<Uuid>,
    session_workspace_id: Option<Uuid>,
    session_project_id: Option<Uuid>,
) -> (Option<Uuid>, Option<Uuid>) {
    let workspace_id = explicit_workspace_id.or(session_workspace_id);
    let project_id = explicit_project_id.or_else(|| {
        if explicit_workspace_id.is_some() && explicit_workspace_id != session_workspace_id {
            None
        } else {
            session_project_id
        }
    });
    (workspace_id, project_id)
}

fn outcome_is_degraded(outcome: std::result::Result<&ToolResult, &Error>) -> bool {
    match outcome {
        Err(_) => true,
        Ok(result) => {
            result.is_error
                || result
                    .structured_content
                    .as_ref()
                    .and_then(|value| value.get("degraded"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        }
    }
}

#[derive(Clone, Copy)]
struct DiscoveryHints {
    aliases: &'static [&'static str],
    tags: &'static [&'static str],
    when_to_use: &'static str,
    avoid_when: &'static str,
    examples: &'static [&'static str],
    latency_class: &'static str,
    parallel_safe: bool,
    batch_safe: bool,
}

/// Tool registry managing all registered tools.
pub struct ToolRegistry {
    tools: HashMap<String, RegisteredTool>,
    /// Operations registry for router mode (tools accessed via meta-tools)
    operations: HashMap<String, RegisteredTool>,
    toolsets: ToolsetConfig,
    enabled_bundles: HashSet<String>,
    progressive_mode: bool,
    router_mode: bool,
    consolidated_mode: bool,
    tool_surface_profile: RwLock<ToolSurfaceProfile>,
    /// The surface profile this registry was constructed with. `initialize`
    /// resets the live `tool_surface_profile` back to this when a request
    /// carries no explicit/auto-detected profile, so a prior client's
    /// auto-detected narrowing can never persist into the next client on a
    /// shared (multi-tenant) process. Immutable after construction.
    default_tool_surface_profile: ToolSurfaceProfile,
    /// Legacy provider compatibility layer. Public builds keep this as a no-op;
    /// current hosted products use `acceleration_layer` below.
    atlas_layer: AtlasLayer,
    /// MongoDB-free acceleration layer. This is separate from the
    /// Atlas compatibility surface while call sites migrate
    /// provider-by-provider.
    acceleration_layer: AccelerationLayer,
    session: Option<Arc<SessionManager>>,
    /// Local stdio client used only for detached, best-effort activation
    /// telemetry. Remote HTTP gateways intentionally leave this unset because
    /// their process installation is not the end user's editor installation.
    activation_client: Option<ContextStreamClient>,
    /// Asks the API who the current caller is (with the caller's own
    /// credentials), so telemetry names the person who made a call.
    caller_client: Option<ContextStreamClient>,
}

fn drop_control_characters_in_value(value: &mut Value) {
    let unwanted = |c: char| c.is_control() && c != '\n' && c != '\t';
    match value {
        Value::String(text) if text.contains(unwanted) => {
            text.retain(|c| !unwanted(c));
        }
        Value::Array(items) => {
            for item in items {
                drop_control_characters_in_value(item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                drop_control_characters_in_value(item);
            }
        }
        _ => {}
    }
}

/// Answers carry stored text as stored, and terminal control bytes in it
/// (ESC, BEL, a bare carriage return) must not reach a client (#419). Line
/// breaks and tabs stay.
pub(crate) fn drop_control_characters(mut result: ToolResult) -> ToolResult {
    let unwanted = |c: char| c.is_control() && c != '\n' && c != '\t';
    for item in &mut result.content {
        if let mcp_types::tool::ContentItem::Text { text } = item {
            if text.contains(unwanted) {
                text.retain(|c| !unwanted(c));
            }
        }
    }
    if let Some(structured) = &mut result.structured_content {
        drop_control_characters_in_value(structured);
    }
    result
}

/// The last step of every call: the answer without control characters, in the
/// form its reader reads ([`crate::text_answers`]).
fn answer_for_its_reader(asked: &crate::text_answers::Call, result: ToolResult) -> ToolResult {
    crate::text_answers::for_its_reader(
        asked,
        drop_control_characters(result),
        &crate::wire_tokens::current_wire_response_context(),
    )
}

impl ToolRegistry {
    /// Create a new tool registry.
    pub fn new(config: &Config) -> Self {
        Self {
            tools: HashMap::new(),
            operations: HashMap::new(),
            toolsets: ToolsetConfig::new(config.toolset),
            enabled_bundles: HashSet::new(),
            progressive_mode: config.progressive_mode,
            router_mode: config.router_mode,
            consolidated_mode: config.consolidated_mode,
            tool_surface_profile: RwLock::new(config.tool_surface_profile),
            default_tool_surface_profile: config.tool_surface_profile,
            atlas_layer: noop_layer(),
            acceleration_layer: noop_acceleration_layer(),
            session: None,
            activation_client: None,
            caller_client: None,
        }
    }

    /// Attach the session manager so runtime tool calls can surface plan-aware
    /// upgrade nudges before sending clearly unavailable premium work to the API.
    pub fn set_session_manager(&mut self, session: Arc<SessionManager>) {
        self.session = Some(session);
    }

    pub fn set_activation_client(&mut self, client: ContextStreamClient) {
        self.activation_client = Some(client);
    }

    /// The client telemetry uses to name the person who made a call
    /// (`caller_access::caller_user_id`).
    pub fn set_caller_client(&mut self, client: ContextStreamClient) {
        self.caller_client = Some(client);
    }

    /// Replace the legacy compatibility layer. Public builds install a no-op.
    pub fn set_atlas_layer(&mut self, layer: AtlasLayer) {
        self.atlas_layer = layer;
    }

    /// Borrow the legacy compatibility layer.
    pub fn atlas_layer(&self) -> &AtlasLayer {
        &self.atlas_layer
    }

    /// Replace the acceleration layer. Called once at startup by
    /// `mcp-server`; defaults to no-op for local stdio builds.
    pub fn set_acceleration_layer(&mut self, layer: AccelerationLayer) {
        self.acceleration_layer = layer;
    }

    /// Borrow the active MongoDB-free acceleration layer.
    pub fn acceleration_layer(&self) -> &AccelerationLayer {
        &self.acceleration_layer
    }

    /// Register a tool.
    ///
    /// The advertised input schema is rewritten into the provider-portable
    /// subset here, once, so every surface (direct tools, router operations,
    /// `tool_search` results) exposes the same schema to every model.
    pub fn register(&mut self, name: &str, handler: Arc<dyn ToolHandler>) {
        let metadata = handler.metadata().clone();
        let input_schema = crate::portable_schema::portable_input_schema(&handler.input_schema());
        let operation_metadata = metadata.clone();
        let operation_input_schema = input_schema.clone();
        let operation_handler = handler.clone();

        // The coach tools belong to their own surface (`/coach`): always
        // registered, never filtered by toolset, bundle, router or
        // consolidated mode, never an operation, and visible only when the
        // surface profile is `Coach`.
        // `studio` is registered the same way: the ContextStudio surface (`/studio`)
        // serves it whatever the toolset; elsewhere it is listed per caller.
        // So are the read-only twins (`domains::read_only`) and the tool of
        // irreversible actions (`domains::destructive`): direct tools only,
        // never in an operations catalog.
        if self.default_tool_surface_profile == ToolSurfaceProfile::ReviewCredential {
            if name == "capsule" {
                self.tools.insert(
                    name.to_string(),
                    RegisteredTool {
                        metadata,
                        handler,
                        input_schema,
                    },
                );
            }
            return;
        }

        if crate::domains::coach::is_coach_tool(name)
            || name == crate::domains::studio::TOOL_NAME
            || crate::domains::read_only::is_read_only_twin(name)
            || name == crate::domains::destructive::DELETE_TOOL
        {
            // `studio` gave its contact erase to `delete`, so it is listed
            // like the other tools that did (#330).
            let mut metadata = metadata;
            let mut input_schema = input_schema;
            crate::domains::destructive::split_listing(
                name,
                &mut input_schema,
                &mut metadata.annotations,
            );
            self.tools.insert(
                name.to_string(),
                RegisteredTool {
                    metadata,
                    handler,
                    input_schema,
                },
            );
            return;
        }

        // Check toolset filtering
        if !self.toolsets.is_allowed(name) {
            return;
        }

        // Check progressive mode
        if self.progressive_mode && !self.is_in_enabled_bundle(name) {
            // Store for later enabling
            return;
        }

        // Check router mode - store non-direct tools in operations registry
        if self.router_mode && !is_router_direct_tool(name) {
            self.operations.insert(
                name.to_string(),
                RegisteredTool {
                    metadata: metadata.clone(),
                    handler: handler.clone(),
                    input_schema: input_schema.clone(),
                },
            );
            return;
        }

        // Check consolidated mode
        if self.consolidated_mode && !is_consolidated_tool(name) {
            return;
        }

        // A listed tool whose irreversible actions moved to `delete` lists
        // only its other actions and is not destructive (#330). Operation
        // catalogs keep every action: `execute_operation` is destructive.
        let mut metadata = metadata;
        let mut input_schema = input_schema;
        crate::domains::destructive::split_listing(
            name,
            &mut input_schema,
            &mut metadata.annotations,
        );

        self.tools.insert(
            name.to_string(),
            RegisteredTool {
                metadata,
                handler,
                input_schema,
            },
        );

        if !is_openai_agentic_core_tool(name) {
            self.operations.insert(
                name.to_string(),
                RegisteredTool {
                    metadata: operation_metadata,
                    handler: operation_handler,
                    input_schema: operation_input_schema,
                },
            );
        }
    }

    /// Register `alias` as a back-compat name of the tool registered as `canonical`, on exactly
    /// the surfaces where `canonical` is (direct tools, router operations). The alias keeps the
    /// canonical metadata, so every listing leaves it out ([`Self::list`],
    /// [`Self::list_operations`], [`Self::search_catalog`]) while calls by the alias still work.
    /// Nothing is registered when `canonical` is not.
    pub fn register_alias(&mut self, alias: &str, canonical: &str) {
        let copy = |tool: &RegisteredTool| RegisteredTool {
            metadata: tool.metadata.clone(),
            handler: tool.handler.clone(),
            input_schema: tool.input_schema.clone(),
        };
        if let Some(tool) = self.tools.get(canonical).map(copy) {
            self.tools.insert(alias.to_string(), tool);
        }
        if let Some(tool) = self.operations.get(canonical).map(copy) {
            self.operations.insert(alias.to_string(), tool);
        }
    }

    /// Get a tool by name.
    pub fn get(&self, name: &str) -> Option<&RegisteredTool> {
        if self.is_tool_visible(name) {
            self.tools.get(name)
        } else {
            None
        }
    }

    /// Whether `name` is a tool, an operation or a router tool of this
    /// server, on any surface. A name a caller sent is its own text until
    /// this says so.
    pub fn is_known_name(&self, name: &str) -> bool {
        matches!(
            name,
            "operations" | "execute_operation" | "batch_operations" | "tool_search"
        ) || self.tools.contains_key(name)
            || self.operations.contains_key(name)
    }

    /// Get a direct tool registered in this registry regardless of surface
    /// visibility filtering (used to wire read-only twins like `graph_read`
    /// on compact profiles where the mutating parent tool stays behind
    /// `tool_search`, while still skipping non-direct tools in router mode).
    pub(crate) fn get_registered(&self, name: &str) -> Option<&RegisteredTool> {
        self.tools.get(name)
    }

    /// List all registered tools.
    ///
    /// Back-compat aliases — registry keys that differ from the tool's
    /// canonical `metadata.name` (e.g. `atlas_chart` → `chart`,
    /// `atlas_job` → `async_job`) — are filtered out. Otherwise
    /// `tools/list` would surface the same canonical name multiple times,
    /// which strict MCP clients (Windsurf) treat as a fatal
    /// duplicate-tool registration error. Aliases stay callable via
    /// [`Self::get`] and [`Self::execute`].
    ///
    /// Tools listed per caller ([`is_listed_per_caller`]) are left out too:
    /// the transport adds them for a caller they apply to. They stay callable.
    pub fn list(&self) -> Vec<&RegisteredTool> {
        self.tools
            .iter()
            .filter(|(name, tool)| {
                self.is_tool_visible(name)
                    && name.as_str() == tool.metadata.name.as_str()
                    && !is_listed_per_caller(name)
            })
            .map(|(_, tool)| tool)
            .collect()
    }

    /// [`Self::list`] by name, as `help` describes it.
    fn listed_tools(&self) -> Vec<ListedTool> {
        let mut tools: Vec<ListedTool> = self
            .list()
            .into_iter()
            .map(|tool| ListedTool {
                name: tool.metadata.name.clone(),
                category: tool.metadata.category.as_str(),
                description: tool.metadata.description.clone(),
            })
            .collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }

    /// List tool names. Like [`Self::list`], back-compat aliases and tools
    /// listed per caller are filtered out so each canonical name appears
    /// exactly once.
    pub fn names(&self) -> Vec<&str> {
        self.tools
            .iter()
            .filter(|(name, tool)| {
                self.is_tool_visible(name)
                    && name.as_str() == tool.metadata.name.as_str()
                    && !is_listed_per_caller(name)
            })
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Execute a tool by name.
    pub async fn execute(&self, name: &str, mut input: Value) -> Result<ToolResult> {
        let review_cred_only = self.is_review_credential_only();
        if review_cred_only && name != "capsule" {
            return Err(Error::Tool(
                "This connection holds only a review credential and is limited to `capsule` actions `open` and `review_answer`."
                    .to_string(),
            ));
        }
        if !self.is_tool_visible(name) {
            return Err(Error::Tool(format!("Unknown tool: {}", name)));
        }
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| Error::Tool(format!("Unknown tool: {}", name)))?;
        // Where only the person's own go-ahead counts, nothing that cannot be undone runs on the
        // agent's word, under any name (crate::go_ahead::refusal).
        if let Some(refusal) =
            crate::go_ahead::refusal(name, tool.metadata.annotations.destructive, &input)
        {
            return Ok(ToolResult::error(refusal));
        }
        // An irreversible action runs only through `delete`, whose listing
        // says it destroys; its old tool says it does not (#330, #334).
        if let Some(refusal) = crate::domains::destructive::moved_refusal(name, &input) {
            return Err(Error::Validation(refusal));
        }

        if !review_cred_only {
            if let Some(result) = self.plan_restriction_for_tool(&tool.metadata).await {
                return Ok(result);
            }
        }
        let mismatches = normalize_input_shape(name, &tool.input_schema, &mut input);
        let absent = crate::input_shape::absent_required(&tool.input_schema, &input);
        refuse_negative_counts(name, &input)?;
        refuse_mistyped_arguments(name, &tool.input_schema, &input)?;
        ignore_placeholder_scope_ids(name, &mut input);
        let undeclared = crate::input_shape::undeclared_arguments(&tool.input_schema, &input);
        let asked = crate::text_answers::Call::of(name, &input);

        // Attribute downstream server-side compliance events to the agent's
        // model: resolve it from the file-backed session model cache (warmed by
        // the hook layer) using the session id the tool carries, then scope it
        // so `ContextStreamClient` forwards `X-ContextStream-Model`.
        let model_id = if review_cred_only {
            None
        } else {
            input
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(mcp_session::session_model_cache::lookup)
        };
        let observation = if review_cred_only {
            None
        } else {
            acceleration_observation_request(name, &input).map(|request| (request, Instant::now()))
        };
        let write_timing = write_timing_start(name, &input, observation.is_some());

        // `help` describes the tools this registry lists, not a fixed catalog (#352).
        let listed = (name == "help").then(|| Arc::new(self.listed_tools()));
        let call = async move {
            match model_id {
                Some(model_id) => {
                    mcp_client::run_with_model_id(model_id, || tool.handler.execute(input)).await
                }
                None => tool.handler.execute(input).await,
            }
        };
        let outcome = match listed {
            Some(listed) => LISTED_TOOLS.scope(listed, call).await,
            None => call.await,
        };
        let outcome = explain_input_error(name, &tool.input_schema, &mismatches, &absent, outcome);
        let outcome = note_undeclared_arguments(name, &undeclared, outcome);

        if let Some((request, started)) = observation {
            self.report_acceleration_observation(request, started.elapsed(), outcome.as_ref());
        }
        record_write_timing(write_timing, outcome.as_ref());
        if !review_cred_only {
            self.report_activation_outcome(name, tool.metadata.category.as_str(), outcome.as_ref())
                .await;
        }
        outcome.map(|result| answer_for_its_reader(&asked, result))
    }

    fn report_acceleration_observation(
        &self,
        request: AccelerationObservationRequest,
        elapsed: Duration,
        outcome: std::result::Result<&ToolResult, &Error>,
    ) {
        let degraded = outcome_is_degraded(outcome);
        let outcome_label = if degraded { "degraded" } else { "ok" };
        let latency_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        let cache = cache_observation(request.cache_layer, outcome);

        metrics::histogram!(
            "mcp_tool_execution_latency_ms",
            "tool" => request.tool,
            "action" => request.action,
            "outcome" => outcome_label,
        )
        .record(latency_ms as f64);
        metrics::counter!(
            "mcp_tool_execution_total",
            "tool" => request.tool,
            "action" => request.action,
            "outcome" => outcome_label,
        )
        .increment(1);
        if let Some(cache) = cache {
            metrics::counter!(
                "mcp_tool_cache_total",
                "tool" => request.tool,
                "cache_layer" => cache.layer,
                "outcome" => if cache.hit { "hit" } else { "miss" },
            )
            .increment(1);
        }

        // Local/stdio builds use a no-op acceleration layer, so there is no
        // network or persistence cost. Remote gateways emit only the bounded
        // hot-read allowlist above, and the request is detached so telemetry
        // can never extend the caller's response latency.
        let Some(signals) = self.acceleration_layer.signals() else {
            return;
        };
        let session = self.session.clone();
        let caller_client = self.caller_client.clone();
        let explicit_workspace_id = request.workspace_id;
        let explicit_project_id = request.project_id;
        let tool = request.tool;
        let action = request.action;
        let cache_layer = cache.map(|observation| observation.layer);

        mcp_client::spawn_with_task_context(async move {
            let session_state = match session {
                Some(session) => Some(session.state().await),
                None => None,
            };
            let (workspace_id, project_id) = resolved_observation_scope(
                explicit_workspace_id,
                explicit_project_id,
                session_state.as_ref().and_then(|state| state.workspace_id),
                session_state.as_ref().and_then(|state| state.project_id),
            );
            let Some(workspace_id) = workspace_id else {
                return;
            };

            let kind = if cache.is_some() {
                AccelerationSignalKind::CacheHitMiss
            } else {
                AccelerationSignalKind::LatencySample
            };
            let mut event = AccelerationSignalEvent::with_scope(
                kind,
                workspace_id,
                project_id,
                serde_json::json!({
                    "source": "mcp_tool_registry",
                    "provider": "mcp_gateway",
                    "cache_layer": cache_layer,
                }),
            );
            event.tool = Some(tool.to_string());
            event.action = Some(action.to_string());
            event.cache_hit = cache.map(|observation| observation.hit);
            event.provider = Some("mcp_gateway".to_string());
            event.latency_ms = Some(latency_ms);
            event.degraded = Some(degraded);
            if let Some(client) = caller_client.as_ref() {
                event.actor_user_id = crate::domains::caller_access::caller_user_id(client).await;
            }

            if let Err(error) = signals.emit(event).await {
                tracing::debug!(%error, "MCP acceleration observation skipped");
            }
        });
    }

    async fn report_activation_outcome(
        &self,
        name: &str,
        category: &str,
        outcome: std::result::Result<&ToolResult, &Error>,
    ) {
        let (Some(client), Some(session)) = (&self.activation_client, &self.session) else {
            return;
        };
        let state = session.state().await;
        match outcome {
            Ok(result) if !result.is_error && !tool_result_is_access_gate(result) => {
                client.spawn_first_mcp_action(
                    state.workspace_id,
                    state.project_id,
                    state.session_id.clone(),
                    name,
                    category,
                );
            }
            // The event is `mcp_connection_failed`: a tool refusing the
            // caller's input is not one (#291).
            Err(error) if error.is_connection_failure() => client.spawn_activation_failure(
                state.workspace_id,
                state.project_id,
                state.session_id.clone(),
                "tool_execution",
                error,
            ),
            _ => {}
        }
    }

    async fn plan_restriction_for_tool(&self, metadata: &ToolMetadata) -> Option<ToolResult> {
        let required = metadata
            .required_tier
            .as_deref()
            .or_else(|| metadata.is_pro.then_some("pro"))?;
        let session = self.session.as_ref()?;
        let state = session.state().await;
        let current_plan = state
            .account_context
            .as_ref()
            .and_then(|ctx| ctx.effective_plan.as_deref())?;

        if plan_allows(current_plan, required) {
            return None;
        }

        Some(ToolResult::plan_restricted(
            metadata.title.clone(),
            Some(current_plan),
            required,
            false,
        ))
    }

    /// Enable a bundle of tools (progressive mode).
    pub fn enable_bundle(&mut self, bundle: &str) {
        self.enabled_bundles.insert(bundle.to_string());
    }

    /// Check if a tool is in an enabled bundle.
    fn is_in_enabled_bundle(&self, name: &str) -> bool {
        // Core bundle is always enabled
        if CORE_BUNDLE.contains(&name) {
            return true;
        }

        for bundle in &self.enabled_bundles {
            if let Some(tools) = TOOL_BUNDLES.get(bundle.as_str()) {
                if tools.contains(&name) {
                    return true;
                }
            }
        }

        false
    }

    /// Get tool count.
    pub fn len(&self) -> usize {
        self.list().len()
    }

    /// Check if empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Get enabled bundles.
    pub fn enabled_bundles(&self) -> Vec<String> {
        self.enabled_bundles.iter().cloned().collect()
    }

    /// List available bundles.
    pub fn available_bundles() -> Vec<(&'static str, &'static [&'static str])> {
        TOOL_BUNDLES
            .entries()
            .map(|(name, tools)| (*name, *tools))
            .collect()
    }

    /// Check if in progressive mode.
    pub fn is_progressive_mode(&self) -> bool {
        self.progressive_mode
    }

    /// Check if in router mode.
    pub fn is_router_mode(&self) -> bool {
        self.router_mode
    }

    /// Check if in consolidated mode.
    pub fn is_consolidated_mode(&self) -> bool {
        self.consolidated_mode
    }

    /// Get the active tool surface profile: the current request's profile when
    /// the HTTP transport set one (see `mcp_client::run_with_tool_surface_profile`),
    /// otherwise this registry's own.
    pub fn tool_surface_profile(&self) -> ToolSurfaceProfile {
        if let Some(profile) = mcp_client::get_task_tool_surface_profile() {
            return profile;
        }
        *self
            .tool_surface_profile
            .read()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// Update the active tool surface profile.
    pub fn set_tool_surface_profile(&self, profile: ToolSurfaceProfile) {
        let mut guard = self
            .tool_surface_profile
            .write()
            .unwrap_or_else(|err| err.into_inner());
        *guard = profile;
    }

    /// The surface profile this registry was constructed with (its baseline).
    pub fn default_tool_surface_profile(&self) -> ToolSurfaceProfile {
        self.default_tool_surface_profile
    }

    /// Apply a per-`initialize` surface decision deterministically.
    ///
    /// `detected` is whatever a single `initialize` request resolved to
    /// (explicit param/header or client-identity auto-detection). When it is
    /// `Some`, that profile is applied; when it is `None`, the registry falls
    /// back to its construction-time default instead of leaving whatever a
    /// previous client set in place. Used by stdio, which serves one client
    /// per process; the hosted HTTP transport never changes the shared
    /// registry and scopes each request's profile as a task-local instead.
    pub fn apply_initialize_surface_profile(&self, detected: Option<ToolSurfaceProfile>) {
        // A server configured as review-credential-only or coach-only stays locked.
        if self.default_tool_surface_profile == ToolSurfaceProfile::ReviewCredential {
            self.set_tool_surface_profile(ToolSurfaceProfile::ReviewCredential);
            return;
        }
        if self.default_tool_surface_profile == ToolSurfaceProfile::Coach {
            self.set_tool_surface_profile(ToolSurfaceProfile::Coach);
            return;
        }
        self.set_tool_surface_profile(detected.unwrap_or(self.default_tool_surface_profile));
    }

    /// Whether this connection/request is isolated to `X-Capsule-Credential`-only
    /// review capsule operations (`capsule` actions `open` and `review_answer`).
    pub fn is_review_credential_only(&self) -> bool {
        self.tool_surface_profile() == ToolSurfaceProfile::ReviewCredential
            || mcp_client::get_task_auth_override()
                .is_some_and(|auth| auth.is_review_credential_only())
    }

    /// Whether the current surface profile is the Agent Coach Kit surface.
    pub fn is_coach_surface(&self) -> bool {
        self.tool_surface_profile() == ToolSurfaceProfile::Coach
    }

    /// Whether the current surface profile is the ContextStudio surface.
    pub fn is_studio_surface(&self) -> bool {
        self.tool_surface_profile() == ToolSurfaceProfile::Studio
    }

    /// Whether the current surface profile is OpenAI agentic mode.
    pub fn is_openai_agentic_surface(&self) -> bool {
        self.tool_surface_profile() == ToolSurfaceProfile::OpenaiAgentic
    }

    /// Whether discovery meta-tools should be exposed.
    pub fn should_expose_discovery_tools(&self) -> bool {
        !self.is_review_credential_only() && (self.router_mode || self.is_openai_agentic_surface())
    }

    // =========================================================================
    // Router Mode Operations
    // =========================================================================

    /// List all operations (router mode). Back-compat aliases (keys that differ from the
    /// operation's `metadata.name`) are left out, so each operation is listed once; they stay
    /// callable through [`Self::get_operation`].
    pub fn list_operations(&self) -> Vec<&RegisteredTool> {
        if self.is_review_credential_only() {
            return Vec::new();
        }
        self.operations
            .iter()
            .filter(|(name, tool)| !self.is_operation_alias(name, tool))
            .map(|(_, tool)| tool)
            .collect()
    }

    /// Get operation names (router mode), back-compat aliases left out.
    pub fn operation_names(&self) -> Vec<&str> {
        if self.is_review_credential_only() {
            return Vec::new();
        }
        self.operations
            .iter()
            .filter(|(name, tool)| !self.is_operation_alias(name, tool))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// An operation registered under a back-compat name whose canonical name is registered too.
    fn is_operation_alias(&self, name: &str, tool: &RegisteredTool) -> bool {
        name != tool.metadata.name.as_str() && self.operations.contains_key(&tool.metadata.name)
    }

    /// Get an operation by name (router mode).
    pub fn get_operation(&self, name: &str) -> Option<&RegisteredTool> {
        if self.is_review_credential_only() {
            return None;
        }
        self.operations.get(name)
    }

    /// Execute an operation by name (router mode).
    pub async fn execute_operation(&self, name: &str, mut input: Value) -> Result<ToolResult> {
        if self.is_review_credential_only() {
            return Err(Error::Tool(
                "This connection holds only a review credential and cannot execute catalog operations."
                    .to_string(),
            ));
        }
        let operation = self
            .operations
            .get(name)
            .ok_or_else(|| Error::Tool(format!("Unknown operation: {}", name)))?;
        // The operations catalog keeps every action, the irreversible ones included: held here
        // as in `execute` (crate::go_ahead::refusal).
        if let Some(refusal) =
            crate::go_ahead::refusal(name, operation.metadata.annotations.destructive, &input)
        {
            return Ok(ToolResult::error(refusal));
        }

        if let Some(result) = self.plan_restriction_for_tool(&operation.metadata).await {
            return Ok(result);
        }
        let mismatches = normalize_input_shape(name, &operation.input_schema, &mut input);
        let absent = crate::input_shape::absent_required(&operation.input_schema, &input);
        refuse_negative_counts(name, &input)?;
        refuse_mistyped_arguments(name, &operation.input_schema, &input)?;
        ignore_placeholder_scope_ids(name, &mut input);
        let undeclared = crate::input_shape::undeclared_arguments(&operation.input_schema, &input);
        let asked = crate::text_answers::Call::of(name, &input);

        let observation =
            acceleration_observation_request(name, &input).map(|request| (request, Instant::now()));
        let write_timing = write_timing_start(name, &input, observation.is_some());
        let outcome = operation.handler.execute(input).await;
        let outcome =
            explain_input_error(name, &operation.input_schema, &mismatches, &absent, outcome);
        let outcome = note_undeclared_arguments(name, &undeclared, outcome);
        if let Some((request, started)) = observation {
            self.report_acceleration_observation(request, started.elapsed(), outcome.as_ref());
        }
        record_write_timing(write_timing, outcome.as_ref());
        self.report_activation_outcome(
            name,
            operation.metadata.category.as_str(),
            outcome.as_ref(),
        )
        .await;
        outcome.map(|result| answer_for_its_reader(&asked, result))
    }

    /// Get operation count (router mode).
    pub fn operation_count(&self) -> usize {
        if self.is_review_credential_only() {
            return 0;
        }
        self.operations.len()
    }

    /// Search visible tools and hidden operations for discovery.
    pub fn search_catalog(&self, query: &str, category: Option<&str>, limit: usize) -> Vec<Value> {
        if self.is_review_credential_only() {
            return Vec::new();
        }
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return Vec::new();
        }

        let limit = limit.max(1).min(20);
        let mut candidates: Vec<(i64, Value)> = Vec::new();

        for (name, tool) in &self.tools {
            let direct = self.is_tool_visible(name);
            // Coach tools are found only where they are visible.
            if !direct && crate::domains::coach::is_coach_tool(name) {
                continue;
            }
            if let Some(value) = self.search_candidate(name, tool, category, direct, &query) {
                candidates.push(value);
            }
        }

        for (name, tool) in &self.operations {
            if self.tools.contains_key(name) {
                continue;
            }
            if let Some(value) = self.search_candidate(name, tool, category, false, &query) {
                candidates.push(value);
            }
        }

        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                let a_name = a.1.get("name").and_then(|v| v.as_str()).unwrap_or_default();
                let b_name = b.1.get("name").and_then(|v| v.as_str()).unwrap_or_default();
                a_name.cmp(b_name)
            })
        });
        // A back-compat alias answers with its canonical metadata: keep the best-scoring
        // entry of each name, so a tool is never offered twice.
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|(_, value)| {
            seen.insert(
                value
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            )
        });
        candidates
            .into_iter()
            .take(limit)
            .map(|(_, value)| value)
            .collect()
    }

    fn search_candidate(
        &self,
        name: &str,
        tool: &RegisteredTool,
        category: Option<&str>,
        direct: bool,
        query: &str,
    ) -> Option<(i64, Value)> {
        if let Some(cat) = category {
            if !tool.metadata.category.as_str().eq_ignore_ascii_case(cat) {
                return None;
            }
        }

        let name_l = name.to_ascii_lowercase();
        let title_l = tool.metadata.title.to_ascii_lowercase();
        let desc_l = tool.metadata.description.to_ascii_lowercase();
        let hints = discovery_hints(name, &tool.metadata);
        let mut score = 0_i64;

        if name_l == query {
            score += 120;
        }
        if title_l == query {
            score += 100;
        }
        if name_l.contains(query) {
            score += 70;
        }
        if title_l.contains(query) {
            score += 50;
        }
        if desc_l.contains(query) {
            score += 25;
        }
        if hints
            .aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(query))
        {
            score += 80;
        }
        if hints.tags.iter().any(|tag| tag.eq_ignore_ascii_case(query)) {
            score += 45;
        }

        for token in query.split_whitespace() {
            if token.is_empty() {
                continue;
            }
            if name_l.split('_').any(|part| part == token) {
                score += 18;
            } else if name_l.contains(token) {
                score += 10;
            }
            if title_l.contains(token) {
                score += 8;
            }
            if desc_l.contains(token) {
                score += 4;
            }
            if hints
                .aliases
                .iter()
                .any(|alias| alias.to_ascii_lowercase().contains(token))
            {
                score += 14;
            }
            if hints
                .tags
                .iter()
                .any(|tag| tag.to_ascii_lowercase().contains(token))
            {
                score += 10;
            }
            if hints.when_to_use.to_ascii_lowercase().contains(token) {
                score += 6;
            }
            if hints
                .examples
                .iter()
                .any(|example| example.to_ascii_lowercase().contains(token))
            {
                score += 6;
            }
        }

        if score <= 0 {
            return None;
        }

        Some((
            score,
            serde_json::json!({
                "name": tool.metadata.name,
                "title": tool.metadata.title,
                "description": tool.metadata.description,
                "category": tool.metadata.category.as_str(),
                "call_mode": if direct { "direct" } else { "execute_operation" },
                "aliases": hints.aliases,
                "tags": hints.tags,
                "when_to_use": hints.when_to_use,
                "avoid_when": hints.avoid_when,
                "examples": hints.examples,
                "latency_class": hints.latency_class,
                "parallel_safe": hints.parallel_safe,
                "batch_safe": hints.batch_safe,
                "annotations": {
                    "read_only": tool.metadata.annotations.read_only,
                    "destructive": tool.metadata.annotations.destructive,
                    "requires_confirmation": tool.metadata.annotations.requires_confirmation,
                    "idempotent": tool.metadata.annotations.idempotent,
                    "long_running": tool.metadata.annotations.long_running
                },
                "inputSchema": tool.input_schema,
                "score": score
            }),
        ))
    }

    /// Save bundle state to file.
    pub fn save_bundle_state(&self) -> std::result::Result<(), std::io::Error> {
        let state_path = bundle_state_path();
        if let Some(parent) = state_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let state = BundleState {
            enabled_bundles: self.enabled_bundles.iter().cloned().collect(),
        };
        let content = serde_json::to_string_pretty(&state).map_err(std::io::Error::other)?;
        std::fs::write(&state_path, content)
    }

    /// Load bundle state from file.
    pub fn load_bundle_state(&mut self) -> std::result::Result<(), std::io::Error> {
        let state_path = bundle_state_path();
        if !state_path.exists() {
            return Ok(());
        }
        let content = std::fs::read_to_string(&state_path)?;
        let state: BundleState = serde_json::from_str(&content).map_err(std::io::Error::other)?;
        for bundle in state.enabled_bundles {
            self.enabled_bundles.insert(bundle);
        }
        Ok(())
    }

    fn is_tool_visible(&self, name: &str) -> bool {
        if !self.tools.contains_key(name) {
            return false;
        }
        if self.is_review_credential_only() {
            return name == "capsule";
        }
        let coach = crate::domains::coach::is_coach_tool(name);
        let studio = name == crate::domains::studio::TOOL_NAME;
        match self.tool_surface_profile() {
            ToolSurfaceProfile::Default => !coach,
            ToolSurfaceProfile::OpenaiAgentic => !coach && is_openai_agentic_core_tool(name),
            ToolSurfaceProfile::Coach => coach,
            ToolSurfaceProfile::Studio => studio,
            ToolSurfaceProfile::ReviewCredential => name == "capsule",
        }
    }
}

#[cfg(test)]
mod acceleration_observation_tests {
    use super::{
        acceleration_observation_action, acceleration_observation_request, cache_observation,
        request_scope, resolved_observation_scope, tool_call_action_label,
        write_observation_labels, AccelerationObservationRequest, CacheObservation, ToolRegistry,
    };
    use async_trait::async_trait;
    use mcp_types::{
        acceleration_layer::{
            AccelerationSignalError, AccelerationSignalEvent, McpAccelerationLayer, SignalProvider,
        },
        tool::ToolResult,
        Config, Error,
    };
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    struct RecordingSignalProvider {
        sender: mpsc::UnboundedSender<AccelerationSignalEvent>,
    }

    #[async_trait]
    impl SignalProvider for RecordingSignalProvider {
        async fn emit(
            &self,
            event: AccelerationSignalEvent,
        ) -> Result<(), AccelerationSignalError> {
            self.sender
                .send(event)
                .map_err(|error| AccelerationSignalError::Unavailable(error.to_string()))
        }
    }

    struct RecordingAccelerationLayer {
        provider: Arc<dyn SignalProvider>,
    }

    impl McpAccelerationLayer for RecordingAccelerationLayer {
        fn is_enabled(&self) -> bool {
            true
        }

        fn has_connection(&self) -> bool {
            true
        }

        fn signals(&self) -> Option<Arc<dyn SignalProvider>> {
            Some(self.provider.clone())
        }
    }

    #[test]
    fn entity_reads_are_labelled_by_action_and_kind() {
        // #490: every entity list and get was labelled `other`.
        let label = |input: serde_json::Value| tool_call_action_label("entity", &input);
        assert_eq!(
            label(serde_json::json!({"action": "list", "kind": "ticket"})),
            "list:ticket"
        );
        assert_eq!(
            label(serde_json::json!({"action": " get ", "kind": " handoff"})),
            "get:handoff"
        );
        assert_eq!(
            label(serde_json::json!({"action": "get", "kind": "made-up"})),
            "get:other"
        );
        assert_eq!(
            label(serde_json::json!({"action": "create", "kind": "ticket"})),
            "create:ticket"
        );
        assert_eq!(
            label(serde_json::json!({"action": "search", "kind": "ticket"})),
            "other"
        );
    }

    #[test]
    fn action_labels_are_allowlisted_and_mutations_are_not_observed() {
        assert_eq!(
            acceleration_observation_action("search", &json!({"mode": "guided"})),
            Some("guided")
        );
        assert_eq!(
            acceleration_observation_action("search", &json!({"mode": "attacker-label"})),
            Some("auto")
        );
        assert_eq!(
            acceleration_observation_action("memory", &json!({"action": "list_tasks"})),
            Some("list_tasks")
        );
        assert_eq!(
            acceleration_observation_action("memory", &json!({"action": "list_transcripts"})),
            Some("list_transcripts")
        );
        assert_eq!(
            acceleration_observation_action("memory", &json!({"action": "list_nodes"})),
            Some("list_nodes")
        );
        assert_eq!(
            acceleration_observation_action("memory", &json!({"action": "list_diagrams"})),
            Some("list_diagrams")
        );
        assert_eq!(
            acceleration_observation_action("memory", &json!({"action": "create_task"})),
            None
        );
        assert_eq!(
            acceleration_observation_action("project", &json!({"action": "index"})),
            None
        );
        // The retired relevance ranking-learning consent no longer bypasses the
        // rendered result cache: a legacy call is an ordinary search.
        assert_eq!(
            acceleration_observation_request(
                "search",
                &json!({"code_rerank_learning_opt_in": true})
            )
            .and_then(|request| request.cache_layer),
            Some("mcp_search_result_cache")
        );
    }

    #[test]
    fn write_actions_get_bounded_timing_labels() {
        assert_eq!(
            write_observation_labels("memory", &json!({"action": "create_task"})),
            Some(("memory", "create_task"))
        );
        assert_eq!(
            write_observation_labels(
                "session",
                &json!({"action": "capture", "event_type": "decision"})
            ),
            Some(("session", "capture:decision"))
        );
        assert_eq!(
            write_observation_labels(
                "session",
                &json!({"action": "capture", "event_type": "attacker-label"})
            ),
            Some(("session", "capture:other"))
        );
        assert_eq!(
            write_observation_labels("entity", &json!({"action": "create", "kind": "ticket"})),
            Some(("entity", "create:ticket"))
        );
        assert_eq!(
            write_observation_labels("entity", &json!({"action": "create", "kind": "zzz"})),
            Some(("entity", "create:other"))
        );
        assert_eq!(
            write_observation_labels("entity", &json!({"action": "list", "kind": "ticket"})),
            None
        );
        assert_eq!(
            write_observation_labels("capture_plan", &json!({})),
            Some(("capture_plan", "capture_plan"))
        );
        assert_eq!(
            write_observation_labels("memory", &json!({"action": "attacker-label"})),
            None
        );
        // Saved questions: writes are timed, reads are not.
        assert_eq!(
            write_observation_labels("questions", &json!({"action": "run"})),
            Some(("questions", "run"))
        );
        assert_eq!(
            write_observation_labels("questions", &json!({"action": "label", "rows": []})),
            Some(("questions", "label"))
        );
        assert_eq!(
            write_observation_labels("questions", &json!({"action": "label"})),
            None
        );
        assert_eq!(
            write_observation_labels("questions", &json!({"action": "results"})),
            None
        );
        assert_eq!(
            write_observation_labels("questions", &json!({"action": "take_check"})),
            Some(("questions", "take_check"))
        );
        assert_eq!(
            write_observation_labels("questions", &json!({"action": "choose", "title": "Ship"})),
            Some(("questions", "choose"))
        );
        for read in [
            "watch",
            "checks",
            "suggestions",
            "ranking",
            "rankings",
            "choose",
        ] {
            assert_eq!(
                write_observation_labels("questions", &json!({"action": read})),
                None,
                "{read}"
            );
        }
        // Reads keep their hot-read label; unknown calls fold to `other`.
        assert_eq!(
            tool_call_action_label("search", &json!({"mode": "keyword"})),
            "keyword"
        );
        assert_eq!(
            tool_call_action_label("memory", &json!({"action": "create_doc"})),
            "create_doc"
        );
        assert_eq!(
            tool_call_action_label("vcs", &json!({"action": "x"})),
            "other"
        );
        // Writes never enter the acceleration signal stream.
        assert!(
            acceleration_observation_request("memory", &json!({"action": "create_doc"})).is_none()
        );
    }

    #[test]
    fn cache_markers_report_hits_without_exposing_cache_keys() {
        let result = ToolResult::with_structured(
            "[SEARCH_CACHED] returning cached result",
            json!({"results": []}),
        );
        assert_eq!(
            cache_observation(Some("mcp_search_result_cache"), Ok(&result)),
            Some(CacheObservation {
                hit: true,
                layer: "mcp_search_result_cache",
            })
        );

        let result = ToolResult::with_structured(
            "[RECALL_CACHED] returning cached result",
            json!({"items": []}),
        );
        assert_eq!(
            cache_observation(Some("mcp_recall_result_cache"), Ok(&result)),
            Some(CacheObservation {
                hit: true,
                layer: "mcp_recall_result_cache",
            })
        );

        let code_result = ToolResult::with_structured(
            "Found source containing `[SEARCH_CACHED]`, but this is a fresh result.",
            json!({"results": []}),
        );
        assert_eq!(
            cache_observation(Some("mcp_search_result_cache"), Ok(&code_result)),
            Some(CacheObservation {
                hit: false,
                layer: "mcp_search_result_cache",
            })
        );

        let guided = ToolResult::with_structured(
            "Evidence first.\n[SEARCH_CACHED] Reused the previous identical guided result (<30s old).",
            json!({"results": []}),
        );
        assert_eq!(
            cache_observation(Some("mcp_search_result_cache"), Ok(&guided)),
            Some(CacheObservation {
                hit: true,
                layer: "mcp_search_result_cache",
            })
        );
    }

    #[test]
    fn structured_cache_provenance_wins_over_marker_inference() {
        let hit = ToolResult::with_structured(
            "cached",
            json!({
                "cache_hit": true,
                "served_from": "regional_warm_cache"
            }),
        );
        assert_eq!(
            cache_observation(None, Ok(&hit)),
            Some(CacheObservation {
                hit: true,
                layer: "regional_warm_cache",
            })
        );

        let miss = ToolResult::with_structured(
            "primary",
            json!({
                "cache_hit": false,
                "served_from": "primary_server"
            }),
        );
        assert_eq!(
            cache_observation(None, Ok(&miss)),
            Some(CacheObservation {
                hit: false,
                layer: "regional_warm_cache",
            })
        );
    }

    #[test]
    fn misses_are_counted_only_for_successful_cacheable_calls() {
        let success = ToolResult::with_structured("fresh", json!({"results": []}));
        assert_eq!(
            cache_observation(Some("mcp_memory_result_cache"), Ok(&success)),
            Some(CacheObservation {
                hit: false,
                layer: "mcp_memory_result_cache",
            })
        );
        assert_eq!(cache_observation(None, Ok(&success)), None);

        let error = Error::Tool("transport failed".to_string());
        assert_eq!(
            cache_observation(Some("mcp_search_result_cache"), Err(&error)),
            None
        );
    }

    #[test]
    fn explicit_scope_parser_accepts_only_uuid_strings() {
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        assert_eq!(
            request_scope(&json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
            })),
            (Some(workspace_id), Some(project_id))
        );
        assert_eq!(
            request_scope(&json!({
                "workspace_id": "not-a-uuid",
                "project_id": 42,
            })),
            (None, None)
        );
    }

    #[test]
    fn explicit_workspace_never_inherits_a_different_sessions_project() {
        let explicit_workspace_id = Uuid::new_v4();
        let session_workspace_id = Uuid::new_v4();
        let session_project_id = Uuid::new_v4();

        assert_eq!(
            resolved_observation_scope(
                Some(explicit_workspace_id),
                None,
                Some(session_workspace_id),
                Some(session_project_id),
            ),
            (Some(explicit_workspace_id), None)
        );
        assert_eq!(
            resolved_observation_scope(
                None,
                None,
                Some(session_workspace_id),
                Some(session_project_id),
            ),
            (Some(session_workspace_id), Some(session_project_id))
        );
    }

    #[tokio::test]
    async fn observed_hot_read_emits_detached_scoped_rollup_event() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let layer = Arc::new(RecordingAccelerationLayer {
            provider: Arc::new(RecordingSignalProvider { sender }),
        });
        let mut registry = ToolRegistry::new(&Config::default());
        registry.set_acceleration_layer(layer);

        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let request = AccelerationObservationRequest {
            tool: "search",
            action: "hybrid",
            cache_layer: Some("mcp_search_result_cache"),
            workspace_id: Some(workspace_id),
            project_id: Some(project_id),
        };
        let result = ToolResult::with_structured(
            "[SEARCH_CACHED] returning cached result",
            json!({"results": []}),
        );

        registry.report_acceleration_observation(request, Duration::from_millis(17), Ok(&result));

        // The detached task sends its event as soon as the runtime runs it;
        // the bound only catches one that never sends, and a busy host takes
        // far less.
        let event = tokio::time::timeout(Duration::from_secs(60), receiver.recv())
            .await
            .expect("detached telemetry should complete")
            .expect("recording provider should receive an event");
        assert_eq!(event.workspace_id, Some(workspace_id));
        assert_eq!(event.project_id, Some(project_id));
        assert_eq!(event.tool.as_deref(), Some("search"));
        assert_eq!(event.action.as_deref(), Some("hybrid"));
        assert_eq!(event.cache_hit, Some(true));
        assert_eq!(event.latency_ms, Some(17));
        assert_eq!(event.provider.as_deref(), Some("mcp_gateway"));
        assert_eq!(event.metadata["source"], "mcp_tool_registry");
        assert_eq!(event.metadata["cache_layer"], "mcp_search_result_cache");
    }
}

#[cfg(test)]
mod activation_tests {
    use super::tool_result_is_access_gate;
    use mcp_types::tool::ToolResult;

    #[test]
    fn access_gate_detection_excludes_false_successes() {
        assert!(tool_result_is_access_gate(&ToolResult::text(
            "[SETUP_REQUIRED] Run setup first"
        )));
        assert!(tool_result_is_access_gate(&ToolResult::text(
            "Authentication required before this action"
        )));
        assert!(tool_result_is_access_gate(&ToolResult::text(
            "Session initialized without a resolved workspace_id.\n\
             No usable workspace_id was returned."
        )));
        assert!(!tool_result_is_access_gate(&ToolResult::text(
            "Found 12 relevant code results"
        )));
    }
}

fn plan_rank(plan: &str) -> i32 {
    match plan.to_ascii_lowercase().as_str() {
        "free" => 0,
        "starter" => 1,
        "pro" | "lite" => 2,
        "elite" | "full" | "semantic" => 3,
        "team" => 4,
        "enterprise" => 5,
        _ => -1,
    }
}

fn plan_allows(current_plan: &str, required_tier: &str) -> bool {
    plan_rank(current_plan) >= plan_rank(required_tier)
}

/// Bundle state for persistence.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BundleState {
    enabled_bundles: Vec<String>,
}

/// Get the path for bundle state file.
fn bundle_state_path() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        std::path::PathBuf::from(home)
            .join(".claude")
            .join("bundle_state.json")
    } else {
        std::path::PathBuf::from(".claude").join("bundle_state.json")
    }
}

/// Toolset configuration for filtering tools.
struct ToolsetConfig {
    toolset: Toolset,
    allowlist: Option<HashSet<String>>,
}

impl ToolsetConfig {
    fn new(toolset: Toolset) -> Self {
        Self {
            toolset,
            allowlist: None,
        }
    }

    fn is_allowed(&self, name: &str) -> bool {
        // Check explicit allowlist first
        if let Some(ref list) = self.allowlist {
            return list.contains(name);
        }

        // Check toolset
        match self.toolset {
            Toolset::Complete => true,
            Toolset::Standard => LIGHT_TOOLS.contains(&name) || STANDARD_TOOLS.contains(&name),
            Toolset::Light => LIGHT_TOOLS.contains(&name),
            Toolset::Lean => LEAN_TOOLS.contains(&name),
        }
    }
}

/// Tools whose `tools/list` entry depends on who asks: `agents` is listed
/// only for a caller whose workspace has agents turned on, with a
/// description written from them; `studio` only for a person Create offers
/// one-prompt making to; `questions` only for a caller whose workspace has
/// saved questions switched on. The registry's own listing leaves them out
/// and the transports add them per caller (`slipstream::listing`,
/// `studio::listed`, `questions::listed`).
const LISTED_PER_CALLER: &[&str] = &[
    crate::domains::slipstream::TOOL_NAME,
    crate::domains::slipstream::LEGACY_TOOL_NAME,
    crate::domains::studio::TOOL_NAME,
    crate::domains::questions::TOOL_NAME,
];

/// Whether `name` is listed per caller rather than from the registry.
pub fn is_listed_per_caller(name: &str) -> bool {
    LISTED_PER_CALLER.contains(&name)
}

/// A tool as the session making a call lists it, for `help(action="tools")`
/// (#352).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedTool {
    pub name: String,
    pub category: &'static str,
    pub description: String,
}

tokio::task_local! {
    /// The tools the registry running the current `help` call lists.
    static LISTED_TOOLS: Arc<Vec<ListedTool>>;
}

/// The tools the session making the current call has: [`ToolRegistry::list`],
/// the set `tools/list` shows it apart from the few listed per caller. Set for
/// `help` calls only; `None` elsewhere.
pub fn listed_tools() -> Option<Arc<Vec<ListedTool>>> {
    LISTED_TOOLS.try_with(Arc::clone).ok()
}

/// Check if tool is a router direct tool (exposed in router mode).
fn is_router_direct_tool(name: &str) -> bool {
    ROUTER_DIRECT_TOOLS.contains(&name)
}

/// Check if tool is a consolidated domain tool.
fn is_consolidated_tool(name: &str) -> bool {
    CONSOLIDATED_TOOLS.contains(&name)
}

/// Check if tool is exposed directly in the OpenAI agentic surface.
fn is_openai_agentic_core_tool(name: &str) -> bool {
    OPENAI_AGENTIC_CORE_TOOLS.contains(&name)
}

fn discovery_hints(name: &str, metadata: &ToolMetadata) -> DiscoveryHints {
    match name {
        "init" => DiscoveryHints {
            aliases: &["bootstrap", "setup session", "initialize contextstream"],
            tags: &["startup", "session", "workspace", "indexing"],
            when_to_use: "First call in a new session to resolve workspace/project state and bootstrap indexing context.",
            avoid_when: "Do not use for ordinary turn-by-turn retrieval after the session is already initialized.",
            examples: &[
                "initialize context for this repo",
                "start a new ContextStream session for this folder",
            ],
            latency_class: "medium",
            parallel_safe: false,
            batch_safe: false,
        },
        "context" => DiscoveryHints {
            aliases: &["context pack", "load context", "refresh context"],
            tags: &["guidance", "lessons", "preferences", "routing"],
            when_to_use: "Primary pre-work retrieval for instructions, lessons, preferences, and task-specific context.",
            avoid_when: "Do not use as a generic search substitute when you need exact code or file matches.",
            examples: &[
                "get context before editing auth code",
                "refresh context for this user request",
            ],
            latency_class: "medium",
            parallel_safe: false,
            batch_safe: false,
        },
        "instruct" => DiscoveryHints {
            aliases: &["instructions cache", "session instructions", "flash memory"],
            tags: &["cache", "session", "instruction", "hot state"],
            when_to_use: "Read or acknowledge session-scoped instruction entries between turns.",
            avoid_when: "Do not use for durable notes or docs; use memory/session capture instead.",
            examples: &[
                "load session instructions",
                "acknowledge consumed instruction entries",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: false,
        },
        "search" => DiscoveryHints {
            aliases: &["code search", "find code", "lookup symbol"],
            tags: &["code", "files", "semantic", "keyword", "refactor"],
            when_to_use: "Primary tool for code/file discovery, symbol lookup, semantic code search, and exhaustive usage scans.",
            avoid_when: "Do not use for memory-only queries, plans, or docs retrieval unless you explicitly need indexed code results.",
            examples: &[
                "find where UserService is used",
                "search code for route definition",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: true,
        },
        "answer" => DiscoveryHints {
            aliases: &[
                "ask contextstream",
                "natural language context query",
                "what changed recently",
                "recover answer receipt",
                "answer feedback",
            ],
            tags: &[
                "answer",
                "current truth",
                "recent changes",
                "cross-workspace",
                "evidence",
                "receipt",
                "feedback",
            ],
            when_to_use: "Synthesize one evidence-backed answer across the caller's authorized ContextStream knowledge, recover a durable Answer receipt without replay, or record explicit receipt-bound feedback.",
            avoid_when: "Do not use for exact code/file discovery; use search. Do not retry a failed query, receipt, or feedback transport automatically; feedback acknowledgement means recorded_only.",
            examples: &[
                "what changed recently across my team's workspaces?",
                "what is the current truth about our rollout?",
                "recover the durable result for this Answer request ID",
                "record that this Answer cited the wrong project",
            ],
            latency_class: "medium",
            parallel_safe: false,
            batch_safe: false,
        },
        "memory" => DiscoveryHints {
            aliases: &[
                "notes",
                "docs",
                "decisions",
                "memory search",
                "AI memory",
                "my memories",
                "recent memories",
                "preferences",
                "saved preferences",
                "lessons",
                "saved lessons",
            ],
            tags: &[
                "knowledge",
                "docs",
                "decisions",
                "preferences",
                "tasks",
                "context",
                "memories",
            ],
            when_to_use: "Query or mutate durable knowledge such as docs, decisions, notes, todos, and tasks. Also use when user asks about memories, context, or past decisions.",
            avoid_when: "Do not use for codebase search; use search for code and files.",
            examples: &[
                "list docs about deployment",
                "search memory for decisions about auth",
                "search memory for saved preferences",
                "find lessons from prior mistakes",
                "show me my recent memories",
                "what decisions have we made",
                "list my AI memories",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: true,
        },
        "capture_plan" => DiscoveryHints {
            aliases: &["save plan", "capture plan", "store plan", "persist plan"],
            tags: &["session", "plan", "write", "save", "tasks"],
            when_to_use: "Save the canonical implementation plan to ContextStream and create linked tasks by default.",
            avoid_when: "Do not use for generic notes, docs, or tickets.",
            examples: &[
                "save this implementation plan",
                "capture plan and create linked tasks",
                "persist the plan to ContextStream",
            ],
            latency_class: "medium",
            parallel_safe: false,
            batch_safe: false,
        },
        "session_capture_lesson" => DiscoveryHints {
            aliases: &["save lesson", "capture lesson", "lesson learned", "remember lesson"],
            tags: &["session", "lessons", "write", "save", "memory"],
            when_to_use: "Persist a lesson learned from a correction, mistake, or workflow insight so it resurfaces later.",
            avoid_when: "Do not use for general code search or ordinary notes without a lesson/prevention pattern.",
            examples: &[
                "save lesson learned about test verification",
                "capture this mistake so it does not happen again",
            ],
            latency_class: "fast",
            parallel_safe: false,
            batch_safe: false,
        },
        "session_remember" => DiscoveryHints {
            aliases: &["remember", "save memory", "save preference", "remember preference"],
            tags: &["session", "memory", "preferences", "remember", "write", "save"],
            when_to_use: "Quick-save important context, user preferences, or durable memory for future sessions.",
            avoid_when: "Do not use for structured lessons; use session_capture_lesson when prevention/impact matters.",
            examples: &[
                "remember this preference",
                "save this note for next time",
                "remember that the user prefers concise output",
            ],
            latency_class: "fast",
            parallel_safe: false,
            batch_safe: false,
        },
        "session" => DiscoveryHints {
            aliases: &[
                "lessons",
                "recall",
                "capture",
                "plan management",
                "remember",
                "save memory",
                "save plan",
                "save lesson",
                "save preference",
                "show context",
            ],
            tags: &[
                "session",
                "lessons",
                "recall",
                "capture",
                "plan",
                "remember",
                "context",
                "memory",
            ],
            when_to_use: "Capture lessons/decisions, recall prior context, remember things for future sessions, or manage session-level plans.",
            avoid_when: "Do not use for exact code/file discovery or workspace administration.",
            examples: &[
                "get lessons for migrations",
                "capture a decision from this conversation",
                "remember this for next time",
                "show me recent context",
                "what do you remember about this project",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: false,
        },
        "project" => DiscoveryHints {
            aliases: &["index project", "ingest repo", "project status"],
            tags: &["project", "indexing", "repo", "status"],
            when_to_use: "Inspect project scope, refresh indexing, or resolve local repo/project associations.",
            avoid_when: "Do not use for workspace-level membership/admin work.",
            examples: &[
                "check whether this repo is indexed",
                "refresh the project index for this folder",
            ],
            latency_class: "medium",
            parallel_safe: true,
            batch_safe: false,
        },
        "workspace" => DiscoveryHints {
            aliases: &["workspace admin", "workspace info", "team context"],
            tags: &["workspace", "membership", "association", "bootstrap"],
            when_to_use: "List or manage workspaces and associate folders with workspace scope.",
            avoid_when: "Do not use when a project-scoped tool already answers the question.",
            examples: &[
                "list available workspaces",
                "associate this folder with a workspace",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: true,
        },
        "help" => DiscoveryHints {
            aliases: &["tools help", "version", "auth status"],
            tags: &["help", "metadata", "version", "bundles"],
            when_to_use: "Inspect available tools, auth state, version info, bundles, and generated rules.",
            avoid_when: "Do not use to execute business operations directly.",
            examples: &[
                "show available tools",
                "check MCP version and auth status",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: true,
        },
        "integration" => DiscoveryHints {
            aliases: &["integrations", "github", "slack", "notion", "team activity"],
            tags: &["integration", "external", "github", "slack", "notion"],
            when_to_use: "Query connected integrations, team activity, provider-specific resources, or external knowledge synced into ContextStream.",
            avoid_when: "Do not use for core codebase search or local project indexing operations.",
            examples: &[
                "check connected integrations for this workspace",
                "search GitHub issues through the integration tool",
            ],
            latency_class: "medium",
            parallel_safe: true,
            batch_safe: true,
        },
        "skill" => DiscoveryHints {
            aliases: &["skills", "skill locker", "reusable instructions", "run skill"],
            tags: &["skill", "instructions", "actions", "portable", "import"],
            when_to_use: "Manage and execute reusable skills (instruction + action bundles). Import skills from other tools, create custom skills, execute skill actions.",
            avoid_when: "Do not use for one-off instructions or session-scoped memory — use session capture or flash for those.",
            examples: &[
                "list available skills",
                "run the deploy-checker skill",
                "import skills from CLAUDE.md",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: true,
        },
        "tool_search" => DiscoveryHints {
            aliases: &["find tool", "discover operation", "tool lookup"],
            tags: &["discovery", "routing", "tooling"],
            when_to_use: "Discover the best direct tool or hidden operation when the capability is unclear.",
            avoid_when: "Do not use when you already know the exact tool to call.",
            examples: &[
                "find the best tool for integration sync status",
                "search for a tool to list decisions",
            ],
            latency_class: "fast",
            parallel_safe: true,
            batch_safe: true,
        },
        "graph" => DiscoveryHints {
            aliases: &[
                "code health",
                "dependency analysis",
                "quality dashboard",
                "circular dependencies",
                "unused code",
                "complexity metrics",
                "scan history",
            ],
            tags: &[
                "graph",
                "dependencies",
                "code-health",
                "quality",
                "dashboard",
                "recommendations",
            ],
            when_to_use: "Use for structural code graph analysis, dependency blast radius, Code Health dashboard data, saved scan history, trends, freshness, and recommendation-oriented quality summaries.",
            avoid_when: "Do not use for keyword/content search in files; use search for code text and memory/session for durable knowledge.",
            examples: &[
                "show code health trends for this project",
                "find circular dependencies and recommend what to fix first",
                "get dependency blast radius for this module",
                "summarize saved quality scan history",
            ],
            latency_class: "variable",
            parallel_safe: true,
            batch_safe: true,
        },
        "execute_operation" => DiscoveryHints {
            aliases: &["run operation", "deferred tool call", "hidden operation"],
            tags: &["operations", "deferred", "router"],
            when_to_use: "Execute a hidden or deferred capability returned by tool_search or operations listing.",
            avoid_when: "Do not use blindly; pick a named operation first via tool_search or operations.",
            examples: &[
                "execute an operation returned by tool_search",
                "run a hidden integration operation by name",
            ],
            latency_class: "variable",
            parallel_safe: false,
            batch_safe: false,
        },
        "feed" => DiscoveryHints {
            aliases: &[
                "context feed",
                "context feeds",
                "activity feed",
                "what changed",
                "workspace digest",
                "project digest",
                "post to feed",
            ],
            tags: &["feed", "digest", "activity", "curation", "grounding", "share"],
            when_to_use: "Read curated workspace/project/topic activity (what changed and why it matters), post agent findings, follow or share feeds, tune sources, and trigger curation.",
            avoid_when: "Do not use for durable notes or docs (memory), live agent notices (coordination), or ownership transfer (entity handoff).",
            examples: &[
                "what changed in this project this week",
                "show unread items in the engineering feed",
                "post these findings to the workspace feed",
                "share this feed with the platform workspace",
            ],
            latency_class: "fast",
            parallel_safe: false,
            batch_safe: false,
        },
        "agents" => DiscoveryHints {
            aliases: &[
                "contextstream agents",
                "specialist agent",
                "ss run",
                "csa",
                "run an agent",
                "review a pull request",
                "release notes",
                "make a pdf",
                "read an image",
                "contextagents",
                "contextagents settings",
                "turn agents on or off",
                "enable agents",
                "disable agents",
                "choose agents",
            ],
            tags: &["agents", "tasks", "delegation", "credits", "settings"],
            when_to_use: "Hand one well-defined job to a ContextStream specialist agent (PR review, release notes, docs drift, memory gardening, repo guide, image reading, PDF, mail digest) and read its result; or see and choose which ContextAgents are on in the workspace.",
            avoid_when: "Do not use for work you can do directly in the session, or without showing the person the quoted price of a priced agent.",
            examples: &[
                "review pull request 42 in acme/api",
                "write release notes from v1.2.0 to v1.3.0",
                "what agents can I use here",
                "turn off the mail agent",
            ],
            latency_class: "slow",
            parallel_safe: false,
            batch_safe: false,
        },
        "studio" => DiscoveryHints {
            aliases: &[
                "contextstudio",
                "make a video",
                "make a film",
                "product explainer",
                "make an image",
                "make a sound",
                "make music",
                "jingle",
                "social media images",
                "ad creatives",
                "sonic logo",
                "voice-over",
                "podcast intro",
                "poster",
            ],
            tags: &[
                "studio", "create", "video", "image", "sound", "music", "brand", "credits",
            ],
            when_to_use: "Make a finished film, product explainer, brand image (social and ad sets in each network's size, hero and product shots, posters, flyers, email headers) or brand sound (sonic logo, music bed, loop, effect pack, voice-over, podcast intro or outro) from one plain request, produced from the team's brand, docs and connected products, delivered as downloadable files.",
            avoid_when: "Do not use to edit local media files, or to spend credits without showing the person the plan's price.",
            examples: &[
                "a 30-second explainer of how decisions are recorded in our product",
                "a short sound sting for the release announcement",
                "a brand board for the launch post",
                "a social set announcing our spring sale on Instagram and LinkedIn",
                "a calm, confident sonic logo",
            ],
            latency_class: "slow",
            parallel_safe: false,
            batch_safe: false,
        },
        "progress" => DiscoveryHints {
            aliases: &[
                "report progress",
                "live progress",
                "status update",
                "what are you working on",
                "run progress",
                "heartbeat",
                "show my work",
                "tracking view",
            ],
            tags: &["progress", "live", "status", "ticket", "run", "tracking"],
            when_to_use: "Report what you are doing so people can watch it live: when you start work on a ticket, a plan step or any multi-step task, whenever your step or checklist changes, when you open a PR, preview or deploy, when you are blocked or need a person, and when you finish (status and an honest summary). Also reads a run or lists the runs in a workspace.",
            avoid_when: "Do not use it to save plans (session capture_plan), notes or decisions (session capture), or to message another agent (coordination). If it says progress was not recorded, carry on; do not retry it.",
            examples: &[
                "report that I started on this ticket",
                "update my checklist: tests are done",
                "I opened a pull request",
                "I am blocked and need a person",
                "mark this run completed with a summary",
                "what are agents working on in this workspace",
            ],
            latency_class: "fast",
            parallel_safe: false,
            batch_safe: false,
        },
        "questions" => DiscoveryHints {
            aliases: &[
                "decision tables",
                "decision table",
                "rubric",
                "saved rubric",
                "saved questions",
                "saved question",
                "ask about every row",
                "screen a list",
                "sort a list",
                "rate tickets",
                "qualify leads",
                "sure or check",
                "export answers as csv",
                "write answers back to the sheet",
                "starter templates",
                "requirement check",
                "check requirements against a document",
                "nightly watch",
                "help me decide",
                "which should we do first",
                "rank options",
                "compare options",
                "what should we decide next",
            ],
            tags: &["questions", "ranking", "tables", "rubrics", "lists", "rows", "answers", "review", "runs"],
            when_to_use: "Help a person decide: put tickets, issues, docs or named options in order with reasons and the records they rest on, then save the one they choose as a decision. Or ask a saved question with fixed answers about every row of a list (leads, tickets, Jira issues, your own mail, contracts): find or save one, label rows with the person's answers, try it, activate it, run it on a list or answer one row, check a list of requirements against a document, read which rows are Sure and which a person checks, export a run as a CSV, write its answers back to a Google Sheet, an Excel workbook or an audience, and read the nightly watch's checks of its answers.",
            avoid_when: "Do not use for questions about the codebase or memory (search, answer, memory), or to label rows with your own guesses: labels are the person's answers.",
            examples: &[
                "use my saved question as a rubric in a skill",
                "list decision tables in this workspace",
                "which saved questions does this workspace have",
                "run the lead fit question on this CSV",
                "show the rows of that run a person needs to check",
                "answer the triage question for this one ticket",
                "export that run's answers as a CSV",
                "copy the lead fit starter template",
                "check these requirements against the vendor's response",
                "run the triage question on our Jira issues",
                "ask the urgency question about every message in my inbox",
                "did the nightly watch hold any of our questions",
            ],
            latency_class: "variable",
            parallel_safe: false,
            batch_safe: false,
        },
        "verify" => DiscoveryHints {
            aliases: &[
                "ms_verify",
                "run checks",
                "verify changes",
                "targeted tests",
                "smart tests",
            ],
            tags: &["verify", "tests", "checks", "graph", "targeted", "ci"],
            when_to_use: "Run graph-driven verification checks for your changed files (selecting only impacted tests when safe, or automatically escalating to full suite for lockfiles, migrations, auth, shared fixtures, or high blast radius).",
            avoid_when: "Do not use for searching code or reading memory; use search or memory instead.",
            examples: &[
                "verify my current changes",
                "run targeted tests for src/billing.ts",
                "run full verification suite",
            ],
            latency_class: "slow",
            parallel_safe: false,
            batch_safe: false,
        },
        _ => DiscoveryHints {
            aliases: &[],
            tags: default_category_tags(metadata.category),
            when_to_use: "Use when this tool best matches the requested capability.",
            avoid_when: "Avoid when a more specific tool or code search path exists.",
            examples: &[],
            latency_class: if metadata.annotations.long_running {
                "slow"
            } else {
                "fast"
            },
            parallel_safe: metadata.annotations.read_only && !metadata.annotations.long_running,
            batch_safe: metadata.annotations.read_only && metadata.annotations.idempotent,
        },
    }
}

fn default_category_tags(category: ToolCategory) -> &'static [&'static str] {
    match category {
        ToolCategory::Session => &["session"],
        ToolCategory::Search => &["search", "code"],
        ToolCategory::Memory => &["memory", "knowledge"],
        ToolCategory::Graph => &["graph", "dependencies"],
        ToolCategory::Workspace => &["workspace"],
        ToolCategory::Project => &["project", "indexing"],
        ToolCategory::Ai => &["ai"],
        ToolCategory::Reminders => &["reminders"],
        ToolCategory::Integrations => &["integrations"],
        ToolCategory::Utility => &["utility"],
    }
}

// Tool sets

/// Light toolset (core tools only)
const LIGHT_TOOLS: &[&str] = &[
    // Session
    "init",
    "account",
    "context",
    "session",
    "session_capture",
    "session_recall",
    // Search
    "search",
    // Natural-language context answers
    "answer",
    // Memory
    "memory",
    "memory_search",
    "memory_decisions",
    // Graph
    "graph",
    "graph_related",
    // Project
    "project",
    "projects_list",
    "projects_create",
    "projects_ingest_local",
    // Workspace
    "workspace",
    "workspaces_list",
    // Utility
    "help",
    "generate_rules",
    "generate_editor_rules",
    // Media
    "media",
];

/// The lean toolset (`CONTEXTSTREAM_TOOLSET=lean`, header
/// `X-ContextStream-Toolset: lean`): what an agent's session calls. A client
/// such as Claude Code lists the name of every tool it does not load in each
/// model call; in the measured sessions (ticket f2ef22bd) that was 41 names, about
/// 550 tokens a call. The four tools Claude Code loads from the start, the
/// read tools, the write tools the rules name (plans, lessons, decisions,
/// handoffs and tickets), live progress (the rules ask for it), the code
/// graph (whose read twin needs it listed), project indexing, notices and the
/// reference.
pub(crate) const LEAN_TOOLS: &[&str] = &[
    "init",
    "context",
    "search",
    "session_capture",
    "session_capture_lesson",
    "capture_plan",
    "memory_read",
    "session_read",
    "memory",
    "session",
    "entity",
    "capsule",
    "progress",
    // `graph_read` is listed only where `graph` is (`read_only::register_read_only_twins`).
    "graph",
    "graph_read",
    "project",
    "coordination",
    "skill",
    "help",
];

/// Standard toolset additions
const STANDARD_TOOLS: &[&str] = &[
    // Workspace management
    "workspaces_create",
    "workspace_bootstrap",
    "workspace_associate",
    // Reminders
    "reminder",
    "reminders_create",
    "reminders_list",
    "reminders_active",
    "coordination",
    // Live run progress: what an agent is doing now, for people watching.
    "progress",
    // Saved questions: a question with fixed answers asked about every row of
    // a list. Not in the light toolset.
    "questions",
    // Graph-driven smart verification checks (`ms_verify` alias).
    "verify",
    // Context Feeds
    "feed",
    // Integrations
    "integration",
    // Media
    "media",
    // Instruction cache (canonical name; `ram` and `mem` aliases were
    // dropped in v0.3.2)
    "instruct",
    // Skills
    "skill",
    // Consolidated advanced assistants
    "ingest",
    "ai",
    "capsule",
    // Agent Q&A surface (added v0.3.5 — was registered but absent
    // from any toolset filter, so tools/list never surfaced it).
    "qa",
    // Structured entities — tickets, handoffs, incidents, releases,
    // experiments, goals, sprints, reviews, risks (added v0.3.5).
    "entity",
    // VCS bridge — pulls, issues, activity, notifications across
    // linked repositories (added v0.3.5).
    "vcs",
    // ContextStream Agents (find, run, get_run, list_runs, cancel_run), listed
    // only for a workspace with agents turned on (see `domains::slipstream`).
    // `slipstream` is its back-compat alias (registered with `register_alias`).
    "agents",
    // ContextStudio making (plan, make, status, result, ...), listed only for a
    // caller Create offers one-prompt making to (see `domains::studio`).
    "studio",
    // Workspace dashboard charts (premium / hosted deployments only —
    // only registered when the premium layer is connected). The
    // `atlas_chart` alias is kept for one minor cycle for back-compat.
    "chart",
    "atlas_chart",
    // Async export jobs (premium / hosted deployments only). The
    // `atlas_job` alias is kept for one minor cycle.
    "async_job",
    "atlas_job",
    // Per-action write surfaces. Surface them in the Standard
    // toolset so MCP clients that display only the tool name
    // (opencode, Cursor, Codex, Claude Code) can render
    // `contextstream_memory_update_doc` instead of the generic
    // `contextstream_memory`. They dispatch to the same handlers as
    // the corresponding `session(action=...)` / `memory(action=...)`
    // calls, so model prompts can still go either route.
    "capture_plan",
    "session_capture_lesson",
    "session_remember",
    "memory_create_doc",
    "memory_update_doc",
    "memory_delete_doc",
    "memory_create_task",
    "memory_update_task",
    "memory_create_todo",
    "memory_complete_todo",
    "memory_create_event",
];

/// Compact default tools for OpenAI/GPT agentic tool calling.
const OPENAI_AGENTIC_CORE_TOOLS: &[&str] = &[
    "init",
    "context",
    "session",
    "instruct",
    "search",
    "answer",
    "memory",
    "media",
    // Capsule creation must remain directly reachable on compact OpenAI/Codex
    // surfaces. Hiding it behind tool_search caused agents to invent a
    // "design-spec wrapped in a handoff" substitute instead of returning the
    // capsule link the user explicitly requested.
    "capsule",
    "project",
    "workspace",
    "help",
    // The read-only twins of graph, memory, project, session and workspace:
    // reads that a client can run without asking its person to confirm (#330).
    "graph_read",
    "memory_read",
    "project_read",
    "session_read",
    "workspace_read",
    // The irreversible actions of the tools above (#330).
    "delete",
];

/// Tools exposed in router mode
const ROUTER_DIRECT_TOOLS: &[&str] = &["operations", "execute_operation", "account"];

/// Consolidated domain tools (v0.4.x default)
const CONSOLIDATED_TOOLS: &[&str] = &[
    "init",
    "account",
    "context",
    "session",
    "instruct",
    "search",
    "answer",
    "memory",
    "graph",
    "workspace",
    "project",
    "ingest",
    "ai",
    "integration",
    "reminder",
    "coordination",
    // Live run progress (report, get, list).
    "progress",
    // Saved questions (list, templates, tables, get, create, version, label, sample,
    // try, activate, describe, run, status, results, export, answer, cancel,
    // resume, write_back, watch, checks, take_check): the hosted gateway
    // serves it as stdio does.
    "questions",
    // Graph-driven smart verification checks (`ms_verify` alias).
    "verify",
    "feed",
    "media",
    "skill",
    "capsule",
    // Agent Q&A surface (added v0.3.5).
    "qa",
    // Structured entities (added v0.3.5).
    "entity",
    // VCS bridge (added v0.3.5).
    "vcs",
    // ContextStream Agents: find, run (priced runs need the person's accepted
    // quote), get_run, list_runs, cancel_run. Listed only for a workspace with
    // agents turned on (see `domains::slipstream`). `slipstream` is its
    // back-compat alias (registered with `register_alias`).
    "agents",
    // ContextStudio making: plan (spends nothing), make (needs the person's
    // go-ahead), status, result, revise, stop, library, brand, products.
    // Listed only for a caller Create offers making to (`domains::studio`).
    "studio",
    "help",
    "generate_rules",
    "generate_editor_rules",
    // Workspace dashboard charts (premium / hosted only).
    "chart",
    "atlas_chart",
    // Async export jobs (premium / hosted only).
    "async_job",
    "atlas_job",
    // Per-action write surfaces. Surface them so MCP clients that
    // display only the tool name (opencode, Cursor, Codex, Claude Code)
    // can render `contextstream_capture_plan` instead of the generic
    // `contextstream_session`. They dispatch to the same handlers as
    // the corresponding `session(action=...)` / `memory(action=...)`
    // calls, so model prompts can still go either route.
    "capture_plan",
    "session_capture",
    "session_capture_lesson",
    "session_remember",
    "memory_create_doc",
    "memory_update_doc",
    "memory_delete_doc",
    "memory_create_task",
    "memory_update_task",
    "memory_create_todo",
    "memory_complete_todo",
    "memory_create_event",
    // Read alias for `memory(action="decisions")`; previously registered
    // but unreachable in consolidated mode.
    "memory_decisions",
];

/// Core bundle (always enabled in progressive mode)
const CORE_BUNDLE: &[&str] = &[
    "init",
    "context",
    "session",
    "instruct",
    "search",
    "answer",
    "help",
    "generate_rules",
    "memory",
    "graph",
    "media",
];

/// Tool bundles for progressive disclosure
static TOOL_BUNDLES: phf::Map<&'static str, &'static [&'static str]> = phf::phf_map! {
    "core" => &["init", "context", "session", "search", "answer", "help", "generate_rules", "media", "coordination", "progress"],
    "session" => &["session_capture", "session_recall", "session_compress", "instruct"],
    "memory" => &["memory", "memory_search", "memory_decisions", "memory_timeline", "memory_create_node"],
    "search" => &["search", "search_semantic", "search_hybrid", "search_keyword"],
    "graph" => &["graph", "graph_dependencies", "graph_impact", "graph_related"],
    "workspace" => &["workspace", "workspaces_list", "workspaces_create", "workspace_bootstrap"],
    "project" => &["project", "projects_list", "projects_create", "projects_ingest_local"],
    "media" => &["media"],
    "reminders" => &["reminders", "reminders_create", "reminders_list", "reminders_active"],
    "integrations" => &["github", "slack", "notion", "linear", "jira", "figma"],
    "feeds" => &["feed"],
};

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
