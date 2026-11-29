//! AI rules generation for editors.
//!
//! Generates editor-specific rules files for ContextStream integration.
//! Supports multiple editors with different rule formats:
//! - Claude Code: MCP tool names prefixed with `mcp__contextstream__`
//! - Other MCP editors: Raw tool names (init, context, search, etc.)
//! - No-hook editors (Codex, OpenCode, Aider, Antigravity): Extra guidance for manual enforcement

use super::safe_edit;
use anyhow::Result;
use mcp_types::{build_harness_teaching, HarnessTeachingDelivery, HARNESS_TEACHING_VERSION};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::editors::Editor;

/// ContextStream block markers (XML-style — LLMs pay more attention to these).
const CONTEXTSTREAM_START: &str = "<contextstream>";
const CONTEXTSTREAM_END: &str = "</contextstream>";
const RULES_HASH_MARKER_PREFIX: &str = "<!-- contextstream-rules-hash:";

/// Legacy markers for backward compatibility during replacement.
const LEGACY_START: &str = "<!-- BEGIN ContextStream -->";
const LEGACY_END: &str = "<!-- END ContextStream -->";

/// Canonical long-form project rules file for editors that support references.
const SHARED_PROJECT_RULES_PATH: &str = ".contextstream/rules.md";
const COPILOT_SKILL_PATH: &str = ".github/skills/contextstream-workflow/SKILL.md";
#[cfg(test)]
const COPILOT_SKILL_LEGACY_MARKER: &str = "<!-- ContextStream managed Copilot skill v1 -->";
const COPILOT_SKILL_HASH_MARKER_PREFIX: &str =
    "<!-- ContextStream managed Copilot skill v2 sha256: ";
const COPILOT_SKILL_HASH_MARKER_SUFFIX: &str = " -->";
const COPILOT_SKILL_HASH_PLACEHOLDER: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// SHA-256 fingerprints of every distinct canonical Copilot skill emitted by
/// released binaries before the self-verifying v2 marker. Exact fingerprints
/// keep migration fail-closed: a user edit changes the fingerprint and is
/// therefore never overwritten merely because a managed marker remains.
const LEGACY_COPILOT_SKILL_SHA256: &[&str] = &[
    // v0.1.89-v0.2.50 (unmarked)
    "9413ce50335fd6c5515dff2cd3ce542bb743cd76f6993c789d7c14054ce9a7a4",
    // v0.2.51 (unmarked)
    "9c5d9bb022df93aff1d62a000a043de1aac289d6a4084e4ad37fab28e6d84261",
    // v0.2.52-v0.3.55 (unmarked)
    "62962ef97f9a6a558fc2128e295ed680311e29f8ff50545637e344842db2c64b",
    // v0.3.56-v0.5.61 (unmarked)
    "5b26171fa294282b87f7aa8c7cb1404e77b319995de159493c8e2e36441b8f39",
    // v0.5.62-v0.5.82 (v1 marker)
    "d92b025b0bb8551fa3a1b14161f04263170088f71a64a4630ced8971c6e685a3",
    // v0.5.83-v0.5.85 (v1 marker + canonical handoff guidance)
    "f394bb3bd849884ee4269acfed10c20f4f7ba8b1e4018104ad4c0451b53928f7",
    // v0.5.86 (v1 marker + explicitly scoped handoff call)
    "4571df4c51a7347e9617dc12b87810d6f87ce84fbfef36a3fd01f6d517b0d758",
];
const DEFAULT_WORKSPACE_NAME: &str = "Workspace";
const DEFAULT_WORKSPACE_ID: &str = "00000000-0000-0000-0000-000000000000";
const RULES_BUNDLE_FINGERPRINT_VERSION: &str = "contextstream-rules-bundle-v1";

static CANONICAL_RULES_BUNDLE_HASH: OnceLock<String> = OnceLock::new();

/// Windsurf rule frontmatter for always-on activation.
const WINDSURF_ALWAYS_ON_FRONTMATTER: &str = "---\ntrigger: always_on\n---\n\n";

/// Cursor `.mdc` frontmatter for always-on activation. `alwaysApply: true`
/// makes Cursor inject the rule into every chat/composer/agent session — the
/// only reliable always-on mechanism now that Agent mode ignores `.cursorrules`.
const CURSOR_MDC_FRONTMATTER: &str = "---\ndescription: ContextStream - persistent memory, plans, tasks, lessons, docs, media, and code search. Always on.\nalwaysApply: true\n---\n\n";

/// MCP tool prefix for Claude Code.
const CLAUDE_MCP_PREFIX: &str = "mcp__contextstream__";

/// Tool names that need prefixing for Claude Code.
const TOOL_NAMES: &[&str] = &[
    "init",
    "context",
    "instruct",
    "flash",
    "ram",
    "search",
    "session",
    "memory",
    "graph",
    "graph_read",
    "workspace",
    "project",
    "integration",
    "reminder",
    "media",
    "capsule",
    "entity",
    "skill",
    "progress",
    "help",
    "generate_rules",
];

/// Common operations and query shortcuts.
/// This list is shared across all rule templates for consistency.
const SIMPLE_OPS_LIST: &str = r#"**Fast direct-read lane (no redundant grounding call):** after the mandatory first-session `init(...)` plus `context(...)`/`session(action="ground", ...)`, call these operations directly — without another `context(...)` or `ground` preamble — when the user's request is only that read and no state-changing tool has run since the last grounding:
- `workspace(action="list"|"get")`
- `memory(action="list_docs"|"list_events"|"list_todos"|"list_tasks"|"list_transcripts"|"list_nodes"|"list_diagrams", workspace_id="<current_workspace_id>", project_id="<current_project_id>")`
- `help(action="version"|"tools"|"auth")`
- `project(action="list"|"get"|"index_status")`
- `reminder(action="list"|"active")`

Do not use the direct-read lane for `recall`, decisions, searches, reading a specific document/event/task/transcript, media queries, or any create/update/delete/index operation. Those operations can depend on task-specific grounding or change state, so call `context(...)` first; if `context` is unavailable, call `session(action="ground", user_message="...")`.

**Common queries — use these exact tool calls:**
Every workspace-scoped call below must include `workspace_id="<current_workspace_id>"` using the exact value returned by `init(...)`/`context(...)`; also include `project_id="<current_project_id>"` when available.
- "list lessons" / "show lessons" → `session(action="get_lessons")`
- "save lesson" / "remember this lesson" / "lesson learned" / "I made a mistake" → `session(action="capture_lesson", title="...", trigger="...", impact="...", prevention="...", severity="low|medium|high|critical")` — **NEVER store lessons in local files** (e.g. `~/.claude/.../memory/`, `.cursorrules`, scratch markdown). Lessons live in ContextStream so they auto-surface as `[LESSONS_WARNING]` on future turns and across sessions.
- "list decisions" / "show decisions" / "how many decisions" → `memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when init/context surfaced ids; otherwise `memory(action="decisions")` after grounding/init
- "save decision" / "decided to" → `session(action="capture", event_type="decision", title="...", content="...")`
- "list docs" → `memory(action="list_docs")`
- "list tasks" → `memory(action="list_tasks", workspace_id="<current_workspace_id>", project_id="<current_project_id>")`
- "list todos" → `memory(action="list_todos")`
- "list plans" → `session(action="list_plans", workspace_id="<current_workspace_id>", project_id="<current_project_id>")`
- "save plan" / "capture plan" / "store plan" → `session(action="capture_plan", title="...", description="...", goals=[...], steps=[{"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}], create_tasks=true, workspace_id="<current_workspace_id>", project_id="<current_project_id>")` — **NEVER** save plans with `session(action="capture", event_type="plan")` or `memory(action="create_event", event_type="plan")`
- "list events" → `memory(action="list_events")`
- "show snapshots" / "list snapshots" → `memory(action="list_events", event_type="session_snapshot")`
- "save snapshot" → `session(action="capture", event_type="session_snapshot", title="...", content="...")`
- "resume" / "resume recent work" / "pick up where we left off" / "continue my last session" → `session(action="resume", session_id="<the session_id init returned>")` (most recent earlier session) or `session(action="resume_list", session_id="<the session_id init returned>")` to choose; always pass `session_id` (init's `resume_hint` names it) so your own session is left out of the result
- "what did we do last session" / "past sessions" / "previous work" → `session(action="recall", query="...")` (ranked context) OR `memory(action="list_transcripts", limit=10)` (chronological list)
- "search past sessions" / "find in past transcripts" / "when did we discuss X" → `memory(action="search_transcripts", query="...")` — full-text search over saved conversation transcripts
- "show transcript" / "read session <id>" → `memory(action="get_transcript", transcript_id="...")`
- "list media" / "show assets" / "show photos/videos/audio/docs" → `media(action="list", content_types=["image"])` (use `image|video|audio|document`; omit `content_types` for all assets)
- "find media" / "search photos/videos/audio/docs" / "what's in this PDF/video/audio?" → `media(action="search", query="...", content_types=["document"])` (use `image|video|audio|document` as needed)
- "index media" / "upload asset" / "read this photo/video/audio/PDF" → `media(action="index", file_path="...", content_type="image")` or `media(action="index", external_url="...", content_type="document")`; use `image`, `video`, `audio`, or `document`, then check `media(action="status", content_id="...")`
- "extract clip" / "trim video" / "clip audio" → `media(action="get_clip", content_id="...", start="1:34", end="2:15", output_format="raw")` (also supports `ffmpeg` and `remotion`)
- "create capsule" / "context capsule" / "capsule link" → `capsule(action="create", scope="session", session_id="<current session id>", purpose="handoff")`. Session creates automatically mint a safe external-agent share and return the capsule id plus Agent URL and Dashboard URL; use `audience="self"` only when the user explicitly asks for no share link. **NEVER substitute a handoff entity, design spec, document, or prose summary for a requested capsule.**
- "share this context with another agent" / "handoff with a link" → first create the durable handoff with `entity(kind="handoff", action="create", body={...}, workspace_id="<current_workspace_id>", project_id="<current_project_id>")`, then create the portable artifact with `capsule(action="create", scope="session", session_id="<current session id>", purpose="handoff", workspace_id="<current_workspace_id>", project_id="<current_project_id>")`. Return both results.
- "live capsule" / "share the project with ChatGPT, Claude or Gemini" / "connector link" / "MCP link for another AI app" → `capsule(action="live", name="...")`. One call returns a live link (paste into ChatGPT or Claude), an MCP link (add as a custom connector in Claude, ChatGPT, Gemini, Cursor or any MCP app; no sign-in), the connector name and a paste-ready message: give the user all of them. Defaults are safe (no file contents, no personal items, 7 days); pass `include_code="lazy"`, `include_personal=true` or `expires_in_days` up to 30 only when the user asks, with `allow_risky_policy=true`. A pasted `/c/<token>/live` or `/c/<token>/mcp` link → `capsule(action="live_read", url="<link>")`, then follow the links each page lists.
- "create diagram" / "save diagram" / "show diagrams" → `memory(action="create_diagram", diagram_type="flowchart|sequence|class|er|gantt|mindmap|pie|other", title="...", content="...")` or `memory(action="list_diagrams")`; use `sequence` for service/API handoffs, `er` for data models, `flowchart` for process flows.
- "list skills" / "show my skills" → `skill(action="list")`
- "create a skill" → `skill(action="create", name="...", instruction_body="...", project_id="<current_project_id>", trigger_patterns=[...])`
- "update a skill" → `skill(action="update", name="...", instruction_body="...", change_summary="...")`
- "run skill" / "use skill" → `skill(action="run", name="...")`
- "import skills" / "import my CLAUDE.md" → `skill(action="import", file_path="...", format="auto")`
- "blast radius" / "what breaks if I change X" / "covering tests" → `graph_read(action="impact", target_type="module|function", target_id="...", project_id="<current_project_id>")`
- "risky files" / "refactoring hotspots" / "tech debt" → `graph_read(action="hotspots", workspace_id="<current_workspace_id>", project_id="<current_project_id>")`
- "PR brief" / "review PR" / "who should review" → `graph_read(action="pr_brief", changed_files=["..."], project_id="<current_project_id>")`
- "code drift" / "graph health" / "contradictions" → `graph_read(action="health_digest"|"code_drift"|"contradictions", workspace_id="<current_workspace_id>", project_id="<current_project_id>")`; resolve with `graph(action="resolve_contradiction"|"resolve_drift", ...)`

**Structured-entity queries (Phase 1-3 taxonomy expansion) — use the `entity` tool:**
- "create ticket" / "file bug" / "track feature" / "log incident" → `entity(kind="ticket", action="create", target_project="<project that owns the code>", body={"title": "...", "kind": "bug|feature|task|chore|incident|epic", "priority": "low|medium|high|urgent"})`. File a ticket in the project that owns the code it is about (the repository of the files it cites), not the session's current project: pass `target_project` or `project_id`.
- "list tickets" / "show open bugs" / "active features" → `entity(kind="ticket", action="list", query={"status": "open", "kind": "bug"})`
- "update ticket" / "close ticket" / "resolve bug" → `entity(kind="ticket", action="update", id="...", body={"status": "resolved"})`
- "create handoff" / "prepare a handoff" / "hand this over" / "continue with another agent/session" → `entity(kind="handoff", action="create", body={"title": "...", "summary": "...", "scope": "...", "next_steps": [...]})`. This is the default for every agent/session handoff; add `to_user_id` only when the recipient is known and never invent it. If the user requests a portable bundle, capsule, or share link, additionally call `capsule(...)`. **NEVER substitute `HANDOFF.md`, a scratch prompt, a generic doc/event, or a prose-only response for the ContextStream handoff.**
- "list handoffs" / "pending handoffs for me" → `entity(kind="handoff", action="list", query={"to_user_id": "<me>", "status": "pending"})`
- "share this with the other project" / "coordination inbox" / "ack coordination" → `coordination(action="inbox"|"share"|"ack")`. Distinct from handoffs. When `[COORDINATION]` appears, read it before continuing and ack after using it via `coordination(action="ack", notice_id="...")`.
- `[CONTEXTAGENTS]` in a `context()` result or a hook → the workspace's owner turned on automatic ContextAgent runs: start the `agents(action="run", ..., automatic=true)` call it names yourself, without asking, keep working, and fold its `get_run` result into your answer. Only when it appears.
- "log incident" / "open incident" / "sev1" → `entity(kind="incident", action="create", body={"title": "...", "severity": "sev1|sev2|sev3|sev4", "status": "detected", "services_affected": ["..."], "started_at": "<RFC3339>"})`. Create and update take `started_at`, `detected_at`, `mitigated_at`, `resolved_at`, `closed_at`; one left out follows the status.
- "list incidents" / "active incidents" → `entity(kind="incident", action="list", query={"status": "investigating"})`
- "create release" / "track release" / "deployment" → `entity(kind="release", action="create", body={"version": "1.4.0", "status": "planned", "environments": ["prod"], "git_ref": "..."})`
- "list releases" / "recent deploys" → `entity(kind="release", action="list", query={"status": "released"})`
- "create experiment" / "start A/B test" → `entity(kind="experiment", action="create", body={"name": "...", "hypothesis": "...", "control": "...", "treatment": "...", "primary_metric": "..."})`
- "list experiments" / "running A/B tests" → `entity(kind="experiment", action="list", query={"status": "running"})`
- "create goal" / "new OKR" / "objective" → `entity(kind="goal", action="create", body={"objective": "...", "period": "2026-Q2", "owner_user_id": "..."})`
- "list goals" / "OKRs this quarter" → `entity(kind="goal", action="list", query={"period": "2026-Q2", "status": "active"})`
- "add key result" / "track KR progress" → `entity(kind="key_result", action="create", body={"goal_id": "<uuid>", "title": "MAU > 10k", "unit": "number", "target_value": 10000, "current_value": 6500})`
- "create sprint" / "new iteration" → `entity(kind="sprint", action="create", body={"name": "Sprint 42", "starts_at": "...", "ends_at": "...", "goal": "..."})`
- "list sprints" / "active sprint" → `entity(kind="sprint", action="list", query={"status": "active"})`
- "request review" / "PR review" / "design review" → `entity(kind="review", action="create", body={"title": "...", "kind": "pr|code|design|security|architecture|product|other", "subject_ref": "github:org/repo#123", "reviewers": [{"entity_type": "team", "handle": "@example-org/platform"}, {"email": "ada@example.com"}]})`. Reviewers are objects (`entity_type` human, agent or team); `reviewer_ids` still takes user ids.
- "list reviews" / "pending reviews" → `entity(kind="review", action="list", query={"status": "requested"})`
- "log risk" / "track risk" / "risk register" → `entity(kind="risk", action="create", body={"title": "...", "likelihood": "possible", "impact": "major", "category": "...", "mitigation": "..."})`
- "list risks" / "open risks" / "severe risks" → `entity(kind="risk", action="list", query={"status": "open", "impact": "severe"})`
- "create backlog view" / "save backlog filter" → `entity(kind="backlog_view", action="create", body={"name": "Now/Next/Later", "bucket": "now", "filters": {...}})`
- "save runbook" / "create runbook" → `memory(action="create_doc", doc_type="runbook", title="...", content="...")` (plus 20 other doc types: adr, rfc, postmortem, retro, release_notes, playbook, prd, user_story, persona, interview, design_spec, critique, glossary, oncall_schedule, slo, q_and_a, changelog, style_guide)
- "save goal node" / "distill OKR" → `memory(action="create_node", node_type="goal"|"risk"|"term", title="...", content="...")`
- "log standup" / "log status" / "log feedback" / "log achievement" → `memory(action="create_event", event_type="standup"|"status_update"|"feedback"|"achievement"|"discovery"|"question"|"approval", title="...", content="...")`

Use `context(user_message="...", mode="fast")` for quick turns.
Use `context(user_message="...")` for deeper analysis and coding tasks.
Match context depth to effort: `mode="fast"` for low/medium-effort lookups; `mode="pack"` or standard for high/xhigh/max deep work. With adaptive, interleaved thinking (e.g. Claude Opus 4.8) you reason *between* tool calls — so think, call `context()`, then `search()`, then act, rather than front-loading one call.
If the `instruct` tool is available, run `instruct(action="get", session_id="...", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` before `context(...)` on each turn, then `instruct(action="ack", session_id="...", workspace_id="<current_workspace_id>", ids=[...])` after using entries. Reuse the ids returned by init/context; if no current project is resolved, omit project_id intentionally for workspace-only instructions rather than inferring it.

**Plan-mode guardrail:** Entering plan mode does NOT bypass search-first. Do NOT use Explore, Task subagents, Grep, Glob, Find, SemanticSearch, `code_search`, `grep_search`, `find_by_name`, or shell search commands (`grep`, `find`, `rg`, `fd`). Start with `search(mode="auto", query="...")` — it handles glob patterns, regex, exact text, file paths, and semantic queries. Only Read narrowed files/line ranges returned by search."#;

/// Canonical handoff policy shared by every generated rules mode and the
/// managed Copilot skill. The compact harness contract carries the same
/// semantics into lifecycle/help/hook surfaces.
const HANDOFF_GUIDANCE: &str = r#"## Canonical Agent Handoffs

When the user asks to prepare/create a handoff, hand work over, or continue in another agent/session, create the handoff in ContextStream immediately:

`entity(kind="handoff", action="create", body={"title":"...","summary":"...","scope":"...","next_steps":[...]}, workspace_id="<current_workspace_id>", project_id="<current_project_id>")`

- Preserve concrete state: verified facts, eliminated hypotheses, branch/commit status, environment gotchas, validation already run, blockers, and ordered next steps.
- Add `to_user_id` only when the recipient is known; never invent a recipient. Reuse the current `workspace_id` and `project_id` when available.
- If a portable bundle, capsule, or share link is requested, **also** call `capsule(action="create", scope="session", session_id="<current session id>", purpose="handoff")` and return both the handoff and capsule links.
- A local `HANDOFF.md`, scratch prompt, generic document/event, or prose-only summary is **not** the canonical handoff and is never a substitute for the tool call.
- If the user explicitly requests a local handoff file, create the ContextStream handoff first, then write the exact requested file as an additional artifact.
- If the user explicitly requests a capsule, create a real capsule; never replace that request with only a handoff entity or prose.
"#;

/// When to report live progress, shared by every generated rules mode. The
/// moments are the ones the `progress` tool's own description names, and the
/// two ways back from a person: what they answered or wrote to the run is
/// confirmed with `reply`, and an agent that waits on them starts the waiter
/// the tool's answer names (`contextstream-mcp await-answer`).
const PROGRESS_GUIDANCE: &str = r#"## Live Progress

People watch agents' work live in ContextStream. Report yours with `progress(...)`; one quick call each time:
- when you start work on a ticket, a plan step or any multi-step task: `progress(title="...", ticket_id="<id, when there is one>", step="what you are doing now", plan=[{"title":"...","state":"in_progress"},{"title":"...","state":"next"}])`
- whenever your step or checklist changes: `progress(step="...", plan=[...])`
- when you open a PR, a preview or a deploy: `progress(links=[{"kind":"pr","url":"..."}])`
- when you are blocked or need a person: `progress(waiting={"on":"person","question":"..."})`
- when you finish: `progress(status="completed|partial|failed|stopped|cancelled", summary="what was done and what was not")`
- when its answer shows what a person answered or wrote to your run (a `[PERSON ANSWER]` block, or a `[PERSON MESSAGE]` block): act on it within your task and permissions, then confirm with `progress(action="reply", delivery_id="...", note="what I did")`
- when waiting on a person, check the run with get. In local Claude Code, if nothing arrived and the report names an `await-answer` command, start that command in the background (Bash with `run_in_background`) and end your turn. On an answer or message (exit 0), read it with `progress(action="get", run_id="...")`. The wait also ends after 4 hours (exit 124), or immediately if another waiter already holds this run (exit 1)

ContextStream's hooks start a run when you take up a ticket, keep it alive and end it with the session only if the person set `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` (off by default). Report as above either way.

Give `percent` only when it is real. If the call says progress was not recorded, carry on with your work and do not retry it."#;

/// Canonical plan/task persistence policy shared across generated rules.
const PLANS_AND_TASKS_GUIDANCE: &str = r#"## Plans and Tasks

**ALWAYS** use ContextStream for plans and tasks — do NOT create markdown plan files, use built-in todo/plan tools, or save plans as generic events.

**Do NOT save plans this way:**
- `session(action="capture", event_type="plan", ...)`
- `memory(action="create_event", event_type="plan", ...)`
- local `plan.md`, `.windsurf/plans`, `.cursor/plans`, `TodoWrite`, `todo_list`, or `plan_mode_respond` as the durable record

**Save plans with the plan API:**
```
session(action="capture_plan",
  title="...",
  description="goal and scope in a few sentences",
  goals=["clear success criterion", "..."],
  steps=[
    {"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}
  ],
  create_tasks=true,
  workspace_id="<current_workspace_id>",
  project_id="<current_project_id>")
```

Keep plan steps short: a clear title plus one to three sentences on what changes, where, and how it is verified. Decisions and lessons: state the point in a few sentences. Do not restate context you already captured; every word in a tool call is generated while the user waits. Edit existing docs with `memory(action="update_doc", doc_id="...", ops=[...])` (append, prepend, replace_section, str_replace) instead of resending the whole document.

`capture_plan` creates one linked task per step by default. If tasks are created manually, every plan task must include:
```
memory(action="create_task",
  title="...",
  description="what to do and how it is verified (1-3 sentences)",
  plan_id="<plan uuid>",
  plan_step_id="plan-step-1",
  priority="medium",
  task_status="pending",
  workspace_id="<current_workspace_id>",
  project_id="<current_project_id>")
```

After saving a plan, verify it is retrievable with `session(action="get_plan", plan_id="<plan uuid>", include_tasks=true, workspace_id="<current_workspace_id>", project_id="<current_project_id>")` or `session(action="list_plans", query="...", include_tasks=true, workspace_id="<current_workspace_id>", project_id="<current_project_id>")`."#;

/// Shared guidance to stop trial-and-error when ContextStream already has help.
const KNOWLEDGE_FIRST_GUIDANCE: &str = r#"## Finding Information — Search ContextStream Knowledge, Not Just Code

**Auto-grounding:** Every `context(user_message="...")` call may include a `[GROUNDING]` block — pre-ranked prior work (transcripts, snapshots, docs, decisions, lessons) for **this** message. When you see it, read those hits **before** fanning out into code search; skipping search entirely is often correct. Outside `context()`, use `session(action="ground", user_message="...")` for the same one-shot bundle (recall + docs + decisions + lessons + skills + git).

### Freshness Before Assumptions

Grounding and memory are evidence, not permission to use stale facts as current truth. Before planning or implementing from prior work, inspect the hit kind and age:
- **Decisions, transcript continuity, session snapshots, active plans, and tasks are time-sensitive.** Prefer recent hits. If a hit is marked stale, older than the local freshness window, or conflicts with newer context, refresh with `session(action="ground", user_message="...")`, `memory(action="decisions", query="...", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when ids are available, or `memory(action="search_transcripts", query="...")` before relying on it.
- **Lessons and preferences are durable but still age-stamped.** Follow them unless superseded, contradicted by newer surfaced context, or explicitly corrected by the user.
- **Docs and runbooks are authoritative unless superseded.** If a doc/runbook has operational facts that may drift (regions, hosts, credentials, deploy paths), verify through the referenced source or a fresh ContextStream lookup before acting.
- **LLM/Gemini-derived insights are advisory until captured as decisions.** Use `[INSIGHT]` or synthesized context to guide investigation, but do not treat it as a durable decision unless it is backed by a current decision/event/doc source.

### Checkout Currency Before Production Diagnosis

Before using local source to explain current production behavior, fetch the upstream/deployed ref and compare it to local `HEAD`. If they differ, do not call the checkout "fine" or treat its files as current until every inspected path is proven identical with a path-scoped comparison. Otherwise read the exact upstream blobs or use a separate clean checkout at the deployed/latest ref. Never pull, reset, rebase, or overwrite a dirty checkout to make it current; preserve user changes and diagnose from a clean clone or worktree.

When you need information, do not default to code search or trial-and-error. ContextStream stores far more than source — docs, decisions, lessons, preferences, plans, tasks, todos, skills, memory nodes, and full session transcripts all live behind dedicated tools. Pick the right knowledge surface by what you're looking for:

- **Source code / symbol / file** → `search(mode="auto", query="...")`
- **Why we did X / past decisions** → `memory(action="decisions", query="...", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when ids are available
- **Architecture / spec / design doc** → `memory(action="list_docs")` then `memory(action="get_doc", doc_id="title or UUID")`
- **Prior mistakes ("never do X again")** → `session(action="get_lessons", query="...")`
- **User preferences / conventions / constraints** → already surfaced as `[PREFERENCE]`; also `memory(action="list_nodes", node_type="preference")` or `memory(action="list_nodes", node_type="constraint")`
- **Open work / tasks / todos** → `memory(action="list_tasks")` / `memory(action="list_todos")`
- **Active or past plans** → `session(action="list_plans")` then `session(action="get_plan", plan_id="...")`
- **Reusable workflows / skills** → `skill(action="list")` then `skill(action="run", name="...")`
- **Diagrams / Mermaid-style architecture maps** → `memory(action="create_diagram", diagram_type="flowchart|sequence|class|er|gantt|mindmap|pie|other", title="...", content="...")`; diagram types are first-class and queryable with `memory(action="list_diagrams")`
- **Media assets (photos/images, video, audio, documents/PDFs)** → `media(action="search", query="...", content_types=["image"])`, `media(action="list")`, or `media(action="status", content_id="...")`. Use `image`, `video`, `audio`, or `document` in `content_types`. To make a local/URL asset readable by ContextStream, use `media(action="index", file_path="...", content_type="image")`; friendly words like photos/images map to `image`, docs/PDFs/slides map to `document`.
- **Tickets / bugs / features / chores / incidents / epics** → `entity(kind="ticket", action="list", query={...})` then `entity(kind="ticket", action="get", id="...")`
- **Handoffs (context bundles between sessions/agents/teammates)** → `entity(kind="handoff", action="list")` — pair with `capsule(...)` for the artefact bundle
- **Coordination (live shared awareness + durable items across workspaces/projects)** → `coordination(action="inbox"|"share"|"ack")`. Not a handoff. When `[COORDINATION]` appears, read it before continuing and ack after use.
- **Incidents (severity + status timeline)** → `entity(kind="incident", action="list")` — distinct from `EventType::Incident` raw events
- **Releases (versioned deploys)** → `entity(kind="release", action="list")` — `changelog_doc_id` links to a `doc_type='release_notes'` doc
- **Experiments / A/B tests** → `entity(kind="experiment", action="list")`
- **Goals / OKRs / key results** → `entity(kind="goal", action="list")`, then `entity(kind="key_result", action="list")` per goal
- **Sprints / iterations** → `entity(kind="sprint", action="list", query={"active_at": "<now>"})`
- **Reviews (PR / code / design / security / architecture / product)** → `entity(kind="review", action="list")`
- **Risks (active risk register)** → `entity(kind="risk", action="list")` — distinct from distilled `node_type='risk'` summary nodes
- **Runbooks / ADRs / RFCs / postmortems / retros / release-notes / playbooks / PRDs / personas / glossary / SLOs / etc.** → `memory(action="list_docs", doc_type="runbook|adr|rfc|postmortem|retro|release_notes|playbook|prd|user_story|persona|interview|design_spec|critique|glossary|oncall_schedule|slo|q_and_a|changelog|style_guide")`
- **"What did we do before?" (continuation work)** → read fresh `[GROUNDING]` from `context()` first; use `session(action="recall", query="...")` only when that grounding is insufficient — see the Past Sessions ladder below
- **"Resume" / "pick up where we left off"** → `session(action="resume", session_id="<the session_id init returned>")` for the most recent earlier session, or `session(action="resume_list", session_id="<the session_id init returned>")` to choose; pass `session_id` so your own session is left out
- **Unsure which surface** → `memory(action="search", query="...")` — hybrid across memory nodes + docs; falls back to `session(action="recall", query="...")` for transcript/snapshot coverage

Default assumption: if the user asks "how do we do X?", "why did we choose Y?", "what's the pattern for Z?", or "did we already decide about Q?" — the answer is likely in a doc, decision, lesson, plan, or skill, NOT in the code. Check the right knowledge surface BEFORE reading source files, re-deriving the answer, or asking the user a clarifying question.

⚠️ **Don't re-ask what you just read.** A common failure mode: you find a runbook/doc/ticket/decision that records a fact (which DB? which region? which env? when's the deadline? which team owns X?), then still ask the user "is this correct?" or "is this still current?". That's a wasted turn — treat surfaced knowledge as the current truth unless you have a specific reason to suspect it's stale (commit history says it changed, the user explicitly contradicts it, etc.). When in doubt about staleness, verify by reading the **referenced source** (`git log` on the file, the cited code, the linked dashboard) — not by re-asking the user.

Clarifying-question budget: before asking the user *anything* a project artefact could answer, do one quick pass through `context()`/`ground()` hits, runbooks, decisions, transcripts, and entity records (tickets/handoffs/releases). If after that the answer is genuinely missing or ambiguous, then ask — and make the question specific ("the runbook from 2026-04-30 says Crunchy Bridge — is that still current as of today?" beats "where is prod running?").

Before guessing, improvising, or struggling through a workflow you don't fully know:
- Start with `context(...)` when that tool is exposed, or `session(action="ground", user_message="...")` when `context` is unavailable, and obey `[GROUNDING]` (prior-work anchors), `[MATCHED_SKILLS]`, `[LESSONS_WARNING]`, `[PREFERENCE]`, `[DECISIONS]`, `[MEMORY]`, and `<system-reminder>` output — those are already filtered to the current task
- Treat `[LESSONS_WARNING]` as active working instructions for the current task, not optional background context; apply them immediately and keep them in mind until the task is done
- Prefer surfaced ContextStream knowledge over inventing a new workflow from memory
- Prefer surfaced ContextStream knowledge over asking the user — clarifying questions are a last resort, not a first reflex
"#;

/// Past-session awareness — make it IMPOSSIBLE to miss that prior
/// conversations are queryable. This is a first-class capability: every
/// exchange is captured as a transcript and indexed for full-text search,
/// and `session(action="capture", event_type="session_snapshot", ...)`
/// bookmarks turning points.
const PAST_SESSIONS_GUIDANCE: &str = r#"## Past Sessions Are Queryable — USE THEM

### Auto-Grounding (in `context()`)

When `context()` returns `[GROUNDING]`, those lines are **pre-ranked prior work for your current message** — read them first (transcript/snapshot/doc/decision/lesson entry points). If the grounding is fresh, relevant, and sufficient to continue, it completes the continuation-retrieval step: **do not immediately call `session(action="recall")` for the same request.** Skipping both duplicate recall and code search is often correct. For the same bundle **outside** `context()`, call `session(action="ground", user_message="...")`.

Freshness matters: when grounding includes old decisions, transcript continuity, snapshots, plans, or tasks, refresh before using them to choose an implementation path. Recent decisions beat older decisions; superseded or stale hits are leads to verify, not assumptions to carry forward.

Transcripts for every turn of every session are captured and indexed automatically. Session snapshots bookmark turning points. **Before asking the user what you did last time, or re-deriving context you built together previously, check the transcript + snapshot layer.** It's fast, it's complete, and the user is paying for it.

Triggers to query past sessions:
- User says "last time", "previous", "yesterday", "earlier", "we decided", "we talked about", "pick up where we left off", "what were we working on"
- You have a task that's clearly a continuation (e.g. finishing a refactor that's half-done on disk)
- You're about to ask a clarifying question whose answer is likely in a prior session
- You're unsure whether a decision or approach has already been made

Continuation-retrieval ladder — walk it in order and stop at the first step that answers the question:

0. **Fresh `[GROUNDING]` from `context()` (or `session(action="ground", ...)`)** — this is the first retrieval. If it is relevant and sufficient, stop here. Do not duplicate it with an immediate recall call.

1. **`session(action="recall", query="<what you're continuing>")`** — the first explicit escalation when `[GROUNDING]` is absent, thin, stale, off-topic, or when the user explicitly requests broader or session-specific history. Ranked fusion across transcripts, snapshots, docs, and decisions.

2. **`memory(action="search_transcripts", query="<keyword or phrase>")`** — fall through when `recall` returns thin or off-topic results, or when you need every mention of a specific term. Full-text search across ALL saved transcripts.

3. **`memory(action="list_events", event_type="session_snapshot")`** — when you want the turning-point bookmarks (manual + auto pre-compaction captures). Useful for "what state were we in at the end of <session>" questions that `recall` misses because the answer isn't in conversational text.

4. **`memory(action="list_transcripts", limit=10)`** — when you need a chronological index of recent sessions (titles, timestamps, IDs). Use when the user wants to know "when did we last work on X".

5. **`memory(action="get_transcript", transcript_id="<uuid>")`** — read a full past session end-to-end. Use only after the steps above pointed you at a specific transcript ID and you need the complete exchange, not snippets.

6. **End of current session — save a bookmark** for the next one: `session(action="capture", event_type="session_snapshot", title="...", content="<what we did + next step>")`.

**Never answer "I don't know what we did before" without first inspecting `[GROUNDING]`; when it is insufficient, run step 1, then step 2 if recall is thin.**
"#;

/// Shared guidance to keep project-scoped writes attached to the right project.
const PROJECT_SCOPE_GUIDANCE: &str = r#"## Project Scope Discipline

- **`workspace_id` is required for every workspace-scoped ContextStream call.** After `init(...)` or `context(...)` returns it, pass that exact value explicitly on every `memory(...)`, `session(...)`, `entity(...)`, plan, task, todo, doc, and handoff call; do not rely on implicit session scope.
- Every task operation must include `workspace_id`, including `memory(action="create_task"|"get_task"|"update_task"|"delete_task"|"list_tasks"|"reorder_tasks", ...)` and the dedicated `memory_create_task(...)` / `memory_update_task(...)` tools. A `task_id` does not replace workspace scope.
- Reuse the `project_id` returned by `init(...)` or `context(...)` for project-scoped writes and lookups
- Reuse the `workspace_id` returned by `init(...)` or `context(...)` for workspace-scoped reads such as `memory(action="decisions")`; pass both `workspace_id` and `project_id` when both ids are available
- For project-scoped `memory(...)`, `session(...)`, and `skill(...)` calls, pass explicit `workspace_id` and `project_id` instead of guessing from the folder name or title
- When `[PROJECT_ROUTING]` appears with `uncertain`, `ambiguous`, `needs_project_selection`, or `needs_project_setup`, resolve scope before project-scoped work: choose a surfaced candidate, pass explicit `workspace_id`/`project_id`, or rerun `init(folder_path="...")` / `context(folder_path="...")`
- If `init(...)` or `context(...)` does not surface a current `project_id`, rerun `init(folder_path="...", repository_url="<git remote get-url origin>")` (the checkout's Git remote finds its project from any clone, on any machine) before creating docs, skills, events, tasks, todos, or other project memory
- Use `target_project` only after init from a multi-project parent folder
- `[SCOPE_MISMATCH]` means the project scope is wrong: the folder belongs to another project, the scope is unresolved, or a write targets a project outside this session's working set. Stop project-scoped writes and apply the fix it names before continuing.

### Cross-project work (primary + related projects)

- The project bound to your working folder is the **primary** project. Keep its `project_id` for the session's own work; do not switch it because the task touches another repository.
- When the same task also changes another project's code (for example a web-app feature that also needs changes in the API repository), that project joins the session's working set as a **related** project: automatically when the user's message points into it or you edit files in its checkout, or explicitly with `project(action="working_set", add=["<name or id>"])`. `[WORKING_SET]` lists primary and related projects.
- Search covers related projects too; their hits come after the primary project's under `[RELATED_PROJECTS]`. To search one related project fully, pass its `project_id`.
- Save decisions, lessons, tickets and docs about a related project's code under that project's `project_id`; everything else stays in the primary project.

### Linked workspaces (shared knowledge)

- A workspace can be linked with other workspaces. Then `context`, `search`, `memory(action="search"|"decisions")` and `session(action="recall")` also return knowledge from the linked workspaces the person can open, ranked with this workspace's own and labeled `from <workspace>`. `[LINKED_WORKSPACES]` names the linked workspaces each answer read.
- Use linked knowledge like this workspace's own, and cite where it came from. To read one linked workspace fully, pass its `workspace_id`.
- Linked knowledge is read-only here: keep writing to the workspace you work in, and never write into a linked workspace unless the user asks.
- A link never gives anyone access: each person gets only what they can open in the linked workspace, and personal notes and transcripts never cross. A link may leave code out.
- See or change links with `workspace(action="sharing")`, `workspace(action="share", with="<name or id>")` (both ways by default; `direction="use"` or `"share"` for one way; `include_code=false` leaves code out) and `workspace(action="unshare", with="...")`. Linking takes an owner or admin of both workspaces.
"#;

/// Shared guidance for Code Health, Knowledge Graph, and Entity Spine workflows.
const GRAPH_QUALITY_GUIDANCE: &str = r#"## Code Health and Dependency Recommendations

Prefer **`graph_read`** (read-only, zero confirmation) for all graph queries; use **`graph`** only for mutations (`ingest`, `quality_snapshot`, `resolve_contradiction`, `resolve_drift`, `entity_upsert`, `relation_upsert`, `event_ingest`, `schema_upsert`, `install_domain_pack`).

### Code Structure, Blast Radius & Health (`graph_read`)
When asking about dependencies, refactor blast radius, covering tests, linked decisions, retired-value code drift, circular dependencies, unused code, complexity, or dashboard scans, use `graph_read` before guessing from source alone:
- Module/function blast radius, co-change peers, owners & covering tests → `graph_read(action="impact", target_type="module|function|type|variable", target_id="...")`
- Imports/callers/dependencies & usages → `graph_read(action="dependencies"|"usages"|"call_path"|"related", ...)`
- Decisions/lessons tied to a file or module → `graph_read(action="decisions", target_id="<file_path>")`
- Retired values still present in code → `graph_read(action="code_drift", project_id="...")`; close/dismiss with `graph(action="resolve_drift", finding_id="<uuid>", status="resolved|dismissed")`
- Decision-prioritized contradictions → `graph_read(action="contradictions", workspace_id="<current_workspace_id>")`; resolve with `graph(action="resolve_contradiction", relation_id="<uuid>", resolution="supersede_older|supersede_newer|dismiss")`
- Dashboard freshness/cache, trends, history → `graph_read(action="quality_freshness"|"quality_trends"|"quality_history", project_id="...")`
- Circular dependencies, unused code, complexity → `graph_read(action="circular_dependencies"|"unused_code"|"complexity_metrics", project_id="...")`
- Save a fresh dashboard baseline after scans/fixes → `graph(action="quality_snapshot", project_id="...")`

### Cross-Artifact Lineage, PR Briefs, Cross-Project Coupling & Health Digest (`graph_read`)
- Graph-powered PR brief & reviewer routing (blast radius, missing co-changes, covering tests, code drift, cross-repo consumers & `OWNED_BY` reviewers) → `graph_read(action="pr_brief", changed_files=["..."], project_id="<current_project_id>")`
- Risk-weighted refactoring hotspots (complexity/cycles × blast radius × co-change churn × missing tests × open drift × owners) → `graph_read(action="hotspots", workspace_id="<current_workspace_id>")`
- Workspace cross-project dependency map (shared HTTP/event contracts, Entity Spine links, cross-repo knowledge) → `graph_read(action="cross_project", workspace_id="<current_workspace_id>")`
- Team graph & decision health digest (open code drift, decision connectivity, circular deps & complexity hotspots) → `graph_read(action="health_digest", workspace_id="<current_workspace_id>")`
- Feature/initiative lineage (OKR ↔ PRD ↔ Design ↔ Ticket ↔ Code ↔ Experiment ↔ Release) + drift detection → `graph_read(action="lineage", query="...", workspace_id="<current_workspace_id>")`
- Proactive pre-meeting context brief (open commitments, risks, blocked tickets, decisions, at-risk OKRs) → `graph_read(action="meeting_brief", title="...", workspace_id="<current_workspace_id>")`
- Multi-hop cross-entity & cross-workspace ripple impact → `graph_read(action="universal_impact", query="...", include_code=true, workspace_id="<current_workspace_id>")`
- Search canonical Entity Spine records → `graph_read(action="entity_search", query="...", workspace_id="<current_workspace_id>")`

Use the returned `recommendations` field and text summary to propose next steps. If results show non-zero cycles, unused code, complexity, regressions, or missing caches, recommend a small tracked plan/ticket set before editing. If results are clean, mention the clean baseline and suggest recording/refreshing snapshots only when useful.
"#;

/// Rules generation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
#[derive(Default)]
pub enum RulesMode {
    /// Minimal rules (~15 lines).
    #[default]
    Bootstrap,
    /// Standard rules (~80 lines).
    Minimal,
    /// Full rules with no-hooks supplement.
    Full,
}

/// Editors whose project rules live in a shared root `AGENTS.md` or
/// `GEMINI.md`. Editors sharing a file must render identical ContextStream
/// content, or configuring two of them would keep rewriting the same block.
fn uses_project_agents_md(editor: &Editor) -> bool {
    project_rules_file_is(editor, "AGENTS.md")
}

fn uses_project_gemini_md(editor: &Editor) -> bool {
    project_rules_file_is(editor, "GEMINI.md")
}

fn project_rules_file_is(editor: &Editor, file: &str) -> bool {
    editor
        .rules_path(Some(Path::new("")))
        .is_some_and(|path| path == Path::new(file))
}

fn mode_for_editor(editor: &Editor) -> RulesMode {
    match editor.enforcement_tier() {
        super::editors::EnforcementTier::TierA => RulesMode::Bootstrap,
        super::editors::EnforcementTier::TierB => RulesMode::Minimal,
        super::editors::EnforcementTier::TierC => RulesMode::Full,
    }
}

fn ensure_windsurf_always_on_frontmatter(content: &str) -> String {
    if content.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER) {
        return content.to_string();
    }
    format!("{}{}", WINDSURF_ALWAYS_ON_FRONTMATTER, content)
}

/// Whether `prefix`, everything in a file before the managed block, is nothing
/// but ContextStream's generated front matter for an editor. Releases through
/// 1.0.41 stacked another copy of the Windsurf front matter on every rewrite,
/// so a file can hold several.
fn is_generated_frontmatter(prefix: &str, frontmatter: &str) -> bool {
    prefix.starts_with(frontmatter)
        && (prefix.trim_end() == frontmatter.trim_end()
            || prefix.replace(frontmatter, "").trim().is_empty())
}

/// Whether a rules file starts with more than one copy of a generated front
/// matter block, which `doctor --repair` collapses on the next rewrite.
pub(super) fn has_duplicated_generated_frontmatter(content: &str) -> bool {
    [WINDSURF_ALWAYS_ON_FRONTMATTER, CURSOR_MDC_FRONTMATTER]
        .into_iter()
        .any(|frontmatter| {
            content
                .strip_prefix(frontmatter)
                .is_some_and(|rest| rest.starts_with(frontmatter))
        })
}

/// Resolve a rules target path to an actual file path.
///
/// Some editors may use directory-style rule locations (for example, `.clinerules/`).
/// When a directory is provided, write/read the managed block in
/// `<dir>/contextstream.md`.
pub(super) fn resolve_rules_file_path(path: &Path) -> PathBuf {
    if path.exists() && path.is_dir() {
        path.join("contextstream.md")
    } else {
        path.to_path_buf()
    }
}

fn write_contextstream_block_to_path(
    path: &Path,
    new_block: &str,
    create_if_missing: bool,
) -> Result<bool> {
    let resolved_path = resolve_rules_file_path(path);
    let allow_create = create_if_missing || (path.exists() && path.is_dir());
    if !resolved_path.exists() && !allow_create {
        return Ok(false);
    }

    let existing = match std::fs::read_to_string(&resolved_path) {
        Ok(existing) => Some(existing),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && allow_create => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let existing_content = existing.as_deref().unwrap_or("");
    let stamped_block = stamp_block_with_canonical_rules_hash(new_block);

    let new_content =
        render_contextstream_block_for_path(&resolved_path, existing_content, &stamped_block)?;
    let skip_backup = existing
        .as_deref()
        .is_some_and(existing_rules_file_is_wholly_owned)
        && !safe_edit::backup_path(&resolved_path)?.exists();
    if skip_backup {
        safe_edit::write_public_owned_file_if_unchanged(
            &resolved_path,
            &new_content,
            existing.as_deref(),
        )?;
    } else {
        safe_edit::write_public_if_unchanged(&resolved_path, &new_content, existing.as_deref())?;
    }
    Ok(true)
}

fn existing_rules_file_is_wholly_owned(content: &str) -> bool {
    let Some((start_pos, end_pos)) = find_contextstream_block_bounds(content) else {
        return false;
    };
    let block = &content[start_pos..end_pos];
    if (!block.contains(CONTEXTSTREAM_END) && !block.contains(LEGACY_END))
        || !contextstream_rules_block_is_owned(block)
    {
        return false;
    }
    let prefix_owned = content[..start_pos].trim().is_empty()
        || [WINDSURF_ALWAYS_ON_FRONTMATTER, CURSOR_MDC_FRONTMATTER]
            .into_iter()
            .any(|frontmatter| is_generated_frontmatter(&content[..start_pos], frontmatter));
    prefix_owned && content[end_pos..].trim().is_empty()
}

fn render_contextstream_block_for_path(
    path: &Path,
    existing: &str,
    stamped_block: &str,
) -> Result<String> {
    let is_mdc = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mdc"));
    if !is_mdc {
        // Windsurf's block arrives with its always-on front matter on the
        // front. Front matter belongs only at the top of a file, so replace
        // just the block and keep the file's own front matter (adding ours
        // only when it has none) rather than stacking another copy above the
        // block on every rewrite.
        if let Some(block) = stamped_block.strip_prefix(WINDSURF_ALWAYS_ON_FRONTMATTER) {
            let (frontmatter, mut body) = split_leading_frontmatter(existing)
                .unwrap_or((WINDSURF_ALWAYS_ON_FRONTMATTER, existing));
            if frontmatter == WINDSURF_ALWAYS_ON_FRONTMATTER {
                // Collapse the copies earlier releases stacked up.
                while let Some(rest) = body.strip_prefix(WINDSURF_ALWAYS_ON_FRONTMATTER) {
                    body = rest;
                }
            }
            return Ok(format!(
                "{}{}",
                frontmatter,
                replace_contextstream_block(body, block)?
            ));
        }
        return replace_contextstream_block(existing, stamped_block);
    }

    // An existing Cursor rule may carry user-authored YAML fields. Preserve
    // that prefix byte-for-byte; only newly created/no-frontmatter files get
    // ContextStream's canonical always-on frontmatter.
    if let Some((frontmatter, body)) = split_leading_frontmatter(existing) {
        Ok(format!(
            "{}{}",
            frontmatter,
            replace_contextstream_block(body, stamped_block)?
        ))
    } else {
        Ok(format!(
            "{}{}",
            CURSOR_MDC_FRONTMATTER,
            replace_contextstream_block(existing, stamped_block)?
        ))
    }
}

/// Split a leading YAML frontmatter block (`---` … `---`) from its body while
/// preserving the prefix, including blank lines after the closing fence.
///
/// Only a frontmatter block anchored at the very start of the file is
/// recognized. A malformed opening fence is ordinary user content.
fn split_leading_frontmatter(content: &str) -> Option<(&str, &str)> {
    let first_newline = content.find('\n')?;
    if content[..first_newline].trim_end() != "---" {
        return None;
    }

    let rest = &content[first_newline + 1..];
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let mut body_start = first_newline + 1 + offset + line.len();
            while body_start < content.len()
                && matches!(content.as_bytes()[body_start], b'\r' | b'\n')
            {
                body_start += 1;
            }
            return Some((&content[..body_start], &content[body_start..]));
        }
        offset += line.len();
    }

    None
}

/// Splice the canonical teaching-bundle fingerprint into a managed block.
///
/// Every editor surface gets the same fingerprint. This is deliberately a
/// release-independent fingerprint of the bundled teaching templates, not a
/// digest of the rendered file: editor-specific formatting and workspace
/// identity must not make a freshly-written rules file look stale to the
/// process-global doctor/runtime checks.
///
/// If the block is malformed (no opening tag) we pass it through
/// untouched. The staleness check then degrades gracefully — readers
/// just see "no embedded hash → can't tell, assume stale on first
/// drift" rather than crashing.
fn stamp_block_with_canonical_rules_hash(block: &str) -> String {
    let cleaned = mcp_types::rules_hash::strip_hash_marker(block);
    let marker = mcp_types::rules_hash::format_hash_marker(canonical_rules_bundle_hash());

    let opening = CONTEXTSTREAM_START;
    let Some(start) = cleaned.find(opening) else {
        return cleaned;
    };
    let line_start = cleaned[..start].rfind('\n').map_or(0, |index| index + 1);
    let opening_prefix = &cleaned[line_start..start];
    let marker_prefix =
        if opening_prefix.chars().all(char::is_whitespace) || opening_prefix.trim() == "#" {
            opening_prefix
        } else {
            ""
        };
    let after_open = start + opening.len();
    // Skip a single trailing newline after the opening tag so the
    // marker sits on its own line, not glued to `<contextstream>`.
    let insert_at = if cleaned.as_bytes().get(after_open) == Some(&b'\n') {
        after_open + 1
    } else {
        after_open
    };

    let mut out = String::with_capacity(cleaned.len() + marker.len());
    out.push_str(&cleaned[..insert_at]);
    if insert_at == after_open {
        // No newline was present; preserve a clean line break before the marker.
        out.push('\n');
    }
    out.push_str(marker_prefix);
    out.push_str(&marker);
    out.push_str(&cleaned[insert_at..]);
    out
}

fn append_fingerprint_component(material: &mut Vec<u8>, label: &str, content: &str) {
    material.extend_from_slice(&(label.len() as u64).to_le_bytes());
    material.extend_from_slice(label.as_bytes());
    material.extend_from_slice(&(content.len() as u64).to_le_bytes());
    material.extend_from_slice(content.as_bytes());
}

/// Identity lines the generated header carries after the opening tag.
const WORKSPACE_IDENTITY_HEADER_PREFIXES: [&str; 3] =
    ["# Workspace: ", "# Project: ", "# Workspace ID: "];

/// Remove the `# Workspace:`, `# Project:` and `# Workspace ID:` header lines.
///
/// The generator fills them with placeholders (`Workspace`, `mcp`, the all-zero
/// UUID) when it has no workspace, and an agent reading rules that name a
/// workspace id passes it to `init`, which fails with `404 Workspace 0000…`.
/// Rules that apply to every project have no workspace to name, so they name
/// none and tell the agent to use the ids `init` returns.
fn without_workspace_identity_header(content: &str) -> String {
    let Some(start) = content.find(CONTEXTSTREAM_START) else {
        return content.to_string();
    };
    let header_start = start + CONTEXTSTREAM_START.len();
    // The header is the run of lines after the opening tag, up to a blank line.
    let header_end = content[header_start..]
        .find("\n\n")
        .map_or(content.len(), |offset| header_start + offset);
    let kept: Vec<&str> = content[header_start..header_end]
        .split('\n')
        .filter(|line| {
            let line = line.trim_start();
            !WORKSPACE_IDENTITY_HEADER_PREFIXES
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect();
    format!(
        "{}{}{}",
        &content[..header_start],
        kept.join("\n"),
        &content[header_end..]
    )
}

/// Rules for the editor's global file. They apply to every project the editor
/// opens, so they carry no workspace identity (see
/// [`without_workspace_identity_header`]).
fn global_rules_content(editor: &Editor) -> String {
    if *editor == Editor::Aider {
        return aider_read_pointer_block("~/.contextstream/rules.md");
    }
    if *editor == Editor::Antigravity {
        return antigravity_plugin_rules();
    }
    without_workspace_identity_header(&generate_rule_content(
        editor,
        None,
        None,
        mode_for_editor(editor),
    ))
}

fn project_rules_content(
    editor: &Editor,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
) -> String {
    let mut rules = generate_rule_content(
        editor,
        workspace_id,
        workspace_name,
        mode_for_editor(editor),
    );
    if let Some(name) = project_name {
        rules = rules.replace("# Project: mcp", &format!("# Project: {}", name));
    }
    if *editor == Editor::Aider {
        return aider_read_pointer_block(SHARED_PROJECT_RULES_PATH);
    }
    if uses_project_gemini_md(editor) {
        rules = rules.replace(
            CONTEXTSTREAM_END,
            &format!(
                "For comprehensive long-form rules, import `@./{}` where supported.\n{}",
                SHARED_PROJECT_RULES_PATH, CONTEXTSTREAM_END
            ),
        );
    }
    rules
}

/// What a project's rules file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectRulesForm {
    /// The whole managed block, with the project's identity header.
    Full,
    /// Only the project's identity header. Every editor on this machine that
    /// reads the file also loads the whole block from its global rules file in
    /// every session, so a full copy here put the block into each session in
    /// the project twice (about 45 KB for Claude Code, 58 KB for Codex).
    Header,
}

/// Marks a project rules block that holds only the project's identity.
pub(crate) const PROJECT_HEADER_MARKER: &str = "<!-- contextstream-project-header -->";

/// Set to `full` to keep the whole block in project rules files, for a
/// checkout whose rules file is committed and read by teammates who have not
/// run ContextStream setup themselves. Set to `header` to put the block back
/// in a global rules file this machine keeps without it (see
/// [`global_rules_left_without_block`]), so project files name only the
/// project.
pub(crate) const ENV_PROJECT_RULES: &str = "CONTEXTSTREAM_PROJECT_RULES";

/// Editors that load their global rules file in every session, beside the
/// project's rules file. Checked with the real binaries (Claude Code 2.1.317,
/// Codex 0.163.0) and Gemini CLI's documented memory hierarchy. Other editors
/// keep the full block in project files.
fn loads_global_rules_in_every_session(editor: &Editor) -> bool {
    matches!(
        editor,
        Editor::ClaudeCode | Editor::Codex | Editor::GeminiCli
    )
}

/// The global rules file `editor` itself reads, which is not always the one
/// setup writes: Claude Code reads `$CLAUDE_CONFIG_DIR/CLAUDE.md` when that is
/// set, and Codex reads `AGENTS.override.md` in `$CODEX_HOME` (default
/// `~/.codex`) in place of `AGENTS.md` when it has content.
fn global_rules_file_read_by(editor: &Editor) -> Option<PathBuf> {
    let set_dir = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    match editor {
        Editor::ClaudeCode => set_dir("CLAUDE_CONFIG_DIR")
            .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
            .map(|dir| dir.join("CLAUDE.md")),
        Editor::Codex => {
            let dir = set_dir("CODEX_HOME")
                .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))?;
            let override_file = dir.join("AGENTS.override.md");
            let has_content = std::fs::read_to_string(&override_file)
                .is_ok_and(|content| !content.trim().is_empty());
            Some(if has_content {
                override_file
            } else {
                dir.join("AGENTS.md")
            })
        }
        _ => editor.rules_path(None),
    }
}

/// Whether the global rules file `editor` reads holds the managed block.
fn global_rules_hold_block(editor: &Editor) -> bool {
    global_rules_file_read_by(editor)
        .and_then(|path| std::fs::read_to_string(resolve_rules_file_path(&path)).ok())
        .is_some_and(|content| content_has_owned_contextstream_rules(&content))
}

/// The explicit choice made with [`ENV_PROJECT_RULES`], if any.
fn project_rules_choice() -> Option<ProjectRulesForm> {
    let value = std::env::var(ENV_PROJECT_RULES).ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "full" => Some(ProjectRulesForm::Full),
        "header" => Some(ProjectRulesForm::Header),
        _ => None,
    }
}

/// The editors setup had recorded before this run replaced the record with
/// its own selection, so a setup re-run tells an editor it set up earlier from
/// one it is adding now.
static SELECTION_BEFORE_SETUP: OnceLock<Option<Vec<String>>> = OnceLock::new();

fn recorded_selection() -> Option<Vec<String>> {
    match mcp_client::activation::configured_client_selection() {
        Ok(selection) if selection.recorded => Some(selection.clients),
        _ => None,
    }
}

/// Called by setup just before it records the editors it is configuring.
pub(crate) fn note_selection_before_setup() {
    SELECTION_BEFORE_SETUP.get_or_init(recorded_selection);
}

/// Whether setup configured `editor` on this machine before this run.
fn set_up_before_this_run(editor: &Editor) -> bool {
    let selection = match SELECTION_BEFORE_SETUP.get() {
        Some(before) => before.clone(),
        None => recorded_selection(),
    };
    selection.is_some_and(|clients| clients.iter().any(|id| id == editor.id()))
}

/// The global rules file `editor` reads, when this machine keeps it without
/// the block: the editor loads that file in every session, setup configured
/// the editor before this run, and the file (one setup writes) holds no
/// ContextStream block. Someone took the block out, so the rules live in the
/// project files. Putting it back would load the block twice in every session
/// of each project whose file still holds it, as 1.0.62's `update` did on the
/// Mac (2026-11-03). Rules writes leave such a file as it is;
/// `CONTEXTSTREAM_PROJECT_RULES=header` puts the block back.
pub fn global_rules_left_without_block(editor: &Editor) -> Option<PathBuf> {
    if project_rules_choice() == Some(ProjectRulesForm::Header)
        || !loads_global_rules_in_every_session(editor)
        || !set_up_before_this_run(editor)
    {
        return None;
    }
    let read = global_rules_file_read_by(editor)?;
    (editor.all_rules_paths(None).contains(&read) && !global_rules_hold_block(editor))
        .then_some(read)
}

/// What setup and update-rules say about a global rules file this machine
/// keeps without the block.
pub fn global_rules_kept_line(editor: &Editor, path: &Path) -> String {
    format!(
        "{}: left {} without the ContextStream block; this machine keeps the rules in project files. To keep them in the global file instead, run `{}=header contextstream-mcp update-rules --scope=all` in each set-up project.",
        editor.display_name(),
        home_relative_display(path),
        ENV_PROJECT_RULES
    )
}

/// `path` as the lines setup prints name it: under `~/` when it is in HOME.
fn home_relative_display(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("`~/{}`", rest.display()),
        None => format!("`{}`", path.display()),
    }
}

/// The global rules file `editor` reads, as the lines setup prints name it.
fn global_rules_read_display(editor: &Editor) -> String {
    match global_rules_file_read_by(editor) {
        Some(path) => home_relative_display(&path),
        None => global_rules_display(editor).to_string(),
    }
}

/// Why a project rules file takes the form it does, for the line setup and
/// update-rules print about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectRulesReason {
    /// Every editor reading the file loads the block from its global rules
    /// file.
    GlobalHoldsBlock,
    /// `CONTEXTSTREAM_PROJECT_RULES=full`.
    AskedForFull,
    /// This editor reads the file and is not known to load a global rules file
    /// in every session.
    ProjectRulesOnly(Editor),
    /// This editor reads the file, and its global rules file holds no block.
    GlobalLacksBlock(Editor),
}

impl ProjectRulesReason {
    /// What setup and update-rules say about `editor`'s project rules file in
    /// `form`; nothing for an editor whose project file always holds the whole
    /// block.
    pub fn describe(self, editor: &Editor, form: ProjectRulesForm) -> Option<String> {
        let file = editor
            .rules_path(Some(Path::new("")))
            .map(|path| format!("`{}`", path.display()))
            .unwrap_or_else(|| "the project rules file".to_string());
        match (form, self) {
            (ProjectRulesForm::Header, _) => Some(format!(
                "{file} names the project only: {} loads the rules from {}",
                editor.display_name(),
                global_rules_read_display(editor)
            )),
            (_, Self::AskedForFull) => Some(format!(
                "{file} keeps the whole block ({}=full)",
                ENV_PROJECT_RULES
            )),
            (_, Self::ProjectRulesOnly(reader)) if reader != *editor => Some(format!(
                "{file} keeps the whole block: {} also reads it",
                reader.display_name()
            )),
            (_, Self::GlobalLacksBlock(reader)) => Some(format!(
                "{file} keeps the whole block: {} holds no ContextStream block, so this machine keeps the rules in project files",
                global_rules_read_display(&reader)
            )),
            _ => None,
        }
    }
}

/// The form `editor`'s project rules file takes, and why, given the editors
/// that read project rules on this machine (`readers`) and whether each one's
/// global rules file holds the block. Editors sharing the file (several read
/// `AGENTS.md`) all decide alike, so they never rewrite each other's block.
pub(crate) fn project_rules_decision_for(
    editor: &Editor,
    readers: &[Editor],
    holds_block: impl Fn(&Editor) -> bool,
) -> (ProjectRulesForm, ProjectRulesReason) {
    let file = editor.rules_path(Some(Path::new("")));
    if file.is_none() {
        return (
            ProjectRulesForm::Full,
            ProjectRulesReason::ProjectRulesOnly(*editor),
        );
    }
    // The editor itself first, so a reason names it before an editor it
    // shares the file with.
    let mut sharing = vec![*editor];
    sharing.extend(
        readers
            .iter()
            .filter(|reader| *reader != editor && reader.rules_path(Some(Path::new(""))) == file)
            .copied(),
    );
    if let Some(reader) = sharing
        .iter()
        .find(|reader| !loads_global_rules_in_every_session(reader))
    {
        return (
            ProjectRulesForm::Full,
            ProjectRulesReason::ProjectRulesOnly(*reader),
        );
    }
    if let Some(reader) = sharing.iter().find(|reader| !holds_block(reader)) {
        return (
            ProjectRulesForm::Full,
            ProjectRulesReason::GlobalLacksBlock(*reader),
        );
    }
    (
        ProjectRulesForm::Header,
        ProjectRulesReason::GlobalHoldsBlock,
    )
}

/// The form [`project_rules_decision_for`] chooses.
#[cfg(test)]
pub(crate) fn project_rules_form_for(
    editor: &Editor,
    readers: &[Editor],
    holds_block: impl Fn(&Editor) -> bool,
) -> ProjectRulesForm {
    project_rules_decision_for(editor, readers, holds_block).0
}

/// The editors that read project rules on this machine: the ones setup
/// configured, or, for an install that predates that record, every editor
/// found installed.
fn project_rules_readers() -> Vec<Editor> {
    match mcp_client::activation::configured_client_selection() {
        Ok(selection) if selection.recorded => selection
            .clients
            .iter()
            .filter_map(|id| Editor::from_id(id))
            .collect(),
        _ => super::editors::detect_installed_editors(),
    }
}

/// The form `editor`'s project rules take on this machine.
pub fn project_rules_form(editor: &Editor) -> ProjectRulesForm {
    project_rules_form_after(editor, false)
}

/// [`project_rules_form`] right after this run wrote `editor`'s global rules
/// (`global_written`). A dry run leaves that file as it was, yet the run would
/// put the block in it, so it counts when it is the file the editor reads.
pub fn project_rules_form_after(editor: &Editor, global_written: bool) -> ProjectRulesForm {
    project_rules_decision_after(editor, global_written).0
}

/// [`project_rules_form_after`], and why.
pub fn project_rules_decision_after(
    editor: &Editor,
    global_written: bool,
) -> (ProjectRulesForm, ProjectRulesReason) {
    if project_rules_choice() == Some(ProjectRulesForm::Full) {
        return (ProjectRulesForm::Full, ProjectRulesReason::AskedForFull);
    }
    let written_is_read = global_written
        && global_rules_file_read_by(editor)
            .is_some_and(|read| editor.all_rules_paths(None).contains(&read));
    project_rules_decision_for(editor, &project_rules_readers(), |reader| {
        (written_is_read && reader == editor) || global_rules_hold_block(reader)
    })
}

/// Where the full rules come from, as the header names it.
fn global_rules_display(editor: &Editor) -> &'static str {
    match editor {
        Editor::ClaudeCode => "`~/.claude/CLAUDE.md`",
        Editor::Codex => "`~/.codex/AGENTS.md`",
        Editor::GeminiCli => "`~/.gemini/GEMINI.md`",
        _ => "your global rules file",
    }
}

/// The project rules block in [`ProjectRulesForm::Header`]: the project's
/// identity, the same lines the full block opens with, and where the full rules
/// come from.
fn project_rules_header_content(
    editor: &Editor,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
) -> String {
    let global = global_rules_display(editor);
    let content = format!(
        "{start}\n{marker}\n# Workspace: {workspace}\n# Project: {project}\n# Workspace ID: {workspace_id}\n\nThis project uses ContextStream: use the workspace and project above with `init(...)` and `context(...)`.\nThe full ContextStream rules are not repeated here. They are in {global}, which {editor_name} loads in every session, in this project and outside it.\nIf your instructions hold no ContextStream rules block from {global}, run `contextstream-mcp update-rules --scope=all` in a terminal to restore it.\n{end}\n",
        start = CONTEXTSTREAM_START,
        marker = PROJECT_HEADER_MARKER,
        workspace = workspace_name.unwrap_or(DEFAULT_WORKSPACE_NAME),
        project = project_name.unwrap_or("mcp"),
        workspace_id = workspace_id.unwrap_or(DEFAULT_WORKSPACE_ID),
        editor_name = editor.display_name(),
        end = CONTEXTSTREAM_END,
    );
    if *editor == Editor::ClaudeCode {
        apply_mcp_prefix(&content)
    } else {
        content
    }
}

/// Whether a rules file's managed block is the project header form.
pub(crate) fn content_is_project_header(content: &str) -> bool {
    find_contextstream_block_bounds(content)
        .is_some_and(|(start, end)| content[start..end].contains(PROJECT_HEADER_MARKER))
}

/// Whether the global rules `editor` reads lack the block a project header
/// relies on.
pub(crate) fn project_header_lacks_global_rules(editor: &Editor) -> bool {
    !global_rules_hold_block(editor)
}

fn compute_rules_bundle_hash(teaching_contract: &str) -> String {
    let mut material = Vec::new();
    append_fingerprint_component(
        &mut material,
        "fingerprint-contract",
        RULES_BUNDLE_FINGERPRINT_VERSION,
    );
    append_fingerprint_component(&mut material, "teaching-contract", teaching_contract);

    for editor in Editor::all() {
        append_fingerprint_component(
            &mut material,
            &format!("{}:global", editor.id()),
            &global_rules_content(editor),
        );
        append_fingerprint_component(
            &mut material,
            &format!("{}:project", editor.id()),
            &project_rules_content(editor, None, None, None),
        );
        if loads_global_rules_in_every_session(editor) {
            append_fingerprint_component(
                &mut material,
                &format!("{}:project-header", editor.id()),
                &project_rules_header_content(editor, None, None, None),
            );
        }
    }

    // These sidecars affect whether/how the managed teaching is loaded even
    // though they are outside the XML block itself. Folding them in ensures a
    // content-only change still invalidates the installed teaching bundle.
    append_fingerprint_component(
        &mut material,
        "shared-project-rules",
        &shared_rules_content(None, None, None),
    );
    append_fingerprint_component(&mut material, "cursor-frontmatter", CURSOR_MDC_FRONTMATTER);
    append_fingerprint_component(
        &mut material,
        "copilot-skill",
        &canonical_copilot_skill_content(),
    );
    let antigravity_skill = antigravity_skill_files();
    append_fingerprint_component(&mut material, "antigravity-skill", &antigravity_skill.skill);
    append_fingerprint_component(
        &mut material,
        "antigravity-skill-reference",
        &antigravity_skill.reference,
    );

    mcp_types::rules_hash::fnv1a_64_hex(&material)
}

fn compute_canonical_rules_bundle_hash() -> String {
    compute_rules_bundle_hash(HARNESS_TEACHING_VERSION)
}

fn canonical_rules_bundle_hash() -> &'static str {
    CANONICAL_RULES_BUNDLE_HASH
        .get_or_init(compute_canonical_rules_bundle_hash)
        .as_str()
}

fn record_taught_evidence(editor: &Editor) {
    if safe_edit::is_dry_run() || !crate::readiness_evidence_writes_enabled() {
        return;
    }

    if let Err(error) = mcp_client::harness_readiness::record_taught(
        editor.harness_id(),
        HARNESS_TEACHING_VERSION,
        canonical_rules_bundle_hash(),
    ) {
        tracing::warn!(
            editor = editor.id(),
            error = %error,
            "Rules were written, but harness readiness evidence could not be recorded"
        );
    }
}

/// Initialize the process-global `canonical_rules_hash()` from this
/// binary's complete teaching bundle. Producers call this once during startup
/// so request bodies, doctor, runtime drift checks, file markers, and readiness
/// evidence all use exactly the same value.
///
/// Rendering and hashing every editor's teaching surface costs milliseconds,
/// and most short-lived processes (editor `hook` invocations fire on every
/// tool call) never read the hash. Registration is therefore lazy: the bundle
/// is rendered once, on the first read, from the same deterministic inputs, so
/// every reader observes the identical value an eager install produced.
pub fn install_canonical_rules_hash() {
    mcp_types::rules_hash::set_canonical_rules_hash_provider(owned_canonical_rules_bundle_hash);
    mcp_types::rules_hash::set_editor_rules_previewer(preview_editor_rules);
}

/// The `help(action="editor_rules")` preview (#393): for each requested
/// editor, the file its rules go to and what `update-rules` would do there,
/// and, when one editor is asked for, the block itself. On the hosted gateway
/// (local files denied) installed files are not read: they would be the
/// gateway's, not the caller's.
fn preview_editor_rules(request: &mcp_types::rules_hash::EditorRulesPreviewRequest) -> String {
    let read_installed = !mcp_client::local_files_denied();
    let wants_all = request.editors.is_empty()
        || request
            .editors
            .iter()
            .any(|editor| editor.trim().eq_ignore_ascii_case("all"));
    let mut editors: Vec<Editor> = Vec::new();
    let mut unknown: Vec<&str> = Vec::new();
    if wants_all {
        editors.extend(Editor::all().iter().copied());
    } else {
        for name in &request.editors {
            match Editor::from_id(name.trim()) {
                Some(editor) if !editors.contains(&editor) => editors.push(editor),
                Some(_) => {}
                None => unknown.push(name.as_str()),
            }
        }
    }
    let project = request.folder_path.as_deref().map(Path::new);
    // The checkout's own binding names its workspace and project, as
    // `update-rules --scope project` would use it, when the call does not.
    let bound = project
        .filter(|_| read_installed)
        .and_then(|project| super::read_project_config(project).ok().flatten());
    let workspace_id = request.workspace_id.clone().or_else(|| {
        bound
            .as_ref()
            .and_then(|config| config.workspace_id.clone())
    });
    let workspace_name = request.workspace_name.clone().or_else(|| {
        bound
            .as_ref()
            .and_then(|config| config.workspace_name.clone())
    });
    let project_name = request.project_name.clone().or_else(|| {
        bound
            .as_ref()
            .and_then(|config| config.project_name.clone())
    });
    let mut lines = Vec::new();
    let mut shown_block: Option<(String, String)> = None;
    for editor in &editors {
        let mut targets = Vec::new();
        if let Some(path) = editor.all_rules_paths(None).into_iter().next() {
            targets.push(("global", path, global_rules_content(editor)));
        }
        if let Some(project) = project {
            if let Some(path) = editor.all_rules_paths(Some(project)).into_iter().next() {
                let form = if read_installed {
                    project_rules_form(editor)
                } else {
                    ProjectRulesForm::Full
                };
                let content = project_rules_content_as(
                    editor,
                    workspace_id.as_deref(),
                    workspace_name.as_deref(),
                    project_name.as_deref(),
                    form,
                );
                targets.push(("project", path, content));
            }
        }
        for (scope, path, content) in targets {
            let block = stamp_block_with_canonical_rules_hash(&content);
            let path = if read_installed {
                resolve_rules_file_path(&path)
            } else {
                path
            };
            let state = if read_installed {
                installed_rules_state(&path, &block)
            } else {
                format!(
                    "update-rules writes a {}-character block here",
                    block.chars().count()
                )
            };
            let shown_path = home_relative(&path);
            lines.push(format!(
                "- {} ({scope}): {shown_path} — {state}",
                editor.display_name()
            ));
            if editors.len() == 1 && (shown_block.is_none() || scope == "project") {
                shown_block = Some((shown_path, block));
            }
        }
    }

    let mut text = if read_installed {
        String::from(
            "Editor rules preview: no files or hooks were changed. `contextstream-mcp update-rules` writes these (add `--scope project` for the checkout's files); restart the editor afterwards.\n",
        )
    } else {
        String::from(
            "Editor rules preview from the hosted gateway (no files or hooks were changed), which cannot see your files: this is what `contextstream-mcp update-rules` writes, not a comparison with what is installed. Run it on your machine to update them.\n",
        )
    };
    if lines.is_empty() && unknown.is_empty() {
        text.push_str("No editor rules files to preview.\n");
    }
    for line in &lines {
        text.push_str(line);
        text.push('\n');
    }
    if !unknown.is_empty() {
        text.push_str(&format!(
            "Unknown editor(s): {}. Known: {}.\n",
            unknown.join(", "),
            Editor::all()
                .iter()
                .map(Editor::id)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    match shown_block {
        Some((path, block)) => text.push_str(&format!(
            "\nThe block for {path} ({} characters):\n\n{block}",
            block.chars().count()
        )),
        None if editors.len() > 1 => {
            text.push_str("\nPass editors=[\"<id>\"] (one editor) to see the block itself.")
        }
        None => {}
    }
    text
}

/// What `update-rules` would do to the rules file at `path`, given the block
/// it writes: nothing, add it, or change the installed block (by how many
/// lines).
fn installed_rules_state(path: &Path, block: &str) -> String {
    let size = block.chars().count();
    let Ok(existing) = std::fs::read_to_string(path) else {
        return format!("not installed; update-rules would add a {size}-character block");
    };
    if find_contextstream_block_bounds(&existing).is_none() {
        return format!(
            "no ContextStream block yet; update-rules would add a {size}-character block"
        );
    }
    match render_contextstream_block_for_path(path, &existing, block) {
        Ok(updated) if updated == existing => "up to date".to_string(),
        Ok(updated) => {
            let (added, removed) = line_changes(&existing, &updated);
            format!(
                "out of date; update-rules would change the block (+{added} −{removed} lines, {} → {} characters in the file)",
                existing.chars().count(),
                updated.chars().count()
            )
        }
        Err(error) => format!("cannot be updated as it stands: {error}"),
    }
}

/// Lines `after` adds and `before` loses, counted as multisets: a summary of
/// the change, not a diff.
fn line_changes(before: &str, after: &str) -> (usize, usize) {
    let mut counts: HashMap<&str, isize> = HashMap::new();
    for line in before.lines() {
        *counts.entry(line).or_default() -= 1;
    }
    for line in after.lines() {
        *counts.entry(line).or_default() += 1;
    }
    let added = counts.values().filter(|count| **count > 0).sum::<isize>();
    let removed = -counts.values().filter(|count| **count < 0).sum::<isize>();
    (added as usize, removed as usize)
}

/// `path` with the home directory shown as `~`.
fn home_relative(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn owned_canonical_rules_bundle_hash() -> String {
    canonical_rules_bundle_hash().to_owned()
}

fn shared_rules_content(
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
) -> String {
    let mut content = generate_rule_content(
        &Editor::Codex,
        workspace_id,
        workspace_name,
        RulesMode::Full,
    );
    if let Some(name) = project_name {
        content = content.replace("# Project: mcp", &format!("# Project: {}", name));
    }
    content
}

fn parse_workspace_identity_from_rules_content(content: &str) -> (Option<String>, Option<String>) {
    let workspace_name = content.lines().find_map(|line| {
        line.trim()
            .strip_prefix("# Workspace: ")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    });

    let workspace_id = content.lines().find_map(|line| {
        line.trim()
            .strip_prefix("# Workspace ID: ")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    });

    (workspace_id, workspace_name)
}

/// Return whether a delimited rules block is recognizably owned by
/// ContextStream.
///
/// The XML-style tags are intentionally human-readable and are not, by
/// themselves, an ownership claim: a user may legitimately use
/// `<contextstream>` in their own instructions. New blocks carry the explicit
/// content-hash marker. For backward compatibility, accept the old HTML
/// sentinels and the stable identity/header combination emitted by all
/// unmarked XML templates.
fn contextstream_rules_block_is_owned(block: &str) -> bool {
    if block.contains(RULES_HASH_MARKER_PREFIX)
        || block.contains(LEGACY_START)
        || block.contains(LEGACY_END)
    {
        return true;
    }

    let has_workspace_name = block
        .lines()
        .any(|line| line.trim_start().starts_with("# Workspace: "));
    let has_workspace_id = block
        .lines()
        .any(|line| line.trim_start().starts_with("# Workspace ID: "));
    let has_generated_header =
        block.contains("# ContextStream Rules") && block.contains("MANDATORY STARTUP:");

    has_workspace_name && has_workspace_id && has_generated_header
}

pub(crate) fn content_has_owned_contextstream_rules(content: &str) -> bool {
    let Some((start, end)) = find_contextstream_block_bounds(content) else {
        return false;
    };
    let block = &content[start..end];
    (block.contains(CONTEXTSTREAM_END) || block.contains(LEGACY_END))
        && contextstream_rules_block_is_owned(block)
}

fn is_placeholder_workspace_name(value: &str) -> bool {
    value == DEFAULT_WORKSPACE_NAME
}

fn is_placeholder_workspace_id(value: &str) -> bool {
    value == DEFAULT_WORKSPACE_ID
}

fn prefer_inferred_value(
    current: &mut Option<String>,
    candidate: Option<String>,
    is_placeholder: fn(&str) -> bool,
) {
    let Some(candidate) = candidate else {
        return;
    };

    let current_is_placeholder = current.as_deref().map(is_placeholder).unwrap_or(true);
    let candidate_is_placeholder = is_placeholder(&candidate);

    if current.is_none() || (current_is_placeholder && !candidate_is_placeholder) {
        *current = Some(candidate);
    }
}

pub(crate) fn infer_workspace_identity_from_existing_rules(
    editors: &[Editor],
    project_path: Option<&Path>,
    include_global: bool,
    include_project: bool,
) -> (Option<String>, Option<String>) {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

    let mut push_candidate = |path: PathBuf| {
        if seen.insert(path.clone()) {
            candidates.push(path);
        }
    };

    if include_global {
        for editor in editors {
            for path in editor.all_rules_paths(None) {
                push_candidate(path);
            }
        }

        if let Some(home) = dirs::home_dir() {
            push_candidate(home.join(".contextstream").join("rules.md"));
        }
    }

    if include_project {
        if let Some(project_path) = project_path {
            for editor in editors {
                for path in editor.all_rules_cleanup_paths(Some(project_path)) {
                    push_candidate(path);
                }
            }

            push_candidate(project_path.join(SHARED_PROJECT_RULES_PATH));
        }
    }

    let mut workspace_id = None;
    let mut workspace_name = None;

    for path in candidates {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some((start, end)) = find_contextstream_block_bounds(&content) else {
            continue;
        };
        let block = &content[start..end];
        if !contextstream_rules_block_is_owned(block)
            || (!block.contains(CONTEXTSTREAM_END) && !block.contains(LEGACY_END))
        {
            continue;
        }

        let (candidate_id, candidate_name) = parse_workspace_identity_from_rules_content(block);
        prefer_inferred_value(&mut workspace_id, candidate_id, is_placeholder_workspace_id);
        prefer_inferred_value(
            &mut workspace_name,
            candidate_name,
            is_placeholder_workspace_name,
        );

        if workspace_id
            .as_deref()
            .is_some_and(|value| !is_placeholder_workspace_id(value))
            && workspace_name
                .as_deref()
                .is_some_and(|value| !is_placeholder_workspace_name(value))
        {
            break;
        }
    }

    (workspace_id, workspace_name)
}

fn write_shared_project_rules(
    project_path: &Path,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
) -> Result<PathBuf> {
    let shared_rules_path = project_path.join(SHARED_PROJECT_RULES_PATH);
    let shared = shared_rules_content(workspace_id, workspace_name, project_name);
    write_contextstream_block_to_path(&shared_rules_path, &shared, true)?;
    Ok(shared_rules_path)
}

fn build_copilot_skill_content() -> String {
    let base = r#"---
name: contextstream-workflow
description: "Manage persistent AI memory across sessions with ContextStream MCP."
---

<!-- ContextStream managed Copilot skill v2 sha256: 0000000000000000000000000000000000000000000000000000000000000000 -->

# ContextStream Workflow Skill

## Purpose

Use ContextStream to keep plans, tasks, decisions, lessons, and implementation context available across Copilot sessions.

## Session Lifecycle

### 1. Start the session

Always call `init` at the beginning of a new session:

```
init(
  folder_path="<project_path>",
  context_hint="<user's first message>"
)
```

Then call `context` with the current request:

```
context(
  user_message="<current user message>"
)
```

For later messages in the same session, call `context` first before doing more work.

Before inventing a workflow from memory, check whether ContextStream already surfaced relevant skills, docs, lessons, or decisions for the task.
Use `skill(action="list")`, `memory(action="list_docs")`, `session(action="get_lessons")`, and `memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when ids are available and the task is unfamiliar or likely already documented.
Reuse the current `project_id` returned by `init` or `context` for project-scoped docs, events, and skills instead of guessing.

### 2. Plan multi-step work

Capture a persistent plan:

```
session(
  action="capture_plan",
  title="Implement feature X",
  steps=[
    {"id": "1", "title": "Research the current code path", "order": 1},
    {"id": "2", "title": "Implement the change", "order": 2},
    {"id": "3", "title": "Add verification", "order": 3}
  ]
)
```

Then create linked tasks:

```
memory(
  action="create_task",
  title="Implement the change",
  plan_id="<plan_id>",
  plan_step_id="2",
  priority="high"
)
```

### 3. Track progress while working

Start a task:

```
memory(
  action="update_task",
  task_id="<task_id>",
  status="in_progress"
)
```

Capture a technical decision:

```
session(
  action="capture",
  event_type="decision",
  title="Use repository pattern for data access",
  content="Chose a repository layer to isolate persistence logic and simplify testing."
)
```

Finish a task:

```
memory(
  action="update_task",
  task_id="<task_id>",
  status="completed"
)
```

### 4. Capture lessons

When a mistake or correction happens, save a lesson immediately:

```
session(
  action="capture_lesson",
  title="Check pagination behavior before assuming full results",
  trigger="Assumed the API returned all records in one response",
  impact="Only the first page was processed",
  prevention="Verify pagination semantics before implementing the fetch path",
  severity="medium"
)
```

### 5. Finish the work

Update the plan:

```
session(
  action="update_plan",
  plan_id="<plan_id>",
  status="completed"
)
```

Capture a summary event:

```
memory(
  action="create_event",
  event_type="implementation",
  title="Feature X complete",
  content="Implemented the change, added tests, and verified the result."
)
```

## Search-First Workflow

- Before local code discovery, use `search(mode="auto", query="...")`
- Use `search(mode="keyword")` for exact symbols or strings
- Use `search(mode="pattern")` for glob or regex-style lookup
- Use local reads only after search narrows the file set
"#;
    format!("{}\n\n{}", base.trim_end(), HANDOFF_GUIDANCE.trim())
}

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hex::encode(hasher.finalize())
}

fn normalize_copilot_skill_line_endings(content: &str) -> Cow<'_, str> {
    if content.contains("\r\n") {
        Cow::Owned(content.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(content)
    }
}

fn stamp_copilot_skill_hash(mut content: String) -> String {
    let hash_start = content
        .find(COPILOT_SKILL_HASH_MARKER_PREFIX)
        .expect("Copilot skill template must contain its managed hash marker")
        + COPILOT_SKILL_HASH_MARKER_PREFIX.len();
    let hash_end = hash_start + COPILOT_SKILL_HASH_PLACEHOLDER.len();
    assert_eq!(
        &content[hash_start..hash_end],
        COPILOT_SKILL_HASH_PLACEHOLDER,
        "Copilot skill template must contain the hash placeholder"
    );

    let fingerprint = sha256_hex(&[content.as_bytes()]);
    content.replace_range(hash_start..hash_end, &fingerprint);
    content
}

fn copilot_skill_hash_marker_is_valid(content: &str) -> bool {
    let normalized = normalize_copilot_skill_line_endings(content);
    let content = normalized.as_ref();
    let Some(marker_start) = content.find(COPILOT_SKILL_HASH_MARKER_PREFIX) else {
        return false;
    };
    let hash_start = marker_start + COPILOT_SKILL_HASH_MARKER_PREFIX.len();
    let Some(relative_hash_end) = content[hash_start..].find(COPILOT_SKILL_HASH_MARKER_SUFFIX)
    else {
        return false;
    };
    let hash_end = hash_start + relative_hash_end;
    let marker_end = hash_end + COPILOT_SKILL_HASH_MARKER_SUFFIX.len();
    let claimed_hash = &content[hash_start..hash_end];

    if claimed_hash.len() != COPILOT_SKILL_HASH_PLACEHOLDER.len()
        || !claimed_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        || content[marker_end..].contains(COPILOT_SKILL_HASH_MARKER_PREFIX)
    {
        return false;
    }

    // The marker must be a standalone line. This prevents an otherwise valid
    // hash-looking fragment embedded in user prose from declaring ownership.
    let line_start = content[..marker_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line_end = content[marker_end..]
        .find('\n')
        .map_or(content.len(), |index| marker_end + index);
    if !content[line_start..marker_start].trim().is_empty()
        || !content[marker_end..line_end].trim().is_empty()
    {
        return false;
    }

    let actual_hash = sha256_hex(&[
        &content.as_bytes()[..hash_start],
        COPILOT_SKILL_HASH_PLACEHOLDER.as_bytes(),
        &content.as_bytes()[hash_end..],
    ]);
    claimed_hash.eq_ignore_ascii_case(&actual_hash)
}

fn write_copilot_skill_file(project_path: &Path) -> Result<()> {
    let skill_path = project_path.join(COPILOT_SKILL_PATH);
    let content = canonical_copilot_skill_content();
    let existing = match std::fs::read_to_string(&skill_path) {
        Ok(existing) => {
            if !copilot_skill_is_owned(&existing) {
                anyhow::bail!(
                    "Refusing to overwrite user-owned Copilot skill {}",
                    skill_path.display()
                );
            }
            Some(existing)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if existing.is_some() && !safe_edit::backup_path(&skill_path)?.exists() {
        safe_edit::write_public_owned_file_if_unchanged(
            &skill_path,
            &content,
            existing.as_deref(),
        )?;
    } else {
        safe_edit::write_public_if_unchanged(&skill_path, &content, existing.as_deref())?;
    }
    Ok(())
}

fn canonical_copilot_skill_content() -> String {
    let mut content = build_copilot_skill_content().trim().to_string();
    content.push('\n');
    stamp_copilot_skill_hash(content)
}

fn copilot_skill_is_owned(content: &str) -> bool {
    let normalized = normalize_copilot_skill_line_endings(content);
    let normalized = normalized.as_ref();

    if normalized == canonical_copilot_skill_content()
        || copilot_skill_hash_marker_is_valid(normalized)
    {
        return true;
    }

    let fingerprint = sha256_hex(&[normalized.as_bytes()]);
    LEGACY_COPILOT_SKILL_SHA256.contains(&fingerprint.as_str())
}

fn aider_read_pointer_block(shared_rules_relative_path: &str) -> String {
    format!(
        "# {}\n# ContextStream managed rules reference\nread:\n  - {}\n# {}",
        CONTEXTSTREAM_START, shared_rules_relative_path, CONTEXTSTREAM_END
    )
}

/// Apply MCP tool name prefix for Claude Code.
/// Converts `init(`, `context(`, etc. to `mcp__contextstream__init(`, etc.
fn apply_mcp_prefix(content: &str) -> String {
    let mut result = content.to_string();
    for &tool in TOOL_NAMES {
        // Match tool_name( but not already prefixed
        let plain = format!("`{}(", tool);
        let prefixed = format!("`{}{}(", CLAUDE_MCP_PREFIX, tool);
        result = result.replace(&plain, &prefixed);

        // Match tool_name) in backtick contexts
        let plain_bt = format!("{}(", tool);
        let prefixed_bt = format!("{}{}(", CLAUDE_MCP_PREFIX, tool);
        // Only replace if not already prefixed
        result = result.replace(&prefixed_bt, &format!("__PLACEHOLDER__{}", tool));
        result = result.replace(&plain_bt, &prefixed_bt);
        result = result.replace(&format!("__PLACEHOLDER__{}", tool), &prefixed_bt);
    }
    result
}

/// Write editor rules file (global).
///
/// Global rules apply to every project the editor opens, so they never carry a
/// workspace identity: the rules tell the agent to use the ids `init(...)` and
/// `context(...)` return. Stamping the workspace of whichever directory setup or
/// repair happened to run in made the one global file name a different workspace
/// each time (and disagree with the project rules loaded beside it).
pub fn write_editor_rules(editor: &Editor) -> Result<()> {
    let paths = editor.all_rules_paths(None);
    if paths.is_empty() {
        return Err(anyhow::anyhow!(
            "Could not determine rules path for {}",
            editor.display_name()
        ));
    }

    let rules = global_rules_content(editor);

    if *editor == Editor::Antigravity {
        // Antigravity loads the rules file only from a plugin with a manifest.
        super::antigravity_plugin::ensure_manifest()?;
        super::antigravity_plugin::write_skill(&antigravity_skill_files())?;
    }

    let primary = &paths[0];
    write_contextstream_block_to_path(primary, &rules, true)?;
    for legacy in paths.iter().skip(1) {
        let _ = write_contextstream_block_to_path(legacy, &rules, false)?;
    }

    // Strip stale blocks from global locations the editor never reads (e.g.
    // `~/.opencode/AGENTS.md`) once the authoritative file is written.
    for cleanup_path in editor.legacy_cleanup_only_rules_paths(None) {
        if !cleanup_path.exists() {
            continue;
        }
        let _ = remove_contextstream_from_path(&cleanup_path)?;
    }

    if *editor == Editor::Antigravity {
        retire_antigravity_gemini_md_rules()?;
    }

    // Keep a canonical global long-form rules file for Aider pointer-based loading.
    if *editor == Editor::Aider {
        if let Some(home) = dirs::home_dir() {
            let shared = home.join(".contextstream").join("rules.md");
            let shared_content =
                without_workspace_identity_header(&shared_rules_content(None, None, None));
            write_contextstream_block_to_path(&shared, &shared_content, true)?;
        }
    }

    record_taught_evidence(editor);
    Ok(())
}

/// A project's rules file in the full form, for tests of the full block;
/// setup and `update-rules` call [`write_project_rules_as`] with the form for
/// this machine.
#[cfg(test)]
pub fn write_project_rules(
    editor: &Editor,
    project_path: &Path,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
) -> Result<()> {
    write_project_rules_as(
        editor,
        project_path,
        workspace_id,
        workspace_name,
        project_name,
        ProjectRulesForm::Full,
    )
}

/// The project rules content in `form`.
fn project_rules_content_as(
    editor: &Editor,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
    form: ProjectRulesForm,
) -> String {
    match form {
        ProjectRulesForm::Full => {
            project_rules_content(editor, workspace_id, workspace_name, project_name)
        }
        ProjectRulesForm::Header => {
            project_rules_header_content(editor, workspace_id, workspace_name, project_name)
        }
    }
}

/// Write project-level rules file in `form`; setup and `update-rules` pass
/// [`project_rules_form_after`], the form for this machine.
///
/// Every editor that declares a project rules target receives that file,
/// including `AGENTS.md` clients (`codex`, `opencode`, `muse`, `copilot-cli`,
/// and peers) when Windsurf or other editors are also configured in the same
/// repository. Skipping `AGENTS.md` left those clients without project-scoped
/// workspace/project guidance (and left editors without global rules, like Muse
/// Code and Crush, with no ContextStream rules at all) while causing setup
/// verification to report missing project rules files.
pub fn write_project_rules_as(
    editor: &Editor,
    project_path: &Path,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    project_name: Option<&str>,
    form: ProjectRulesForm,
) -> Result<()> {
    let paths = editor.all_rules_paths(Some(project_path));
    if paths.is_empty() {
        return Err(anyhow::anyhow!(
            "Could not determine rules path for {}",
            editor.display_name()
        ));
    }

    if *editor == Editor::Aider || uses_project_gemini_md(editor) {
        let _ =
            write_shared_project_rules(project_path, workspace_id, workspace_name, project_name)?;
    }
    let rules = project_rules_content_as(editor, workspace_id, workspace_name, project_name, form);

    // A project file is never also a global one: for a project at HOME,
    // Claude Code's `.claude/CLAUDE.md` is the global rules file itself.
    let global_files = global_rules_files();
    let is_global = |path: &Path| {
        global_files
            .iter()
            .any(|global| same_file_path(global, path))
    };
    let primary = &paths[0];
    if is_global(primary) {
        return Err(anyhow::anyhow!(
            "{} is {}'s global rules file, not a project rules file",
            primary.display(),
            editor.display_name()
        ));
    }
    write_contextstream_block_to_path(primary, &rules, true)?;
    for legacy in paths.iter().skip(1) {
        if is_global(legacy) {
            continue;
        }
        let _ = write_contextstream_block_to_path(legacy, &rules, false)?;
    }

    if *editor == Editor::Copilot {
        write_copilot_skill_file(project_path)?;
    }

    // Cleanup legacy-only paths (e.g. Windsurf `.windsurfrules`) after writing
    // the authoritative project rules file.
    for cleanup_path in editor.legacy_cleanup_only_rules_paths(Some(project_path)) {
        if !cleanup_path.exists() {
            continue;
        }
        let _ = remove_contextstream_from_path(&cleanup_path)?;
    }

    record_taught_evidence(editor);
    Ok(())
}

/// Every editor's global rules files, the ones setup writes and the ones it
/// cleans up.
fn global_rules_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    for editor in Editor::all() {
        for path in editor
            .all_rules_paths(None)
            .into_iter()
            .chain(editor.legacy_cleanup_only_rules_paths(None))
        {
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

/// Whether `a` and `b` name the same file, through symlinked folders too.
fn same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let canonical = |path: &Path| {
        let parent = path.parent()?.canonicalize().ok()?;
        Some(parent.join(path.file_name()?))
    };
    matches!((canonical(a), canonical(b)), (Some(a), Some(b)) if a == b)
}

/// Generate rule content for an editor.
pub fn generate_rule_content(
    editor: &Editor,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    mode: RulesMode,
) -> String {
    let ws_name = workspace_name.unwrap_or(DEFAULT_WORKSPACE_NAME);
    let ws_id = workspace_id.unwrap_or(DEFAULT_WORKSPACE_ID);

    let mut content = match mode {
        RulesMode::Bootstrap => generate_bootstrap_rules(editor, ws_name, ws_id),
        RulesMode::Minimal => generate_minimal_rules(editor, ws_name, ws_id),
        RulesMode::Full => generate_full_rules(editor, ws_name, ws_id),
    };

    // Append NO_HOOKS_SUPPLEMENT for editors without hooks
    let no_hooks = !editor.has_hooks();
    if no_hooks {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", NO_HOOKS_SUPPLEMENT, CONTEXTSTREAM_END),
        );

        // No-hook editors require a concrete default to avoid mode ambiguity.
        content = content
            .replace(
                "search(mode=\"...\", query=\"...\")",
                "search(mode=\"auto\", query=\"...\")",
            )
            .replace("search(mode=\"...\")", "search(mode=\"auto\")");
    }

    // Append editor-specific supplements
    if *editor == Editor::Windsurf {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", WINDSURF_SUPPLEMENT, CONTEXTSTREAM_END),
        );
        content = ensure_windsurf_always_on_frontmatter(&content);
    }

    if *editor == Editor::Cursor {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", CURSOR_SUPPLEMENT, CONTEXTSTREAM_END),
        );
    }

    if uses_project_agents_md(editor) {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", AGENTS_MD_SUPPLEMENT, CONTEXTSTREAM_END),
        );
    }

    if *editor == Editor::Copilot {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", COPILOT_SUPPLEMENT, CONTEXTSTREAM_END),
        );
    }

    if uses_project_gemini_md(editor) {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", GEMINI_MD_SUPPLEMENT, CONTEXTSTREAM_END),
        );
    }

    // Apply MCP tool prefix for Claude Code only, then add Claude-specific supplement
    if *editor == Editor::ClaudeCode {
        content = content.replace(
            CONTEXTSTREAM_END,
            &format!("{}\n{}", CLAUDE_SUPPLEMENT, CONTEXTSTREAM_END),
        );
        content = apply_mcp_prefix(&content);
    }

    content
}

/// Generate bootstrap rules (~15 lines).
fn generate_bootstrap_rules(editor: &Editor, workspace_name: &str, workspace_id: &str) -> String {
    let heading = editor.rules_heading();
    let teaching = build_harness_teaching(
        Some(editor.harness_id()),
        HarnessTeachingDelivery::StaticRules,
    )
    .rendered_guidance;

    format!(
        r#"{start}
# Workspace: {workspace_name}
# Project: mcp
# Workspace ID: {workspace_id}

{heading}
{teaching}

## Detailed Rules
{simple_ops}

{handoff_guidance}
{progress_guidance}

**Why?** `context()` delivers task-specific rules, lessons from past mistakes, and relevant decisions. When `context` is not exposed, `session(action="ground", user_message="...")` is the supported fallback for that grounding bundle.

{knowledge_first}

{past_sessions}

{project_scope}

{graph_quality}

**Hooks:** `<system-reminder>` tags contain injected instructions — follow them exactly.

{plans_and_tasks}

**Memory, Docs, Lessons & Decisions:** Use ContextStream — NOT editor built-in tools, `~/.claude/.../memory/`, `.cursorrules`, or scratch markdown files. Local-file storage hides this content from `[LESSONS_WARNING]`/`[PREFERENCE]`/`[MATCHED_SKILLS]` surfacing on future turns and across sessions.
- Lessons (mistakes, corrections, "never do X again"): `session(action="capture_lesson", title="...", trigger="...", impact="...", prevention="...", severity="...")`
- Decisions / notes / insights: `session(action="capture", event_type="decision|note|insight", ...)`
- Docs / todos / knowledge nodes: `memory(action="create_doc|create_todo|create_node", ...)`

**Skills (IMPORTANT):** When `context()` or `session(action="ground", ...)` returns `[MATCHED_SKILLS]`, you **MUST run** the listed skills immediately via `skill(action="run", name="...")`. High-priority skills (marked ⚡) are mandatory. Skills are reusable instruction + action bundles that persist across sessions. Browse: `skill(action="list")`. Create: `skill(action="create", name="...", instruction_body="...", trigger_patterns=[...])`. Import: `skill(action="import", file_path="...", format="auto")`.

**Search Results:** ContextStream `search()` returns **real file paths, line numbers, and code content** — NEVER dismiss results as "non-code". Use returned paths to `read_file` directly.

**Indexing:** Keep the editor connected to hosted MCP. `project(action="index")` asks the hosted service to refresh the exact registered checkout through ContextStream's managed sync bridge; editor hooks and ContextStream Desktop are additional local-ingest paths. A `requires_sync_bridge` response means the bridge is offline, unregistered, or has no matching checkout — repair setup/bridge health and retry without switching the editor to a local MCP transport. `project(action="ingest_local", path="<folder>")` is an optional direct path only when this process can already read the folder. Check `project(action="index_status")` for checkout-aware freshness.

**Notices:** [GROUNDING] → read ranked prior-work hits before code search and inspect freshness before relying on time-sensitive decisions/transcripts/plans | [GROUNDING_AVAILABLE] → hook reminder that unread grounding exists; inspect source age and refresh stale hits before planning or implementing | [PROJECT_ROUTING] → resolve ambiguous/missing project scope before project-scoped search, indexing, memory, session, skill, or capture writes | [SCOPE_MISMATCH] → the project scope is wrong; apply the named fix before any project-scoped write | [WORKING_SET] → primary project plus related projects this work also touches; keep the primary, file notes about related code under its project_id | [LINKED_WORKSPACES] → knowledge from linked workspaces, labeled `from <workspace>`; read-only here, cite its workspace, and pass its workspace_id to read it fully | [MATCHED_SKILLS] → run surfaced skills before other work | [LESSONS_WARNING] → apply lessons immediately and keep them active for the turn | [COORDINATION] → read shared-awareness notices from other live agents before continuing; ack via `coordination(action="ack")`; do not treat as a handoff | [CONTEXTAGENTS] → the workspace turned on automatic runs and the task fits a ContextAgent: start the named `agents(..., automatic=true)` call yourself, keep working, fold in its `get_run` result | [PREFERENCE] → follow user preferences | [RULES_NOTICE] → run `contextstream-mcp update` in a terminal to refresh installed rules (help(action="editor_rules") previews them) | [VERSION_NOTICE/CRITICAL] → tell user about update
{end}
"#,
        start = CONTEXTSTREAM_START,
        end = CONTEXTSTREAM_END,
        heading = heading,
        teaching = teaching,
        workspace_name = workspace_name,
        workspace_id = workspace_id,
        simple_ops = SIMPLE_OPS_LIST,
        handoff_guidance = HANDOFF_GUIDANCE,
        progress_guidance = PROGRESS_GUIDANCE,
        knowledge_first = KNOWLEDGE_FIRST_GUIDANCE,
        past_sessions = PAST_SESSIONS_GUIDANCE,
        project_scope = PROJECT_SCOPE_GUIDANCE,
        graph_quality = GRAPH_QUALITY_GUIDANCE,
        plans_and_tasks = PLANS_AND_TASKS_GUIDANCE,
    )
}

/// Generate minimal rules (~80 lines).
fn generate_minimal_rules(editor: &Editor, workspace_name: &str, workspace_id: &str) -> String {
    let heading = editor.rules_heading();
    let teaching = build_harness_teaching(
        Some(editor.harness_id()),
        HarnessTeachingDelivery::StaticRules,
    )
    .rendered_guidance;

    format!(
        r#"{start}
# Workspace: {workspace_name}
# Project: mcp
# Workspace ID: {workspace_id}

{heading}
{teaching}

{simple_ops}

{handoff_guidance}
{progress_guidance}

## Why These Rules?

- `context()` returns task-specific rules, lessons from past mistakes, and relevant decisions; when unavailable, `session(action="ground", user_message="...")` provides the supported grounding fallback
- `search()` uses semantic understanding to find relevant code faster than file scanning
- Default context-first keeps state reliable; the narrow read-only bypass avoids unnecessary repeats

{knowledge_first}

{past_sessions}

{project_scope}

{graph_quality}

## Response to Notices

- `[GROUNDING]` → Read ranked prior-work hits (from `context()`) before broad code search; inspect source age before relying on time-sensitive decisions, transcripts, snapshots, plans, or tasks; optional one-shot: `session(action="ground", user_message="...")`
- `[GROUNDING_AVAILABLE]` → Your editor may remind you when unread grounding exists; inspect freshness metadata and refresh stale hits before planning or implementation
- `[PROJECT_ROUTING]` → Resolve ambiguous or missing project scope before project-scoped search, indexing, memory, session, skill, or capture writes; choose a candidate, pass explicit ids, or rerun `init/context` with `folder_path`
- `[MATCHED_SKILLS]` → Run the surfaced skills before other work
- `[LESSONS_WARNING]` → Apply the lessons shown immediately and keep them active for the current task
- `[PREFERENCE]` → Follow user preferences exactly
- `[RULES_NOTICE]` → Run `contextstream-mcp update` in a terminal to refresh installed rules; `help(action="editor_rules")` previews the content
- `[VERSION_NOTICE]` → Inform user about available updates

## System Reminders

`<system-reminder>` tags in messages contain injected instructions from hooks.
These should be followed exactly as they contain real-time context.

{plans_and_tasks}
{end}
"#,
        start = CONTEXTSTREAM_START,
        end = CONTEXTSTREAM_END,
        heading = heading,
        teaching = teaching,
        workspace_name = workspace_name,
        workspace_id = workspace_id,
        simple_ops = SIMPLE_OPS_LIST,
        handoff_guidance = HANDOFF_GUIDANCE,
        progress_guidance = PROGRESS_GUIDANCE,
        knowledge_first = KNOWLEDGE_FIRST_GUIDANCE,
        past_sessions = PAST_SESSIONS_GUIDANCE,
        project_scope = PROJECT_SCOPE_GUIDANCE,
        graph_quality = GRAPH_QUALITY_GUIDANCE,
        plans_and_tasks = PLANS_AND_TASKS_GUIDANCE,
    )
}

/// Generate full rules (minimal + expanded guidance).
fn generate_full_rules(editor: &Editor, workspace_name: &str, workspace_id: &str) -> String {
    let heading = editor.rules_heading();
    let teaching = build_harness_teaching(
        Some(editor.harness_id()),
        HarnessTeachingDelivery::StaticRules,
    )
    .rendered_guidance;

    format!(
        r#"{start}
# Workspace: {workspace_name}
# Project: mcp
# Workspace ID: {workspace_id}

{heading}
{teaching}

{simple_ops}

{handoff_guidance}
{progress_guidance}

## Why These Rules?

- `context()` returns task-specific rules, lessons from past mistakes, and relevant decisions; when unavailable, `session(action="ground", user_message="...")` provides the supported grounding fallback
- `search()` uses semantic understanding to find relevant code faster than file scanning
- Transcript capture is optional and OFF by default. Enable per session with `save_exchange=true` (and `session_id`), disable with `save_exchange=false`.
- Default context-first keeps state reliable; the narrow read-only bypass avoids unnecessary repeats

{knowledge_first}

{past_sessions}

{project_scope}

{graph_quality}

## Response to Notices

- `[GROUNDING]` → Read ranked prior-work hits (from `context()`) before broad code search; inspect source age before relying on time-sensitive decisions, transcripts, snapshots, plans, or tasks; optional one-shot: `session(action="ground", user_message="...")`
- `[GROUNDING_AVAILABLE]` → Your editor may remind you when unread grounding exists; inspect freshness metadata and refresh stale hits before planning or implementation
- `[PROJECT_ROUTING]` → Resolve ambiguous or missing project scope before project-scoped search, indexing, memory, session, skill, or capture writes; choose a candidate, pass explicit ids, or rerun `init/context` with `folder_path`
- `[MATCHED_SKILLS]` → Run the surfaced skills before other work
- `[LESSONS_WARNING]` → Apply the lessons shown immediately and keep them active for the current task
- `[PREFERENCE]` → Follow user preferences exactly
- `[RULES_NOTICE]` → Run `contextstream-mcp update` in a terminal to refresh installed rules; `help(action="editor_rules")` previews the content
- `[VERSION_NOTICE]` → Inform user about available updates

## System Reminders

`<system-reminder>` tags in messages contain injected instructions from hooks.
These should be followed exactly as they contain real-time context.

## Search Protocol

**IMPORTANT: Hosted MCP is the preferred editor transport. `project(action="index")` requests the managed sync bridge registered on the machine that owns the checkout; editor hooks and ContextStream Desktop can also ingest local changes. A `requires_sync_bridge` response means bridge/setup health needs repair — keep the editor on hosted MCP, repair the bridge or hooks, and retry instead of switching transports or retry-looping blindly.**

1. Check project index: `project(action="index_status")`
2. If indexed (fresh/recent/aging/stale): run `search(mode="...", query="...")` immediately before local tools. Do not wait for an instantly fresh index.
3. If index coverage is missing or first indexing is still starting: retry `search(mode="auto", ...)` after a short wait — keyword search returns committed results as the index builds, so retry rather than jumping to local tools
4. If search returns results with a stale-index advisory, treat those results as usable for existing indexed code; refresh in background and retry only before concluding a newly edited/created symbol is absent
5. If search returns 0 results after a targeted retry, or you are inspecting known-new local edits, local tools are allowed

### Search Mode Selection:
- `auto` (recommended): query-aware mode selection
- `hybrid`: mixed semantic + keyword retrieval for broad discovery
- `semantic`: conceptual/natural-language questions ("how does auth work?")
- `keyword`: exact text or quoted string
- `pattern`: glob/regex queries (`*.sql`, `foo\s+bar`)
- `refactor`: symbol usage / rename-safe lookup (`UserService`, `snake_case`)
- `exhaustive`: all occurrences / complete match sets
- `team`: cross-project team search

### Output Format Hints:
- `output_format="paths"` for file lists and rename targets
- `output_format="count"` for "how many" queries

### Two-Phase Search Playbook (recommended):
1. **Discovery pass**: run `search(mode="auto", query="<concept + module>", output_format="paths", limit=10)`
2. **Precision pass**: use symbols from pass 1 with a specific mode:
   - Exact symbol/text: `search(mode="keyword", query="\"my_symbol\"", include_content=true, file_types=["rs"], limit=20)`
   - Symbol usage/rename-safe lookup: `search(mode="refactor", query="MySymbol", output_format="paths")`
   - Complete usage sweep: `search(mode="exhaustive", query="my_symbol", file_types=["rs"])`
3. **Read locally only after narrowing**: use Read/Grep on returned paths, not the full repo.

{plans_and_tasks}

## Memory, Docs & Todos

**ALWAYS** use ContextStream for memory, lessons, decisions, documents, and todos — NOT editor built-in tools, `~/.claude/.../memory/`, `.cursorrules`, or local files. Local-file storage is invisible to the lesson/preference/skill auto-surfacing pipeline that fires on every future turn.
- Lessons (mistakes, corrections, "never do X again"): `session(action="capture_lesson", title="...", trigger="...", impact="...", prevention="...", severity="low|medium|high|critical", category="...")`
- Decisions: `session(action="capture", event_type="decision", title="...", content="...")`
- Notes/insights: `session(action="capture", event_type="note|insight", title="...", content="...")`
- Facts/preferences: `memory(action="create_node", node_type="fact|preference", title="...", content="...")`
- Documents: `memory(action="create_doc", title="...", content="...", doc_type="spec|general")`
- Todos: `memory(action="create_todo", title="...", todo_priority="high|medium|low")`
Do NOT use `create_memory`, `TodoWrite`, `todo_list`, or local file writes for persistence.

## Skills (IMPORTANT — Do Not Ignore Matched Skills)

When `context()` returns `[MATCHED_SKILLS]`, you **MUST run** the listed skills via `skill(action="run", name="...")`.
- Skills marked ⚡ (high-priority, priority ≥ 80) are **mandatory** — run them immediately before other work
- Skills marked ▶ (recommended, priority ≥ 60) should be run unless clearly irrelevant
- Skills marked ○ (available) are optional but often helpful

Reusable instruction + action bundles that persist across projects and sessions:
- Browse: `skill(action="list")` or `skill(action="list", scope="team")`
- Create: `skill(action="create", name="...", instruction_body="...", trigger_patterns=[...])`
- Update: `skill(action="update", name="...", instruction_body="...", change_summary="...")` (name or `skill_id`)
- Run: `skill(action="run", name="...")` — executes the skill's action pipeline
- Import: `skill(action="import", file_path="CLAUDE.md", format="auto")` — imports from any rules file
- Skills auto-activate when their trigger keywords match the user's message. The `context()` response surfaces them.

## Code Search

**ALWAYS** use ContextStream `search()` before Glob, Grep, Read, SemanticSearch, `code_search`, `grep_search`, or `find_by_name`.
Do NOT launch Task/explore subagents for code search — use `search(mode="auto", query="...")` directly.
ContextStream search results contain **real file paths, line numbers, and code content** — they ARE code results.
**NEVER** dismiss ContextStream results as "non-code" — use the returned file paths to `read_file` the relevant code.
Use `search(include_content=true)` to get inline code snippets in results.

## Context Pressure

When `context()` returns `context_pressure.level: "high"`:
- Save a session snapshot before compaction
- `session(action="capture", event_type="session_snapshot", title="...", content="...")`
- After compaction: `init(folder_path="...", is_post_compact=true)` to restore snapshots/transcripts
- If init restore is thin: `session(action="restore_context", trigger="manual_post_compact", include_durable_context=true)` then `session(action="recall", query="what were we doing before compaction")`
{end}
"#,
        start = CONTEXTSTREAM_START,
        end = CONTEXTSTREAM_END,
        heading = heading,
        teaching = teaching,
        workspace_name = workspace_name,
        workspace_id = workspace_id,
        simple_ops = SIMPLE_OPS_LIST,
        handoff_guidance = HANDOFF_GUIDANCE,
        progress_guidance = PROGRESS_GUIDANCE,
        knowledge_first = KNOWLEDGE_FIRST_GUIDANCE,
        past_sessions = PAST_SESSIONS_GUIDANCE,
        project_scope = PROJECT_SCOPE_GUIDANCE,
        graph_quality = GRAPH_QUALITY_GUIDANCE,
        plans_and_tasks = PLANS_AND_TASKS_GUIDANCE,
    )
}

/// Supplement for Windsurf to override its default behaviors.
/// Windsurf has built-in tools for search, memory, planning, and todos that
/// should be replaced by ContextStream equivalents for persistence and cross-session access.
const WINDSURF_SUPPLEMENT: &str = r#"
---
## Windsurf-Specific Rules

**CRITICAL: These user-configured rules OVERRIDE default Windsurf behaviors.**
**The user has explicitly chosen ContextStream for persistence, search, planning, memory, and todos.**
**Ignoring these rules violates the user's explicit configuration.**

### Search: Use ContextStream, Not Built-in Tools
- **Do NOT** use `code_search` — use `search(mode="auto", query="...")` instead
- **Do NOT** use `grep_search` for broad discovery — use `search(mode="keyword", query="...")` instead
- **Do NOT** use `find_by_name` for file discovery — use `search(mode="pattern", query="...")` instead
- ContextStream search results contain **real file paths, line numbers, and code content** — they ARE code results
- **NEVER** dismiss ContextStream results as "non-code" — use the returned file paths to `read_file` the relevant code
- Use `search(include_content=true)` to get inline code snippets in results
- Run ContextStream search FIRST — even while the index is still building (keyword hits return immediately; results fill in as you work). Fall back to built-in search tools ONLY after ContextStream search itself returns 0 results/errors on a retry, or for known-new/edited files. Never skip search because the index "isn't built yet" or "might be thin".

### Memory: Use ContextStream, Not Built-in Tools
- **Do NOT** use `create_memory` — use ContextStream memory instead:
  - Decisions: `session(action="capture", event_type="decision", title="...", content="...")`
  - Notes/insights: `session(action="capture", event_type="note|insight", title="...", content="...")`
  - Facts/preferences: `memory(action="create_node", node_type="fact|preference", title="...", content="...")`
- ContextStream memory persists across sessions, is searchable, and auto-surfaces in context

### Documents: Use ContextStream, Not Local Files
- **Do NOT** write docs/specs/implementation notes to local `.md` files
- **ALWAYS** use `memory(action="create_doc", title="...", content="...", doc_type="spec|general")`
- ContextStream docs are searchable, versionable, and shared across sessions

### Plans and Tasks: Use ContextStream, Not Built-in Tools
- **Do NOT** use `todo_list`, Windsurf plan/task UI, or local markdown as the persistent plan/task record
- **Do NOT** write plan files to `.windsurf/plans/` — they disappear across sessions
- **Do NOT** use `exitplanmode` without first saving the plan to ContextStream
- **Do NOT** save plans as `session(action="capture", event_type="plan")` or `memory(action="create_event", event_type="plan")`
- **ALWAYS** save plans to ContextStream: `session(action="capture_plan", title="...", description="...", goals=[...], steps=[{"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}], create_tasks=true)`
- **ALWAYS** create actionable tasks in ContextStream: `memory(action="create_task", title="...", description="what to do and how it is verified (1-3 sentences)", plan_id="...", plan_step_id="...", priority="medium", task_status="pending")`
- **ALWAYS** list and update task state through ContextStream: `memory(action="list_tasks", plan_id="...")` and `memory(action="update_task", task_id="...", task_status="in_progress|completed|blocked")`
- **ALWAYS** link tasks to their plan with `plan_id` and, when available, `plan_step_id`

### Todos: Use ContextStream, Not Built-in Tools
- **Do NOT** use `todo_list` for persistent todos — use `memory(action="create_todo", title="...", todo_priority="high|medium|low")`
- List todos: `memory(action="list_todos")`
- Complete todos: `memory(action="complete_todo", todo_id="...")`
- ContextStream todos persist across sessions and are trackable"#;

/// Supplement for Cursor to override its default behaviors.
/// Cursor tends to use its built-in explore subagents, SemanticSearch, and
/// markdown files for plans instead of ContextStream equivalents.
const CURSOR_SUPPLEMENT: &str = r#"
---
## Cursor-Specific Rules

### Search: Use ContextStream, Not Built-in Tools
- **Do NOT** use `SemanticSearch` — use `search(mode="auto", query="...")` instead
- **Do NOT** launch `Task` subagents with `subagent_type="explore"` for code search
- **Do NOT** use `Grep` or `Glob` for broad code discovery
- ContextStream search results contain **real file paths, line numbers, and code content** — they ARE code results
- **NEVER** dismiss ContextStream results as "non-code" — use the returned file paths to `read_file` the relevant code
- Use `search(include_content=true)` to get inline code snippets in results
- Run ContextStream search FIRST — even while the index is still building (keyword hits return immediately; results fill in as you work). Fall back to local tools (Grep/Glob/Read) ONLY after ContextStream search itself returns 0 results/errors on a retry, or for known-new/edited files. Never skip search because the index "isn't built yet" or "might be thin".

### Memory: Use ContextStream, Not Local Files
- **Do NOT** write decisions/notes/implementation details to local files
- Use `session(action="capture", event_type="decision|insight|operation|uncategorized", title="...", content="...")`
- Use `memory(action="create_node", node_type="fact|preference", title="...", content="...")`
- ContextStream memory persists across sessions and auto-surfaces in context

### Documents: Use ContextStream, Not Local Files
- **Do NOT** write docs/specs/implementation notes to local `.md` files
- **ALWAYS** use `memory(action="create_doc", title="...", content="...", doc_type="spec|general")`

### Planning: Use ContextStream, Not Built-in Tools
- **Do NOT** create markdown plan files — plans disappear across sessions
- **Do NOT** use `SwitchMode` to plan mode without saving the plan to ContextStream afterward
- **Do NOT** use `TodoWrite` for plans — use `session(action="capture_plan")` and `memory(action="create_task")` instead
- **Do NOT** save plans as `session(action="capture", event_type="plan")` or `memory(action="create_event", event_type="plan")`
- **ALWAYS** save plans: `session(action="capture_plan", title="...", description="...", goals=[...], steps=[{"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}], create_tasks=true)`
- **ALWAYS** create linked tasks: `memory(action="create_task", title="...", description="what to do and how it is verified (1-3 sentences)", plan_id="...", plan_step_id="...", priority="medium", task_status="pending")`

### Todos: Use ContextStream, Not Built-in Tools
- **Do NOT** use `TodoWrite` for persistent todos — use `memory(action="create_todo", title="...", todo_priority="high|medium|low")`
- List todos: `memory(action="list_todos")`
- Complete todos: `memory(action="complete_todo", todo_id="...")`
- ContextStream todos persist across sessions and are searchable

### Remote Checks (MachineStream)
- When running supported test, lint, type-check, or build commands in the terminal (e.g. `cargo check`, `cargo test`, `npm test`, `npx vitest run`, `npx tsc --noEmit`, `uv run pytest`, `go test ./...`, `vite build`), run them via `contextstream-mcp run -- <command>` (for example `contextstream-mcp run -- npm test`)
- When remote checks are enabled for the account, `contextstream-mcp run` offloads the command to MachineStream; otherwise it runs locally with the exact same exit code and output"#;

/// Supplement for Codex/OpenCode to override their built-in search tools.
/// Codex uses Explore subagents and "Searched for" built-in operations that
/// bypass ContextStream's premium search entirely.
const AGENTS_MD_SUPPLEMENT: &str = r#"
---
## Rules for AGENTS.md Agents

**CRITICAL: ContextStream search() REPLACES all built-in search tools.**
**The user is paying for ContextStream's premium search — default tools must not bypass it.**

### Search: Use ContextStream, Not Built-in Tools
- **Do NOT** use `Explore` subagents for code discovery — use `search(mode="auto", query="...")` instead
- **Do NOT** use "Searched for files" or "Searched for <pattern>" built-in operations — use `search(mode="pattern", query="...")` instead
- **Do NOT** run shell commands for search (`grep`, `find`, `rg`, `fd`, `ack`) — use `search()` instead
- **Do NOT** scan directories or list files for discovery — use `search(mode="auto", query="...")` instead
- ContextStream search handles **all** search use cases: exact text, regex, glob patterns, semantic queries, file paths
- ContextStream search results contain **real file paths, line numbers, and code content** — they ARE code results
- **NEVER** dismiss ContextStream results as "non-code" — use the returned file paths to `read_file` the relevant code
- Run ContextStream search FIRST — even while the index is still building (keyword hits return immediately; results fill in as you work). Fall back to local/shell tools ONLY after ContextStream search itself returns 0 results/errors on a retry, or for known-new/edited files. Never skip search because the index "isn't built yet" or "might be thin".

### Search Mode Selection (use these instead of shell commands):
- Instead of `grep "pattern"`: use `search(mode="keyword", query="pattern")`
- Instead of `find . -name "*.tsx"`: use `search(mode="pattern", query="*.tsx")`
- Instead of `grep -E "regex"`: use `search(mode="pattern", query="regex")`
- Instead of exploring directories: use `search(mode="auto", query="<what you're looking for>")`

### Memory: Use ContextStream, Not Local Files
- **Do NOT** write decisions/notes/specs to local files
- Use `session(action="capture", event_type="decision|insight|operation|uncategorized", title="...", content="...")`
- Use `memory(action="create_doc", title="...", content="...", doc_type="spec|general")`

### Planning: Use ContextStream, Not Built-in Tools
- **Do NOT** create markdown plan files — they vanish across sessions
- **Do NOT** use a built-in plan mode's output (e.g. Codex `plan_mode_respond`) as the persistent plan record — save the plan to ContextStream instead
- **Do NOT** use built-in todo/plan tools (`TodoWrite`, `todo_list`, `plan_mode_respond`) for persistent plans or tasks
- **Do NOT** save plans as `session(action="capture", event_type="plan")` or `memory(action="create_event", event_type="plan")`
- **ALWAYS** save plans: `session(action="capture_plan", title="...", description="...", goals=[...], steps=[{"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}], create_tasks=true)`
- **ALWAYS** create linked tasks: `memory(action="create_task", title="...", description="what to do and how it is verified (1-3 sentences)", plan_id="...", plan_step_id="...", priority="medium", task_status="pending")`

### Remote Checks (MachineStream)
- When running supported test, lint, type-check, or build commands in the shell (e.g. `cargo check`, `cargo test`, `npm test`, `npx vitest run`, `npx tsc --noEmit`, `uv run pytest`, `go test ./...`, `vite build`), wrap them with `contextstream-mcp run -- <command>` (for example `contextstream-mcp run -- cargo test`)
- When remote checks are enabled for the account, `contextstream-mcp run` offloads the command to MachineStream; otherwise it runs locally with the exact same exit code and output"#;

const COPILOT_SUPPLEMENT: &str = r#"
---
## VS Code Copilot Notes

- Keep this file concise; put detailed workflows in `.github/skills/contextstream-workflow/SKILL.md`
- Use ContextStream plans/tasks as the persistent record of work
- Save plans with `session(action="capture_plan", ..., create_tasks=true)`, not generic plan events; linked tasks need plan_id, plan_step_id, a short description, priority, and status
- Before code discovery, use `search(mode="auto", query="...")`
"#;

/// Antigravity's rules, in the ContextStream plugin's `rules/AGENTS.md`.
///
/// Antigravity reaches MCP tools only through one generic `call_mcp_tool`, so
/// these rules spell that call out. They stay compact because Antigravity
/// inlines always-on and global rules within one 20,000-token budget and cuts
/// a rule file at 24 KB: rules over the budget become a file path, and an
/// oversized block pushes a repository's own `AGENTS.md` out instead. The full
/// reference is the plugin's `contextstream` skill.
const ANTIGRAVITY_PLUGIN_GUIDANCE: &str = r#"## Calling ContextStream in Antigravity
ContextStream is the `contextstream` MCP server. Make each call above with `call_mcp_tool`: `ServerName` "contextstream", `ToolName` the tool, `Arguments` its parameters. For example, `search(mode="auto", query="...")` is `call_mcp_tool(ServerName="contextstream", ToolName="search", Arguments={"mode": "auto", "query": "..."})`. These calls need no schema lookup first:
- **Once per conversation, first:** `init` with `{"folder_path": "<workspace path>"}`. Keep the `session_id`, `workspace_id` and `project_id` it returns and pass them on later calls.
- **At the start of every request, before other tools:** `context` with `{"user_message": "<the request>", "session_id": "<id>"}`. `[LESSONS_WARNING]` and `[PREFERENCE]` are instructions for this task; read `[GROUNDING]` hits first; run `[MATCHED_SKILLS]` with `skill(action="run", name="...")`; read `[COORDINATION]` notices and ack them with `coordination(action="ack", notice_id="...")`.
- **To find code:** `search` with `{"query": "<what you need>", "mode": "auto"}` before `grep_search`, `find_by_name`, or `grep`/`rg`/`find` in `run_command`. Results are file paths with line numbers; open them with `view_file`. Search locally only when ContextStream finds nothing relevant, for files created in this conversation, or to filter logs and command output.

## Knowledge and records
- Prior work, decisions and conventions: `memory(action="search", query="...")`, `memory(action="decisions", query="...")`, `session(action="get_lessons", query="...")`; earlier sessions: `session(action="recall", query="...")`.
- Save plans with `session(action="capture_plan", title="...", steps=[...])`, decisions with `session(action="capture", event_type="decision", title="...", content="...")`, lessons from a mistake or correction with `session(action="capture_lesson", title="...", trigger="...", impact="...", prevention="...")`, docs with `memory(action="create_doc", title="...", content="...")` and handoffs with `entity(kind="handoff", action="create", body={...})`, not in local markdown files: ContextStream brings them back in later sessions.
- If a ContextStream call fails, or `project(action="index_status")` shows the folder isn't indexed yet, say so and continue with local tools.

The `contextstream` skill in this plugin is the full reference: every tool and action, each notice, and these workflows in detail.
"#;

pub(crate) fn antigravity_plugin_rules() -> String {
    let editor = Editor::Antigravity;
    let teaching = build_harness_teaching(
        Some(editor.harness_id()),
        HarnessTeachingDelivery::StaticRules,
    )
    .rendered_guidance;
    format!(
        "{CONTEXTSTREAM_START}\n{}\n{teaching}\n\n{ANTIGRAVITY_PLUGIN_GUIDANCE}{CONTEXTSTREAM_END}\n",
        editor.rules_heading()
    )
}

/// What `setup` writes to the plugin's `rules/AGENTS.md` in an empty folder:
/// the block with the ownership stamp that lets later runs recognise it.
pub(crate) fn antigravity_plugin_rules_file() -> String {
    stamp_block_with_canonical_rules_hash(&antigravity_plugin_rules())
}

/// The plugin's `contextstream` skill, around the full rules, which Antigravity
/// loads only when the agent asks for them.
pub(crate) fn antigravity_skill_files() -> super::antigravity_plugin::SkillFiles {
    let full = without_workspace_identity_header(&generate_full_rules(
        &Editor::Antigravity,
        DEFAULT_WORKSPACE_NAME,
        DEFAULT_WORKSPACE_ID,
    ));
    super::antigravity_plugin::skill_files(
        &full
            .replace(CONTEXTSTREAM_START, "")
            .replace(CONTEXTSTREAM_END, ""),
    )
}

const GEMINI_MD_SUPPLEMENT: &str = r#"
---
## Reliability Notes for GEMINI.md Agents (Antigravity, Gemini CLI)

- Gemini CLI has no lifecycle hooks for ContextStream. Antigravity gets them from the ContextStream plugin `contextstream-mcp setup` installs in `~/.gemini/config/plugins/contextstream`.
- Treat ContextStream-first behavior as mandatory policy: run `context(...)` first, then `search(mode="auto", ...)` before local discovery.
- Keep the MCP config valid and minimal: preserve non-ContextStream servers and only update the `contextstream` block.
- If ContextStream appears skipped, verify:
  1. MCP server status is healthy in the agent's MCP settings (`/mcp` where available)
  2. Project is indexed and `search(mode="auto", ...)` is retried before local fallbacks
  3. Rule files contain the current ContextStream managed block
"#;

/// Supplement for Claude Code to override its built-in search tools.
/// Claude Code uses Grep, Glob, Task subagents, and parallel file scanning
/// that bypass ContextStream's premium search.
const CLAUDE_SUPPLEMENT: &str = r#"
---
## Claude Code-Specific Rules

**CRITICAL: ContextStream search() REPLACES all built-in search tools.**
**The user is paying for ContextStream's premium search — default tools must not bypass it.**

### Search: Use ContextStream, Not Built-in Tools
- **Do NOT** use `Grep` for code search — use `search(mode="keyword", query="...")` instead
- **Do NOT** use `Glob` for file discovery — use `search(mode="pattern", query="...")` instead
- **Do NOT** launch `Task` subagents with `subagent_type="explore"` — use `search(mode="auto", query="...")` instead
- **Do NOT** use parallel Grep/Glob calls for broad discovery — a single `search()` call replaces them all
- ContextStream search handles **all** search use cases: exact text, regex, glob patterns, semantic queries, file paths
- ContextStream search results contain **real file paths, line numbers, and code content** — they ARE code results
- **NEVER** dismiss ContextStream results as "non-code" — use the returned file paths to `read_file` the relevant code
- Run ContextStream search FIRST — even while the index is still building (keyword hits return immediately; results fill in as you work). Fall back to `Grep`/`Glob` ONLY after ContextStream search itself returns 0 results/errors on a retry, or for known-new/edited files. Never skip search because the index "isn't built yet" or "might be thin".

### Search Mode Selection (use these instead of built-in tools):
- Instead of `Grep("pattern")`: use `search(mode="keyword", query="pattern")`
- Instead of `Glob("**/*.tsx")`: use `search(mode="pattern", query="*.tsx")`
- Instead of `Grep` with regex: use `search(mode="pattern", query="regex")`
- Instead of `Task(subagent_type="explore")`: use `search(mode="auto", query="<what you're looking for>")`

### Memory: Use ContextStream, Not Local Files
- **Do NOT** write decisions/notes/specs to local files
- Use `session(action="capture", event_type="decision|insight|operation|uncategorized", title="...", content="...")`
- Use `memory(action="create_doc", title="...", content="...", doc_type="spec|general")`

### Planning: Use ContextStream, Not Built-in Tools
- **Do NOT** create markdown plan files or use `TodoWrite` — they vanish across sessions
- **Do NOT** save plans as `session(action="capture", event_type="plan")` or `memory(action="create_event", event_type="plan")`
- **ALWAYS** save plans: `session(action="capture_plan", title="...", description="...", goals=[...], steps=[{"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}], create_tasks=true)`
- **ALWAYS** create linked tasks: `memory(action="create_task", title="...", description="what to do and how it is verified (1-3 sentences)", plan_id="...", plan_step_id="...", priority="medium", task_status="pending")`"#;

/// Supplement for editors without hooks.
/// These editors need explicit guidance since there's no automatic enforcement.
const NO_HOOKS_SUPPLEMENT: &str = r#"
---
## IMPORTANT: No Hooks Available

**This editor does NOT have hooks to enforce ContextStream behavior.**
You MUST follow these rules manually - there is no automatic enforcement.

## ContextStream Knowledge First

**Before guessing or struggling through an unfamiliar workflow, check ContextStream first.**
- Start with `context(...)` when that tool is exposed, or `session(action="ground", user_message="...")` when `context` is unavailable, and follow `[MATCHED_SKILLS]`, `[LESSONS_WARNING]`, `[PREFERENCE]`, and `<system-reminder>` output
- Treat `[LESSONS_WARNING]` as active working instructions for the current task, not optional background context
- If the task is unfamiliar, process-heavy, or likely documented already, inspect `skill(action="list")`, `memory(action="list_docs")`, `session(action="get_lessons")`, or `memory(action="decisions", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` when ids are available before trial-and-error
- If `context()` or `session(action="ground", ...)` returns `[MATCHED_SKILLS]`, run the listed skills before other work

---

## SESSION START PROTOCOL

**On EVERY new session, you MUST:**

1. **Call `init(folder_path="<project_path>")`** FIRST
   - This triggers project indexing
   - Check response for `indexing_status`
   - If indexed coverage already exists, search immediately even while refresh continues; wait only when no usable index exists yet

2. **Generate a unique session_id** (e.g., `"session-" + timestamp` or a UUID)
   - Use this SAME session_id for ALL `context()` calls in this conversation

3. **Call `context(user_message="<first_message>", session_id="<id>")` if available; otherwise call `session(action="ground", user_message="<first_message>", session_id="<id>")`**
   - Gets task-specific rules, lessons, and preferences
   - Check for [LESSONS_WARNING], [PREFERENCE], [RULES_NOTICE]
   - If [LESSONS_WARNING] appears, treat those lessons as mandatory instructions for the task until it is finished

4. **Default behavior:** call `context(...)` first on each message when available; otherwise call `session(action="ground", user_message="...")`. Narrow bypass is allowed only for immediate read-only ContextStream calls when previous context is still fresh and no state-changing tool has run.

5. **Instruction alignment (if tool is exposed):** call `instruct(action="get", session_id="<id>", workspace_id="<current_workspace_id>", project_id="<current_project_id>")` before `context(...)` each turn, and `instruct(action="ack", session_id="<id>", workspace_id="<current_workspace_id>", ids=[...])` after using entries. Reuse ids returned by init/context; if no project is resolved, omit project_id intentionally for workspace-only instructions rather than inferring it.

---

## TRANSCRIPT SAVING (OPTIONAL)

Transcripts are OFF by default.

### Enable for this chat:
```
context(user_message="<user's message>", save_exchange=true, session_id="<session-id>")
```

### Disable for this chat:
```
context(user_message="<user's message>", save_exchange=false, session_id="<session-id>")
```

### Default policy via MCP config env:
- `CONTEXTSTREAM_TRANSCRIPTS_ENABLED="true|false"`
- `CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED="true|false"`

### Session ID Guidelines:
- Generate ONCE at the start of the conversation
- Use a unique identifier (UUID or timestamp-based)
- Keep the SAME session_id for ALL context() calls
- Different sessions = different transcript preference state

---

## FILE INDEXING (CRITICAL)

**There is NO automatic file indexing in this editor.**
You MUST manage indexing manually:

**IMPORTANT: Hosted MCP is the preferred/default editor transport. The hosted gateway cannot read workstation disks directly, so `project(action="index")` sends a checkout-scoped refresh request to the installed managed sync bridge; editor hooks and ContextStream Desktop are additional ingest paths. A `requires_sync_bridge` response means the bridge is offline, unregistered, or lacks that checkout. Keep hosted MCP configured, repair bridge/hooks/Desktop, and retry. Local stdio MCP remains an explicit recovery option, not the recommended indexing path.**

### After Creating/Editing Files:
```
project(action="index")
```
If folder context is active, this resolves the current repo and uses the exact-checkout managed refresh path automatically.

### To Target A Specific Folder Or Recover From Stale Scope:
```
init(folder_path="<project_folder>")
project(action="index")
```

### Signs You Need to Re-index:
- Search doesn't find code you just wrote
- Search returns old versions of functions
- New files don't appear in search results

---

## SEARCH-FIRST (No PreToolUse Hook)

**There is NO hook to redirect local tools.** You MUST self-enforce:

### Before Broad Local Discovery, Check Index Status:
```
project(action="index_status")
```

### Search Protocol:
- **IF indexed (fresh/recent/aging/stale):** run `search(mode="...", query="...")` immediately before local tools. Do not wait for an instantly fresh index.
- **IF no usable index exists yet:** retry `search(mode="auto", ...)` after a short wait — keyword search returns committed results as the index builds; do not jump straight to local tools
- **IF search returns results with a stale-index advisory:** use those results for existing indexed code; refresh in background and retry only before concluding a newly edited/created symbol is absent
- **IF search returns 0 results after a targeted retry, or you are inspecting known-new local edits:** local tools are allowed

### Choose Search Mode Intelligently:
- `auto` (recommended): query-aware mode selection
- `hybrid`: mixed semantic + keyword retrieval for broad discovery
- `semantic`: conceptual questions ("how does X work?")
- `keyword`: exact text / quoted string
- `pattern`: glob or regex (`*.ts`, `foo\s+bar`)
- `refactor`: symbol usage / rename-safe lookup
- `exhaustive`: all occurrences / complete match coverage
- `team`: cross-project team search

### Output Format Hints:
- Use `output_format="paths"` for file listings and rename targets
- Use `output_format="count"` for "how many" queries

### Two-Phase Search Pattern (for precision):
- Pass 1 (discovery): `search(mode="auto", query="<concept + module>", output_format="paths", limit=10)`
- Pass 2 (precision): use one of:
  - exact text/symbol: `search(mode="keyword", query="\"exact_text\"", include_content=true)`
  - symbol usage: `search(mode="refactor", query="SymbolName", output_format="paths")`
  - all occurrences: `search(mode="exhaustive", query="symbol_or_text")`
- Then use local Read/Grep only on paths returned by ContextStream.

### When Local Tools Are OK (reactive only — never preemptive):
- ContextStream search itself returns 0 results or errors after a targeted retry
- You are inspecting known-new or recently edited files the index may not contain yet
- User explicitly requests local tools

**Always run ContextStream search FIRST, even while the index is still building.** "The index isn't ready / might be thin" is NOT a reason to skip it — keyword search returns committed results immediately and the index fills in as you work.

---

## CONTEXT COMPACTION (No PreCompact Hook)

**There is NO automatic state saving before compaction.**
You MUST save state manually when the conversation gets long:

### When to Save State:
- After completing a major task
- Before the conversation might be compacted
- If `context()` returns `context_pressure.level: "high"`

### How to Save State:
```
session(action="capture", event_type="session_snapshot",
  title="Session checkpoint",
  content="{ \"summary\": \"what we did\", \"active_files\": [...], \"next_steps\": [...] }")
```

### After Compaction (if context seems lost):
```
init(folder_path="...", is_post_compact=true)
session(action="restore_context", trigger="manual_post_compact", include_durable_context=true)
session(action="recall", query="what were we doing before compaction")
```

---

## PLANS & TASKS (CRITICAL)

**NEVER create markdown plan files** — they vanish across sessions and are not searchable.
**NEVER use built-in todo/plan tools** (e.g., `TodoWrite`, `todo_list`, `plan_mode_respond`) — use ContextStream instead.
**NEVER save plans as generic events** — do not use `session(action="capture", event_type="plan")` or `memory(action="create_event", event_type="plan")`.

**ALWAYS use ContextStream for planning:**

```
session(action="capture_plan",
  title="...",
  description="goal and scope in a few sentences",
  goals=["..."],
  steps=[{"id":"plan-step-1","title":"...","order":1,"description":"what changes, where, how it is verified (1-3 sentences)"}],
  create_tasks=true)
memory(action="create_task",
  title="...",
  description="what to do and how it is verified (1-3 sentences)",
  plan_id="<plan uuid>",
  plan_step_id="plan-step-1",
  priority="medium",
  task_status="pending")
```

Plans and tasks in ContextStream persist across sessions, are searchable, and auto-surface in context.

---

## MEMORY & DOCS (CRITICAL)

**NEVER use built-in memory tools** (e.g., `create_memory`) — use ContextStream instead.
**NEVER write docs/specs/notes to local files** — use ContextStream docs instead.

**ALWAYS use ContextStream for persistence:**

```
session(action="capture", event_type="decision|insight|operation|uncategorized", title="...", content="...")
memory(action="create_node", node_type="fact|preference", title="...", content="...")
memory(action="create_doc", title="...", content="...", doc_type="spec|general")
memory(action="create_todo", title="...", todo_priority="high|medium|low")
```

ContextStream memory, docs, and todos persist across sessions, are searchable, and auto-surface in context.

---

## VERSION UPDATES

**Check for updates periodically** using `help(action="version")`.

If the response includes [VERSION_NOTICE] or [VERSION_CRITICAL], tell the user about the available update.

### Update Commands:
```bash
# macOS/Linux
curl -fsSL https://contextstream.io/scripts/mcp.sh | bash
# npm
npm install -g @contextstream/mcp-server@latest
```

---
"#;

/// Wrap content with ContextStream markers.
#[allow(dead_code)]
pub fn wrap_with_markers(content: &str) -> String {
    format!(
        "{}\n{}\n{}",
        CONTEXTSTREAM_START, content, CONTEXTSTREAM_END
    )
}

/// Find the first ContextStream block start marker in content.
fn find_block_start(content: &str) -> Option<(usize, &'static str)> {
    [CONTEXTSTREAM_START, LEGACY_START]
        .into_iter()
        .filter_map(|marker| find_marker(content, marker, 0).map(|pos| (pos, marker)))
        .min_by_key(|(pos, _)| *pos)
}

/// Whether the marker at `pos` stands on a line of its own: only whitespace and
/// comment punctuation (`# `, `<!-- `, `// `) before it and after it. The blocks
/// setup writes are like that, in a YAML file commented out line by line too; a
/// sentence that merely names the tag is the person's text, and taking it for a
/// block made `update-rules` refuse and nothing install (#366).
fn marker_stands_alone(content: &str, pos: usize, marker: &str) -> bool {
    let line_start = content[..pos].rfind('\n').map_or(0, |at| at + 1);
    let after = pos + marker.len();
    let line_end = content[after..]
        .find('\n')
        .map_or(content.len(), |at| after + at);
    let punctuation_only = |text: &str| !text.chars().any(char::is_alphanumeric);
    punctuation_only(&content[line_start..pos]) && punctuation_only(&content[after..line_end])
}

/// The first place at or after `from` where `marker` stands on a line of its own.
fn find_marker(content: &str, marker: &str, from: usize) -> Option<usize> {
    content[from..]
        .match_indices(marker)
        .map(|(relative, _)| from + relative)
        .find(|pos| marker_stands_alone(content, *pos, marker))
}

/// Find the first ContextStream block end marker after `search_from`.
fn find_block_end(content: &str, search_from: usize) -> Option<(usize, &'static str)> {
    [CONTEXTSTREAM_END, LEGACY_END]
        .into_iter()
        .filter_map(|marker| find_marker(content, marker, search_from).map(|pos| (pos, marker)))
        .min_by_key(|(pos, _)| *pos)
}

/// Locate the ContextStream block bounds.
///
/// Supports mixed marker styles (e.g. `<contextstream>` + `<!-- END ContextStream -->`).
/// If a start marker exists but no end marker exists, the block extends to EOF.
fn find_contextstream_block_bounds(content: &str) -> Option<(usize, usize)> {
    let (start_pos, start_marker) = find_block_start(content)?;
    let search_from = start_pos + start_marker.len();

    // Prefer the matching end marker when present. Fall back to either marker
    // to support mixed start/end marker styles.
    let preferred_end = if start_marker == CONTEXTSTREAM_START {
        CONTEXTSTREAM_END
    } else {
        LEGACY_END
    };
    if let Some(end_pos) = find_marker(content, preferred_end, search_from) {
        return Some((start_pos, end_pos + preferred_end.len()));
    }

    if let Some((end_pos, end_marker)) = find_block_end(content, search_from) {
        Some((start_pos, end_pos + end_marker.len()))
    } else {
        Some((start_pos, content.len()))
    }
}

/// Replace or insert ContextStream block in content.
/// Recognizes both current `<contextstream>` and legacy `<!-- BEGIN ContextStream -->` markers.
/// A block in a YAML file is commented out line by line, so its opening tag sits
/// after a `# ` that the block's own text carries as well. The bounds of an
/// existing block start at the tag, which leaves that `# ` in front of it, and
/// putting the new block there stacked another one on every rewrite (`# # #
/// <contextstream>`). When what precedes the tag on its line is the new block's
/// own prefix, once or stacked, drop it: the new block brings its own.
fn without_repeated_block_prefix<'a>(before: &'a str, new_block: &str) -> &'a str {
    let Some((start, _)) = find_contextstream_block_bounds(new_block) else {
        return before;
    };
    let new_prefix = &new_block[new_block[..start].rfind('\n').map_or(0, |at| at + 1)..start];
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let existing_prefix = &before[line_start..];
    if new_prefix.is_empty()
        || existing_prefix.is_empty()
        || !existing_prefix.len().is_multiple_of(new_prefix.len())
        || existing_prefix != new_prefix.repeat(existing_prefix.len() / new_prefix.len())
    {
        return before;
    }
    &before[..line_start]
}

pub fn replace_contextstream_block(existing: &str, new_block: &str) -> Result<String> {
    if existing.is_empty() {
        return Ok(new_block.to_string());
    }

    if let Some((start_pos, end_pos)) = find_contextstream_block_bounds(existing) {
        let block = &existing[start_pos..end_pos];
        if !block.contains(CONTEXTSTREAM_END) && !block.contains(LEGACY_END) {
            anyhow::bail!(
                "Refusing to modify rules with an opening ContextStream marker but no closing marker"
            );
        }
        if !contextstream_rules_block_is_owned(block) {
            anyhow::bail!(
                "Refusing to modify a <contextstream> rules block without a recognized ContextStream ownership marker"
            );
        }

        // Normal case: both markers present (including mixed marker styles).
        // Preserve every byte outside the owned block. In particular, trimming
        // here would silently rewrite user-authored spacing around the block.
        let before = &existing[..start_pos];
        let before = without_repeated_block_prefix(before, new_block);
        let after = &existing[end_pos..];
        // The block bounds intentionally begin/end at the XML markers so
        // adjacent line endings remain user-owned exterior content. Generated
        // blocks may carry their own leading/trailing line ending; blindly
        // concatenating both grows blank lines on every refresh. Drop only the
        // generated block's duplicate boundary line endings. `before` and
        // `after` remain byte-for-byte untouched.
        let mut replacement = new_block;
        if before.ends_with('\r') || before.ends_with('\n') {
            replacement = replacement
                .strip_prefix("\r\n")
                .or_else(|| replacement.strip_prefix('\n'))
                .or_else(|| replacement.strip_prefix('\r'))
                .unwrap_or(replacement);
        }
        if after.starts_with('\r') || after.starts_with('\n') {
            replacement = replacement
                .strip_suffix("\r\n")
                .or_else(|| replacement.strip_suffix('\n'))
                .or_else(|| replacement.strip_suffix('\r'))
                .unwrap_or(replacement);
        }
        return Ok(format!("{}{}{}", before, replacement, after));
    }

    // The person's own text comes first: their instructions are read before
    // the managed block (clients that cap how much of the file they read, such
    // as Codex's 32 KiB for AGENTS.md, would otherwise cut their text and not
    // ours), and their tracked file is changed at the end, not the top (#323).
    let separator = if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Ok(format!("{}{}{}", existing, separator, new_block))
}

/// Remove the shared `.contextstream/rules.md` that Aider and Gemini point at,
/// once nothing points at it any more and it holds only what setup wrote.
/// Another editor that still names it keeps it (#322).
fn remove_unreferenced_shared_project_rules(project_path: &Path) -> Result<bool> {
    let shared = project_path.join(SHARED_PROJECT_RULES_PATH);
    let Ok(existing) = std::fs::read_to_string(&shared) else {
        return Ok(false);
    };
    if !mcp_types::rules_hash::is_managed_rules_only(&existing) {
        return Ok(false);
    }
    let still_pointed_at = ["GEMINI.md", ".aider.conf.yml"].iter().any(|name| {
        std::fs::read_to_string(project_path.join(name))
            .is_ok_and(|text| text.contains(SHARED_PROJECT_RULES_PATH))
    });
    if still_pointed_at {
        return Ok(false);
    }
    let backup = safe_edit::backup_path(&shared)?;
    let backup_text = safe_edit::read_recovery_file(&backup)?;
    let removed = safe_edit::remove_owned_file_if_unchanged(&shared, &existing)?;
    if let Some(backup_text) =
        backup_text.filter(|text| mcp_types::rules_hash::is_managed_rules_only(text))
    {
        safe_edit::remove_owned_file_if_unchanged(&backup, &backup_text)?;
    }
    Ok(removed)
}

/// Remove the ContextStream block from a rules file, preserving other content.
///
/// Returns the cleaned content, or None if the file didn't contain a block.
pub fn remove_contextstream_from_rules(
    editor: &Editor,
    project_path: Option<&Path>,
) -> Result<bool> {
    let mut removed = false;
    for path in editor.all_rules_cleanup_paths(project_path) {
        if !path.try_exists()? {
            continue;
        }
        removed |= remove_contextstream_from_path(&path)?;
    }

    if *editor == Editor::Aider || uses_project_gemini_md(editor) {
        if let Some(project_path) = project_path {
            removed |= remove_unreferenced_shared_project_rules(project_path)?;
        }
    }

    if *editor == Editor::Copilot {
        if let Some(project_path) = project_path {
            let skill_path = project_path.join(COPILOT_SKILL_PATH);
            if skill_path.try_exists()? {
                let existing = std::fs::read_to_string(&skill_path)?;
                if copilot_skill_is_owned(&existing) {
                    let backup = safe_edit::backup_path(&skill_path)?;
                    let backup_content = safe_edit::read_recovery_file(&backup)?;
                    if backup_content
                        .as_deref()
                        .is_some_and(|content| !copilot_skill_is_owned(content))
                    {
                        anyhow::bail!(
                            "Refusing to remove {} because recovery backup {} is not a recognized ContextStream-owned skill",
                            skill_path.display(),
                            backup.display()
                        );
                    }
                    removed |= safe_edit::remove_owned_file_if_unchanged(&skill_path, &existing)?;
                    if let Some(backup_content) = backup_content {
                        safe_edit::remove_owned_file_if_unchanged(&backup, &backup_content)?;
                    }
                }
            }
        }
    }

    if *editor == Editor::Antigravity && project_path.is_none() {
        removed |= retire_antigravity_gemini_md_rules()?;
        removed |= super::antigravity_plugin::remove_if_unused()?;
    }

    Ok(removed)
}

/// Nothing but whitespace and bare comment markers: what a config file such as
/// `.aider.conf.yml` is left with once the commented-out managed block is gone.
fn is_effectively_empty(text: &str) -> bool {
    text.chars().all(|c| c == '#' || c.is_whitespace())
}

/// `text` without its managed block, or `None` when it has no closed one.
fn without_managed_block(text: &str) -> Option<String> {
    let (start, end) = find_contextstream_block_bounds(text)?;
    let block = &text[start..end];
    if !block.contains(CONTEXTSTREAM_END) && !block.contains(LEGACY_END) {
        return None;
    }
    Some(format!("{}{}", &text[..start], &text[end..]))
}

/// Where releases before the ContextStream plugin wrote Antigravity's global
/// rules. The file is Gemini CLI's; Antigravity's CLI reads it as well.
pub(crate) fn legacy_antigravity_gemini_md_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gemini").join("GEMINI.md"))
}

/// Whether Gemini CLI is set up and reads its global rules from `path`. When
/// the saved selection can't be read, assume it does, so its rules stay.
fn gemini_cli_reads_global_rules_at(path: &Path) -> bool {
    let configured = mcp_client::activation::configured_clients()
        .map(|ids| ids.iter().any(|id| id == Editor::GeminiCli.id()))
        .unwrap_or(true);
    configured && Editor::GeminiCli.rules_path(None).as_deref() == Some(path)
}

/// `~/.gemini/GEMINI.md` when it still holds the managed block written for
/// Antigravity and Gemini CLI doesn't use it.
pub(crate) fn retired_antigravity_gemini_md_rules() -> Option<PathBuf> {
    let path = legacy_antigravity_gemini_md_path()?;
    let content = std::fs::read_to_string(&path).ok()?;
    (content_has_owned_contextstream_rules(&content) && !gemini_cli_reads_global_rules_at(&path))
        .then_some(path)
}

/// Take the managed block out of `~/.gemini/GEMINI.md` once the plugin holds
/// Antigravity's rules, unless Gemini CLI uses that file. Antigravity's CLI
/// inlines up to 24 KB of it beside the plugin's rules, from the same budget.
fn retire_antigravity_gemini_md_rules() -> Result<bool> {
    match retired_antigravity_gemini_md_rules() {
        Some(path) => remove_contextstream_from_path(&path),
        None => Ok(false),
    }
}

fn remove_contextstream_from_path(path: &Path) -> Result<bool> {
    let resolved_path = resolve_rules_file_path(path);
    if !resolved_path.try_exists()? {
        return Ok(false);
    }

    let content = std::fs::read_to_string(&resolved_path)?;
    if content.is_empty() {
        return Ok(false);
    }
    if try_restore_exact_rules_backup(&resolved_path, &content)? {
        return Ok(true);
    }

    // Try marker-based removal (current, legacy, and mixed markers)
    if let Some((start_pos, end_pos)) = find_contextstream_block_bounds(&content) {
        let block = &content[start_pos..end_pos];
        if !block.contains(CONTEXTSTREAM_END) && !block.contains(LEGACY_END) {
            anyhow::bail!(
                "Refusing to remove rules from {}: an opening ContextStream marker has no closing marker",
                resolved_path.display()
            );
        }
        if !contextstream_rules_block_is_owned(block) {
            return Ok(false);
        }
        let generated_frontmatter = [WINDSURF_ALWAYS_ON_FRONTMATTER, CURSOR_MDC_FRONTMATTER]
            .into_iter()
            .find(|frontmatter| is_generated_frontmatter(&content[..start_pos], frontmatter));
        let backup_path = safe_edit::backup_path(&resolved_path)?;
        let backup = safe_edit::read_recovery_file(&backup_path)?;
        let generated_frontmatter_was_preexisting =
            generated_frontmatter.is_some_and(|frontmatter| {
                backup
                    .as_deref()
                    .is_some_and(|original| original.starts_with(frontmatter))
            });
        let adjusted_start =
            if generated_frontmatter.is_some() && !generated_frontmatter_was_preexisting {
                0
            } else {
                start_pos
            };
        let mut before = &content[..adjusted_start];
        let mut after = &content[end_pos..];
        // A block in a YAML file is commented out line by line, so the `# ` in
        // front of the opening tag and the line break after the closing one
        // are the block's own lines. Take them with it, and the blank line
        // setup put between the person's text and the block, so a file that
        // was theirs comes back as it was (#327).
        if adjusted_start == start_pos {
            let line_start = before.rfind('\n').map_or(0, |at| at + 1);
            let prefix = &before[line_start..];
            if prefix.contains('#') && is_effectively_empty(prefix) {
                before = &before[..line_start];
                let ends_line = after.starts_with('\n') || after.starts_with("\r\n");
                if ends_line {
                    after = after
                        .strip_prefix("\r\n")
                        .or_else(|| after.strip_prefix('\n'))
                        .unwrap_or(after);
                }
                if after.is_empty() {
                    before = before
                        .strip_suffix("\r\n\r\n")
                        .map(|rest| &before[..rest.len() + 2])
                        .or_else(|| {
                            before
                                .strip_suffix("\n\n")
                                .map(|_| &before[..before.len() - 1])
                        })
                        .unwrap_or(before);
                }
            }
        }
        if let Some(original) = backup.as_deref() {
            let original_body = if resolved_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("mdc"))
            {
                split_leading_frontmatter(original)
                    .map(|(_, body)| body)
                    .unwrap_or(original)
            } else {
                original
            };
            if !original_body.is_empty() {
                if let Some(offset) = after.find(original_body) {
                    if after[..offset]
                        .bytes()
                        .all(|byte| matches!(byte, b'\r' | b'\n'))
                    {
                        after = &after[offset..];
                    }
                }
            }
        } else if adjusted_start == 0 {
            after = after.trim_start_matches(['\r', '\n']);
        }
        let cleaned = format!("{}{}", before, after);
        if is_effectively_empty(&cleaned) {
            // Nothing before the block but comment markers (Aider's `# `) is as
            // much ours as an empty prefix: delete it without keeping a
            // recovery copy of a file we created, which would be the leftover
            // `.contextstream.bak` of #322.
            if backup.is_none() && is_effectively_empty(before) {
                safe_edit::remove_owned_file_if_unchanged(&resolved_path, &content)?;
            } else {
                safe_edit::remove_file_if_unchanged(&resolved_path, &content)?;
            }
            // The backup a later refresh left holds an earlier managed version.
            // When that is all it held, it goes with the file (#322).
            if let Some(backup_text) = backup.as_deref() {
                if without_managed_block(backup_text)
                    .is_some_and(|rest| is_effectively_empty(&rest))
                {
                    safe_edit::remove_owned_file_if_unchanged(&backup_path, backup_text)?;
                }
            }
        } else {
            safe_edit::write_if_unchanged(&resolved_path, &cleaned, Some(&content))?;
            // Setup's copy of the person's file is redundant once the file is
            // back to exactly that (#327).
            if let Some(backup_text) = backup.as_deref().filter(|text| *text == cleaned) {
                safe_edit::remove_owned_file_if_unchanged(&backup_path, backup_text)?;
            }
        }
        return Ok(true);
    }

    Ok(false)
}

fn try_restore_exact_rules_backup(path: &Path, current: &str) -> Result<bool> {
    let Some((start, end)) = find_contextstream_block_bounds(current) else {
        return Ok(false);
    };
    if end == current.len()
        && !current[start..].contains(CONTEXTSTREAM_END)
        && !current[start..].contains(LEGACY_END)
    {
        return Ok(false);
    }
    if !contextstream_rules_block_is_owned(&current[start..end]) {
        return Ok(false);
    }

    let backup_path = safe_edit::backup_path(path)?;
    let backup = match safe_edit::read_recovery_file(&backup_path)? {
        Some(backup) => backup,
        None => return Ok(false),
    };
    if find_contextstream_block_bounds(&backup).is_some() {
        // Restoring this snapshot would leave ContextStream installed.
        return Ok(false);
    }

    let whitespace_end = current[end..]
        .char_indices()
        .find_map(|(offset, character)| (!character.is_whitespace()).then_some(end + offset))
        .unwrap_or(current.len());
    let mut candidate_ends = vec![end];
    candidate_ends.extend(
        current[end..whitespace_end]
            .char_indices()
            .skip(1)
            .map(|(offset, _)| end + offset),
    );
    candidate_ends.push(whitespace_end);
    candidate_ends.sort_unstable();
    candidate_ends.dedup();

    let exact_match = candidate_ends.into_iter().any(|candidate_end| {
        let managed_block = &current[start..candidate_end];
        render_contextstream_block_for_path(path, &backup, managed_block)
            .is_ok_and(|rendered| rendered == current)
    });
    if !exact_match {
        return Ok(false);
    }

    safe_edit::restore_text_first_backup(path, current, true, &backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_editor_rules_preview_says_what_update_rules_would_do() {
        // #393: help(action="editor_rules") said "preview generated" and showed nothing.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let block =
            stamp_block_with_canonical_rules_hash(&wrap_with_markers("Rule one.\nRule two.\n"));
        assert!(installed_rules_state(&path, &block)
            .starts_with("not installed; update-rules would add a"));

        std::fs::write(&path, "# My notes\n").unwrap();
        assert!(installed_rules_state(&path, &block).starts_with("no ContextStream block yet"));

        let current = render_contextstream_block_for_path(&path, "# My notes\n", &block).unwrap();
        std::fs::write(&path, &current).unwrap();
        assert_eq!(installed_rules_state(&path, &block), "up to date");

        let older =
            stamp_block_with_canonical_rules_hash(&wrap_with_markers("Rule one.\nOld rule.\n"));
        let stale = render_contextstream_block_for_path(&path, "# My notes\n", &older).unwrap();
        std::fs::write(&path, &stale).unwrap();
        let state = installed_rules_state(&path, &block);
        assert!(
            state.starts_with("out of date; update-rules would change the block (+1 −1 lines"),
            "{state}"
        );
        assert_eq!(line_changes("a\nb\nb\n", "a\nb\nc\n"), (1, 1));
    }

    #[test]
    fn editors_sharing_a_rules_file_render_identical_content() {
        let project = Path::new("/tmp/shared-rules-project");
        let mut checked = 0;
        for (i, left) in Editor::all().iter().enumerate() {
            for right in &Editor::all()[i + 1..] {
                if left.rules_path(Some(project)).is_some()
                    && left.rules_path(Some(project)) == right.rules_path(Some(project))
                {
                    checked += 1;
                    assert_eq!(
                        project_rules_content(left, Some("ws"), Some("Workspace"), Some("proj")),
                        project_rules_content(right, Some("ws"), Some("Workspace"), Some("proj")),
                        "{} and {} share project rules but render different content",
                        left.id(),
                        right.id()
                    );
                }
                if left.rules_path(None).is_some()
                    && left.rules_path(None) == right.rules_path(None)
                {
                    checked += 1;
                    assert_eq!(
                        global_rules_content(left),
                        global_rules_content(right),
                        "{} and {} share global rules but render different content",
                        left.id(),
                        right.id()
                    );
                }
            }
        }
        assert!(checked >= 1, "Codex and OpenCode share AGENTS.md");
    }

    use crate::env_test_mutex;
    use tempfile::tempdir;

    #[test]
    fn test_generate_bootstrap_rules_claude() {
        let rules = generate_rule_content(
            &Editor::ClaudeCode,
            Some("test-id"),
            Some("Test"),
            RulesMode::Bootstrap,
        );
        assert!(rules.contains(CONTEXTSTREAM_START));
        assert!(rules.contains(CONTEXTSTREAM_END));
        // Claude Code should have prefixed tool names
        assert!(rules.contains("mcp__contextstream__context"));
        assert!(rules.contains("mcp__contextstream__init"));
        assert!(rules.contains("mcp__contextstream__search"));
        assert!(rules.contains("# ContextStream Rules"));
        assert!(rules.contains("## Core ContextStream Workflow"));
        assert!(rules.contains("## Detailed Rules"));
        assert!(rules.contains(mcp_types::HARNESS_TEACHING_VERSION));
        assert!(rules.contains("session(action=\"ground\", user_message=\"...\")"));
        assert!(rules.contains("Code Health and Dependency Recommendations"));
        assert!(rules.contains("mcp__contextstream__graph_read"));
        assert!(rules.contains("lineage"));
        assert!(rules.contains("meeting_brief"));
        assert!(rules.contains("universal_impact"));
        assert!(rules.contains("entity_search"));
        assert!(rules.contains("quality_trends"));
        assert!(rules.contains("Do NOT save plans this way"));
        assert!(rules.contains("event_type=\"plan\""));
        assert!(rules.contains("create_tasks=true"));
        assert!(rules.contains("plan_step_id"));
    }

    #[test]
    fn test_generate_bootstrap_rules_cursor() {
        let rules = generate_rule_content(
            &Editor::Cursor,
            Some("test-id"),
            Some("Test"),
            RulesMode::Bootstrap,
        );
        // Cursor should NOT have prefixed tool names
        assert!(rules.contains("`context("));
        assert!(rules.contains("`init("));
        assert!(rules.contains("`search("));
        assert!(!rules.contains("mcp__contextstream__"));
        assert!(rules.contains("# ContextStream Rules"));
        assert!(rules.contains(mcp_types::HARNESS_TEACHING_VERSION));
    }

    #[test]
    fn test_generate_bootstrap_rules_codex() {
        let rules = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Bootstrap,
        );
        // Codex should NOT have prefixed tool names
        assert!(!rules.contains("mcp__contextstream__"));
        assert!(rules.contains("# ContextStream Rules"));
        assert!(rules.contains(mcp_types::HARNESS_TEACHING_VERSION));
        assert!(rules.contains("if `context` is unavailable"));
        assert!(rules.contains("`capsule(action=\"create\""));
        assert!(rules.contains("NEVER substitute a handoff entity"));
        // Codex has no hooks, so even bootstrap should get NO_HOOKS_SUPPLEMENT
        // (but only through write_project_rules which uses Full mode)
    }

    #[test]
    fn codex_and_claude_rules_require_workspace_id_on_every_task_operation() {
        for editor in [Editor::Codex, Editor::ClaudeCode] {
            let rules =
                generate_rule_content(&editor, Some("test-id"), Some("Test"), RulesMode::Full);
            assert!(
                rules.contains("Every task operation must include `workspace_id`")
                    && rules.contains("memory_update_task")
                    && rules.contains("memory(action=\"list_tasks\", workspace_id=")
                    && rules.contains("A `task_id` does not replace workspace scope"),
                "missing task workspace contract for {editor:?}"
            );
        }
    }

    #[test]
    fn every_editor_and_rules_mode_embeds_one_shared_teaching_contract() {
        for editor in Editor::all() {
            for mode in [RulesMode::Bootstrap, RulesMode::Minimal, RulesMode::Full] {
                let rules = generate_rule_content(editor, Some("test-id"), Some("Test"), mode);
                assert!(
                    rules.contains(mcp_types::HARNESS_TEACHING_VERSION),
                    "missing teaching version for {editor:?} {mode:?}"
                );
                assert_eq!(
                    rules.matches("contextstream-teaching-version:").count(),
                    1,
                    "duplicated teaching contract for {editor:?} {mode:?}"
                );
                assert!(
                    rules.contains("Initialize once")
                        && rules.contains("Ground every turn")
                        && rules.contains("Search before local discovery")
                        && rules.contains("Consult durable knowledge")
                        && rules.contains("Persist durable work canonically"),
                    "incomplete teaching contract for {editor:?} {mode:?}"
                );
                assert!(
                    rules.contains("workspace_id is mandatory")
                        && rules.contains("workspace_id=\"<current_workspace_id>\""),
                    "missing mandatory workspace scope teaching for {editor:?} {mode:?}"
                );
                assert!(
                    !rules.contains("before or after context"),
                    "contradictory initialization order for {editor:?} {mode:?}"
                );
                assert!(
                    rules.contains("do not immediately call")
                        && rules.contains("the first explicit escalation")
                        && rules.contains("absent, thin, stale, off-topic"),
                    "missing duplicate-recall guardrail for {editor:?} {mode:?}"
                );
                assert!(
                    !rules.contains("always the first call"),
                    "unconditional continuation recall remains for {editor:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn test_capsule_requests_require_the_capsule_tool_and_link_result() {
        let codex = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        let claude = generate_rule_content(
            &Editor::ClaudeCode,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );

        assert!(codex.contains("`capsule(action=\"create\""));
        assert!(claude.contains("`mcp__contextstream__capsule(action=\"create\""));
        for rules in [&codex, &claude] {
            assert!(rules.contains("return the capsule id plus Agent URL and Dashboard URL"));
            assert!(rules.contains("NEVER substitute a handoff entity"));
        }
    }

    #[test]
    fn live_capsule_requests_route_to_capsule_live_and_live_read() {
        let codex = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        let claude = generate_rule_content(
            &Editor::ClaudeCode,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(codex.contains("`capsule(action=\"live\", name=\"...\")`"));
        assert!(codex.contains("`capsule(action=\"live_read\", url=\"<link>\")`"));
        assert!(claude.contains("`mcp__contextstream__capsule(action=\"live\""));
        assert!(claude.contains("`mcp__contextstream__capsule(action=\"live_read\""));
        for rules in [&codex, &claude] {
            assert!(rules.contains("\"live capsule\""));
            assert!(rules.contains("an MCP link (add as a custom connector"));
            assert!(rules.contains("with `allow_risky_policy=true`"));
        }
    }

    #[test]
    fn test_no_hooks_supplement_for_codex() {
        let rules = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("No Hooks Available"));
        assert!(rules.contains("SESSION START PROTOCOL"));
        assert!(rules.contains("TRANSCRIPT SAVING"));
        assert!(rules.contains("FILE INDEXING"));
        assert!(rules.contains("SEARCH-FIRST"));
        assert!(rules.contains("CONTEXT COMPACTION"));
        assert!(rules.contains("restore_context"));
        assert!(rules.contains("manual_post_compact"));
        assert!(rules.contains("ContextStream Knowledge First"));
        assert!(rules.contains("plan_mode_respond"));
        assert!(rules.contains("memory(action=\"create_task\""));
        assert!(rules.contains("NEVER save plans as generic events"));
        assert!(rules.contains("create_tasks=true"));
        assert!(rules.contains("plan_step_id"));
        assert!(rules.contains("session(action=\"ground\", user_message=\"...\")"));
    }

    #[test]
    fn test_rules_include_project_routing_notice_guidance() {
        let claude_rules = generate_rule_content(
            &Editor::ClaudeCode,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        let codex_rules = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );

        for rules in [claude_rules, codex_rules] {
            assert!(rules.contains("[PROJECT_ROUTING]"));
            assert!(rules.contains("needs_project_selection"));
            assert!(rules.contains("needs_project_setup"));
            assert!(rules.contains("rerun `init/context` with `folder_path`"));
        }
    }

    #[test]
    fn test_no_hooks_supplement_for_opencode() {
        let rules = generate_rule_content(
            &Editor::OpenCode,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("No Hooks Available"));
        assert!(rules.contains("SESSION START PROTOCOL"));
        assert!(rules.contains("TRANSCRIPT SAVING"));
        assert!(rules.contains("FILE INDEXING"));
        assert!(rules.contains("SEARCH-FIRST"));
        assert!(rules.contains("CONTEXT COMPACTION"));
    }

    #[test]
    fn test_no_hooks_supplement_not_for_claude() {
        let rules = generate_rule_content(
            &Editor::ClaudeCode,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(!rules.contains("No Hooks Available"));
        assert!(!rules.contains("SESSION START PROTOCOL"));
    }

    #[test]
    fn test_no_hooks_supplement_for_aider() {
        let rules = generate_rule_content(
            &Editor::Aider,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("No Hooks Available"));
        assert!(rules.contains("FILE INDEXING"));
    }

    #[test]
    fn test_no_hooks_supplement_for_antigravity() {
        let rules = generate_rule_content(
            &Editor::Antigravity,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("No Hooks Available"));
        assert!(rules.contains("Reliability Notes for GEMINI.md Agents"));
    }

    #[test]
    fn test_no_hooks_supplement_for_copilot() {
        let rules = generate_rule_content(
            &Editor::Copilot,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("No Hooks Available"));
        assert!(rules.contains("SESSION START PROTOCOL"));
        assert!(rules.contains("VS Code Copilot Notes"));
    }

    #[test]
    fn test_windsurf_rules_require_contextstream_plans_and_tasks() {
        let rules = generate_rule_content(
            &Editor::Windsurf,
            Some("test-id"),
            Some("Test"),
            RulesMode::Bootstrap,
        );

        assert!(rules.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER));
        assert!(rules.contains("Windsurf-Specific Rules"));
        assert!(rules.contains("Plans and Tasks: Use ContextStream"));
        assert!(rules.contains("session(action=\"capture_plan\""));
        assert!(rules.contains("memory(action=\"create_task\""));
        assert!(rules.contains("memory(action=\"list_tasks\""));
        assert!(rules.contains("memory(action=\"update_task\""));
        assert!(rules.contains("plan_step_id"));
        assert!(rules.contains("Windsurf plan/task UI"));
    }

    #[test]
    fn test_no_hooks_supplement_not_for_cline() {
        let rules = generate_rule_content(
            &Editor::Cline,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(!rules.contains("No Hooks Available"));
    }

    #[test]
    fn test_no_hooks_rules_default_search_mode_to_auto() {
        let rules = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("search(mode=\"auto\", query=\"...\")"));
        assert!(!rules.contains("search(mode=\"...\", query=\"...\")"));
        assert!(rules.contains("mode=\"auto\""));
        assert!(!rules.contains("mode=\"...\""));
    }

    #[test]
    fn every_rules_mode_scopes_instruction_reads_explicitly() {
        for editor in Editor::all() {
            for mode in [RulesMode::Bootstrap, RulesMode::Minimal, RulesMode::Full] {
                let rules = generate_rule_content(editor, None, None, mode);
                assert!(
                    rules.contains(
                        "workspace_id=\"<current_workspace_id>\", project_id=\"<current_project_id>\""
                    ),
                    "missing explicit instruct scope for {editor:?} {mode:?}"
                );
                assert!(
                    rules.contains("omit project_id intentionally for workspace-only"),
                    "missing workspace-only fail-closed guidance for {editor:?} {mode:?}"
                );
                assert!(
                    !rules.contains("instruct(action=\"get\", session_id=\"...\")"),
                    "found unsafe unscoped instruct guidance for {editor:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn test_rules_surface_diagram_types() {
        let rules = generate_rule_content(
            &Editor::Codex,
            Some("test-id"),
            Some("Test"),
            RulesMode::Full,
        );
        assert!(rules.contains("memory(action=\"create_diagram\""));
        assert!(
            rules.contains("diagram_type=\"flowchart|sequence|class|er|gantt|mindmap|pie|other\"")
        );
        assert!(rules.contains("memory(action=\"list_diagrams\")"));
    }

    #[test]
    fn test_mcp_prefix_only_for_claude() {
        let claude = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Minimal);
        let cursor = generate_rule_content(&Editor::Cursor, None, None, RulesMode::Minimal);

        assert!(claude.contains("mcp__contextstream__context"));
        assert!(!cursor.contains("mcp__contextstream__"));
    }

    #[test]
    fn test_editor_headings() {
        let claude = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Bootstrap);
        assert!(claude.contains("# ContextStream Rules"));

        let cursor = generate_rule_content(&Editor::Cursor, None, None, RulesMode::Bootstrap);
        assert!(cursor.contains("# ContextStream Rules"));

        let cline = generate_rule_content(&Editor::Cline, None, None, RulesMode::Bootstrap);
        assert!(cline.contains("# ContextStream Rules"));
    }

    #[test]
    fn test_replace_contextstream_block_empty() {
        let result = replace_contextstream_block("", "new content").expect("replace empty rules");
        assert_eq!(result, "new content");
    }

    #[test]
    fn user_contextstream_heading_is_not_treated_as_owned_content() {
        let existing =
            "# Team notes\n\n# ContextStream API troubleshooting\nNever delete this runbook.\n";
        let result =
            replace_contextstream_block(existing, "<contextstream>\nmanaged\n</contextstream>")
                .expect("append managed block");

        assert!(result.contains("# ContextStream API troubleshooting"));
        assert!(result.contains("Never delete this runbook."));
        // The person's text stays first (#323).
        assert!(result.starts_with(existing));
        assert!(result.ends_with("<contextstream>\nmanaged\n</contextstream>"));
    }

    #[test]
    fn the_block_goes_after_a_persons_existing_rules_and_uninstall_restores_them() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let agents = project.join("AGENTS.md");
        for original in [
            "# Team notes\nAlways run the unit tests before pushing.\n",
            "# No trailing newline\nKeep commits small.",
        ] {
            std::fs::write(&agents, original).unwrap();
            let _ = std::fs::remove_file(safe_edit::backup_path(&agents).unwrap());

            write_project_rules(&Editor::Codex, project, Some("ws"), Some("W"), Some("p"))
                .expect("write rules");
            let written = std::fs::read_to_string(&agents).unwrap();
            assert!(written.starts_with(original), "{written:.200}");
            let block_at = written.find(CONTEXTSTREAM_START).expect("block");
            assert!(block_at >= original.len());
            // A second write replaces the block in place and moves nothing.
            write_project_rules(&Editor::Codex, project, Some("ws"), Some("W"), Some("p"))
                .expect("rewrite rules");
            assert_eq!(std::fs::read_to_string(&agents).unwrap(), written);

            remove_contextstream_from_rules(&Editor::Codex, Some(project)).expect("remove");
            assert_eq!(std::fs::read_to_string(&agents).unwrap(), original);
        }
    }

    #[test]
    fn test_replace_contextstream_block_existing() {
        let existing = format!(
            "Before\n{}\n{} 0123456789abcdef -->\nOld content\n{}\nAfter",
            CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
        );
        let result =
            replace_contextstream_block(&existing, "new block").expect("replace managed block");
        assert!(result.contains("Before"));
        assert!(result.contains("new block"));
        assert!(result.contains("After"));
        assert!(!result.contains("Old content"));
    }

    #[test]
    fn replacement_preserves_every_byte_outside_owned_block() {
        let before = "User prefix  \n\t\n";
        let after = "\r\n \tUser suffix\n";
        let existing = format!(
            "{before}{CONTEXTSTREAM_START}\n{RULES_HASH_MARKER_PREFIX} 0123456789abcdef -->\nold\n{CONTEXTSTREAM_END}{after}"
        );

        let result =
            replace_contextstream_block(&existing, "replacement").expect("replace managed block");

        assert_eq!(result, format!("{before}replacement{after}"));
    }

    // #366: a sentence that names the tags is the person's text, not a block.
    #[test]
    fn a_tag_named_inside_a_sentence_is_not_a_block_but_a_tag_on_its_own_line_is() {
        let prose = "We document the <contextstream> tag, and the closing </contextstream> too.\n";
        assert_eq!(find_contextstream_block_bounds(prose), None);
        assert_eq!(
            find_contextstream_block_bounds(
                "see <!-- BEGIN ContextStream --> and <!-- END ContextStream -->"
            ),
            None
        );

        // On a line of its own, bare or after comment punctuation, it is one.
        for (text, opening) in [
            (
                "a\n<contextstream>\nx\n</contextstream>\nb\n",
                "<contextstream>",
            ),
            (
                "a\n  <contextstream>\nx\n  </contextstream>\nb\n",
                "<contextstream>",
            ),
            (
                "a\n# <contextstream>\n# x\n# </contextstream>\nb\n",
                "<contextstream>",
            ),
            (
                "a\n<!-- BEGIN ContextStream -->\nx\n<!-- END ContextStream -->\nb\n",
                "<!-- BEGIN ContextStream -->",
            ),
        ] {
            let (start, end) = find_contextstream_block_bounds(text)
                .unwrap_or_else(|| panic!("no block found in {text:?}"));
            assert!(text[start..].starts_with(opening), "{text:?}");
            let before = text[..start].trim_end_matches(' ');
            assert!(before.ends_with("a\n") || before.ends_with('#'), "{text:?}");
            assert!(
                text[end..].starts_with('\n') && text[end..].contains('b'),
                "{text:?}"
            );
        }

        // A real block after a sentence that names the tags: the block is found,
        // not the sentence.
        let both = format!("{prose}\n<contextstream>\nmanaged\n</contextstream>\n");
        let (start, end) = find_contextstream_block_bounds(&both).expect("the real block");
        assert_eq!(
            &both[start..end],
            "<contextstream>\nmanaged\n</contextstream>"
        );

        // Installing next to the sentence keeps the sentence and adds the block
        // (the real-binary test covers the second install and uninstall).
        let installed =
            replace_contextstream_block(prose, "<contextstream>\nmanaged\n</contextstream>\n")
                .expect("the sentence is not a block");
        assert!(installed.contains(prose), "{installed:?}");
        assert!(installed.contains("<contextstream>\nmanaged\n</contextstream>"));
    }

    #[test]
    fn unmarked_user_contextstream_block_fails_closed_and_survives_uninstall() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("AGENTS.md");
        let existing = concat!(
            "# User instructions\n\n",
            "<contextstream>\n",
            "This is my own domain-specific XML section.\n",
            "</contextstream>\n\n",
            "# Keep this too\n",
        );
        std::fs::write(&path, existing).expect("seed user rules");
        let backup = safe_edit::backup_path(&path).expect("backup path");
        std::fs::write(&backup, "# unrelated stale recovery file\n").expect("seed stale backup");

        let install_error = write_contextstream_block_to_path(
            &path,
            "<contextstream>\nmanaged\n</contextstream>",
            true,
        )
        .expect_err("ambiguous user block must not be replaced");
        assert!(install_error
            .to_string()
            .contains("without a recognized ContextStream ownership marker"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);

        assert!(
            !remove_contextstream_from_path(&path).expect("unowned block must be ignored"),
            "uninstall must report that it removed nothing"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "# unrelated stale recovery file\n"
        );
    }

    #[test]
    fn recognizable_unmarked_legacy_xml_template_remains_migratable() {
        let old = concat!(
            "<contextstream>\n",
            "# Workspace: Engineering\n",
            "# Workspace ID: 11111111-2222-4333-8444-555555555555\n",
            "# ContextStream Rules\n",
            "**MANDATORY STARTUP:** call init.\n",
            "</contextstream>\n",
        );

        assert!(content_has_owned_contextstream_rules(old));
        assert_eq!(
            replace_contextstream_block(old, "replacement").expect("migrate legacy rules"),
            "replacement\n"
        );
    }

    #[test]
    fn test_replace_contextstream_block_mixed_markers_new_start_legacy_end() {
        let existing = format!(
            "Before\n{}\nOld content\n{}\nAfter",
            CONTEXTSTREAM_START, LEGACY_END
        );
        let result = replace_contextstream_block(&existing, "new block")
            .expect("replace mixed managed block");
        assert!(result.contains("Before"));
        assert!(result.contains("new block"));
        assert!(result.contains("After"));
        assert!(!result.contains("Old content"));
    }

    #[test]
    fn test_replace_contextstream_block_mixed_markers_legacy_start_new_end() {
        let existing = format!(
            "Before\n{}\nOld content\n{}\nAfter",
            LEGACY_START, CONTEXTSTREAM_END
        );
        let result = replace_contextstream_block(&existing, "new block")
            .expect("replace mixed managed block");
        assert!(result.contains("Before"));
        assert!(result.contains("new block"));
        assert!(result.contains("After"));
        assert!(!result.contains("Old content"));
    }

    #[test]
    fn test_replace_contextstream_block_nested_legacy_and_new_markers() {
        let existing = format!(
            "Before\n{}\n{}\nOld content\n{}\n{}\nAfter",
            LEGACY_START, CONTEXTSTREAM_START, CONTEXTSTREAM_END, LEGACY_END
        );
        let result = replace_contextstream_block(&existing, "new block")
            .expect("replace nested legacy managed block");
        assert!(result.contains("Before"));
        assert!(result.contains("new block"));
        assert!(result.contains("After"));
        assert!(!result.contains("Old content"));
        assert!(!result.contains(LEGACY_END));
    }

    #[test]
    fn test_wrap_with_markers() {
        let wrapped = wrap_with_markers("content");
        assert!(wrapped.starts_with(CONTEXTSTREAM_START));
        assert!(wrapped.ends_with(CONTEXTSTREAM_END));
    }

    #[test]
    fn test_full_mode_includes_search_protocol() {
        let rules = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Full);
        assert!(rules.contains("Search Protocol"));
        assert!(rules.contains("Two-Phase Search Playbook"));
        assert!(rules.contains("search(mode=\"auto\", query=\"<concept + module>\""));
        assert!(rules.contains("Context Pressure"));
        assert!(rules.contains("capture_plan"));
    }

    #[test]
    fn test_full_mode_uses_stable_update_script() {
        let rules = generate_rule_content(&Editor::Codex, None, None, RulesMode::Full);
        assert!(rules.contains("https://contextstream.io/scripts/mcp.sh"));
        assert!(!rules.contains("setup-beta.sh"));
    }

    #[test]
    fn test_rules_define_an_exact_fast_direct_read_lane() {
        for editor in Editor::all() {
            for mode in [RulesMode::Bootstrap, RulesMode::Minimal, RulesMode::Full] {
                let rules = generate_rule_content(editor, None, None, mode);
                assert!(
                    rules.contains("Fast direct-read lane (no redundant grounding call)"),
                    "missing direct-read lane for {editor:?} {mode:?}"
                );
                assert!(
                    rules.contains("without another"),
                    "missing direct-call instruction for {editor:?} {mode:?}"
                );
                assert!(
                    !rules.contains("Narrow bypass only"),
                    "legacy ambiguous bypass survived for {editor:?} {mode:?}"
                );
            }
        }

        let rules = generate_rule_content(&Editor::Codex, None, None, RulesMode::Full);
        let lane_start = rules
            .find("**Fast direct-read lane")
            .expect("direct-read lane start");
        let lane_end = rules[lane_start..]
            .find("**Common queries")
            .map(|offset| lane_start + offset)
            .expect("direct-read lane end");
        let lane = &rules[lane_start..lane_end];

        for allowed in [
            "`workspace(action=\"list\"|\"get\")`",
            "`memory(action=\"list_docs\"|\"list_events\"|\"list_todos\"|\"list_tasks\"|\"list_transcripts\"|\"list_nodes\"|\"list_diagrams\", workspace_id=\"<current_workspace_id>\", project_id=\"<current_project_id>\")`",
            "`help(action=\"version\"|\"tools\"|\"auth\")`",
            "`project(action=\"list\"|\"get\"|\"index_status\")`",
            "`reminder(action=\"list\"|\"active\")`",
        ] {
            assert!(lane.contains(allowed), "missing exact direct read {allowed}");
        }

        for forbidden in [
            "workspace(action=\"create\"",
            "memory(action=\"decisions\"",
            "memory(action=\"get_doc\"",
            "session(action=\"recall\"",
            "media(action=\"search\"",
        ] {
            assert!(
                !lane.contains(forbidden),
                "grounding-sensitive operation leaked into direct lane: {forbidden}"
            );
        }
    }

    #[test]
    fn test_rules_emphasize_knowledge_first_before_improvising() {
        for (editor, mode) in [
            (&Editor::ClaudeCode, RulesMode::Bootstrap),
            (&Editor::KiloCode, RulesMode::Minimal),
            (&Editor::Codex, RulesMode::Full),
        ] {
            let rules = generate_rule_content(editor, None, None, mode);
            // Heading for the knowledge-first section.
            assert!(rules.contains("Finding Information — Search ContextStream Knowledge"));
            // Decision-table entries for every major knowledge surface.
            assert!(rules.contains("memory(action=\"decisions\""));
            assert!(rules.contains("memory(action=\"list_docs\")"));
            assert!(rules.contains("memory(action=\"get_doc\""));
            assert!(rules.contains("session(action=\"get_lessons\""));
            assert!(rules.contains("memory(action=\"list_nodes\""));
            assert!(rules.contains("memory(action=\"list_tasks\")"));
            assert!(rules.contains("memory(action=\"list_todos\")"));
            assert!(rules.contains("session(action=\"list_plans\")"));
            assert!(rules.contains("skill(action=\"list\")"));
            assert!(rules.contains("session(action=\"recall\""));
            assert!(rules.contains("memory(action=\"search\""));
            assert!(rules.contains("[MATCHED_SKILLS]"));
            assert!(rules.contains("[GROUNDING]"));
            assert!(rules.contains("[GROUNDING_AVAILABLE]"));
            assert!(rules.contains("active working instructions for the current task"));
            assert!(rules.contains("Project Scope Discipline"));
            assert!(rules.contains("Reuse the `project_id` returned by"));
            // Cross-project work: primary vs related projects and the loud scope notice.
            assert!(rules.contains("Cross-project work (primary + related projects)"));
            assert!(rules.contains("project(action=\"working_set\", add=["));
            assert!(rules.contains("[SCOPE_MISMATCH]"));
            assert!(rules.contains("[WORKING_SET]"));
        }
    }

    #[test]
    fn every_rules_mode_requires_current_source_for_production_diagnosis() {
        for editor in Editor::all() {
            for mode in [RulesMode::Bootstrap, RulesMode::Minimal, RulesMode::Full] {
                let rules = generate_rule_content(editor, None, None, mode);
                for required in [
                    "Checkout Currency Before Production Diagnosis",
                    "fetch the upstream/deployed ref",
                    "every inspected path is proven identical",
                    "Never pull, reset, rebase, or overwrite a dirty checkout",
                    "separate clean checkout",
                ] {
                    assert!(
                        rules.contains(required),
                        "{} {:?} rules must prevent stale-checkout production diagnosis: {required}",
                        editor.display_name(),
                        mode
                    );
                }
            }
        }
    }

    #[test]
    fn test_stamp_block_inserts_canonical_hash_marker_after_opening_tag() {
        // The marker has to land inside the `<contextstream>` block and
        // before any rule content, so a future read can grab it without
        // needing to parse the whole file. Place it on its own line for
        // readability.
        let block = "<contextstream>\n# Workspace: Engineering\n</contextstream>\n";
        let stamped = stamp_block_with_canonical_rules_hash(block);
        let marker_pos = stamped
            .find("<!-- contextstream-rules-hash:")
            .expect("marker must be present after stamping");
        let opening_pos = stamped
            .find(CONTEXTSTREAM_START)
            .expect("opening tag must remain present");
        assert!(
            marker_pos > opening_pos,
            "marker must follow `<contextstream>` opening tag"
        );
        // Round-trip: stripping and re-stamping yields the same hash.
        // Without this the hash would change on every write and the
        // staleness check would false-fire on every `generate_rules()`.
        let restamped = stamp_block_with_canonical_rules_hash(&stamped);
        let h1 = mcp_types::rules_hash::extract_hash_marker(&stamped).unwrap();
        let h2 = mcp_types::rules_hash::extract_hash_marker(&restamped).unwrap();
        assert_eq!(h1, h2, "stamping must be idempotent on identical content");
        assert_eq!(h1, canonical_rules_bundle_hash());
    }

    #[test]
    fn lazily_installed_canonical_rules_hash_equals_the_full_bundle_render() {
        // `install_canonical_rules_hash` only registers a provider; the first
        // reader renders the bundle. Pin that the lazily produced process-wide
        // value is exactly the eager, from-scratch render of every editor
        // surface, so deferring the work can never change a request body,
        // doctor verdict, or file marker.
        install_canonical_rules_hash();
        let full_render = compute_canonical_rules_bundle_hash();
        assert_eq!(
            mcp_types::rules_hash::canonical_rules_hash(),
            Some(full_render.as_str())
        );
        assert_eq!(canonical_rules_bundle_hash(), full_render);
        // Re-installing is a no-op and the value stays fixed.
        install_canonical_rules_hash();
        assert_eq!(
            mcp_types::rules_hash::canonical_rules_hash(),
            Some(full_render.as_str())
        );
    }

    #[test]
    fn canonical_rules_bundle_hash_is_stable_and_content_sensitive() {
        let canonical = compute_canonical_rules_bundle_hash();
        assert_eq!(canonical.len(), 16);
        assert_ne!(canonical, "0000000000000000");
        assert_eq!(canonical, compute_canonical_rules_bundle_hash());

        assert_ne!(
            canonical,
            compute_rules_bundle_hash("deliberately-different-teaching-contract"),
            "changing bundled teaching material must change the fingerprint"
        );
    }

    #[test]
    fn every_editor_surface_uses_the_same_canonical_bundle_marker() {
        let expected = canonical_rules_bundle_hash();
        for editor in Editor::all() {
            let global = global_rules_content(editor);
            let project = project_rules_content(
                editor,
                Some("22222222-2222-2222-2222-222222222222"),
                Some("Another Workspace"),
                Some("custom-project"),
            );
            for (surface, content) in [("global", global), ("project", project)] {
                let stamped = stamp_block_with_canonical_rules_hash(&content);
                assert_eq!(
                    mcp_types::rules_hash::extract_hash_marker(&stamped).as_deref(),
                    Some(expected),
                    "{} {} rules must use the process-wide teaching-bundle fingerprint",
                    editor.display_name(),
                    surface
                );
            }
        }
    }

    #[test]
    fn aider_hash_marker_remains_a_yaml_comment() {
        for content in [
            global_rules_content(&Editor::Aider),
            project_rules_content(&Editor::Aider, None, None, None),
        ] {
            let stamped = stamp_block_with_canonical_rules_hash(&content);
            let restamped = stamp_block_with_canonical_rules_hash(&stamped);
            assert_eq!(
                restamped, stamped,
                "re-stamping Aider YAML must be byte-identical"
            );
            let marker_line = stamped
                .lines()
                .find(|line| line.contains(RULES_HASH_MARKER_PREFIX))
                .expect("Aider rules must carry a bundle marker");
            assert!(
                marker_line.starts_with("# "),
                "Aider's YAML config must not gain an unknown top-level key: {marker_line}"
            );
            assert_eq!(
                mcp_types::rules_hash::extract_hash_marker(&stamped).as_deref(),
                Some(canonical_rules_bundle_hash())
            );
        }
    }

    #[test]
    fn test_rules_warn_against_redundant_clarifying_questions() {
        // Regression guard for the gap reported when an agent read a runbook
        // saying prod was on Crunchy Bridge, then *still* asked the user
        // "where is prod running?". The rules must explicitly forbid this
        // anti-pattern so it doesn't recur after future tightening of the
        // knowledge-first content.
        for (editor, mode) in [
            (&Editor::ClaudeCode, RulesMode::Bootstrap),
            (&Editor::KiloCode, RulesMode::Minimal),
            (&Editor::Codex, RulesMode::Full),
        ] {
            let rules = generate_rule_content(editor, None, None, mode);
            assert!(
                rules.contains("Don't re-ask what you just read"),
                "{} {:?} rules must call out the don't-re-ask anti-pattern",
                editor.display_name(),
                mode
            );
            assert!(
                rules.contains("Clarifying-question budget")
                    || rules.contains("clarifying-question budget"),
                "{} {:?} rules must establish a budget for clarifying questions",
                editor.display_name(),
                mode
            );
            assert!(
                rules.contains("clarifying questions are a last resort"),
                "{} {:?} rules must say clarifying questions are a last resort",
                editor.display_name(),
                mode
            );
        }
    }

    #[test]
    fn test_rules_surface_media_asset_tooling() {
        for (editor, mode) in [
            (&Editor::ClaudeCode, RulesMode::Bootstrap),
            (&Editor::Cursor, RulesMode::Minimal),
            (&Editor::Codex, RulesMode::Full),
        ] {
            let rules = generate_rule_content(editor, None, None, mode);
            assert!(
                rules.contains("Media assets (photos/images, video, audio, documents/PDFs)"),
                "{} {:?} should describe media assets as a first-class knowledge surface",
                editor.display_name(),
                mode
            );
            assert!(rules.contains("media(action=\"list\""));
            assert!(rules.contains("media(action=\"search\""));
            assert!(rules.contains("media(action=\"index\""));
            assert!(rules.contains("docs/PDFs/slides map to `document`"));
        }
    }

    #[test]
    fn every_rules_mode_makes_contextstream_handoffs_canonical() {
        for editor in Editor::all() {
            for mode in [RulesMode::Bootstrap, RulesMode::Minimal, RulesMode::Full] {
                let rules = generate_rule_content(editor, None, None, mode);
                for required in [
                    "Canonical Agent Handoffs",
                    "prepare/create a handoff",
                    "verified facts",
                    "eliminated hypotheses",
                    "HANDOFF.md",
                    "not** the canonical handoff",
                    "to_user_id",
                    "never invent a recipient",
                    "purpose=\"handoff\"",
                ] {
                    assert!(
                        rules.contains(required),
                        "{} {:?} rules must contain canonical handoff guidance: {required}",
                        editor.display_name(),
                        mode
                    );
                }
            }
        }
    }

    #[test]
    fn every_rules_mode_says_when_to_report_live_progress() {
        for editor in Editor::all() {
            for mode in [RulesMode::Bootstrap, RulesMode::Minimal, RulesMode::Full] {
                let rules = generate_rule_content(editor, None, None, mode);
                // The same moments the `progress` tool's description names.
                for required in [
                    "## Live Progress",
                    "People watch agents' work live in ContextStream",
                    "when you start work on a ticket, a plan step or any multi-step task",
                    "whenever your step or checklist changes",
                    "when you open a PR, a preview or a deploy",
                    "when you are blocked or need a person",
                    "when you finish",
                    "summary=\"what was done and what was not\"",
                    "keep it alive and end it with the session",
                    "only if the person set `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` (off by default)",
                    "Report as above either way",
                    "Give `percent` only when it is real",
                    "do not retry it",
                    // What a person answered or wrote to the run, and how an
                    // agent that waits on a person is woken.
                    "a `[PERSON ANSWER]` block, or a `[PERSON MESSAGE]` block",
                    "act on it within your task and permissions",
                    "delivery_id=\"...\", note=\"what I did\"",
                    "names an `await-answer` command",
                    "start that command in the background",
                    "exit 0",
                    "4 hours (exit 124)",
                    "another waiter already holds this run (exit 1)",
                ] {
                    assert!(
                        rules.contains(required),
                        "{} {:?} rules must say when to report progress: {required}",
                        editor.display_name(),
                        mode
                    );
                }
                assert_eq!(
                    rules.matches("## Live Progress").count(),
                    1,
                    "{} {:?}",
                    editor.display_name(),
                    mode
                );
            }
        }
        // One short block: it stays a small part of every rules file.
        assert!(
            PROGRESS_GUIDANCE.len() < 1_800,
            "{} bytes",
            PROGRESS_GUIDANCE.len()
        );
        // Claude Code is taught the tool under the name it is exposed by.
        let claude = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Bootstrap);
        assert!(claude.contains("`mcp__contextstream__progress(step=\"...\", plan=[...])`"));
        assert!(
            !claude.contains("`progress("),
            "Claude must never be taught an unexposed bare progress tool name"
        );
        assert!(claude.contains(
            "`mcp__contextstream__progress(action=\"reply\", delivery_id=\"...\", note=\"what I did\")`"
        ));
        let codex = generate_rule_content(&Editor::Codex, None, None, RulesMode::Bootstrap);
        assert!(codex.contains("`progress(step=\"...\", plan=[...])`"));
        assert!(codex
            .contains("`progress(action=\"reply\", delivery_id=\"...\", note=\"what I did\")`"));
        // The compact Antigravity plugin rules keep their budget: the block
        // is in the skill's full reference instead.
        assert!(!global_rules_content(&Editor::Antigravity).contains("## Live Progress"));
        assert!(antigravity_skill_files()
            .reference
            .contains("## Live Progress"));
    }

    #[test]
    fn claude_rules_use_the_exposed_prefixed_entity_tool() {
        let rules = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Bootstrap);
        assert!(rules.contains("mcp__contextstream__entity(kind=\"handoff\""));
        assert!(rules.contains("mcp__contextstream__capsule(action=\"create\""));
        assert!(
            !rules.contains("`entity(kind=\"handoff\""),
            "Claude must never be taught an unexposed bare entity tool name"
        );
    }

    #[test]
    fn the_incident_example_names_its_lifecycle_times() {
        // The API takes them on create and update; the example showed none.
        let rules = generate_rule_content(&Editor::Codex, None, None, RulesMode::Bootstrap);
        let line = rules
            .lines()
            .find(|line| line.contains("entity(kind=\"incident\", action=\"create\""))
            .expect("the incident example");
        for field in [
            "started_at",
            "detected_at",
            "mitigated_at",
            "resolved_at",
            "closed_at",
        ] {
            assert!(line.contains(field), "{field}: {line}");
        }
    }

    #[test]
    fn the_review_example_names_reviewers_as_objects() {
        // The example showed only reviewer_ids (user ids), so a team or a
        // person known by email had nowhere to go.
        let rules = generate_rule_content(&Editor::Codex, None, None, RulesMode::Bootstrap);
        let line = rules
            .lines()
            .find(|line| line.contains("entity(kind=\"review\", action=\"create\""))
            .expect("the review example");
        for said in [
            "\"reviewers\": [",
            "{\"entity_type\": \"team\", \"handle\": \"@example-org/platform\"}",
            "{\"email\": \"ada@example.com\"}",
            // Every review kind the API takes (its review KIND table), as the
            // entity tool's reference names them (ticket 574e8c81).
            "\"kind\": \"pr|code|design|security|architecture|product|other\"",
        ] {
            assert!(line.contains(said), "{said}: {line}");
        }
    }

    #[test]
    fn copilot_skill_carries_the_same_canonical_handoff_policy() {
        let skill = build_copilot_skill_content();
        assert!(skill.contains(HANDOFF_GUIDANCE.trim()));
        assert!(skill.contains("entity(kind=\"handoff\""));
        assert!(skill.contains("HANDOFF.md"));
    }

    #[test]
    fn test_indexing_transport_guidance_in_all_modes() {
        for (editor, mode) in [
            (&Editor::ClaudeCode, RulesMode::Bootstrap),
            (&Editor::Cursor, RulesMode::Bootstrap),
            (&Editor::Codex, RulesMode::Full),
            (&Editor::OpenCode, RulesMode::Full),
        ] {
            let rules = generate_rule_content(editor, None, None, mode);
            assert!(
                rules.contains("requires_sync_bridge"),
                "{} {:?} should contain truthful indexing-transport guidance",
                editor.display_name(),
                mode
            );
            assert!(
                !rules.contains("NEVER claim that transport mode"),
                "{} {:?} should not promise local-path ingest on remote transports",
                editor.display_name(),
                mode
            );
            assert!(
                rules.contains("hosted MCP") && rules.contains("sync bridge"),
                "{} {:?} should keep hosted MCP as the preferred transport",
                editor.display_name(),
                mode
            );
        }
    }

    #[test]
    fn test_bootstrap_mode_includes_plan_mode_guardrail() {
        let rules = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Bootstrap);
        assert!(rules.contains("Entering plan mode does NOT bypass search-first"));
        assert!(rules.contains("Explore, Task subagents"));
    }

    #[test]
    fn test_no_hooks_supplement_includes_two_phase_search_pattern() {
        let rules = generate_rule_content(&Editor::Codex, None, None, RulesMode::Full);
        assert!(rules.contains("Two-Phase Search Pattern (for precision)"));
        assert!(rules.contains("search(mode=\"refactor\", query=\"SymbolName\""));
        assert!(rules.contains("search(mode=\"exhaustive\", query=\"symbol_or_text\")"));
    }

    #[test]
    fn test_replace_contextstream_block_malformed_begin_without_end() {
        // BEGIN marker exists but END marker is missing (malformed)
        let existing = format!(
            "User content before\n{}\nOrphaned ContextStream content\nMore orphaned stuff",
            CONTEXTSTREAM_START
        );
        let error = replace_contextstream_block(&existing, "new block")
            .expect_err("an unclosed marker must fail closed");

        assert!(error.to_string().contains("no closing marker"));
    }

    #[test]
    fn malformed_rules_file_is_unchanged_by_install_and_uninstall() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("CLAUDE.md");
        let existing = format!(
            "{}\nPossibly user-authored content after a stray marker.\n",
            CONTEXTSTREAM_START
        );
        std::fs::write(&path, &existing).expect("seed malformed rules");

        let install_error =
            write_contextstream_block_to_path(&path, "new block", true).expect_err("install");
        assert!(install_error.to_string().contains("no closing marker"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        assert!(!safe_edit::backup_path(&path).unwrap().exists());

        let uninstall_error =
            remove_contextstream_from_path(&path).expect_err("uninstall must also fail closed");
        assert!(uninstall_error.to_string().contains("no closing marker"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        assert!(!safe_edit::backup_path(&path).unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn rules_uninstall_refuses_a_symlinked_recovery_backup() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("CLAUDE.md");
        let live = format!(
            "# User rules\n\n{}\n{} 0123456789abcdef -->\nmanaged\n{}\n",
            CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
        );
        std::fs::write(&path, &live).expect("seed live rules");
        let unrelated = temp.path().join("unrelated.md");
        std::fs::write(&unrelated, "# unrelated user file\n").expect("seed unrelated file");
        let backup = safe_edit::backup_path(&path).expect("backup path");
        symlink(&unrelated, &backup).expect("plant backup symlink");

        let error =
            remove_contextstream_from_path(&path).expect_err("backup symlink must fail closed");

        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), live);
        assert_eq!(
            std::fs::read_to_string(&unrelated).unwrap(),
            "# unrelated user file\n"
        );
    }

    #[test]
    fn test_replace_contextstream_block_idempotent() {
        // Running replace twice must preserve every byte. Generated blocks end
        // in a newline while the scanner leaves the prior block's following
        // newline outside its bounds; concatenating both used to grow one blank
        // line (and create a backup) on every refresh.
        let initial = "User rules\nSome custom content";
        let block = stamp_block_with_canonical_rules_hash(&format!(
            "\n{}\nContextStream rules\n{}\n",
            CONTEXTSTREAM_START, CONTEXTSTREAM_END
        ));

        let first = replace_contextstream_block(initial, &block).expect("first replacement");
        let second = replace_contextstream_block(&first, &block).expect("second replacement");

        assert_eq!(first, second, "replacing twice must be byte-idempotent");
        // Both runs must contain exactly one copy of the block and user content
        assert_eq!(
            second.matches(CONTEXTSTREAM_START).count(),
            1,
            "should contain exactly one BEGIN marker"
        );
        assert_eq!(
            second.matches(CONTEXTSTREAM_END).count(),
            1,
            "should contain exactly one END marker"
        );
        assert!(second.contains("User rules"));
        assert!(second.contains("Some custom content"));
    }

    #[test]
    fn test_cursor_supplement_only_for_cursor() {
        let cursor = generate_rule_content(&Editor::Cursor, None, None, RulesMode::Full);
        let claude = generate_rule_content(&Editor::ClaudeCode, None, None, RulesMode::Full);

        assert!(
            cursor.contains("Cursor-Specific Rules"),
            "Cursor should get the Cursor supplement"
        );
        assert!(
            !claude.contains("Cursor-Specific Rules"),
            "Claude Code should NOT get the Cursor supplement"
        );
    }

    #[test]
    fn test_agents_md_editors_write_project_rules_when_windsurf_is_configured() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        write_project_rules(
            &Editor::Windsurf,
            project,
            Some("ws-1"),
            Some("Personal"),
            Some("streamingmusic"),
        )
        .expect("write windsurf project rules");

        let agents_path = project.join("AGENTS.md");
        std::fs::write(
            &agents_path,
            format!(
                "{}\nStale codex rules\n{}\nUser notes",
                LEGACY_START, LEGACY_END
            ),
        )
        .expect("seed legacy agents");

        for editor in [
            Editor::Codex,
            Editor::OpenCode,
            Editor::MuseCode,
            Editor::CopilotCli,
        ] {
            write_project_rules(
                &editor,
                project,
                Some("ws-1"),
                Some("Personal"),
                Some("streamingmusic"),
            )
            .expect("write AGENTS.md rules alongside Windsurf");
        }

        let updated = std::fs::read_to_string(&agents_path).expect("read agents");
        assert!(content_has_owned_contextstream_rules(&updated));
        assert!(!updated.contains(LEGACY_START));
        assert!(!updated.contains(LEGACY_END));
        assert!(updated.contains("User notes"));
        assert!(
            project
                .join(".windsurf")
                .join("rules")
                .join("contextstream.md")
                .exists(),
            "Windsurf project rules remain intact"
        );
    }

    #[test]
    fn test_opencode_writes_agents_when_only_cursor_has_rules() {
        // Regression: previously the dedup skipped AGENTS.md whenever any of
        // [Windsurf, Cursor, ClaudeCode, Cline, KiloCode, RooCode] had rules.
        // Cursor reads its own `.cursor/rules/*.mdc`, not AGENTS.md, so OpenCode
        // must still receive its AGENTS.md when only Cursor is present.
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        let cursor_path = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc");
        std::fs::create_dir_all(cursor_path.parent().expect("cursor rules parent"))
            .expect("mkdirs");
        std::fs::write(
            &cursor_path,
            format!(
                "{}\nCursor content\n{}",
                CONTEXTSTREAM_START, CONTEXTSTREAM_END
            ),
        )
        .expect("write cursor rules");

        write_project_rules(&Editor::OpenCode, project, None, None, Some("project"))
            .expect("write");

        let agents = project.join("AGENTS.md");
        assert!(
            agents.exists(),
            "AGENTS.md must be written even when .cursorrules already exists"
        );
        let content = std::fs::read_to_string(&agents).expect("read agents");
        assert!(
            content.contains(CONTEXTSTREAM_START),
            "AGENTS.md should contain ContextStream rules"
        );
    }

    #[test]
    fn test_codex_writes_agents_when_only_claude_has_rules() {
        // Regression: ClaudeCode reads CLAUDE.md only, not AGENTS.md, so Codex
        // must still receive its AGENTS.md when only ClaudeCode is present.
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        let claude_path = project.join("CLAUDE.md");
        std::fs::write(
            &claude_path,
            format!(
                "{}\nClaude content\n{}",
                CONTEXTSTREAM_START, CONTEXTSTREAM_END
            ),
        )
        .expect("write claude rules");

        write_project_rules(&Editor::Codex, project, None, None, Some("project")).expect("write");

        let agents = project.join("AGENTS.md");
        assert!(
            agents.exists(),
            "AGENTS.md must be written even when CLAUDE.md already exists"
        );
        let content = std::fs::read_to_string(&agents).expect("read agents");
        assert!(
            content.contains(CONTEXTSTREAM_START),
            "AGENTS.md should contain ContextStream rules"
        );
    }

    #[test]
    fn all_selectable_editors_have_matching_project_rules_after_write() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        for editor in Editor::selectable() {
            if editor.rules_path(Some(project)).is_some() {
                write_project_rules(
                    &editor,
                    project,
                    Some("ws-1"),
                    Some("Personal"),
                    Some("streamingmusic"),
                )
                .unwrap_or_else(|e| panic!("write_project_rules failed for {editor:?}: {e:#}"));
            }
        }

        for editor in Editor::selectable() {
            if let Some(expected) = editor.rules_path(Some(project)) {
                let resolved = resolve_rules_file_path(&expected);
                let content = std::fs::read_to_string(&resolved).unwrap_or_else(|e| {
                    panic!(
                        "missing project rules for {editor:?} at {}: {e}",
                        resolved.display()
                    )
                });
                assert!(
                    content_has_owned_contextstream_rules(&content),
                    "expected owned ContextStream rules for {editor:?} at {}",
                    resolved.display()
                );
            }
        }
    }

    /// Ingest leaves a rules file with nothing but the managed block out of the
    /// index (so the agent's own instructions never outrank project code in
    /// search). This ties that to what `setup` really writes: every file it
    /// creates with a managed block, in a directory ingest does not prune, has
    /// to be one the detector recognizes.
    #[test]
    fn every_managed_rules_file_setup_creates_is_left_out_of_the_index() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        for editor in Editor::selectable() {
            if editor.rules_path(Some(project)).is_some() {
                write_project_rules(
                    &editor,
                    project,
                    Some("ws-1"),
                    Some("Personal"),
                    Some("streamingmusic"),
                )
                .unwrap_or_else(|e| panic!("write_project_rules failed for {editor:?}: {e:#}"));
            }
        }

        let mut checked = Vec::new();
        let mut unrecognized = Vec::new();
        let mut pending = vec![project.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if path.is_dir() {
                    // Ingest never descends into these, so nothing in them is indexed.
                    if !mcp_client::ContextStreamClient::should_skip_ingest_directory(&name) {
                        pending.push(path);
                    }
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                if !content.contains(CONTEXTSTREAM_START) {
                    continue;
                }
                if !mcp_types::rules_hash::is_managed_rules_file_name(&name)
                    || !mcp_types::rules_hash::is_managed_rules_only(&content)
                {
                    unrecognized.push(
                        path.strip_prefix(project)
                            .unwrap_or(&path)
                            .display()
                            .to_string(),
                    );
                }
                checked.push(name);
            }
        }
        unrecognized.sort();
        assert!(
            unrecognized.is_empty(),
            "setup writes a managed rules block into these files, but ingest would index \
             them as project code (add the file name to MANAGED_RULES_FILE_NAMES in \
             mcp-types rules_hash.rs): {unrecognized:?}"
        );
        checked.sort();
        assert!(
            checked.iter().any(|name| name == "CLAUDE.md")
                && checked.iter().any(|name| name == "AGENTS.md"),
            "the walk must reach the root rules files, saw {checked:?}"
        );
    }

    #[test]
    fn test_mode_for_editor_uses_tier_mapping() {
        assert_eq!(mode_for_editor(&Editor::ClaudeCode), RulesMode::Bootstrap);
        assert_eq!(mode_for_editor(&Editor::Cline), RulesMode::Bootstrap);
        assert_eq!(mode_for_editor(&Editor::KiloCode), RulesMode::Minimal);
        assert_eq!(mode_for_editor(&Editor::RooCode), RulesMode::Minimal);
        assert_eq!(mode_for_editor(&Editor::Copilot), RulesMode::Full);
        assert_eq!(mode_for_editor(&Editor::Codex), RulesMode::Full);
        assert_eq!(mode_for_editor(&Editor::OpenCode), RulesMode::Full);
        assert_eq!(mode_for_editor(&Editor::Aider), RulesMode::Full);
    }

    #[test]
    fn test_write_project_rules_updates_existing_cursor_legacy_rule_file() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let legacy = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.md");
        std::fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("mkdirs");
        std::fs::write(
            &legacy,
            format!(
                "{}\n# Workspace: Legacy\n# Workspace ID: legacy-id\n# ContextStream Rules\n**MANDATORY STARTUP:** legacy\n{}",
                CONTEXTSTREAM_START, CONTEXTSTREAM_END
            ),
        )
        .expect("write legacy file");

        write_project_rules(
            &Editor::Cursor,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write rules");

        let updated = std::fs::read_to_string(&legacy).expect("read legacy updated");
        assert!(!updated.contains("legacy"));
        assert!(updated.contains(mcp_types::HARNESS_TEACHING_VERSION));
    }

    #[test]
    fn test_write_project_rules_cursor_writes_mdc_with_frontmatter() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        write_project_rules(
            &Editor::Cursor,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write cursor rules");

        let mdc = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc");
        let content = std::fs::read_to_string(&mdc).expect("read cursor mdc");

        assert!(
            content.starts_with("---\n"),
            "mdc must start with YAML frontmatter"
        );
        assert!(
            content.contains("alwaysApply: true"),
            "mdc frontmatter must set alwaysApply: true"
        );
        assert!(content.contains(CONTEXTSTREAM_START));
        assert!(content.contains(mcp_types::HARNESS_TEACHING_VERSION));
        // Cursor uses raw (unprefixed) tool names, never the Claude prefix.
        assert!(!content.contains("mcp__contextstream__"));
    }

    #[test]
    fn test_write_project_rules_cursor_mdc_frontmatter_idempotent() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        for _ in 0..3 {
            write_project_rules(
                &Editor::Cursor,
                project,
                Some("ws"),
                Some("Workspace"),
                Some("proj"),
            )
            .expect("write cursor rules");
        }

        let mdc = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc");
        let content = std::fs::read_to_string(&mdc).expect("read cursor mdc");

        assert_eq!(
            content.matches("alwaysApply: true").count(),
            1,
            "frontmatter must not duplicate across refreshes"
        );
        assert_eq!(
            content.matches(CONTEXTSTREAM_START).count(),
            1,
            "exactly one ContextStream block after refreshes"
        );
    }

    #[test]
    fn cursor_mdc_preserves_custom_frontmatter_and_uninstalls_exactly() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let mdc = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc");
        std::fs::create_dir_all(mdc.parent().unwrap()).unwrap();
        let original = concat!(
            "---\n",
            "description: Team-owned rule\n",
            "alwaysApply: false\n",
            "globs: [\"src/**\"]\n",
            "---\n\n",
            "# User workflow\n",
            "Keep this text byte-for-byte.\n",
        );
        std::fs::write(&mdc, original).unwrap();

        write_project_rules(
            &Editor::Cursor,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("install cursor rules");

        let installed = std::fs::read_to_string(&mdc).unwrap();
        assert!(installed.starts_with(
            "---\ndescription: Team-owned rule\nalwaysApply: false\nglobs: [\"src/**\"]\n---\n\n"
        ));
        assert!(installed.contains("# User workflow\nKeep this text byte-for-byte.\n"));
        assert!(installed.contains(CONTEXTSTREAM_START));

        assert!(
            remove_contextstream_from_rules(&Editor::Cursor, Some(project))
                .expect("uninstall cursor rules")
        );
        assert_eq!(std::fs::read_to_string(&mdc).unwrap(), original);
        assert!(!safe_edit::backup_path(&mdc).unwrap().exists());
    }

    #[test]
    fn cursor_mdc_surgical_uninstall_preserves_post_install_user_edits() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let mdc = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc");
        std::fs::create_dir_all(mdc.parent().unwrap()).unwrap();
        let original =
            "---\ndescription: Team-owned rule\ncustom: yes\n---\n\n# Original user rule\n";
        std::fs::write(&mdc, original).unwrap();

        write_project_rules(
            &Editor::Cursor,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("install cursor rules");
        let mut edited = std::fs::read_to_string(&mdc).unwrap();
        edited.push_str("\n# Added after install\n");
        std::fs::write(&mdc, edited).unwrap();

        remove_contextstream_from_rules(&Editor::Cursor, Some(project))
            .expect("surgical uninstall");
        let cleaned = std::fs::read_to_string(&mdc).unwrap();
        assert!(cleaned.starts_with("---\ndescription: Team-owned rule\ncustom: yes\n---\n\n"));
        assert!(cleaned.contains("# Original user rule"));
        assert!(cleaned.contains("# Added after install"));
        assert!(!cleaned.contains(CONTEXTSTREAM_START));
        assert!(safe_edit::backup_path(&mdc).unwrap().exists());
    }

    #[test]
    fn generated_cursor_mdc_uninstalls_without_frontmatter_or_backup_debris() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let mdc = project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc");

        write_project_rules(
            &Editor::Cursor,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("install cursor rules");
        remove_contextstream_from_rules(&Editor::Cursor, Some(project))
            .expect("uninstall cursor rules");

        assert!(!mdc.exists());
        assert!(!safe_edit::backup_path(&mdc).unwrap().exists());
    }

    #[test]
    fn test_write_project_rules_cursor_strips_legacy_cursorrules_block() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        let cursorrules = project.join(".cursorrules");
        std::fs::write(
            &cursorrules,
            format!(
                "# My rules\n{}\n{} 0123456789abcdef -->\nstale block\n{}\n\nkeep this\n",
                CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
            ),
        )
        .expect("write .cursorrules");

        write_project_rules(
            &Editor::Cursor,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write cursor rules");

        // Primary `.mdc` is created.
        assert!(project
            .join(".cursor")
            .join("rules")
            .join("contextstream.mdc")
            .exists());

        // Legacy `.cursorrules` block is stripped, unmanaged content preserved,
        // and the file is never turned back into a managed rules target.
        let leftover = std::fs::read_to_string(&cursorrules).unwrap_or_default();
        assert!(!leftover.contains(CONTEXTSTREAM_START));
        assert!(!leftover.contains("stale block"));
        assert!(leftover.contains("keep this"));
    }

    #[test]
    fn test_write_project_rules_for_aider_writes_read_pointer_and_shared_rules() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        write_project_rules(
            &Editor::Aider,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write aider rules");

        let aider_path = project.join(".aider.conf.yml");
        let aider = std::fs::read_to_string(&aider_path).expect("read aider config");
        assert!(aider.contains("read:"));
        assert!(aider.contains(".contextstream/rules.md"));
        assert!(aider.contains(CONTEXTSTREAM_START));
        assert!(aider.contains(CONTEXTSTREAM_END));

        let shared = project.join(".contextstream").join("rules.md");
        let shared_content = std::fs::read_to_string(&shared).expect("read shared rules");
        assert!(shared_content.contains(CONTEXTSTREAM_START));
        assert!(shared_content.contains(mcp_types::HARNESS_TEACHING_VERSION));
        assert!(shared_content.contains("No Hooks Available"));
    }

    #[test]
    fn test_windsurf_rules_have_always_on_frontmatter_once() {
        let rules = generate_rule_content(
            &Editor::Windsurf,
            Some("test-id"),
            Some("Test"),
            RulesMode::Bootstrap,
        );
        assert!(rules.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER));
        assert_eq!(
            rules.matches(WINDSURF_ALWAYS_ON_FRONTMATTER).count(),
            1,
            "frontmatter should appear exactly once"
        );
    }

    fn windsurf_project_rules(project: &Path) -> PathBuf {
        project
            .join(".windsurf")
            .join("rules")
            .join("contextstream.md")
    }

    fn write_windsurf_project_rules(project: &Path) {
        write_project_rules(
            &Editor::Windsurf,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write windsurf project rules");
    }

    #[test]
    fn aider_files_setup_created_are_removed_with_their_backup_and_the_shared_rules() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let conf = project.join(".aider.conf.yml");
        let shared = project.join(".contextstream").join("rules.md");
        let write = || {
            write_project_rules(&Editor::Aider, project, Some("ws"), Some("W"), Some("p"))
                .expect("write aider rules");
        };

        write();
        // A refresh from an older version leaves a backup of the managed file.
        let older = std::fs::read_to_string(&conf).unwrap().replace(
            "contextstream-rules-hash: ",
            "contextstream-rules-hash: 0000",
        );
        std::fs::write(&conf, older).unwrap();
        write();
        assert!(safe_edit::backup_path(&conf).unwrap().exists());
        assert!(shared.is_file());

        assert!(remove_contextstream_from_rules(&Editor::Aider, Some(project)).expect("remove"));
        assert!(
            !conf.exists(),
            "the aider config remained: {:?}",
            std::fs::read_to_string(&conf)
        );
        assert!(!safe_edit::backup_path(&conf).unwrap().exists());
        assert!(!shared.exists(), "the shared rules file remained");
    }

    #[test]
    fn the_global_aider_config_and_its_backup_are_removed_on_uninstall() {
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        let conf = Editor::Aider
            .rules_path(None)
            .expect("global aider rules path");
        assert!(conf.starts_with(temp.path()), "{}", conf.display());
        write_editor_rules(&Editor::Aider).expect("write global rules");
        let older = std::fs::read_to_string(&conf).unwrap().replace(
            "contextstream-rules-hash: ",
            "contextstream-rules-hash: 0000",
        );
        std::fs::write(&conf, older).unwrap();
        write_editor_rules(&Editor::Aider).expect("refresh global rules");
        let backup = safe_edit::backup_path(&conf).unwrap();
        assert!(backup.exists(), "a refresh leaves a backup");

        remove_contextstream_from_rules(&Editor::Aider, None).expect("remove");
        let left = (
            conf.exists().then(|| std::fs::read_to_string(&conf).ok()),
            backup
                .exists()
                .then(|| std::fs::read_to_string(&backup).ok()),
        );
        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
        assert_eq!(left, (None, None), "global aider files remained");
    }

    #[test]
    fn uninstalling_a_config_setup_wrote_once_leaves_no_recovery_copy() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let conf = project.join(".aider.conf.yml");
        write_project_rules(&Editor::Aider, project, Some("ws"), Some("W"), Some("p"))
            .expect("write aider rules");
        assert!(!safe_edit::backup_path(&conf).unwrap().exists());

        remove_contextstream_from_rules(&Editor::Aider, Some(project)).expect("remove");
        assert!(!conf.exists());
        assert!(
            !safe_edit::backup_path(&conf).unwrap().exists(),
            "deleting a file ContextStream created must not leave a copy of it"
        );
    }

    #[test]
    fn rewriting_the_aider_config_does_not_stack_comment_prefixes() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let conf = project.join(".aider.conf.yml");
        let write = || {
            write_project_rules(&Editor::Aider, project, Some("ws"), Some("W"), Some("p"))
                .expect("write aider rules");
        };
        write();
        let first = std::fs::read_to_string(&conf).unwrap();
        for _ in 0..3 {
            write();
        }
        let after = std::fs::read_to_string(&conf).unwrap();
        assert_eq!(after, first, "a plain rewrite changes nothing");
        assert_eq!(after.matches("# <contextstream>").count(), 1, "{after}");
        assert!(!after.contains("# # "), "{after}");

        // A file the old behaviour already stacked is put right by a rewrite.
        let stacked = first.replacen("# <contextstream>", "# # # # <contextstream>", 1);
        assert_ne!(stacked, first);
        std::fs::write(&conf, stacked).unwrap();
        write();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), first);
    }

    #[test]
    fn uninstall_gives_a_persons_aider_config_back_as_it_was() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let conf = project.join(".aider.conf.yml");
        let write = || {
            write_project_rules(&Editor::Aider, project, Some("ws"), Some("W"), Some("p"))
                .expect("write aider rules");
        };

        // Their settings, then setup's block at the end.
        let original = "model: gpt-4o\nauto-commits: false\n";
        std::fs::write(&conf, original).unwrap();
        write();
        assert!(std::fs::read_to_string(&conf)
            .unwrap()
            .starts_with(original));
        remove_contextstream_from_rules(&Editor::Aider, Some(project)).expect("remove");
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), original);
        assert!(
            !safe_edit::backup_path(&conf).unwrap().exists(),
            "setup's copy of a file that is back as it was is not kept"
        );

        // Windows line endings: setup's separator is a bare newline after theirs.
        let crlf = "model: gpt-4o\r\n";
        std::fs::write(&conf, crlf).unwrap();
        write();
        remove_contextstream_from_rules(&Editor::Aider, Some(project)).expect("remove");
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), crlf);

        // A block they put between two of their own lines takes only its own lines.
        std::fs::remove_file(&conf).unwrap();
        let _ = std::fs::remove_file(safe_edit::backup_path(&conf).unwrap());
        write();
        let block = std::fs::read_to_string(&conf).unwrap();
        std::fs::write(
            &conf,
            format!("# my own notes about aider\n{block}\nmodel: claude-3-opus\n"),
        )
        .unwrap();
        remove_contextstream_from_rules(&Editor::Aider, Some(project)).expect("remove");
        assert_eq!(
            std::fs::read_to_string(&conf).unwrap(),
            "# my own notes about aider\nmodel: claude-3-opus\n"
        );
    }

    #[test]
    fn the_shared_rules_stay_while_another_editor_still_points_at_them() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        for editor in [Editor::Aider, Editor::GeminiCli] {
            write_project_rules(&editor, project, Some("ws"), Some("W"), Some("p"))
                .expect("write rules");
        }
        let shared = project.join(".contextstream").join("rules.md");
        remove_contextstream_from_rules(&Editor::Aider, Some(project)).expect("remove aider");
        assert!(shared.is_file(), "Gemini still reads it");
        remove_contextstream_from_rules(&Editor::GeminiCli, Some(project)).expect("remove gemini");
        assert!(!shared.exists());
    }

    #[test]
    fn a_config_with_only_comment_markers_left_counts_as_empty() {
        assert!(is_effectively_empty(""));
        assert!(is_effectively_empty("# \n#\n\n"));
        assert!(is_effectively_empty("# # "));
        assert!(!is_effectively_empty("# a comment\n"));
        assert!(!is_effectively_empty("model: gpt\n"));
    }

    #[test]
    fn rewriting_windsurf_rules_keeps_exactly_one_front_matter_block() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let path = windsurf_project_rules(project);

        write_windsurf_project_rules(project);
        let first = std::fs::read_to_string(&path).expect("read rules");
        assert!(first.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER));

        // Every managed rewrite (setup, update-rules, doctor --repair) goes
        // through the same writer; it used to add a copy per run.
        for _ in 0..3 {
            write_windsurf_project_rules(project);
        }
        let rewritten = std::fs::read_to_string(&path).expect("read rules");
        assert_eq!(rewritten, first, "a rewrite changes nothing");
        assert_eq!(rewritten.matches(WINDSURF_ALWAYS_ON_FRONTMATTER).count(), 1);
        assert_eq!(rewritten.matches(CONTEXTSTREAM_START).count(), 1);
        assert!(!has_duplicated_generated_frontmatter(&rewritten));
    }

    #[test]
    fn rewriting_global_style_windsurf_rules_keeps_one_front_matter_block() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("global_rules.md");
        let block = generate_rule_content(
            &Editor::Windsurf,
            Some("ws"),
            Some("Workspace"),
            RulesMode::Bootstrap,
        );

        for _ in 0..3 {
            write_contextstream_block_to_path(&path, &block, true).expect("write rules");
        }
        let content = std::fs::read_to_string(&path).expect("read rules");
        assert!(content.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER));
        assert_eq!(content.matches(WINDSURF_ALWAYS_ON_FRONTMATTER).count(), 1);
    }

    #[test]
    fn a_rewrite_collapses_front_matter_stacked_by_earlier_releases() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let path = windsurf_project_rules(project);
        write_windsurf_project_rules(project);
        let healthy = std::fs::read_to_string(&path).expect("read rules");

        let stacked = format!(
            "{}{}{}",
            WINDSURF_ALWAYS_ON_FRONTMATTER, WINDSURF_ALWAYS_ON_FRONTMATTER, healthy
        );
        assert!(has_duplicated_generated_frontmatter(&stacked));
        std::fs::write(&path, &stacked).expect("seed stacked rules");

        write_windsurf_project_rules(project);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read rules"),
            healthy,
            "the duplicates are gone and nothing else changed"
        );
        assert!(
            !path.with_extension("md.contextstream.bak").exists()
                && std::fs::read_dir(path.parent().unwrap())
                    .unwrap()
                    .flatten()
                    .all(|entry| !entry.file_name().to_string_lossy().ends_with(".bak")),
            "collapsing a file ContextStream owns leaves no backup behind"
        );
    }

    #[test]
    fn a_windsurf_rules_file_keeps_the_persons_own_front_matter_and_text() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let path = windsurf_project_rules(project);
        std::fs::create_dir_all(path.parent().unwrap()).expect("rules dir");

        // The person chose another trigger and wrote their own notes.
        std::fs::write(&path, "---\ntrigger: manual\n---\n\nMy own notes.\n").expect("seed rules");
        write_windsurf_project_rules(project);
        write_windsurf_project_rules(project);

        let content = std::fs::read_to_string(&path).expect("read rules");
        assert!(
            content.starts_with("---\ntrigger: manual\n---\n\n"),
            "{content}"
        );
        assert!(content.contains("My own notes."), "{content}");
        assert_eq!(content.matches("trigger: manual").count(), 1, "{content}");
        assert_eq!(
            content.matches("trigger: always_on").count(),
            0,
            "{content}"
        );
        assert_eq!(content.matches(CONTEXTSTREAM_START).count(), 1);
    }

    #[test]
    fn a_windsurf_rules_file_without_front_matter_gets_it_once_at_the_top() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let path = windsurf_project_rules(project);
        std::fs::create_dir_all(path.parent().unwrap()).expect("rules dir");
        std::fs::write(&path, "My own notes.\n").expect("seed rules");

        write_windsurf_project_rules(project);
        write_windsurf_project_rules(project);

        let content = std::fs::read_to_string(&path).expect("read rules");
        assert!(
            content.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER),
            "{content}"
        );
        assert!(content.contains("My own notes."));
        assert_eq!(content.matches(WINDSURF_ALWAYS_ON_FRONTMATTER).count(), 1);
        assert_eq!(content.matches(CONTEXTSTREAM_START).count(), 1);
    }

    #[test]
    fn removing_the_rules_also_removes_stacked_front_matter() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let path = windsurf_project_rules(project);
        write_windsurf_project_rules(project);
        let healthy = std::fs::read_to_string(&path).expect("read rules");
        std::fs::write(
            &path,
            format!("{}{}", WINDSURF_ALWAYS_ON_FRONTMATTER, healthy),
        )
        .expect("seed stacked rules");

        assert!(remove_contextstream_from_path(&path).expect("remove rules"));
        assert!(
            !path.exists(),
            "a file that held only generated front matter and the block is removed"
        );
    }

    #[test]
    fn test_write_project_rules_migrates_legacy_windsurfrules() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let legacy = project.join(".windsurfrules");
        std::fs::write(
            &legacy,
            format!(
                "{}\n{} 0123456789abcdef -->\nlegacy contextstream\n{}\ncustom user content",
                CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
            ),
        )
        .expect("write legacy windsurfrules");

        write_project_rules(
            &Editor::Windsurf,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write windsurf project rules");

        let new_rules = project
            .join(".windsurf")
            .join("rules")
            .join("contextstream.md");
        let new_content = std::fs::read_to_string(&new_rules).expect("read new windsurf rules");
        assert!(new_content.starts_with(WINDSURF_ALWAYS_ON_FRONTMATTER));
        assert!(new_content.contains(CONTEXTSTREAM_START));
        assert!(new_content.contains(CONTEXTSTREAM_END));

        let migrated_legacy = std::fs::read_to_string(&legacy).expect("read legacy after migrate");
        assert!(
            !migrated_legacy.contains(CONTEXTSTREAM_START),
            "legacy file should no longer contain managed ContextStream block"
        );
        assert!(
            !migrated_legacy.contains(CONTEXTSTREAM_END),
            "legacy file should no longer contain managed ContextStream block"
        );
        assert!(
            migrated_legacy.contains("custom user content"),
            "legacy file should preserve unrelated user content"
        );
    }

    #[test]
    fn test_write_project_rules_handles_directory_style_target_for_cline() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let cline_rules_dir = project.join(".clinerules");
        std::fs::create_dir_all(&cline_rules_dir).expect("create .clinerules directory");

        write_project_rules(
            &Editor::Cline,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write cline project rules");

        let managed = cline_rules_dir.join("contextstream.md");
        let content = std::fs::read_to_string(&managed).expect("read managed rule file");
        assert!(content.contains(CONTEXTSTREAM_START));
        assert!(content.contains(CONTEXTSTREAM_END));
    }

    #[test]
    fn test_write_project_rules_for_copilot_writes_skill_file() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();

        write_project_rules(
            &Editor::Copilot,
            project,
            Some("ws"),
            Some("Workspace"),
            Some("proj"),
        )
        .expect("write copilot rules");

        let instructions = project.join(".github").join("copilot-instructions.md");
        let instructions_content =
            std::fs::read_to_string(&instructions).expect("read copilot instructions");
        assert!(instructions_content.contains(CONTEXTSTREAM_START));
        assert!(instructions_content.contains(CONTEXTSTREAM_END));

        let skill = project
            .join(".github")
            .join("skills")
            .join("contextstream-workflow")
            .join("SKILL.md");
        let skill_content = std::fs::read_to_string(&skill).expect("read copilot skill file");
        assert!(skill_content.contains("name: contextstream-workflow"));
        assert!(skill_content.contains("Session Lifecycle"));
        assert!(skill_content
            .contains("check whether ContextStream already surfaced relevant skills, docs, lessons, or decisions"));
        assert!(skill_content
            .contains("Reuse the current `project_id` returned by `init` or `context`"));
        assert!(skill_content.contains("search(mode=\"auto\", query=\"...\")"));
        assert!(skill_content.contains(COPILOT_SKILL_HASH_MARKER_PREFIX));
        assert!(copilot_skill_hash_marker_is_valid(&skill_content));
        assert!(copilot_skill_is_owned(&skill_content));
    }

    fn replace_copilot_hash_marker(mut content: String, replacement: &str) -> String {
        let marker_start = content
            .find(COPILOT_SKILL_HASH_MARKER_PREFIX)
            .expect("current skill hash marker");
        let marker_end = content[marker_start..]
            .find(COPILOT_SKILL_HASH_MARKER_SUFFIX)
            .map(|offset| marker_start + offset + COPILOT_SKILL_HASH_MARKER_SUFFIX.len())
            .expect("current skill hash marker suffix");
        content.replace_range(marker_start..marker_end, replacement);
        content
    }

    fn v0_5_86_copilot_skill_content() -> String {
        replace_copilot_hash_marker(
            canonical_copilot_skill_content(),
            COPILOT_SKILL_LEGACY_MARKER,
        )
    }

    fn v0_5_85_copilot_skill_content() -> String {
        v0_5_86_copilot_skill_content().replace(
            "`entity(kind=\"handoff\", action=\"create\", body={\"title\":\"...\",\"summary\":\"...\",\"scope\":\"...\",\"next_steps\":[...]}, workspace_id=\"<current_workspace_id>\", project_id=\"<current_project_id>\")`",
            "`entity(kind=\"handoff\", action=\"create\", body={\"title\":\"...\",\"summary\":\"...\",\"scope\":\"...\",\"next_steps\":[...]})`",
        )
    }

    #[test]
    fn copilot_skill_self_verifying_marker_detects_user_edits() {
        let current = canonical_copilot_skill_content();
        assert!(copilot_skill_hash_marker_is_valid(&current));

        let crlf = current.replace('\n', "\r\n");
        assert!(copilot_skill_hash_marker_is_valid(&crlf));
        assert!(copilot_skill_is_owned(&crlf));

        let edited = current.replacen(
            "# ContextStream Workflow Skill",
            "# My Customized ContextStream Workflow",
            1,
        );
        assert!(!copilot_skill_hash_marker_is_valid(&edited));
        assert!(!copilot_skill_is_owned(&edited));
    }

    #[test]
    fn copilot_skill_previous_releases_are_recognized_and_upgraded() {
        let v0_5_85 = v0_5_85_copilot_skill_content();
        assert_eq!(
            sha256_hex(&[v0_5_85.as_bytes()]),
            "f394bb3bd849884ee4269acfed10c20f4f7ba8b1e4018104ad4c0451b53928f7"
        );
        assert!(copilot_skill_is_owned(&v0_5_85));

        let v0_5_86 = v0_5_86_copilot_skill_content();
        assert_eq!(
            sha256_hex(&[v0_5_86.as_bytes()]),
            "4571df4c51a7347e9617dc12b87810d6f87ce84fbfef36a3fd01f6d517b0d758"
        );
        assert!(copilot_skill_is_owned(&v0_5_86));

        let temp = tempdir().expect("tempdir");
        let skill = temp.path().join(COPILOT_SKILL_PATH);
        std::fs::create_dir_all(skill.parent().expect("skill parent")).expect("create skill dir");
        std::fs::write(&skill, v0_5_85).expect("seed v0.5.85 skill");

        write_project_rules(
            &Editor::Copilot,
            temp.path(),
            Some("workspace-id"),
            Some("Workspace"),
            Some("project"),
        )
        .expect("update Copilot rules with previous-release skill");

        assert_eq!(
            std::fs::read_to_string(&skill).expect("read upgraded skill"),
            canonical_copilot_skill_content()
        );
    }

    #[test]
    fn copilot_skill_marker_does_not_authorize_overwriting_user_edits() {
        let temp = tempdir().expect("tempdir");
        let skill = temp.path().join(COPILOT_SKILL_PATH);
        std::fs::create_dir_all(skill.parent().expect("skill parent")).expect("create skill dir");
        let user_content = format!(
            "---\nname: contextstream-workflow\n---\n\n{COPILOT_SKILL_LEGACY_MARKER}\n\nUser-authored workflow.\n"
        );
        std::fs::write(&skill, &user_content).expect("seed user skill");

        let error = write_copilot_skill_file(temp.path())
            .expect_err("a marker alone must not imply whole-file ownership");

        assert!(error
            .to_string()
            .contains("Refusing to overwrite user-owned"));
        assert_eq!(
            std::fs::read_to_string(&skill).expect("read preserved skill"),
            user_content
        );
        assert!(!safe_edit::backup_path(&skill).unwrap().exists());
    }

    #[test]
    fn copilot_skill_uninstall_deletes_only_exact_owned_content_without_backup() {
        let temp = tempdir().expect("tempdir");
        let skill = temp.path().join(COPILOT_SKILL_PATH);
        std::fs::create_dir_all(skill.parent().expect("skill parent")).expect("create skill dir");
        std::fs::write(&skill, canonical_copilot_skill_content()).expect("seed owned skill");

        assert!(
            remove_contextstream_from_rules(&Editor::Copilot, Some(temp.path()))
                .expect("uninstall owned skill")
        );
        assert!(!skill.exists());
        assert!(!safe_edit::backup_path(&skill).unwrap().exists());

        let modified = format!(
            "{}\nUser customization.\n",
            canonical_copilot_skill_content().trim_end()
        );
        std::fs::write(&skill, &modified).expect("seed modified skill");
        remove_contextstream_from_rules(&Editor::Copilot, Some(temp.path()))
            .expect("uninstall preserves modified skill");
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), modified);
    }

    #[test]
    fn copilot_skill_uninstall_validates_recovery_before_deleting_live_file() {
        let temp = tempdir().expect("tempdir");
        let skill = temp.path().join(COPILOT_SKILL_PATH);
        std::fs::create_dir_all(skill.parent().expect("skill parent")).expect("create skill dir");
        let owned = canonical_copilot_skill_content();
        std::fs::write(&skill, &owned).expect("seed owned skill");
        let backup = safe_edit::backup_path(&skill).expect("backup path");
        std::fs::write(&backup, "user or corrupt recovery content\n").expect("seed bad backup");

        let error = remove_contextstream_from_rules(&Editor::Copilot, Some(temp.path()))
            .expect_err("unrecognized recovery state must fail closed");

        assert!(error.to_string().contains("not a recognized"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), owned);
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "user or corrupt recovery content\n"
        );
    }

    #[test]
    fn test_infer_workspace_identity_prefers_existing_rule_headers() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        let global_rules = temp.path().join(".codex").join("AGENTS.md");
        std::fs::create_dir_all(global_rules.parent().expect("parent")).expect("mkdirs");
        std::fs::write(
            &global_rules,
            format!(
                "{}\n{} 0123456789abcdef -->\n# Workspace: Engineering\n# Workspace ID: 11111111-2222-4333-8444-555555555555\n{}\n",
                CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
            ),
        )
        .expect("write rules");

        let (workspace_id, workspace_name) =
            infer_workspace_identity_from_existing_rules(&[Editor::Codex], None, true, false);
        assert_eq!(
            workspace_id.as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );
        assert_eq!(workspace_name.as_deref(), Some("Engineering"));

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn inferred_workspace_identity_never_reads_an_unselected_editor() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        let claude_rules = temp.path().join(".claude").join("CLAUDE.md");
        let codex_rules = temp.path().join(".codex").join("AGENTS.md");
        for (path, name, id) in [
            (&claude_rules, "Wrong Claude workspace", "wrong-workspace"),
            (
                &codex_rules,
                "Selected Codex workspace",
                "selected-workspace",
            ),
        ] {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdirs");
            std::fs::write(
                path,
                format!(
                    "{}\n{} 0123456789abcdef -->\n# Workspace: {name}\n# Workspace ID: {id}\n{}\n",
                    CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
                ),
            )
            .expect("write rules");
        }

        let (workspace_id, workspace_name) =
            infer_workspace_identity_from_existing_rules(&[Editor::Codex], None, true, false);
        assert_eq!(workspace_id.as_deref(), Some("selected-workspace"));
        assert_eq!(workspace_name.as_deref(), Some("Selected Codex workspace"));

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn rewriting_global_rules_drops_a_stale_workspace_stamp_and_keeps_user_content() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        // A global block stamped with some other directory's workspace, the way
        // repeated setup/repair runs left it, with the user's own text around it.
        let global_rules = temp.path().join(".codex").join("AGENTS.md");
        std::fs::create_dir_all(global_rules.parent().expect("parent")).expect("mkdirs");
        std::fs::write(
            &global_rules,
            format!(
                "my own notes above\n\n{}\n{} 0123456789abcdef -->\n# Workspace: Stale Example Workspace\n# Workspace ID: 11111111-2222-4333-8444-555555555555\n# ContextStream Rules\nMANDATORY STARTUP:\n{}\n\nmy own notes below\n",
                CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
            ),
        )
        .expect("seed stale global rules");

        let result = write_editor_rules(&Editor::Codex);
        let rewritten = std::fs::read_to_string(&global_rules).unwrap_or_default();

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }

        result.expect("global rules rewrite");
        assert!(
            !rewritten.contains("Stale Example Workspace")
                && !rewritten.contains("11111111-2222-4333-8444-555555555555"),
            "stale workspace identity survived a global rewrite:\n{rewritten}"
        );
        // Global rules name no workspace at all: a placeholder here is what an
        // agent passes to init, which then fails with 404 Workspace 0000… .
        assert!(
            !rewritten.contains("# Workspace: ")
                && !rewritten.contains("# Workspace ID: ")
                && !rewritten.contains("# Project: ")
                && !rewritten.contains(DEFAULT_WORKSPACE_ID),
            "global rules must carry no workspace identity:\n{rewritten}"
        );
        assert!(rewritten.starts_with("my own notes above\n"), "{rewritten}");
        assert!(rewritten.contains("my own notes below"), "{rewritten}");
        assert_eq!(
            rewritten.matches(CONTEXTSTREAM_START).count(),
            1,
            "exactly one managed block expected:\n{rewritten}"
        );
    }

    #[test]
    fn test_remove_contextstream_from_directory_style_target() {
        let temp = tempdir().expect("tempdir");
        let project = temp.path();
        let cline_rules_dir = project.join(".clinerules");
        std::fs::create_dir_all(&cline_rules_dir).expect("create .clinerules directory");
        let managed = cline_rules_dir.join("contextstream.md");

        std::fs::write(
            &managed,
            format!(
                "{}\n{} 0123456789abcdef -->\nmanaged\n{}\nextra content",
                CONTEXTSTREAM_START, RULES_HASH_MARKER_PREFIX, CONTEXTSTREAM_END
            ),
        )
        .expect("write managed file");

        let removed =
            remove_contextstream_from_rules(&Editor::Cline, Some(project)).expect("remove block");
        assert!(removed, "expected ContextStream block removal to succeed");
        let cleaned = std::fs::read_to_string(&managed).expect("read cleaned file");
        assert!(!cleaned.contains(CONTEXTSTREAM_START));
        assert!(!cleaned.contains(CONTEXTSTREAM_END));
        assert!(cleaned.contains("extra content"));
    }
}

#[cfg(test)]
mod resume_rules_tests {
    use super::*;

    #[test]
    fn every_full_rules_file_tells_the_agent_how_to_resume() {
        let mut checked = 0;
        for editor in Editor::all().iter() {
            for content in [
                global_rules_content(editor),
                project_rules_content(editor, Some("ws"), Some("Workspace"), Some("proj")),
            ] {
                // Pointer files and short bootstrap rules do not carry this list.
                if !content.contains("\"list lessons\"") {
                    continue;
                }
                checked += 1;
                let id = editor.id();
                assert!(
                    content.contains(
                        "session(action=\"resume\", session_id=\"<the session_id init returned>\")"
                    ),
                    "{id}: no resume mapping"
                );
                assert!(
                    content.contains("session(action=\"resume_list\", session_id="),
                    "{id}: no resume_list mapping"
                );
                assert!(content.contains("resume_hint"), "{id}");
                // "Pick up where we left off" is a resume request, not a recall one.
                let recall_line = content
                    .lines()
                    .find(|line| line.contains("(ranked context) OR"))
                    .expect("the recall mapping");
                assert!(
                    !recall_line.contains("pick up where we left off"),
                    "{id}: {recall_line}"
                );
            }
        }
        assert!(checked >= 5, "only {checked} full rules files were checked");
    }
}

#[cfg(test)]
mod global_rules_identity_tests {
    use super::*;

    #[test]
    fn no_editors_global_rules_name_a_workspace_or_a_project() {
        let mut checked = 0;
        for editor in Editor::all().iter() {
            let content = global_rules_content(editor);
            if !content.contains(CONTEXTSTREAM_START) {
                continue; // pointer files carry no header
            }
            checked += 1;
            let id = editor.id();
            for needle in [
                "# Workspace: ",
                "# Workspace ID: ",
                "# Project: ",
                DEFAULT_WORKSPACE_ID,
            ] {
                assert!(
                    !content.contains(needle),
                    "{id}: global rules must not contain {needle:?}"
                );
            }
            assert!(content.contains(CONTEXTSTREAM_END), "{id}");
            // Dropping the header must leave the rules themselves intact. Aider's
            // global file only points at the shared rules file, checked below.
            if *editor != Editor::Aider {
                assert!(
                    content.contains("Initialize once")
                        && content.contains("workspace_id is mandatory"),
                    "{id}: teaching contract missing"
                );
            }
        }
        assert!(checked >= 5, "only {checked} editors were checked");
    }

    #[test]
    fn aiders_shared_rules_file_carries_no_workspace_identity_either() {
        let shared = without_workspace_identity_header(&shared_rules_content(None, None, None));
        assert!(!shared.contains("# Workspace"), "{shared}");
        assert!(!shared.contains("# Project: "), "{shared}");
        assert!(!shared.contains(DEFAULT_WORKSPACE_ID), "{shared}");
        assert!(shared.contains("workspace_id is mandatory"), "{shared}");
        assert!(global_rules_content(&Editor::Aider).contains("~/.contextstream/rules.md"));
    }

    #[test]
    fn project_rules_still_name_their_workspace() {
        let content = project_rules_content(
            &Editor::ClaudeCode,
            Some("11111111-2222-4333-8444-555555555555"),
            Some("Engineering"),
            Some("mcp-server"),
        );
        assert!(content.contains("# Workspace: Engineering"));
        assert!(content.contains("# Workspace ID: 11111111-2222-4333-8444-555555555555"));
        assert!(content.contains("# Project: mcp-server"));
    }

    #[test]
    fn only_the_header_lines_after_the_opening_tag_are_removed() {
        let content = format!(
            "---\nalwaysApply: true\n---\n{CONTEXTSTREAM_START}\n# Workspace: W\n# Project: mcp\n# Workspace ID: 0\n\n# ContextStream Rules\n# Project: this later line is rule text\nbody\n{CONTEXTSTREAM_END}\n"
        );
        let stripped = without_workspace_identity_header(&content);
        assert_eq!(
            stripped,
            format!(
                "---\nalwaysApply: true\n---\n{CONTEXTSTREAM_START}\n\n# ContextStream Rules\n# Project: this later line is rule text\nbody\n{CONTEXTSTREAM_END}\n"
            )
        );
    }

    #[test]
    fn content_without_a_header_or_an_opening_tag_is_unchanged() {
        let no_tag = "read ~/.contextstream/rules.md\n".to_string();
        assert_eq!(without_workspace_identity_header(&no_tag), no_tag);

        let no_header =
            format!("{CONTEXTSTREAM_START}\n\n# ContextStream Rules\n{CONTEXTSTREAM_END}\n");
        assert_eq!(without_workspace_identity_header(&no_header), no_header);
    }

    #[test]
    fn a_header_marker_comment_after_the_tag_survives() {
        let content = format!(
            "{CONTEXTSTREAM_START}\n{RULES_HASH_MARKER_PREFIX} 0123456789abcdef -->\n# Workspace: W\n# Project: mcp\n# Workspace ID: 0\n\n# ContextStream Rules\n{CONTEXTSTREAM_END}\n"
        );
        let stripped = without_workspace_identity_header(&content);
        assert!(stripped.contains(RULES_HASH_MARKER_PREFIX), "{stripped}");
        assert!(!stripped.contains("# Workspace"), "{stripped}");
    }

    #[test]
    fn antigravity_plugin_rules_fit_its_rules_budget_and_name_call_mcp_tool() {
        let rules = global_rules_content(&Editor::Antigravity);
        // Antigravity shares 20,000 tokens among all always-on and global
        // rules; stay a small part of that (about 2,000 tokens).
        assert!(rules.len() < 8_000, "{} bytes", rules.len());
        assert!(rules.starts_with(CONTEXTSTREAM_START));
        assert!(rules.trim_end().ends_with(CONTEXTSTREAM_END));
        assert!(rules.contains(HARNESS_TEACHING_VERSION));
        assert!(rules.contains(
            r#"call_mcp_tool(ServerName="contextstream", ToolName="search", Arguments={"mode": "auto", "query": "..."})"#
        ));
        assert!(rules.contains("`grep_search`, `find_by_name`"));
        assert!(!rules.contains("# Workspace"));
        assert!(!rules.contains("No Hooks Available"));
    }

    #[test]
    fn antigravity_skill_stays_within_the_size_antigravity_reads() {
        let files = antigravity_skill_files();
        // Antigravity loads only the first 24,000 bytes of a skill.
        assert!(files.skill.len() < 24_000, "{} bytes", files.skill.len());
        assert!(files.skill.contains("- Plans and Tasks"), "{}", files.skill);
        assert!(files.reference.contains("## Past Sessions Are Queryable"));
        assert!(!files.reference.contains(CONTEXTSTREAM_START));
        assert!(!files.reference.contains("# Workspace ID"));
    }

    fn with_temp_home<T>(run: impl FnOnce(&Path) -> T) -> T {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(temp.path())));
        match previous {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn configure_clients(home: &Path, clients: &[&str]) {
        let dir = home.join(".contextstream");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("installation.json"),
            serde_json::json!({
                "schema_version": 1,
                "installation_id": uuid::Uuid::new_v4().to_string(),
                "created_at": "2026-10-29T00:00:00Z",
                "configured_clients": clients,
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn antigravity_global_rules_install_the_plugin_and_retire_the_gemini_md_block() {
        with_temp_home(|home| {
            // An earlier release wrote Antigravity's rules into Gemini CLI's file,
            // next to the person's own.
            let gemini_md = home.join(".gemini").join("GEMINI.md");
            std::fs::create_dir_all(gemini_md.parent().unwrap()).unwrap();
            std::fs::write(&gemini_md, "My own Gemini notes.\n").unwrap();
            write_contextstream_block_to_path(
                &gemini_md,
                &global_rules_content(&Editor::GeminiCli),
                true,
            )
            .unwrap();
            configure_clients(home, &["antigravity"]);
            assert_eq!(
                retired_antigravity_gemini_md_rules(),
                Some(gemini_md.clone())
            );

            write_editor_rules(&Editor::Antigravity).expect("write Antigravity rules");
            let plugin = home.join(".gemini/config/plugins/contextstream");
            for file in [
                "plugin.json",
                "rules/AGENTS.md",
                "skills/contextstream/SKILL.md",
                "skills/contextstream/references/reference.md",
            ] {
                assert!(plugin.join(file).exists(), "{file} missing");
            }
            assert_eq!(
                std::fs::read_to_string(&gemini_md).unwrap(),
                "My own Gemini notes.\n"
            );
            assert_eq!(retired_antigravity_gemini_md_rules(), None);

            // A second run changes nothing.
            let before = std::fs::read_to_string(plugin.join("rules/AGENTS.md")).unwrap();
            write_editor_rules(&Editor::Antigravity).expect("rewrite");
            assert_eq!(
                std::fs::read_to_string(plugin.join("rules/AGENTS.md")).unwrap(),
                before
            );

            // Uninstall takes the plugin away.
            assert!(remove_contextstream_from_rules(&Editor::Antigravity, None).unwrap());
            assert!(!plugin.exists());
        });
    }

    #[test]
    fn gemini_md_rules_stay_while_gemini_cli_uses_them() {
        with_temp_home(|home| {
            let gemini_md = home.join(".gemini").join("GEMINI.md");
            write_editor_rules(&Editor::GeminiCli).expect("write Gemini CLI rules");
            configure_clients(home, &["antigravity", Editor::GeminiCli.id()]);
            let before = std::fs::read_to_string(&gemini_md).unwrap();
            assert!(content_has_owned_contextstream_rules(&before));

            write_editor_rules(&Editor::Antigravity).expect("write Antigravity rules");
            assert_eq!(std::fs::read_to_string(&gemini_md).unwrap(), before);
            assert_eq!(retired_antigravity_gemini_md_rules(), None);

            // An unreadable selection keeps them too.
            std::fs::write(home.join(".contextstream/installation.json"), "{not json").unwrap();
            assert_eq!(retired_antigravity_gemini_md_rules(), None);
        });
    }
}

#[cfg(test)]
mod project_rules_form_tests {
    use super::*;

    fn holding(editors: &'static [Editor]) -> impl Fn(&Editor) -> bool {
        move |editor| editors.contains(editor)
    }

    #[test]
    fn a_project_file_says_why_it_takes_its_form() {
        use ProjectRulesForm::{Full, Header};
        let claude = Editor::ClaudeCode;
        let codex = Editor::Codex;
        assert_eq!(
            project_rules_decision_for(&claude, &[claude], holding(&[Editor::ClaudeCode])),
            (Header, ProjectRulesReason::GlobalHoldsBlock)
        );
        assert_eq!(
            project_rules_decision_for(&claude, &[claude], holding(&[])),
            (Full, ProjectRulesReason::GlobalLacksBlock(claude))
        );
        assert_eq!(
            project_rules_decision_for(
                &codex,
                &[codex, Editor::OpenCode],
                holding(&[Editor::Codex, Editor::OpenCode])
            ),
            (Full, ProjectRulesReason::ProjectRulesOnly(Editor::OpenCode))
        );
        assert_eq!(
            ProjectRulesReason::ProjectRulesOnly(Editor::OpenCode).describe(&codex, Full),
            Some(format!(
                "`AGENTS.md` keeps the whole block: {} also reads it",
                Editor::OpenCode.display_name()
            ))
        );
        assert_eq!(
            ProjectRulesReason::AskedForFull.describe(&claude, Full),
            Some(
                "`CLAUDE.md` keeps the whole block (CONTEXTSTREAM_PROJECT_RULES=full)".to_string()
            )
        );
        // An editor whose project file always held the whole block says nothing new.
        assert_eq!(
            ProjectRulesReason::ProjectRulesOnly(Editor::OpenCode)
                .describe(&Editor::OpenCode, Full),
            None
        );
    }

    #[test]
    fn a_project_file_names_only_the_project_when_its_readers_load_the_global_block() {
        use ProjectRulesForm::{Full, Header};
        let claude = Editor::ClaudeCode;
        let codex = Editor::Codex;
        // Claude Code alone reads CLAUDE.md.
        assert_eq!(
            project_rules_form_for(&claude, &[claude], holding(&[Editor::ClaudeCode])),
            Header
        );
        assert_eq!(
            project_rules_form_for(&claude, &[], holding(&[Editor::ClaudeCode])),
            Header
        );
        assert_eq!(
            project_rules_form_for(&claude, &[claude], holding(&[])),
            Full
        );
        // Readers of other files don't count.
        assert_eq!(
            project_rules_form_for(
                &codex,
                &[claude, codex, Editor::GeminiCli],
                holding(&[Editor::Codex])
            ),
            Header
        );
        // AGENTS.md is shared: every reader has to hold the block globally,
        // and editors not known to load their global file keep the full one.
        assert_eq!(
            project_rules_form_for(
                &codex,
                &[codex, Editor::OpenCode],
                holding(&[Editor::Codex, Editor::OpenCode])
            ),
            Full
        );
        assert_eq!(
            project_rules_form_for(
                &codex,
                &[codex, Editor::MuseCode],
                holding(&[Editor::Codex])
            ),
            Full
        );
        assert_eq!(
            project_rules_form_for(
                &Editor::OpenCode,
                &[Editor::OpenCode],
                holding(&[Editor::OpenCode])
            ),
            Full
        );
        // Gemini CLI shares GEMINI.md with Antigravity.
        assert_eq!(
            project_rules_form_for(
                &Editor::GeminiCli,
                &[Editor::GeminiCli],
                holding(&[Editor::GeminiCli])
            ),
            Header
        );
        assert_eq!(
            project_rules_form_for(
                &Editor::GeminiCli,
                &[Editor::GeminiCli, Editor::Antigravity],
                holding(&[Editor::GeminiCli, Editor::Antigravity])
            ),
            Full
        );
        // An editor without project rules has nothing to shorten.
        assert_eq!(
            project_rules_form_for(&Editor::ClaudeDesktop, &[], holding(&[])),
            Full
        );
    }

    #[test]
    fn the_project_header_names_the_project_and_where_the_rules_are() {
        for editor in [Editor::ClaudeCode, Editor::Codex, Editor::GeminiCli] {
            let header = stamp_block_with_canonical_rules_hash(&project_rules_header_content(
                &editor,
                Some("550e8400-e29b-41d4-a716-446655440000"),
                Some("Example Team"),
                Some("app"),
            ));
            let full = project_rules_content(
                &editor,
                Some("550e8400-e29b-41d4-a716-446655440000"),
                Some("Example Team"),
                Some("app"),
            );
            assert!(content_has_owned_contextstream_rules(&header), "{header}");
            assert!(content_is_project_header(&header), "{header}");
            assert!(!content_is_project_header(&full));
            assert_eq!(
                parse_workspace_identity_from_rules_content(&header),
                (
                    Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
                    Some("Example Team".to_string())
                )
            );
            assert!(header.contains("# Project: app"), "{header}");
            assert!(header.contains(global_rules_display(&editor)), "{header}");
            assert!(
                header.len() * 20 < full.len(),
                "{} vs {}",
                header.len(),
                full.len()
            );
        }
        let claude = project_rules_header_content(&Editor::ClaudeCode, None, None, None);
        assert!(
            claude.contains("`mcp__contextstream__init(...)`"),
            "{claude}"
        );
    }
}

#[cfg(test)]
mod project_rules_form_machine_tests {
    use super::*;

    #[test]
    fn a_global_write_in_the_same_run_counts_only_where_the_editor_reads_it() {
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let saved: Vec<_> = ["HOME", "CLAUDE_CONFIG_DIR", ENV_PROJECT_RULES]
            .into_iter()
            .map(|name| (name, std::env::var_os(name)))
            .collect();
        std::env::set_var("HOME", temp.path());
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        std::env::remove_var(ENV_PROJECT_RULES);

        let claude = Editor::ClaudeCode;
        // Nothing on disk: a dry run's global write still counts.
        let fresh = (
            project_rules_form(&claude),
            project_rules_form_after(&claude, true),
        );
        // Claude Code reading another directory's CLAUDE.md does not see it.
        std::env::set_var("CLAUDE_CONFIG_DIR", temp.path().join("elsewhere"));
        let elsewhere = project_rules_form_after(&claude, true);
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        // Written for real, it counts without being told.
        write_editor_rules(&claude).expect("global rules");
        let written = project_rules_form(&claude);
        std::env::set_var(ENV_PROJECT_RULES, "full");
        let opted_out = project_rules_form(&claude);

        for (name, value) in saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        use ProjectRulesForm::{Full, Header};
        assert_eq!(fresh, (Full, Header));
        assert_eq!(elsewhere, Full);
        assert_eq!(written, Header);
        assert_eq!(opted_out, Full);
    }

    #[test]
    fn cursor_and_codex_supplements_include_remote_checks_run_guidance() {
        assert!(CURSOR_SUPPLEMENT.contains("contextstream-mcp run -- <command>"));
        assert!(AGENTS_MD_SUPPLEMENT.contains("contextstream-mcp run -- <command>"));
        assert!(GRAPH_QUALITY_GUIDANCE.contains("action=\"cross_project\""));
        assert!(GRAPH_QUALITY_GUIDANCE.contains("action=\"health_digest\""));
    }
}
