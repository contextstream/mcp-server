//! UserPromptSubmit hook handler.
//!
//! Injects ContextStream context (preferences, lessons, rules) on every user message.
//! In Claude Code and Codex a session gets the standing part of it once per
//! window (`CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS`, default 600; `0` repeats
//! everything with every prompt) and a coordination notice in full once, then
//! as a count (`CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS`, default 1800): see
//! `mid_run_notices::throttle_prompt_standing_text`.
//!
//! PERFORMANCE: Fast path via /api/v1/context/hook (~20-50ms, Redis-cached).
//! Falls back to a static reminder if the API is unreachable.
//!
//! For a person's message it also wakes the checkout's MachineStream machine
//! in the background, at most once per hosted run (`prewarm::on_prompt`). The
//! answer is never later for it and prints the same: the wake's local reads
//! run on a thread the hook does not wait for, which starts with the context
//! request and can run past the answer.

use anyhow::Result;
use mcp_types::{build_harness_teaching, HarnessId, HarnessTeachingDelivery};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::answer::{self, Answer, Record, RECORD_LOCK_WAIT};
use super::common::extract_cwd;
use super::prompt_state;
use super::save_intent;
use super::HookOutput;

/// How long the prompt hook takes at most before it answers, in a client
/// that stops it at a limit of its own ([`stops_the_prompt_hook`]): Claude
/// Code and Cursor stop a prompt hook at 5 s, and Claude Code shows the
/// person an error with that prompt. The hook waits for the API, for other
/// hooks' locks and for the disk, and on a busy machine those waits add up
/// past it. At this deadline the hook prints what it had by then (the
/// version of its answer it published last, see `super::answer`), or the
/// editor's empty answer when it had nothing, and ends; what it did not print
/// is not recorded as shown. `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` changes it,
/// within 500 to 4500. Where the process's start is not read (macOS,
/// Windows) the default is 2 s ([`answer::default_budget`]).
const PROMPT_HOOK_BUDGET: Duration = Duration::from_millis(3_000);
const PROMPT_HOOK_BUDGET_ENV: &str = "CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS";
const MIN_PROMPT_HOOK_BUDGET_MS: u64 = 500;
const MAX_PROMPT_HOOK_BUDGET_MS: u64 = 4_500;

fn prompt_hook_budget() -> Duration {
    prompt_hook_budget_from(
        std::env::var(PROMPT_HOOK_BUDGET_ENV).ok().as_deref(),
        answer::START_IS_READ,
    )
}

fn prompt_hook_budget_from(raw: Option<&str>, start_is_read: bool) -> Duration {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|ms| {
            Duration::from_millis(ms.clamp(MIN_PROMPT_HOOK_BUDGET_MS, MAX_PROMPT_HOOK_BUDGET_MS))
        })
        .unwrap_or(answer::default_budget(PROMPT_HOOK_BUDGET, start_is_read))
}

/// Whether the editor stops the prompt hook at a time limit of its own:
/// setup gives Claude Code's and Cursor's prompt hooks 5 s. Cline, Roo, Kilo
/// and Windsurf are given none, and a deadline there would only cost a slow
/// prompt its context.
fn stops_the_prompt_hook(editor: EditorFormat) -> bool {
    matches!(editor, EditorFormat::Claude | EditorFormat::Cursor)
}

/// How long before its deadline the prompt hook stops waiting for anything:
/// the context, the transcript's request, the run's lock, ContextAgents, the
/// file sync, the opt-in hook init and coaching. It then has the time to put
/// its answer together and print it itself. (A prompt the transcript did not
/// send waits in its queue for the next hook; a prompt the run's lock kept
/// out is left beside it as a marker; a coaching reply not sent stays.)
/// A quarter of a smaller budget ([`answer_margin`]).
const ANSWER_MARGIN: Duration = Duration::from_millis(500);

/// The margin a hook with `budget` keeps: [`ANSWER_MARGIN`], or a quarter of
/// a budget under 2 s, so that the least budget the variable takes still
/// leaves three quarters of it to wait for the API.
fn answer_margin(budget: Duration) -> Duration {
    ANSWER_MARGIN.min(budget / 4)
}

/// The margin of this hook's budget, set with its deadline.
static MARGIN: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();

/// How long the hook may still wait, at most `wait`: `wait` itself without a
/// deadline.
fn wait_before_answer(deadline: Option<Instant>, wait: Duration) -> Duration {
    deadline.map_or(wait, |deadline| {
        wait.min(
            deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(*MARGIN.get().unwrap_or(&ANSWER_MARGIN)),
        )
    })
}

/// `future`, given up [`ANSWER_MARGIN`] before the deadline: `None` when it
/// did not end by then. Without a deadline, as long as it takes (each such
/// wait has a limit of its own).
async fn until_answer<F: std::future::Future>(
    deadline: Option<Instant>,
    future: F,
) -> Option<F::Output> {
    match deadline {
        Some(_) => tokio::time::timeout(wait_before_answer(deadline, Duration::MAX), future)
            .await
            .ok(),
        None => Some(future.await),
    }
}

/// Static fallback reminder base, sent when the hook API is unreachable.
const FALLBACK_REMINDER_BASE: &str = r#"[CONTEXTSTREAM EXTENDED GUIDANCE]
AUTO-GROUNDING: when `context()` returns `[GROUNDING]`, those lines are pre-ranked prior work for this message — read them before code search; skipping search is often correct. One-shot outside `context()`: mcp__contextstream__session(action="ground", user_message="...").
PROJECT ROUTING: when `init()` or `context()` surfaces `[PROJECT_ROUTING]`, treat it as an active scope guardrail. If status is uncertain/ambiguous/needs_project_selection/needs_project_setup, do not do project-scoped search, memory, session, skill, indexing, or capture writes until you pass the selected `workspace_id`/`project_id`, rerun `init(folder_path="...")` or `context(folder_path="...")`, or ask the user to choose from surfaced candidates. `[SCOPE_MISMATCH]` means the scope is wrong right now: apply its fix before any project-scoped write. `[WORKING_SET]` lists the primary project and related projects this work also touches: keep the primary project_id for the session's own work and save notes about a related project's code under that project's id; add one with project(action="working_set", add=["<name or id>"]).
FRESHNESS: decisions, transcript continuity, snapshots, active plans, and tasks are time-sensitive. If grounding or hook context shows old/stale hits, refresh with session(action="ground"), memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>") when ids are available, or memory(action="search_transcripts") before using them to plan or implement. Treat Gemini/LLM-derived [INSIGHT] items as advisory unless backed by a current captured decision/event/doc.
If ContextStream surfaces `[LESSONS_WARNING]`, treat those lessons as mandatory working instructions for the current task, not optional background context.
If ContextStream surfaces `[COORDINATION]`, read it before continuing, act on the shared context, then ack via coordination(action="ack", notice_id="..."). Coordination is shared awareness, not a handoff.
INSTRUCT ALIGNMENT: if available, call mcp__contextstream__instruct(action="get", session_id="...", workspace_id="<current_workspace_id>", project_id="<current_project_id>") before context each turn and ack consumed ids with the same session/workspace after use. Reuse the ids returned by init/context; if no current project is resolved, omit project_id intentionally for workspace-only instructions rather than inferring it.
TOOL DISAMBIGUATION: 'search' is the ONLY tool for codebase/file search. Do NOT use 'session'(smart_search) or 'memory'(search) for code search — those search conversation history and memory nodes respectively. For codebase search: use search(mode="auto") first when indexed. If search returns results with a stale-index advisory, those results are still usable for existing indexed code; refresh/retry before concluding a new symbol is absent. Use local tools only after the stale/not-indexed grace path or an explicit 0-result retry.
COMMON MEMORY CALLS: list docs via memory(action="list_docs"), list lessons via session(action="get_lessons"), list decisions via memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>") when init/context surfaced ids (otherwise call init/ground first or omit ids only after scope is initialized), list plans via session(action="list_plans"), list tasks/todos via memory(action="list_tasks"|"list_todos").
MEDIA ASSETS: photos/images, videos, audio, and documents/PDFs live behind media, not code search or local file reads. List assets with media(action="list"), semantically search indexed assets/transcripts/OCR with media(action="search", query="...", content_types=["image"]) using image/video/audio/document as needed, index local/URL assets with media(action="index", file_path="...", content_type="image") or media(action="index", external_url="...", content_type="document") using the matching canonical type, then check media(action="status", content_id="..."). Friendly words map as photos/images -> image and docs/PDFs/slides -> document.
STRUCTURED ENTITIES: tickets/handoffs/incidents/releases/experiments/goals/key_results/sprints/reviews/risks/backlog_views all live behind one tool — entity(kind="<kind>", action="list|get|create|update|delete", body={...}, query={...}). Every request to prepare/create a handoff, hand work over, or continue in another agent/session must create entity(kind="handoff", action="create", body={"title":"...","summary":"...","scope":"...","next_steps":[...]}). Add to_user_id only when known. HANDOFF.md, scratch prompts, generic docs/events, and prose are not substitutes; add capsule only when a portable bundle/share link is requested. Other examples: entity(kind="ticket", action="create", body={"title": "Fix replication lag", "kind": "bug", "priority": "high"}); entity(kind="goal", action="list", query={"period": "2026-Q2"}); entity(kind="risk", action="list", query={"status": "open", "impact": "severe"}). Markdown-shaped artefacts (runbook, adr, rfc, postmortem, retro, release_notes, playbook, prd, user_story, persona, interview, design_spec, critique, glossary, oncall_schedule, slo, q_and_a, changelog, style_guide) are docs — use memory(action="create_doc", doc_type="<type>", title="...", content="..."). Distilled summary nodes for goal/risk/term — use memory(action="create_node", node_type="goal|risk|term", ...). Recurring signals — use memory(action="create_event", event_type="standup|status_update|question|approval|feedback|discovery|achievement", ...).
CODE HEALTH / DEPENDENCY RECOMMENDATIONS: when the user asks about code quality, dependency risk, circular dependencies, unused code, complexity, dashboard scans, or recommendations from prior dashboard analysis, call graph before guessing from source alone. Use graph(action="quality_freshness"), graph(action="quality_trends"), graph(action="quality_history"), graph(action="circular_dependencies"), graph(action="unused_code"), graph(action="complexity_metrics"), or graph(action="dependencies") with the current project_id. Use returned recommendations to propose small plans/tickets before edits; use graph(action="quality_snapshot") after scans/fixes when a saved baseline is useful.
KNOWLEDGE FIRST (not just code): when the user asks "how/why/what pattern/did we decide X?", the answer usually lives in docs/decisions/lessons/preferences/plans/tasks/skills — NOT in source. Pick by type: decisions → memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>") when ids are available, docs → memory(action="list_docs"|"get_doc"), lessons → session(action="get_lessons"), preferences/constraints → memory(action="list_nodes", node_type="preference"|"constraint"), tasks/todos → memory(action="list_tasks"|"list_todos"), plans → session(action="list_plans"|"get_plan"), skills → skill(action="list"|"run"), unsure → memory(action="search") (hybrid memory + docs). Search code only after checking the right knowledge surface.
PAST SESSIONS: when the user references prior work ("last time", "yesterday"), read any `[GROUNDING]` from your last `context()` first. Fresh, relevant, sufficient grounding completes the retrieval step; do not immediately duplicate it with session(action="recall"). Use recall only when grounding is absent, thin, stale, off-topic, or the user explicitly requests broader or session-specific history. For a bundled pack without waiting on context: session(action="ground", user_message="..."). If recall is thin, fall through to memory(action="search_transcripts", query="...") for full-text or memory(action="list_events", event_type="session_snapshot") for turning-point bookmarks. Save a session_snapshot at the end so the next session can pick up.
RESUME: when the user asks to resume or pick up earlier work ("resume recent work", "pick up where we left off"), call session(action="resume", session_id="<the session_id init returned>") for the most recent earlier session, or session(action="resume_list", session_id="<the session_id init returned>") to choose. Always pass session_id (init's resume_hint names it) so your own session is left out."#;

/// Build the full fallback reminder.
fn fallback_reminder() -> String {
    format!("{FALLBACK_REMINDER_BASE}\n[END]")
}

/// Compensation guidance for editors without full lifecycle hook coverage.
const MISSING_LIFECYCLE_COMPENSATION: &str = r#"[CONTEXTSTREAM LIFECYCLE]
This editor has partial hook support (no SessionStart/PreCompact lifecycle hooks).
- If ContextStream surfaces `[LESSONS_WARNING]`, treat those lessons as active instructions for the task until it is finished.
- If ContextStream surfaces `[COORDINATION]`, read it before continuing and ack after using it via `coordination(action="ack", notice_id="...")`. Do not treat it as a handoff.
- Use a stable `session_id` and reuse it for all context calls in this conversation.
- If instruct is enabled, call `mcp__contextstream__instruct(action="get", session_id="...", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` before each context call and ack consumed IDs with the same session/workspace after use. Reuse ids returned by init/context; if no project is resolved, omit project_id intentionally for workspace-only instructions rather than inferring it.
- Conversations are saved unless the person's settings turn that off. When the person says it of one conversation, pass `save_exchange=false` (or `true`) with its `session_id` once: it holds from then on.
- Capture checkpoints after major work: `mcp__contextstream__session(action="capture", event_type="session_snapshot", title="Session checkpoint", content="...")`.
- Auto-grounding: read `[GROUNDING]` from your last `context()` when present. If it is fresh, relevant, and sufficient, stop the continuation retrieval there; do not immediately duplicate it with `mcp__contextstream__session(action="recall")`. Use recall only when grounding is absent, thin, stale, off-topic, or the user explicitly requests broader or session-specific history. One-shot bundle: `mcp__contextstream__session(action="ground", user_message="...")`. If recall is thin, fall through to `mcp__contextstream__memory(action="search_transcripts", query="...")` or `mcp__contextstream__memory(action="list_events", event_type="session_snapshot")` for turning-point bookmarks.
- Project routing: when `[PROJECT_ROUTING]` appears, resolve it before project-scoped work. For uncertain/ambiguous/needs_project_selection/needs_project_setup statuses, pass the selected `workspace_id`/`project_id`, rerun `init(folder_path="...")` or `context(folder_path="...")`, or ask the user to choose from the surfaced candidates before writing/searching/indexing under a project. `[SCOPE_MISMATCH]` means the scope is wrong right now: apply its fix before any project-scoped write. `[WORKING_SET]` lists related projects: keep the primary project_id and save notes about a related project's code under that project's id.
- Freshness: inspect source age before relying on decisions, transcript continuity, snapshots, active plans, or tasks. Refresh stale hits with `mcp__contextstream__session(action="ground", user_message="...")`, `mcp__contextstream__memory(action="decisions", query="...", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when ids are available, or `mcp__contextstream__memory(action="search_transcripts", query="...")`. Gemini/LLM-derived insights guide investigation but are not durable decisions until captured as decisions/events/docs.
- Finding non-code info: pick the right ContextStream surface — decisions → `memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when ids are available, docs → `memory(action="list_docs"|"get_doc")`, lessons → `session(action="get_lessons")`, preferences/constraints → `memory(action="list_nodes", node_type="...")`, tasks/todos → `memory(action="list_tasks"|"list_todos")`, plans → `session(action="list_plans"|"get_plan")`, skills → `skill(action="list"|"run")`, unsure → `memory(action="search")`. Search code only after checking the right knowledge surface.
- Media assets: photos/images, videos, audio, and documents/PDFs use `mcp__contextstream__media(...)`. Use `media(action="search", query="...", content_types=["image"])` or `media(action="list")` to inspect indexed assets; use `media(action="index", file_path="...", content_type="image")` with the matching canonical type before expecting ContextStream to read a local/URL asset.
- Structured entities (tickets, handoffs, incidents, releases, experiments, goals, key_results, sprints, reviews, risks, backlog_views) all live behind `entity(kind="<kind>", action="list|get|create|update|delete", body={...}, query={...})`. A generic agent/session handoff always uses `entity(kind="handoff", action="create", body={"title":"...","summary":"...","scope":"...","next_steps":[...]})`; omit unknown `to_user_id`, never substitute HANDOFF.md/docs/events/prose, and additionally call capsule only for a requested portable bundle/share link. Other examples: `entity(kind="ticket", action="create", body={"title": "...", "kind": "bug"})`, `entity(kind="risk", action="list", query={"status": "open"})`. Markdown-shaped knowledge (runbook/adr/rfc/postmortem/retro/release_notes/playbook/prd/user_story/persona/interview/design_spec/critique/glossary/oncall_schedule/slo/q_and_a/changelog/style_guide) is still docs — use `memory(action="create_doc", doc_type="<type>")`.
- Code Health/dependency recommendations: when asked about code quality, dependency risk, circular dependencies, unused code, complexity, dashboard scans, or recommendations from prior dashboard analysis, call `graph(...)` with the current `project_id` before guessing. Useful actions: `quality_freshness`, `quality_trends`, `quality_history`, `circular_dependencies`, `unused_code`, `complexity_metrics`, `dependencies`, and `quality_snapshot`. Use the returned recommendations field to propose small tracked plans/tickets before edits.
- Persist plans/tasks so work doesn't disappear: `mcp__contextstream__session(action="capture_plan", title="...", steps=[...])` and `mcp__contextstream__memory(action="create_task", title="...", plan_id="...")`.
- For long-running/queued ContextStream writes (docs, plans, tasks, todos, events, remember/capture, indexing), post user-visible progress updates before and after the tool call so the user never thinks it is hanging.
[END]"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorFormat {
    Claude,
    ClineLike,
    Cursor,
    Windsurf,
}

impl EditorFormat {
    fn as_api_str(self) -> &'static str {
        match self {
            EditorFormat::Claude => "claude",
            EditorFormat::ClineLike => "cline_like",
            EditorFormat::Cursor => "cursor",
            EditorFormat::Windsurf => "windsurf",
        }
    }

    fn harness_id(self) -> HarnessId {
        match self {
            EditorFormat::Claude => HarnessId::ClaudeCode,
            EditorFormat::ClineLike => HarnessId::Cline,
            EditorFormat::Cursor => HarnessId::Cursor,
            EditorFormat::Windsurf => HarnessId::Windsurf,
        }
    }
}

fn supports_hard_first_call_enforcement(editor: EditorFormat) -> bool {
    matches!(
        editor,
        EditorFormat::Claude
            | EditorFormat::Cursor
            | EditorFormat::Windsurf
            | EditorFormat::ClineLike
    )
}

fn detect_editor(input: &Value) -> EditorFormat {
    // 1. Payload-based detection (most specific — check all editors first)

    // Windsurf payload markers
    let windsurf_payload = input
        .get("hook_event_name")
        .and_then(|v| v.as_str())
        .map(|name| name.eq_ignore_ascii_case("pre_user_prompt"))
        .unwrap_or(false)
        || input
            .get("hookEventName")
            .and_then(|v| v.as_str())
            .map(|name| name.eq_ignore_ascii_case("pre_user_prompt"))
            .unwrap_or(false);

    if windsurf_payload {
        return EditorFormat::Windsurf;
    }

    // Cline/Roo/Kilo use camelCase
    if input.get("hookName").is_some()
        || input.get("toolName").is_some()
        || input.get("workspaceRoots").is_some()
    {
        return EditorFormat::ClineLike;
    }

    if super::input_is_cursor(input) {
        return EditorFormat::Cursor;
    }

    // Claude and Codex share the canonical prompt event and output schema.
    if input.get("tool_name").is_some()
        || input.get("hook_event_name").and_then(Value::as_str) == Some("UserPromptSubmit")
    {
        return EditorFormat::Claude;
    }

    // 2. Environment-based fallback (when payload has no editor-specific markers)
    // Only use WINDSURF_CASCADE_TERMINAL_KIND — this env var is set exclusively
    // by the Windsurf editor at runtime. Do NOT check PATH for "windsurf" as
    // having Windsurf installed doesn't mean we're running inside it.
    if std::env::var("WINDSURF_CASCADE_TERMINAL_KIND").is_ok() {
        return EditorFormat::Windsurf;
    }

    EditorFormat::Claude
}

fn extract_session_id(input: &Value) -> Option<String> {
    input
        .get("session_id")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("sessionId").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// What every answer of this prompt opens with, when the dispatcher set it
/// ([`open_with`]).
static OPENING: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Open this prompt's answer with `text`, whatever else it carries and also
/// when its deadline answers for it: the start text of a Claude Code session
/// whose connection lists ContextStream's tools again (`super::connected_off`).
pub(super) fn open_with(text: String) {
    let _ = OPENING.set(text);
}

/// `context` under the opening, where there is one.
fn opened(context: Option<String>) -> Option<String> {
    match (OPENING.get(), context) {
        (Some(opening), Some(text)) => Some(format!("{opening}\n\n{text}")),
        (Some(opening), None) => Some(opening.clone()),
        (None, context) => context,
    }
}

/// The line the editor reads for this answer, or `None` for an editor that
/// reads the exit code alone. For a client with hook names of its own this
/// is its one answer of the process: render it only to print it.
fn editor_line(
    editor: EditorFormat,
    context: Option<String>,
    user_message: Option<String>,
) -> Result<Option<String>> {
    Ok(match editor {
        EditorFormat::Claude => {
            let output = match opened(context) {
                Some(text) => {
                    let mut output = HookOutput::context(text);
                    output.system_message = user_message;
                    output
                }
                None => HookOutput::empty(),
            };
            super::stdout_json_line(&output)?
        }
        EditorFormat::ClineLike => {
            let output = if let Some(text) = context {
                serde_json::json!({
                    "cancel": false,
                    "contextModification": text,
                })
            } else {
                serde_json::json!({ "cancel": false })
            };
            Some(serde_json::to_string(&output)?)
        }
        EditorFormat::Cursor => {
            // Cursor's `beforeSubmitPrompt` cannot inject context into the agent
            // — `user_message` is only surfaced when the prompt is *blocked*
            // (`continue: false`), and blocking here would drop the user's
            // message before the agent ever sees it. So this hook is
            // continue-only: its real job is the `mark_context_required`
            // side-effect in `handle()`, which the PreToolUse gate enforces via
            // `deny` + `agent_message`. Per-message guidance is delivered by the
            // always-on `.cursor/rules/*.mdc` and the `sessionStart` primer.
            let _ = context;
            Some(serde_json::to_string(
                &serde_json::json!({ "continue": true }),
            )?)
        }
        EditorFormat::Windsurf => {
            // Windsurf pre_user_prompt hooks are exit-code based and do not
            // support the Cursor/Claude JSON response formats.
            let _ = context;
            None
        }
    })
}

/// Whether the editor's answer carries the hook's text to the agent or the
/// person. Cursor's answer only lets the prompt go on, and Windsurf's is its
/// exit code ([`editor_line`]): what is told once must not be told there,
/// it would count as told and nobody would have read it.
fn answer_carries_text(editor: EditorFormat) -> bool {
    matches!(editor, EditorFormat::Claude | EditorFormat::ClineLike)
}

/// The editor's empty answer: nothing added.
fn empty_answer(editor: EditorFormat) -> Answer {
    Answer::new(editor_line(editor, None, None).ok().flatten())
}

/// The whole prompt context, nothing left out.
#[cfg(test)]
fn build_context_message(editor: EditorFormat, base_context: String, input: &Value) -> String {
    build_context_message_with(editor, base_context, input, |standing| standing)
}

/// The prompt context in two parts. The standing part (workflow block, hook
/// context or fallback reminder, lifecycle note) is what every prompt of a
/// session would repeat, and goes through `standing_filter`. The guidance
/// chosen from this prompt's own words (save, handoff, resume) follows it and
/// is never filtered.
#[cfg(test)]
fn build_context_message_with(
    editor: EditorFormat,
    base_context: String,
    input: &Value,
    standing_filter: impl FnOnce(String) -> String,
) -> String {
    build_context_message_for(
        editor,
        editor.harness_id(),
        base_context,
        input,
        false,
        standing_filter,
    )
}

/// [`build_context_message_with`], told which client it is for
/// (`harness_id`: Codex sends the same event as Claude Code) and whether the
/// session already carries the workflow (`rules_loaded`: Claude Code or Codex
/// with the rules block in its global rules file). It is then not said
/// again: the standing text is the hook context alone.
#[cfg(test)]
fn build_context_message_for(
    editor: EditorFormat,
    harness_id: HarnessId,
    base_context: String,
    input: &Value,
    rules_loaded: bool,
    standing_filter: impl FnOnce(String) -> String,
) -> String {
    build_context_message_from(
        editor,
        build_harness_teaching(Some(harness_id), HarnessTeachingDelivery::HookReminder)
            .rendered_guidance,
        base_context,
        input,
        rules_loaded,
        standing_filter,
    )
}

/// `workflow` and, for Cline and Roo Code (`ClineLike`), in a folder linked
/// to a project, the folder's `init` call with its workspace and project
/// (`session_start::folder_init_line`). They have no session-start hook:
/// this prompt's text is the one a hook gives their model, as Claude Code's,
/// Codex's and the named clients' session start gives theirs. `other_client`:
/// Codex or a client with hook names of its own, whose session start names
/// the call.
fn with_folder_init_line(
    editor: EditorFormat,
    other_client: bool,
    cwd: &str,
    workflow: String,
) -> String {
    if editor != EditorFormat::ClineLike || other_client {
        return workflow;
    }
    match super::session_start::folder_init_line(cwd) {
        Some(line) => format!("{workflow}\n\n{line}"),
        None => workflow,
    }
}

/// [`build_context_message_for`], given the workflow reminder itself: a
/// client with hook names of its own (`super::host`) has its own names for
/// the tools in it.
fn build_context_message_from(
    editor: EditorFormat,
    workflow: String,
    base_context: String,
    input: &Value,
    rules_loaded: bool,
    standing_filter: impl FnOnce(String) -> String,
) -> String {
    let core = workflow;
    let mut standing_parts = if rules_loaded && matches!(editor, EditorFormat::Claude) {
        vec![base_context]
    } else {
        vec![core, base_context]
    };

    if !matches!(editor, EditorFormat::Claude) {
        standing_parts.push(MISSING_LIFECYCLE_COMPENSATION.to_string());
    }

    let mut context_parts = vec![standing_filter(standing_parts.join("\n\n"))];

    if let Some(save_guidance) = save_intent::guidance_for_input(input) {
        context_parts.push(save_guidance);
    }

    context_parts.join("\n\n")
}

fn compact_one_line(value: &str, max_chars: usize) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

pub(super) fn hook_project_routing_needs_attention(routing: &Value) -> bool {
    let status = routing
        .get("status")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    // Quiet, resolved statuses never warrant a reminder — resolved_by_folder
    // intentionally ships its candidate, so it must not fall through to the
    // missing-current-project fallback below.
    if matches!(status.as_str(), "confirmed" | "resolved_by_folder") {
        return false;
    }
    let status_needs_attention = matches!(
        status.as_str(),
        "ambiguous"
            | "uncertain"
            | "missing_project"
            | "needs_project_selection"
            | "needs_project_setup"
            | "needs_workspace_selection"
            | "project_missing"
            | "switch_suggested"
            | "unresolved"
    );
    let project_switch_signal = routing
        .get("project_switch_signal")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let has_candidates = routing
        .get("candidates")
        .and_then(|value| value.as_array())
        .map(|values| !values.is_empty())
        .unwrap_or(false);
    let missing_current_project = routing
        .get("current_project_id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none();

    status_needs_attention || project_switch_signal || (missing_current_project && has_candidates)
}

fn hook_project_routing_notice(data: &Value) -> Option<String> {
    let routing = data.get("project_routing")?;
    if !hook_project_routing_needs_attention(routing) {
        return None;
    }

    let status = routing
        .get("status")
        .and_then(|value| value.as_str())
        .unwrap_or("unresolved");
    let action = routing
        .get("suggested_action")
        .and_then(|value| value.as_str())
        .unwrap_or(
            "Resolve project scope before project-scoped search, memory, session, skill, indexing, or capture calls.",
        );

    let mut parts = vec![format!("[PROJECT_ROUTING] status={status}")];
    if let Some(reason) = routing.get("reason").and_then(|value| value.as_str()) {
        if !reason.trim().is_empty() {
            parts.push(format!("reason={}", compact_one_line(reason, 180)));
        }
    }
    if let Some(project_name) = routing
        .get("current_project_name")
        .and_then(|value| value.as_str())
    {
        parts.push(format!(
            "current_project={}",
            compact_one_line(project_name, 80)
        ));
    }
    if let Some(project_id) = routing
        .get("current_project_id")
        .and_then(|value| value.as_str())
    {
        parts.push(format!("current_project_id={project_id}"));
    }
    if let Some(folder_path) = routing.get("folder_path").and_then(|value| value.as_str()) {
        parts.push(format!("folder={}", compact_one_line(folder_path, 120)));
    }
    parts.push(format!("action={}", compact_one_line(action, 220)));

    if let Some(candidates) = routing.get("candidates").and_then(|value| value.as_array()) {
        let rendered = candidates
            .iter()
            .take(3)
            .map(|candidate| {
                let name = candidate
                    .get("project_name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("Unnamed project");
                let id = candidate
                    .get("project_id")
                    .and_then(|value| value.as_str())
                    .map(|value| format!(" id={value}"))
                    .unwrap_or_default();
                let score = candidate
                    .get("score")
                    .and_then(|value| value.as_f64())
                    .map(|value| format!(" score={value:.2}"))
                    .unwrap_or_default();
                format!("{}{}{}", compact_one_line(name, 80), id, score)
            })
            .collect::<Vec<_>>()
            .join(" | ");
        if !rendered.is_empty() {
            parts.push(format!("candidates={rendered}"));
        }
    }

    Some(parts.join(" "))
}

struct ApiConfig {
    api_key: String,
    api_url: String,
    workspace_id: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
    /// The prompt, collapsed and capped, so the turn checks in for coordination.
    task_summary: Option<String>,
    /// The ContextStream session `init` named for this host session, so the
    /// hook and the agent's own `context()` calls share one coordination identity.
    coordination_session_id: Option<String>,
    /// Agent handle (e.g. `cc-qa`, `mcp-eng2`) for direct recipient targeting.
    agent_name: Option<String>,
    /// Human-readable agent title (spaces allowed, e.g. `"Lead Architect"`).
    agent_title: Option<String>,
    /// Transcripts are off here: the API makes no title of the prompt.
    transcripts_off: bool,
    /// What the person said about saving this conversation, as the hooks know
    /// it (`super::save_choice`).
    said: Option<super::save_choice::Choice>,
    /// What the hooks do with a stop from the Agent Hub, and when the person
    /// last typed (`super::orders`).
    orders: super::orders::Says,
}

/// What the API answers the prompt hook.
struct Fetched {
    context: String,
    /// That a person wrote something to the agent (`super::orders`).
    to_read: Option<String>,
}

/// The hook context as the prompt hook has it.
enum HookContext {
    /// The API's: its notices count as delivered once it is printed.
    Fetched(Fetched),
    /// The static reminder: no credentials, or the API failed or answered an
    /// error within its own time.
    Fallback,
}

/// What the prompt's answer is put together from, the same for each version
/// of it the hook publishes.
struct Composer<'a> {
    editor: EditorFormat,
    codex: bool,
    input: &'a Value,
    workflow: &'a str,
    rules_loaded: bool,
    /// Claude Code's answer may add nothing (see `handle`).
    may_be_empty: bool,
}

/// What this prompt tells the person besides the assistant's text, each once.
#[derive(Default)]
struct Notices {
    /// Indexing paused because the account is out of credits.
    credit: Option<mcp_client::credit_hold::CreditHold>,
    /// Messages of this conversation that the API refused to save.
    unsaved: Option<Arc<super::transcript_capture::Unsaved>>,
}

impl Notices {
    /// What the assistant is told of them, before the rest of the text.
    fn assistant_context(&self) -> Vec<String> {
        let credit = self
            .credit
            .as_ref()
            .map(super::credit_notice::assistant_context);
        let unsaved = self
            .unsaved
            .as_ref()
            .map(|unsaved| unsaved.assistant_context());
        credit.into_iter().chain(unsaved).collect()
    }

    /// What the person reads, where the editor shows a hook's message.
    fn user_message(&self) -> Option<String> {
        let credit = self.credit.as_ref().map(super::credit_notice::user_message);
        let unsaved = self.unsaved.as_ref().map(|unsaved| unsaved.user_message());
        let lines: Vec<String> = credit.into_iter().chain(unsaved).collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

impl Composer<'_> {
    /// The workflow, `context` and the lifecycle note (the standing text,
    /// through `standing_filter`), then the guidance chosen from the prompt.
    fn message(&self, context: &str, standing_filter: impl FnOnce(String) -> String) -> String {
        build_context_message_from(
            self.editor,
            self.workflow.to_string(),
            context.to_string(),
            self.input,
            self.rules_loaded,
            standing_filter,
        )
    }

    /// The answer's text: `message` after the notices, the ContextAgents
    /// hint and the hook init's note.
    fn text(
        &self,
        message: String,
        notices: &Notices,
        hint: Option<&str>,
        note: Option<&str>,
    ) -> Option<String> {
        let mut combined = message;
        for notice in notices.assistant_context().iter().rev() {
            combined = format!("{notice}\n\n{combined}");
        }
        // The ContextAgents call goes first: it is the one thing to do before the work starts.
        if let Some(hint) = hint {
            combined = format!("{hint}\n\n{combined}");
        }
        // What the hook's `init` resolved opens the text: the model reads it
        // before anything that would make it call init itself, and the API's
        // opening line no longer tells it to call init or context first.
        if let Some(note) = note {
            combined = format!(
                "{note}\n\n{}",
                super::hook_init::with_note_opening(&combined)
            );
        }
        if self.codex {
            combined = super::session_start::without_claude_tool_prefix(&combined);
        }
        // Everything this prompt would have carried is in the session already
        // (the session-start hook printed it a moment ago): nothing is added.
        Some(combined).filter(|text| !self.may_be_empty || !text.trim().is_empty())
    }

    /// The answer that prints `text`, with the notices for the person.
    fn answer(&self, text: Option<String>, notices: &Notices) -> Result<Answer> {
        Ok(Answer::new(editor_line(
            self.editor,
            text,
            notices.user_message(),
        )?))
    }
}

/// The context's part of the answer, and what printing it records.
struct ContextPart {
    message: String,
    records: Vec<Record>,
}

/// Handle the UserPromptSubmit hook.
///
/// Fast path: call /api/v1/context/hook (Redis-cached, ~20-50ms).
/// Fallback: output static reminder if API unavailable.
///
/// What the answer records (standing lines shown in this window, notices
/// delivered, agents suggested, the credit notice told, the init gate down)
/// is recorded once the answer has been printed, by whichever prints it,
/// the hook or its deadline (`super::answer`).
pub async fn handle() -> Result<()> {
    let started = answer::process_started();
    let input: Value = super::folder::stdin_json_or(serde_json::json!({}));
    // A client with hook names of its own (`super::host`) sends its own
    // fields and takes its own answer; the handler reads Claude Code's.
    let input = super::host::adapt_input(input);
    let named = super::host::named_host();
    // Codex takes Claude Code's answer for this event, with its own limit on
    // the text's size and its own names for the tools.
    super::note_hook_input(&input);
    let codex = super::input_is_codex(&input);
    let editor = if named.is_some() {
        EditorFormat::Claude
    } else {
        detect_editor(&input)
    };
    let reminder_enabled = std::env::var("CONTEXTSTREAM_REMINDER_ENABLED")
        .map(|v| v != "false")
        .unwrap_or(true);
    // The prompt goes to the session's transcript queue first, on a thread
    // of its own, before the deadline is set (`queue_the_prompt`). Not for
    // Codex or a named client: no hook of ours hears its replies, so the
    // transcript would hold a session's prompts alone.
    let (queued_prompt, kept_setting) = if reminder_enabled && !codex && named.is_none() {
        queue_the_prompt(&input, editor).unzip()
    } else {
        (None, None)
    };
    // Codex and the clients with hook names of their own wait as released
    // (`mid_run_notices::hook_state_wait`), and so do the editors that give
    // the hook no time limit; Claude Code's and Cursor's prompt hooks answer
    // by their deadline.
    let budget = prompt_hook_budget();
    let deadline =
        (!codex && named.is_none() && stops_the_prompt_hook(editor)).then(|| started + budget);
    if let Some(deadline) = deadline {
        let _ = MARGIN.set(answer_margin(budget));
        answer::publish(empty_answer(editor));
        answer::answer_by(deadline, answer::process_end(started, deadline));
    }
    // What the deadline prints if it comes first. Only a hook with a
    // deadline builds it: a named client's answer is rendered once, to be
    // printed (`super::host::render` claims it).
    let publish = |answer: &dyn Fn() -> Result<Answer>| {
        if deadline.is_some() {
            if let Ok(answer) = answer() {
                answer::publish(answer);
            }
        }
    };
    // The person spoke: this session's waiting runs are at work again. The
    // record waits for the run's state within the hook's budget (Codex,
    // Droid, Qwen Code, Gemini CLI, Copilot CLI and Kimi Code: as long as it
    // takes, as before), and ends before the deadline, so that a prompt
    // the lock kept out is left beside it as a marker.
    super::run_progress::prompt_submitted_within(
        &input,
        &extract_cwd(&input),
        super::mid_run_notices::hook_state_wait(&input)
            .map(|wait| wait_before_answer(deadline, wait)),
    );
    // Whatever they stopped on the Agent Hub before goes on now.
    let orders = super::orders::prompt_submitted(
        &input,
        &extract_cwd(&input),
        super::mid_run_notices::hook_state_wait(&input)
            .map(|wait| wait_before_answer(deadline, wait)),
    );

    if !reminder_enabled {
        answer::give(empty_answer(editor));
        return Ok(());
    }

    let cwd = extract_cwd(&input);

    // Mark this prompt as requiring a first `context(...)` tool call so
    // PreToolUse can enforce it before non-simple MCP operations. The mark
    // is kept by folder, and neither Codex nor a named client has a hook
    // that enforces it: their prompt must not set it for a Claude Code
    // session in the same folder.
    if supports_hard_first_call_enforcement(editor) && !codex && named.is_none() {
        prompt_state::cleanup_stale(180);
        prompt_state::mark_context_required(&cwd);
    }

    super::mid_run_notices::observe_session_context(&input, &cwd);
    let resolved_scope = super::mid_run_notices::resolve_hook_scope(&input, &cwd);
    super::hook_rules::on_prompt(&input, &cwd);
    let mut config = load_config(&cwd);
    // The folder's scope, with what was resolved for the session (a
    // scratch-folder session takes the repository scope its prompt, brief,
    // or tool calls point at): `mid_run_notices::context_scope`, which the
    // other hooks that save the session's transcript read.
    (config.workspace_id, config.project_id) = super::mid_run_notices::with_resolved_scope(
        (config.workspace_id.take(), config.project_id.take()),
        &resolved_scope.config,
        &cwd,
    );
    let effective_folder = resolved_scope.effective_folder_path;
    config.session_id = extract_session_id(&input);
    config.said = super::save_choice::said(&input);
    config.orders = orders;
    if coordination_checkin_enabled() {
        config.task_summary = prompt_task_summary(&input);
        config.coordination_session_id = config
            .session_id
            .as_deref()
            .and_then(super::durable_capture::session_api_session_id);
        config.agent_name = resolved_scope.agent_name;
        config.agent_title = resolved_scope.agent_title;
        config.transcripts_off = config.task_summary.is_some()
            && !match kept_setting {
                // The thread that queues the prompt read it already. Where the
                // disk is so slow that it has not, the prompt is not known to
                // be kept: no title now, and one with the next prompt.
                Some(setting) => setting
                    .recv_timeout(wait_before_answer(deadline, SETTING_WAIT))
                    .unwrap_or(false),
                None => super::common::keeps_transcripts(&input, &cwd),
            };
    }

    // Standing text goes to a session once per window, not with every prompt.
    // Only for the Claude Code and Codex format: both run the session-start
    // hook that makes the next prompt full again after a compaction. Editors
    // without that hook keep getting everything with every prompt.
    // The workflow is in Claude Code's or Codex's session already when its
    // global rules file holds the block, and for Codex and the named clients
    // when the project rules file they read in this folder does (see
    // `session_start`).
    let rules_loaded = matches!(editor, EditorFormat::Claude)
        && if let Some(client) = named {
            client.rules_are_loaded(Path::new(&cwd))
        } else if codex {
            crate::setup::codex_rules_are_loaded(Path::new(&cwd))
        } else {
            crate::setup::claude_code_rules_are_loaded()
        };
    let workflow = match named {
        Some(client) => client.workflow_reminder(),
        None => {
            let harness_id = if codex {
                HarnessId::Codex
            } else {
                editor.harness_id()
            };
            build_harness_teaching(Some(harness_id), HarnessTeachingDelivery::HookReminder)
                .rendered_guidance
        }
    };
    let workflow = with_folder_init_line(editor, named.is_some() || codex, &cwd, workflow);
    // How long a record made after the answer waits for the session's state:
    // as long as it takes for the clients that wait as released (Codex, the
    // named clients), `RECORD_LOCK_WAIT` for every other.
    let record_wait = super::mid_run_notices::hook_state_wait(&input).map(|_| RECORD_LOCK_WAIT);
    let composer = Composer {
        editor,
        codex,
        input: &input,
        workflow: &workflow,
        rules_loaded,
        // Only for Claude Code, whose session-start hook records what it
        // printed; Codex, the clients with hook names of their own and the
        // other editors are written their text as before.
        may_be_empty: matches!(editor, EditorFormat::Claude) && !codex && named.is_none(),
    };

    let no_notices = Notices::default();

    // Try fast API call if we have credentials. Reconcile unflushed local
    // edits (P6 content freshness) concurrently with the context fetch, with a
    // tight deadline so the per-prompt fast path stays fast. The drain's own
    // cooldown makes the vast majority of prompts a cheap no-op. With a
    // deadline every wait below ends before the answer is due.
    let context_fut = async {
        let context = if config.api_key.is_empty() {
            HookContext::Fallback
        } else {
            match until_answer(
                deadline,
                fetch_hook_context(&config, editor, &input, &effective_folder, &cwd),
            )
            .await?
            {
                Some(fetched) => HookContext::Fetched(fetched),
                None => HookContext::Fallback,
            }
        };
        let (context, to_read, fetched) = match context {
            HookContext::Fetched(Fetched { context, to_read }) => (context, to_read, true),
            HookContext::Fallback => (fallback_reminder(), None, false),
        };
        // That goes first, and with every prompt it is due with: a client may
        // cut a long text at its end.
        let with_words = |message: String| match &to_read {
            Some(say) => format!("{say}\n\n{message}"),
            None => message,
        };
        // The API's notices, lessons and preferences the person was shown
        // count as delivered (a mid-run poll does not show them again). An
        // answer that carries no text showed none of them: the session is
        // still checked in, with nothing delivered.
        let delivered = |printed: String| -> Option<Record> {
            let input = input.clone();
            let cwd = cwd.clone();
            let printed = if answer_carries_text(editor) {
                printed
            } else {
                String::new()
            };
            fetched.then(|| -> Record {
                Arc::new(move || {
                    super::mid_run_notices::record_prompt_delivery(
                        &input,
                        &cwd,
                        &printed,
                        record_wait,
                    )
                })
            })
        };
        // What is ready now goes out if the deadline comes: the whole text,
        // then (once the session's window is read) the text it still needs.
        if deadline.is_some() {
            let mut printed = String::new();
            let message = with_words(composer.message(&context, |standing| {
                printed.clone_from(&standing);
                standing
            }));
            publish(&|| {
                composer
                    .answer(
                        composer.text(message.clone(), &no_notices, None, None),
                        &no_notices,
                    )
                    .map(|answer| answer.recording_all(delivered(printed.clone())))
            });
        }
        let mut printed = String::new();
        let mut standing_record = None;
        let message = composer.message(&context, |standing| {
            let shown = if matches!(editor, EditorFormat::Claude) {
                let (shown, record) =
                    super::mid_run_notices::plan_prompt_standing_text(&input, &cwd, standing);
                standing_record = record;
                shown
            } else {
                standing
            };
            printed.clone_from(&shown);
            shown
        });
        let message = with_words(message);
        let mut records: Vec<Record> = delivered(printed).into_iter().collect();
        if let Some(record) = standing_record {
            records.push(Arc::new(move || {
                record.make(record_wait);
            }));
        }
        publish(&|| {
            composer
                .answer(
                    composer.text(message.clone(), &no_notices, None, None),
                    &no_notices,
                )
                .map(|answer| answer.recording_all(records.clone()))
        });
        Some(ContextPart { message, records })
    };
    // Coaching loop: the reply the Stop hook kept is answered by this prompt.
    // Sent alongside the context fetch so the prompt path does not wait on it.
    // The reply is cleared once the server has it: a send that was cut leaves
    // it for the next prompt, and it goes again as the same turn with the
    // message it was first sent with (noted before the process ends, as the
    // server may have it).
    let coaching_fut = async {
        if !super::coaching_turn::enabled() || config.api_key.is_empty() {
            return;
        }
        let Some(session) = super::common::host_session_key(&input) else {
            return;
        };
        let Some(prompt) = input
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        else {
            return;
        };
        let Some(super::coaching_turn::KeptReply {
            reply,
            turn_number,
            sent_with,
        }) = super::coaching_turn::peek_reply(&session)
        else {
            return;
        };
        // Kept before the person said not to save the conversation.
        if super::save_choice::is_not_saved(&input) {
            let wait = wait_before_answer(deadline, RECORD_LOCK_WAIT);
            super::coaching_turn::settle_reply(&session, &reply, wait);
            return;
        }
        let first_send = sent_with.is_none();
        let message = sent_with.unwrap_or_else(|| prompt.to_string());
        let unsettled = Arc::new(Mutex::new(first_send.then(|| message.clone())));
        if first_send {
            let unsettled = unsettled.clone();
            let session = session.clone();
            let reply = reply.clone();
            answer::wait_before_ending(Arc::new(move || {
                let message = unsettled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(message) = message {
                    super::coaching_turn::note_unsettled_send(
                        &session,
                        &reply,
                        &message,
                        RECORD_LOCK_WAIT,
                    );
                }
            }));
        }
        let sent = until_answer(
            deadline,
            super::coaching_turn::send(
                &super::coaching_turn::Destination {
                    api_url: &config.api_url,
                    api_key: &config.api_key,
                    workspace_id: config.workspace_id.as_deref(),
                    project_id: config.project_id.as_deref(),
                },
                &super::coaching_turn::Turn {
                    session_id: &session,
                    turn_number,
                    user_message: &message,
                    assistant_message: &reply,
                },
            ),
        )
        .await;
        // The lock wait holds the runtime's one thread: it ends before the
        // answer, and a reply not cleared is sent again with the next prompt.
        if sent == Some(true) {
            unsettled
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            super::coaching_turn::settle_reply(
                &session,
                &reply,
                wait_before_answer(deadline, RECORD_LOCK_WAIT),
            );
        }
    };
    // ContextAgents: when the request fits one and the workspace's automatic runs are on,
    // the call that starts it. Nothing is read unless the request fits a moment. The
    // suggestion is recorded once it has been printed, in a ledger the person's other
    // clients on this machine share: an answer that carries no text (Cursor, Windsurf)
    // neither shows nor records one.
    let contextagents_fut = async {
        if !answer_carries_text(editor) {
            return None;
        }
        let prompt = input
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !is_harness_notification(prompt))?;
        let fitting = mcp_tools::domains::slipstream::moments::prompt_moments(prompt);
        let tool = match editor {
            EditorFormat::Claude => super::contextagents::CLAUDE_AGENTS_TOOL,
            _ => "agents",
        };
        until_answer(
            deadline,
            super::contextagents::hint_unrecorded(
                &super::contextagents::HookScope {
                    api_url: &config.api_url,
                    api_key: &config.api_key,
                    workspace_id: config.workspace_id.as_deref(),
                    project_id: config.project_id.as_deref(),
                    folder: &effective_folder,
                },
                &fitting,
                Some(prompt),
                mcp_tools::domains::slipstream::auto::Trigger::Request,
                tool,
            ),
        )
        .await
        .flatten()
    };
    // Hand the queue to the detached sender with the same scope as context.
    // Wait for the local write off the runtime thread so neither it nor an
    // inline fallback on spawn failure can stall the context request.
    let transcript_fut = async {
        let Some(queued_prompt) = queued_prompt else {
            return;
        };
        let budget = wait_before_answer(deadline, super::transcript_capture::PROMPT_CAPTURE_BUDGET);
        if budget < super::transcript_capture::MIN_REQUEST_TIMEOUT {
            return;
        }
        let has_deadline = deadline.is_some();
        // The session's transcript is saved where its context comes from:
        // with the workspace and project the context request is made with,
        // and nothing else that names one.
        let scope = (config.workspace_id.clone(), config.project_id.clone());
        super::dirty_drain::off_runtime(budget, move || async move {
            let waited = Instant::now();
            // Its thread began with the hook: as a rule, done long since.
            let Ok((mut transcript_config, prompt)) = queued_prompt.recv_timeout(budget) else {
                return;
            };
            (transcript_config.workspace_id, transcript_config.project_id) = scope;
            super::transcript_capture::send_user_prompt(
                &transcript_config,
                prompt,
                budget.saturating_sub(waited.elapsed()),
                has_deadline,
            )
            .await;
        })
        .await;
    };

    // Opt-in prototype (ticket f2ef22bd, `CONTEXTSTREAM_HOOK_INIT=on`): for a
    // Claude Code session whose init gate is still up, the session's own MCP
    // server runs `init` with the message, beside the hook's other calls, so
    // the model does not write the call. Nothing is printed when there is no
    // such server or the call fails; the model then calls init.
    let hook_init_fut = async {
        if !super::hook_init::enabled()
            || !matches!(editor, EditorFormat::Claude)
            || codex
            || named.is_some()
            || !prompt_state::is_session_init_required(&cwd, &input)
        {
            return None;
        }
        let host_session = super::common::host_session_key(&input)?;
        let prompt = input
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !is_harness_notification(prompt))?;
        let scope = super::common::ApiConfig {
            api_key: config.api_key.clone(),
            api_url: config.api_url.clone(),
            workspace_id: config.workspace_id.clone(),
            project_id: config.project_id.clone(),
        };
        until_answer(
            deadline,
            super::hook_init::run(&host_session, &scope, &effective_folder, prompt),
        )
        .await
        .flatten()
    };

    // MachineStream: a person back at an open session after a break starts
    // waking the checkout's machine now, in a process of its own, so the
    // agent's first remote command does not wait for it to resume. Only for
    // a person's message (no harness notification, no empty turn), and at
    // most once per hosted run (`prewarm::on_prompt`). Its reads run on a
    // thread of their own and print nothing. That thread is started here,
    // just before the context request, and is never joined or waited for:
    // the answer goes out when the hook's own work below is done, no later
    // than without the wake. Reads still running when the hook ends stop
    // with it, and that message wakes nothing; a read the kernel holds (some
    // FUSE mounts) can keep the process, though not its answer, until it
    // returns.
    if super::transcript_capture::extract_verbatim_user_prompt(&input).is_some() {
        super::prewarm::on_prompt(cwd.clone());
    }

    let (context, _, (), contextagents, (), hook_init_note) = tokio::join!(
        context_fut,
        super::dirty_drain::drain_best_effort(wait_before_answer(
            deadline,
            std::time::Duration::from_secs(2)
        )),
        coaching_fut,
        contextagents_fut,
        transcript_fut,
        hook_init_fut,
    );
    // The API did not answer in the time the deadline left: nothing is
    // added, as the deadline itself would answer, and nothing is recorded.
    let Some(ContextPart {
        message,
        mut records,
    }) = context
    else {
        answer::give(empty_answer(editor));
        return Ok(());
    };
    let hint = contextagents
        .as_ref()
        .map(|suggested| suggested.text.as_str());
    if let Some(suggested) = contextagents.as_ref() {
        let record = suggested.record.clone();
        records.push(Arc::new(move || record.make()));
    }
    if hook_init_note.is_some() {
        // The session is initialized and the model has the note: no gate
        // holds its tools back.
        let input = input.clone();
        let cwd = cwd.clone();
        records.push(Arc::new(move || {
            prompt_state::clear_session_init_required_waiting(&cwd, &input, Some(RECORD_LOCK_WAIT));
            prompt_state::clear_context_required(&cwd);
        }));
    }
    let note = hook_init_note.as_deref();
    publish(&|| {
        composer
            .answer(
                composer.text(message.clone(), &no_notices, hint, note),
                &no_notices,
            )
            .map(|answer| answer.recording_all(records.clone()))
    });

    // Indexing paused because the account is out of credits: told once, and
    // marked told once printed. The holds file's lock is kept from the read
    // to the mark, so no other prompt tells it meanwhile. With a deadline the
    // wait for the lock may run to it: the answer without the notice is
    // published, and the deadline prints that. An answer that carries no
    // text (Cursor, Windsurf) leaves it for one that does. Its record runs
    // first after the print: the others may wait for other hooks (with no
    // limit for Codex and the named clients), and the sync bridge waits for
    // the holds file's lock with no limit.
    let credit_wait = deadline.map_or(super::credit_notice::LOCK_WAIT, |deadline| {
        deadline.saturating_duration_since(Instant::now())
    });
    let credit = answer_carries_text(editor)
        .then(|| super::credit_notice::peek(&cwd, credit_wait))
        .flatten()
        .map(|notice| Arc::new(Mutex::new(Some(notice))));
    let hold = credit.as_ref().and_then(|notice| {
        notice
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|notice| notice.hold().clone())
    });
    if let Some(notice) = credit.clone() {
        records.insert(
            0,
            Arc::new(move || {
                let taken = notice
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(notice) = taken {
                    notice.mark_told(chrono::Utc::now());
                }
            }),
        );
    }
    // Messages of this conversation were refused: told by the first prompt
    // after it, and marked told once printed. Reading it waits for no lock.
    let unsaved = answer_carries_text(editor)
        .then(|| super::transcript_capture::unsaved(&input))
        .flatten()
        .map(Arc::new);
    if let Some(unsaved) = unsaved.clone() {
        records.push(Arc::new(move || unsaved.mark_told()));
    }
    let notices = Notices {
        credit: hold,
        unsaved,
    };
    let text = composer.text(message, &notices, hint, note);
    answer::give(composer.answer(text, &notices)?.recording_all(records));
    Ok(())
}

/// A prompt the transcript keeps, in the session's transcript queue, and the
/// transcript settings it was queued with: the key the context is asked with,
/// and whether transcripts are saved. It is sent with the scope the context
/// request is made with (`transcript_fut`).
type QueuedPrompt = (
    super::common::TranscriptHookConfig,
    super::transcript_capture::Recorded,
);

/// How long the context request waits to hear whether transcripts are saved
/// here, from the thread that reads the setting ([`queue_the_prompt`]).
const SETTING_WAIT: Duration = Duration::from_millis(100);

/// Put the prompt in the session's transcript queue, on a thread of its own
/// started now, before the hook's deadline is set: the hook sends it later
/// (`transcript_fut`), and a prompt it does not send waits there for the next
/// hook. The process does not end before the prompt is queued, whoever ends
/// it, short of the latest it ends inside the editor's own limit
/// (`answer::hold_the_end`): it is local file work, and nothing the hook
/// waits for on its own thread (the run's lock, the folder's scope, the
/// disk) comes before it. The capture used to begin only when the hook got
/// to its requests, and on a slow machine the deadline ended the process
/// before then, and the prompt was lost. What came of it, once queued, and,
/// before that, whether transcripts are saved here: `None` when no thread
/// could be started.
fn queue_the_prompt(
    input: &Value,
    editor: EditorFormat,
) -> Option<(
    std::sync::mpsc::Receiver<QueuedPrompt>,
    std::sync::mpsc::Receiver<bool>,
)> {
    let hold = answer::hold_the_end();
    let (queued, receiver) = std::sync::mpsc::channel::<QueuedPrompt>();
    let (kept, setting) = std::sync::mpsc::channel::<bool>();
    let input = input.clone();
    let client = editor.as_api_str();
    std::thread::Builder::new()
        .name("contextstream-transcript-queue".to_string())
        .spawn(move || {
            let _hold = hold;
            let config = super::common::session_transcript_hook_config(
                &input,
                &extract_cwd(&input),
                "CONTEXTSTREAM_USER_PROMPT_SAVE_TRANSCRIPT",
                true,
            );
            let save_transcript = super::common::saves(&input, || config.save_transcript_default);
            let _ = kept.send(save_transcript);
            if !save_transcript || config.api_key.is_empty() {
                return;
            }
            if let Some(prompt) =
                super::transcript_capture::queue_user_prompt(&config, &input, Some(client))
            {
                let _ = queued.send((config, prompt));
            }
        })
        .ok()?;
    Some((receiver, setting))
}

/// Body for POST /api/v1/context/hook. The prompt's summary rides along so the
/// server checks this session in for live coordination on every turn, without
/// relying on the model to call `context()`. `client` is who runs the hook,
/// where `editor` does not say it ([`super::client_name`]). `cwd` is the folder
/// the scope is read for (the repository a scratch session works on);
/// `working_dir` is the session's own folder, whose branch it is on.
fn hook_context_body(
    config: &ApiConfig,
    editor: EditorFormat,
    client: Option<&str>,
    cwd: &str,
    working_dir: &str,
) -> serde_json::Map<String, Value> {
    let mut body = serde_json::Map::new();
    if let Some(ref ws_id) = config.workspace_id {
        body.insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }
    if let Some(ref proj_id) = config.project_id {
        body.insert("project_id".to_string(), Value::String(proj_id.clone()));
    }
    if let Some(ref session_id) = config.session_id {
        body.insert("session_id".to_string(), Value::String(session_id.clone()));
        body.insert(
            "host_session_id".to_string(),
            Value::String(session_id.clone()),
        );
    }
    body.insert(
        "hook_type".to_string(),
        Value::String("user_prompt_submit".to_string()),
    );
    if !cwd.trim().is_empty() {
        body.insert("folder_path".to_string(), Value::String(cwd.to_string()));
        if let Some(repo_name) = Path::new(cwd.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
        {
            body.insert(
                "repo_name".to_string(),
                Value::String(repo_name.to_string()),
            );
        }
    }
    body.insert(
        "editor".to_string(),
        Value::String(editor.as_api_str().to_string()),
    );
    body.insert(
        "harness".to_string(),
        Value::String(editor.as_api_str().to_string()),
    );
    if let Some(client) = client {
        body.insert("client_name".to_string(), Value::String(client.to_string()));
    }
    body.insert("transport".to_string(), Value::String("hook".to_string()));
    if let Some(ref summary) = config.task_summary {
        body.insert("task_summary".to_string(), Value::String(summary.clone()));
        if config.transcripts_off {
            body.insert("transcripts_off".to_string(), Value::Bool(true));
        }
    }
    // The API knows the word by the session id the agent's call named, and
    // hears it here for the editor's.
    if let Some(save) = config.said.as_ref().and_then(|said| said.to_tell()) {
        body.insert("save_choice".to_string(), Value::Bool(save));
    }
    if let Some(ref session) = config.coordination_session_id {
        body.insert(
            "coordination_session_id".to_string(),
            Value::String(session.clone()),
        );
    }
    if let Some(ref agent_name) = config.agent_name {
        body.insert("agent_name".to_string(), Value::String(agent_name.clone()));
    }
    // The Agent Hub names the session by its branch when it has no name: the
    // branch of the folder the session works in (a worktree's, for a session
    // in one), not of the repository its scope was read for, and none where
    // Git capture is off.
    if let Some(branch) = super::git_common::branch_to_send(working_dir) {
        body.insert("git_branch".to_string(), Value::String(branch));
    }
    if let Some(ref agent_title) = config.agent_title {
        body.insert(
            "agent_title".to_string(),
            Value::String(agent_title.clone()),
        );
        body.insert("title".to_string(), Value::String(agent_title.clone()));
        if let Some(role) = mcp_client::agent_handle::infer_role_from_title(agent_title) {
            body.insert("agent_role".to_string(), Value::String(role.to_string()));
            body.insert("role".to_string(), Value::String(role.to_string()));
        }
    }
    if let Some(device_id) = mcp_client::ContextStreamClient::local_machine_id() {
        body.insert("device_id".to_string(), Value::String(device_id));
    }
    if let Some(device_name) = mcp_client::agent_handle::local_device_name() {
        body.insert("device_name".to_string(), Value::String(device_name));
    }
    body.insert(
        "device_os".to_string(),
        Value::String(mcp_client::agent_handle::local_device_os().to_string()),
    );
    body.insert("consume_notices".to_string(), Value::Bool(false));
    config.orders.add_to(&mut body);

    body
}

/// `CONTEXTSTREAM_COORDINATION_CHECKIN=false` keeps prompts out of the hook request.
fn coordination_checkin_enabled() -> bool {
    !std::env::var("CONTEXTSTREAM_COORDINATION_CHECKIN").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// A turn the harness starts on its own to report a background task (Claude
/// Code's `<task-notification>` block), not a request from the person.
fn is_harness_notification(prompt: &str) -> bool {
    prompt.contains("<task-notification>")
        || prompt.contains("SYSTEM NOTIFICATION - NOT USER INPUT")
}

/// The turn's prompt as a single line, its credentials masked, capped at the
/// 500 characters the server keeps for a coordination summary. A harness notification is no summary:
/// the server keeps the session's last one. Sent as the task, "background
/// command completed (exit code 0)" made unrelated agents look alike, and the
/// coordination judge paired them on it.
fn prompt_task_summary(input: &Value) -> Option<String> {
    let prompt = input.get("prompt").and_then(Value::as_str)?;
    if is_harness_notification(prompt) {
        return None;
    }
    let masked = super::common::scrub_credential_tokens(prompt);
    let collapsed = masked.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then(|| collapsed.chars().take(500).collect())
}

/// Fetch hook context from the fast /api/v1/context/hook endpoint.
/// Returns None if the API is unreachable or returns an error.
async fn fetch_hook_context(
    config: &ApiConfig,
    editor: EditorFormat,
    input: &Value,
    cwd: &str,
    working_dir: &str,
) -> Option<Fetched> {
    let url = format!("{}/api/v1/context/hook", config.api_url);
    let client = super::client_name(input);
    let body = hook_context_body(config, editor, client, cwd, working_dir);
    let asked = super::mid_run_notices::now_unix_ms();

    let response = super::api_http_client()
        .post(&url)
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&body)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let data: Value = response.json().await.ok()?;
    let payload = data.get("data")?;
    if let Some(saving) = payload.get("saving").cloned() {
        let (input, said) = (input.clone(), config.said.clone());
        answer::after_the_answer(Arc::new(move || {
            super::save_choice::answered(&input, said.as_ref(), &saving);
        }));
    }
    let mut to_read = None;
    if let Some(orders) = super::orders::Order::all_in(payload) {
        to_read = super::orders::to_read(input, working_dir, &orders);
        let (input, working_dir) = (input.clone(), working_dir.to_string());
        answer::after_the_answer(Arc::new(move || {
            super::orders::answered(&input, &working_dir, &orders, asked);
        }));
    }
    let mut context = payload
        .get("context")
        .and_then(|c| c.as_str())
        .map(String::from)?;
    if !context.contains("[PROJECT_ROUTING]") {
        if let Some(notice) = hook_project_routing_notice(payload) {
            context.push('\n');
            context.push_str(&notice);
        }
    }
    Some(Fetched { context, to_read })
}

// ============================================================================
// Config Loading
// ============================================================================

fn load_config(cwd: &str) -> ApiConfig {
    // The key and address the context is asked with, which the session's
    // transcripts go with too (`common::prompt_hook_credentials`).
    let (api_key, api_url) = super::common::prompt_hook_credentials(cwd);
    // The session's scope as every hook reads it (`common::hook_scope`).
    let (workspace_id, project_id) = super::common::hook_scope(cwd);

    ApiConfig {
        api_key,
        api_url,
        workspace_id,
        project_id,
        session_id: None,
        task_summary: None,
        coordination_session_id: None,
        agent_name: None,
        agent_title: None,
        transcripts_off: false,
        said: None,
        orders: super::orders::Says::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_hooks_deadline_stays_inside_claude_codes_five_seconds() {
        assert_eq!(prompt_hook_budget_from(None, true), Duration::from_secs(3));
        assert_eq!(
            prompt_hook_budget_from(Some("soon"), true),
            Duration::from_secs(3)
        );
        assert_eq!(
            prompt_hook_budget_from(Some(" 1200 "), true),
            Duration::from_millis(1200)
        );
        assert_eq!(
            prompt_hook_budget_from(Some("60000"), true),
            Duration::from_millis(4500)
        );
        assert_eq!(
            prompt_hook_budget_from(Some("0"), true),
            Duration::from_millis(500)
        );
        // Where the process's start is not read, the default is a second
        // shorter; a budget that is set is kept.
        assert_eq!(prompt_hook_budget_from(None, false), Duration::from_secs(2));
        assert_eq!(
            prompt_hook_budget_from(Some("soon"), false),
            Duration::from_secs(2)
        );
        assert_eq!(
            prompt_hook_budget_from(Some(" 1200 "), false),
            Duration::from_millis(1200)
        );
        // Every budget leaves the waits most of it.
        assert_eq!(answer_margin(Duration::from_secs(3)), ANSWER_MARGIN);
        assert_eq!(
            answer_margin(Duration::from_millis(500)),
            Duration::from_millis(125)
        );
    }

    #[test]
    fn prompt_summary_is_one_capped_line() {
        let input = serde_json::json!({"prompt": "  Change order.total\n\tto integer cents  "});
        assert_eq!(
            prompt_task_summary(&input).as_deref(),
            Some("Change order.total to integer cents")
        );
        assert_eq!(
            prompt_task_summary(&serde_json::json!({"prompt": "   "})),
            None
        );
        assert_eq!(prompt_task_summary(&serde_json::json!({})), None);
        let long = serde_json::json!({"prompt": "word ".repeat(300)});
        assert_eq!(prompt_task_summary(&long).unwrap().chars().count(), 500);
        // Masked before the cut: what 500 characters leave of a token may no
        // longer look like one.
        let token = format!("{}{}", "ghp_", "a7Kq2Zr9".repeat(5));
        let cut = serde_json::json!({"prompt": format!("{}{token}", "word ".repeat(97))});
        let summary = prompt_task_summary(&cut).unwrap();
        assert!(summary.ends_with("word [redacted-crede"), "{summary}");
        let notification = serde_json::json!({"prompt": "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Background command \"Rust gate\" completed (exit code 0)</summary>\n</task-notification>"});
        assert_eq!(prompt_task_summary(&notification), None);
    }

    #[test]
    fn hook_request_carries_the_summary_only_when_present() {
        let mut config = ApiConfig {
            api_key: "key".to_string(),
            api_url: "https://api.example".to_string(),
            workspace_id: Some("ws".to_string()),
            project_id: None,
            session_id: Some("claude-session".to_string()),
            task_summary: None,
            coordination_session_id: None,
            agent_name: None,
            agent_title: None,
            transcripts_off: false,
            said: None,
            orders: crate::hook_handlers::orders::Says::default(),
        };
        let body = hook_context_body(&config, EditorFormat::Claude, None, "/repo", "/repo");
        assert!(!body.contains_key("task_summary"));
        assert!(!body.contains_key("client_name"));
        assert_eq!(body["session_id"], "claude-session");
        assert_eq!(body["hook_type"], "user_prompt_submit");

        config.task_summary = Some("Add free shipping when order.total is $50 or more".to_string());
        let body = hook_context_body(&config, EditorFormat::Claude, None, "/repo", "/repo");
        assert_eq!(
            body["task_summary"],
            "Add free shipping when order.total is $50 or more"
        );
        assert!(!body.contains_key("coordination_session_id"));

        config.coordination_session_id = Some("api-session-7".to_string());
        let body = hook_context_body(&config, EditorFormat::Claude, None, "/repo", "/repo");
        assert_eq!(body["coordination_session_id"], "api-session-7");
        assert_eq!(body["session_id"], "claude-session");

        // Codex takes Claude Code's answer and is an agent of its own.
        let codex = Some("codex");
        let body = hook_context_body(&config, EditorFormat::Claude, codex, "/repo", "/repo");
        assert_eq!(body["editor"], "claude");
        assert_eq!(body["client_name"], "codex");
    }

    #[test]
    fn the_prompt_hook_names_the_checkouts_branch_for_the_agent_hub() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().expect("a folder");
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/fix/hub\n").unwrap();
        let config = ApiConfig {
            api_key: "key".to_string(),
            api_url: "https://api.example".to_string(),
            workspace_id: Some("ws".to_string()),
            project_id: None,
            session_id: Some("claude-session".to_string()),
            task_summary: None,
            coordination_session_id: None,
            agent_name: None,
            agent_title: None,
            transcripts_off: false,
            said: None,
            orders: crate::hook_handlers::orders::Says::default(),
        };
        let repo = root.path().to_str().unwrap();
        let body = hook_context_body(&config, EditorFormat::Claude, None, repo, repo);
        assert_eq!(body["git_branch"], "fix/hub");
        let outside = tempfile::tempdir().expect("a folder");
        let outside = outside.path().to_str().unwrap();
        let body = hook_context_body(&config, EditorFormat::Claude, None, outside, outside);
        assert!(!body.contains_key("git_branch"));
    }

    #[test]
    fn detects_cline_like_editor_format() {
        let input = serde_json::json!({
            "hookName": "UserPromptSubmit",
            "workspaceRoots": ["/tmp/project"]
        });
        assert!(matches!(detect_editor(&input), EditorFormat::ClineLike));
    }

    #[test]
    fn detects_cursor_editor_format() {
        let input = serde_json::json!({
            "hook_event_name": "beforeSubmitPrompt"
        });
        assert!(matches!(detect_editor(&input), EditorFormat::Cursor));
    }

    #[test]
    fn canonical_prompt_event_keeps_context_for_claude_and_codex() {
        let input = serde_json::json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "imported-session",
            "turn_id": "codex-turn",
            "transcript_path": "/tmp/imported-claude.jsonl",
            "prompt": "Explain this module."
        });
        let editor = detect_editor(&input);
        assert_eq!(editor, EditorFormat::Claude);
        let message = build_context_message(editor, "base context".to_string(), &input);
        assert!(message.contains("base context"));
        assert!(!message.contains("partial hook support"));
    }

    #[test]
    fn non_claude_context_includes_lifecycle_compensation() {
        let input = serde_json::json!({});
        let message = build_context_message(EditorFormat::Cursor, "base".to_string(), &input);
        assert!(message.contains("partial hook support"));
        assert!(message.contains("[LESSONS_WARNING]"));
    }

    #[test]
    fn fallback_reminder_treats_lessons_as_mandatory() {
        let reminder = fallback_reminder();
        assert!(reminder.contains("[LESSONS_WARNING]"));
        assert!(reminder.contains("mandatory working instructions"));
    }

    #[test]
    fn instruction_alignment_requires_explicit_current_scope() {
        let reminder = fallback_reminder();
        for guidance in [reminder.as_str(), MISSING_LIFECYCLE_COMPENSATION] {
            assert!(guidance.contains(
                "workspace_id=\"<current_workspace_id>\", project_id=\"<current_project_id>\""
            ));
            assert!(guidance.contains("omit project_id intentionally for workspace-only"));
            assert!(!guidance.contains("instruct(action=\"get\", session_id=\"...\")"));
        }
    }

    #[test]
    fn continuation_guidance_stops_after_sufficient_auto_grounding() {
        let reminder = fallback_reminder();
        assert!(reminder.contains("do not immediately duplicate"));
        assert!(reminder.contains("absent, thin, stale, off-topic"));
        assert!(!reminder.contains("first, then call session(action=\"recall\""));

        assert!(MISSING_LIFECYCLE_COMPENSATION.contains("stop the continuation retrieval there"));
        assert!(MISSING_LIFECYCLE_COMPENSATION.contains("absent, thin, stale, off-topic"));
        assert!(!MISSING_LIFECYCLE_COMPENSATION.contains("when present; then"));
    }

    #[test]
    fn fallback_reminder_surfaces_project_routing_guardrail() {
        let reminder = fallback_reminder();
        assert!(reminder.contains("PROJECT ROUTING"));
        assert!(reminder.contains("[PROJECT_ROUTING]"));
        assert!(reminder.contains("needs_project_selection"));
    }

    #[test]
    fn fallback_reminder_surfaces_media_assets() {
        let reminder = fallback_reminder();
        assert!(reminder.contains("MEDIA ASSETS"));
        assert!(reminder.contains("photos/images"));
        assert!(reminder.contains("documents/PDFs"));
        assert!(reminder.contains("media(action=\"search\""));
        assert!(reminder.contains("media(action=\"index\""));
    }

    #[test]
    fn fallback_reminder_surfaces_code_health_graph_actions() {
        let reminder = fallback_reminder();
        assert!(reminder.contains("CODE HEALTH / DEPENDENCY RECOMMENDATIONS"));
        assert!(reminder.contains("graph(action=\"quality_trends\""));
        assert!(reminder.contains("graph(action=\"complexity_metrics\""));
        assert!(reminder.contains("graph(action=\"quality_snapshot\""));
    }

    #[test]
    fn lifecycle_compensation_surfaces_media_assets() {
        let input = serde_json::json!({});
        let message = build_context_message(EditorFormat::Cursor, "base".to_string(), &input);
        assert!(message.contains("Media assets"));
        assert!(message.contains("mcp__contextstream__media"));
        assert!(message.contains("media(action=\"list\""));
    }

    #[test]
    fn lifecycle_compensation_surfaces_code_health_graph_actions() {
        let input = serde_json::json!({});
        let message = build_context_message(EditorFormat::Cursor, "base".to_string(), &input);
        assert!(message.contains("Code Health/dependency recommendations"));
        assert!(message.contains("quality_freshness"));
        assert!(message.contains("complexity_metrics"));
    }

    #[test]
    fn lifecycle_compensation_surfaces_project_routing_guardrail() {
        let input = serde_json::json!({});
        let message = build_context_message(EditorFormat::Cursor, "base".to_string(), &input);
        assert!(message.contains("Project routing"));
        assert!(message.contains("[PROJECT_ROUTING]"));
        assert!(message.contains("needs_project_setup"));
    }

    #[test]
    fn hook_project_routing_notice_formats_structured_payload() {
        let data = serde_json::json!({
            "project_routing": {
                "status": "uncertain",
                "reason": "Folder matched multiple projects",
                "folder_path": "/tmp/workspace/app",
                "suggested_action": "Choose a candidate",
                "candidates": [{
                    "project_id": "22222222-2222-4222-8222-222222222222",
                    "project_name": "app",
                    "score": 0.91
                }]
            }
        });

        let notice = hook_project_routing_notice(&data).expect("routing notice");
        assert!(notice.contains("[PROJECT_ROUTING]"));
        assert!(notice.contains("status=uncertain"));
        assert!(notice.contains("Choose a candidate"));
        assert!(notice.contains("app"));
        assert!(notice.contains("score=0.91"));
    }

    #[test]
    fn hook_project_routing_quiet_statuses_stay_quiet() {
        // confirmed and resolved_by_folder must not surface a reminder even
        // with candidates present and no current project id — the fallback
        // clause below the status match must not catch them.
        for status in ["confirmed", "resolved_by_folder"] {
            let data = serde_json::json!({
                "project_routing": {
                    "status": status,
                    "reason": "folder_binding",
                    "suggested_action": "Continue with the current project scope.",
                    "candidates": [{
                        "project_id": "22222222-2222-4222-8222-222222222222",
                        "project_name": "app",
                        "score": 1.0
                    }]
                }
            });
            assert!(
                hook_project_routing_notice(&data).is_none(),
                "status {status} should stay quiet"
            );
        }
    }

    #[test]
    fn save_intent_guidance_is_appended_when_detected() {
        let input = serde_json::json!({
            "prompt": "Please save this decision for future reference."
        });
        let message = build_context_message(EditorFormat::Claude, "base".to_string(), &input);
        assert!(message.contains("[CONTEXTSTREAM DOCUMENT STORAGE]"));
    }

    #[test]
    fn the_standing_filter_never_sees_guidance_chosen_from_the_prompt() {
        let input = serde_json::json!({
            "prompt": "Please save this decision for future reference."
        });
        let mut seen = String::new();
        let message =
            build_context_message_with(EditorFormat::Claude, "base".to_string(), &input, |text| {
                seen = text;
                "[FILTERED]".to_string()
            });
        // The filter gets the workflow block and the hook context, nothing else.
        assert!(seen.starts_with("[CONTEXTSTREAM WORKFLOW "));
        assert!(seen.ends_with("\n\nbase"));
        assert!(!seen.contains("CONTEXTSTREAM DOCUMENT STORAGE"));
        // Whatever it returns, the prompt's own guidance follows.
        assert!(message.starts_with("[FILTERED]\n\n"));
        assert!(message.contains("CONTEXTSTREAM DOCUMENT STORAGE"));

        // A session that already carries the workflow is not told it again;
        // an editor that does not load the global rules file still is.
        let lean = build_context_message_for(
            EditorFormat::Claude,
            HarnessId::ClaudeCode,
            "base".to_string(),
            &input,
            true,
            |text| text,
        );
        assert!(lean.starts_with("base"), "{lean}");
        assert!(!lean.contains("[CONTEXTSTREAM WORKFLOW "), "{lean}");
        assert!(lean.contains("CONTEXTSTREAM DOCUMENT STORAGE"));
        // Codex sends Claude Code's event: the same holds for it.
        let codex = build_context_message_for(
            EditorFormat::Claude,
            HarnessId::Codex,
            "base".to_string(),
            &input,
            true,
            |text| text,
        );
        assert_eq!(codex, lean);
        let cursor = build_context_message_for(
            EditorFormat::Cursor,
            HarnessId::Cursor,
            "base".to_string(),
            &input,
            true,
            |text| text,
        );
        assert!(cursor.starts_with("[CONTEXTSTREAM WORKFLOW "), "{cursor}");

        // With nothing filtered the message is the one every prompt got before.
        assert_eq!(
            build_context_message_with(EditorFormat::Claude, "base".to_string(), &input, |text| {
                text
            }),
            format!(
                "{seen}\n\n{}",
                save_intent::guidance_for_input(&input).unwrap()
            )
        );
    }

    #[test]
    fn handoff_intent_gets_specific_entity_first_guidance() {
        let input = serde_json::json!({
            "prompt": "Please prepare a handoff so the next agent can continue."
        });
        let message = build_context_message(EditorFormat::Claude, "base".to_string(), &input);
        assert!(message.contains("[CONTEXTSTREAM CANONICAL HANDOFF]"));
        assert!(message.contains("mcp__contextstream__entity"));
        assert!(message.contains("kind=\"handoff\""));
        assert!(message.contains("HANDOFF.md"));
        assert!(message.contains("NOT a substitute"));
    }

    #[test]
    fn hook_messages_use_the_shared_versioned_workflow() {
        for editor in [
            EditorFormat::Claude,
            EditorFormat::Cursor,
            EditorFormat::Windsurf,
            EditorFormat::ClineLike,
        ] {
            let message = build_context_message(
                editor,
                "dynamic context".to_string(),
                &serde_json::json!({}),
            );
            assert!(message.contains(mcp_types::HARNESS_TEACHING_VERSION));
            let init = message.find("init(").expect("init instruction");
            let context = message.find("context(").expect("context instruction");
            assert!(init < context, "init must precede context for {editor:?}");
            assert!(!message.contains("before or after context"));
        }
    }

    #[test]
    fn fallback_extended_guidance_does_not_redefine_core_ordering() {
        let reminder = fallback_reminder();
        assert!(reminder.contains("[CONTEXTSTREAM EXTENDED GUIDANCE]"));
        assert!(!reminder.contains("before or after"));
        assert!(!reminder.contains("Quick-start on a new session"));
    }

    #[test]
    fn hard_first_call_enforcement_supported_for_all_tier_a_formats() {
        assert!(supports_hard_first_call_enforcement(EditorFormat::Claude));
        assert!(supports_hard_first_call_enforcement(EditorFormat::Cursor));
        assert!(supports_hard_first_call_enforcement(EditorFormat::Windsurf));
        assert!(supports_hard_first_call_enforcement(
            EditorFormat::ClineLike
        ));
    }

    /// Cline and Roo Code have no session-start hook: in a folder linked to
    /// a project their prompt's text names the folder's `init` call with its
    /// workspace and project, as Claude Code's and Codex's session start
    /// does. Unlinked folders, and the other formats, keep their text.
    #[test]
    fn cline_and_roo_are_given_a_linked_folders_init_call() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let saved = ["CONTEXTSTREAM_WORKSPACE_ID", "CONTEXTSTREAM_PROJECT_ID"]
            .map(|key| (key, std::env::var_os(key)));
        for (key, _) in &saved {
            std::env::remove_var(key);
        }
        let workspace = "550e8400-e29b-41d4-a716-446655440000";
        let project = "11111111-1111-4111-8111-111111111111";
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let linked = base.join("notes");
        std::fs::create_dir_all(linked.join(".contextstream")).unwrap();
        std::fs::write(
            linked.join(".contextstream").join("config.json"),
            serde_json::json!({"workspace_id": workspace, "project_id": project}).to_string(),
        )
        .unwrap();
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let (linked, plain) = (linked.to_str().unwrap(), plain.to_str().unwrap());
        let workflow = || "the workflow".to_string();

        let text = with_folder_init_line(EditorFormat::ClineLike, false, linked, workflow());
        assert_eq!(
            text,
            format!(
                "the workflow\n\nThis folder is linked to a project. Start with exactly this call: `init(folder_path=\"{linked}\", workspace_id=\"{workspace}\", project_id=\"{project}\", context_hint=\"<the user's message>\")`. With the project id, `repository_url` and a `git remote` call are not needed."
            )
        );
        // The whole prompt text carries it beside the workflow.
        let input = serde_json::json!({"hookName": "UserPromptSubmit", "workspaceRoots": [linked]});
        let message = build_context_message_from(
            detect_editor(&input),
            text,
            "base".to_string(),
            &input,
            false,
            |standing| standing,
        );
        assert!(
            message.contains(&format!("project_id=\"{project}\"")),
            "{message}"
        );

        // Unlinked: as before.
        assert_eq!(
            with_folder_init_line(EditorFormat::ClineLike, false, plain, workflow()),
            workflow()
        );
        // Claude Code, Codex and the named clients are told at session start;
        // Cursor's and Windsurf's prompt answers carry no text.
        for (editor, other_client) in [
            (EditorFormat::Claude, false),
            (EditorFormat::Claude, true),
            (EditorFormat::ClineLike, true),
            (EditorFormat::Cursor, false),
            (EditorFormat::Windsurf, false),
        ] {
            assert_eq!(
                with_folder_init_line(editor, other_client, linked, workflow()),
                workflow(),
                "{editor:?}"
            );
        }
        for (key, value) in saved {
            if let Some(value) = value {
                std::env::set_var(key, value);
            }
        }
    }
}

#[cfg(test)]
mod resume_text_tests {
    use super::*;

    #[test]
    fn the_static_reminder_sends_resume_requests_to_resume_not_recall() {
        assert!(
            FALLBACK_REMINDER_BASE.contains("session(action=\"resume\", session_id="),
            "the reminder names the resume call"
        );
        assert!(FALLBACK_REMINDER_BASE.contains("so your own session is left out"));
        assert!(
            !FALLBACK_REMINDER_BASE
                .contains("(\"last time\", \"yesterday\", \"pick up where we left off\")"),
            "pick up where we left off is no longer a recall trigger"
        );
    }
}
