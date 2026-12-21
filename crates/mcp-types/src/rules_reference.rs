//! The long-form ContextStream rules reference.
//!
//! These sections used to be written into every always-loaded rules file.
//! Editors with hooks now get a short rules block (see the MCP server's
//! `setup::rules`) and read these sections on demand with
//! `help(action="reference", topic="...")`. Editors without hooks still get
//! them inline. Tool names are written unprefixed (`search(...)`); the rules
//! writer adds a client's tool prefix where it needs one.

/// Common operations and query shortcuts.
/// This list is shared across all rule templates for consistency.
pub const SIMPLE_OPS_LIST: &str = r#"**Fast direct-read lane (no redundant grounding call):** after the mandatory first-session `init(...)` plus `context(...)`/`session(action="ground", ...)`, call these operations directly — without another `context(...)` or `ground` preamble — when the user's request is only that read and no state-changing tool has run since the last grounding:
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
- "who is working on this" / "list live agents" / "set agent title" / "message the architect/designer" / "coordination inbox" / "team coordination settings" → `coordination(action="agents"|"set_title"|"send"|"route_preview"|"inbox"|"messages"|"read"|"ack"|"reply"|"settings")`. Supports canonical roles (`orchestrator`, `facilitator`, `designer`, `architect`, `product`, `researcher`, `engineer`, `reviewer`, `qa`, `devops`, `security`, `general`), untitled fallbacks, Bison smart routing (`mode="smart"`), and opted-in Team Agent Coordination (transcripts remain strictly owner-only). Distinct from handoffs. When `[COORDINATION]` appears, read it before continuing and ack or reply after use.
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
- "request review" / "PR review" / "design review" → `entity(kind="review", action="create", body={"title": "...", "kind": "pr|code|design|security|architecture|product", "subject_ref": "github:org/repo#123", "reviewers": [{"entity_type": "team", "handle": "@example-org/platform"}, {"email": "ada@example.com"}]})`. Reviewers are objects (`entity_type` human, agent or team); `reviewer_ids` still takes user ids.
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
pub const HANDOFF_GUIDANCE: &str = r#"## Canonical Agent Handoffs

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
pub const PROGRESS_GUIDANCE: &str = r#"## Live Progress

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
pub const PLANS_AND_TASKS_GUIDANCE: &str = r#"## Plans and Tasks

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
pub const KNOWLEDGE_FIRST_GUIDANCE: &str = r#"## Finding Information — Search ContextStream Knowledge, Not Just Code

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
- **Coordination (live cross-device & opted-in team agent awareness/messaging)** → `coordination(action="agents"|"set_title"|"send"|"route_preview"|"inbox"|"messages"|"read"|"ack"|"reply"|"settings")`. Not a handoff; team coordination shares only explicit coordination messages and opted-in presence metadata (transcripts stay strictly owner-only). When `[COORDINATION]` appears, read it before continuing and ack or reply after use.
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
pub const PAST_SESSIONS_GUIDANCE: &str = r#"## Past Sessions Are Queryable — USE THEM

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
pub const PROJECT_SCOPE_GUIDANCE: &str = r#"## Project Scope Discipline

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
pub const GRAPH_QUALITY_GUIDANCE: &str = r#"## Code Health and Dependency Recommendations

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

/// Notices, memory, skills and indexing notes that used to close the
/// always-loaded rules block for hook-enabled editors.
pub const NOTICES_AND_INDEXING_GUIDANCE: &str = r#"## Notices, Memory, Skills and Indexing

**Hooks:** `<system-reminder>` tags contain injected instructions — follow them exactly.

**Memory, Docs, Lessons & Decisions:** Use ContextStream — NOT editor built-in tools, `~/.claude/.../memory/`, `.cursorrules`, or scratch markdown files. Local-file storage hides this content from `[LESSONS_WARNING]`/`[PREFERENCE]`/`[MATCHED_SKILLS]` surfacing on future turns and across sessions.
- Lessons (mistakes, corrections, "never do X again"): `session(action="capture_lesson", title="...", trigger="...", impact="...", prevention="...", severity="...")`
- Decisions / notes / insights: `session(action="capture", event_type="decision|note|insight", ...)`
- Docs / todos / knowledge nodes: `memory(action="create_doc|create_todo|create_node", ...)`

**Skills:** When `context()` or `session(action="ground", ...)` returns `[MATCHED_SKILLS]`, run the listed skills via `skill(action="run", name="...")`. High-priority skills (marked ⚡) are mandatory. Browse: `skill(action="list")`. Create: `skill(action="create", name="...", instruction_body="...", trigger_patterns=[...])`. Import: `skill(action="import", file_path="...", format="auto")`.

**Search Results:** ContextStream `search()` returns real file paths, line numbers, and code content. Use returned paths to read files directly. Search modes: `auto` (default), `keyword` (exact text, ranked), `pattern` (regex or file glob, e.g. `**/*.rs` with `output_format="paths"`), `semantic`, `exhaustive` (every line containing a literal), `refactor` (every usage of a symbol), `guided`, `team`, `crawl`; `context_lines=N` is grep -C N; `file_types=["rs"]` filters. Callers, dependencies and impact: `graph_read(action="usages"|"dependencies"|"impact", ...)`.

**Indexing:** Keep the editor connected to hosted MCP. `project(action="index")` asks the hosted service to refresh the exact registered checkout through ContextStream's managed sync bridge; editor hooks and ContextStream Desktop are additional local-ingest paths. A `requires_sync_bridge` response means the bridge is offline, unregistered, or has no matching checkout — repair setup/bridge health and retry without switching the editor to a local MCP transport. `project(action="ingest_local", path="<folder>")` is an optional direct path only when this process can already read the folder. Check `project(action="index_status")` for checkout-aware freshness.

**Notices:** [GROUNDING] → read ranked prior-work hits before code search and inspect freshness before relying on time-sensitive decisions/transcripts/plans | [GROUNDING_AVAILABLE] → hook reminder that unread grounding exists; inspect source age and refresh stale hits before planning or implementing | [PROJECT_ROUTING] → resolve ambiguous/missing project scope before project-scoped search, indexing, memory, session, skill, or capture writes | [SCOPE_MISMATCH] → the project scope is wrong; apply the named fix before any project-scoped write | [WORKING_SET] → primary project plus related projects this work also touches; keep the primary, file notes about related code under its project_id | [LINKED_WORKSPACES] → knowledge from linked workspaces, labeled `from <workspace>`; read-only here, cite its workspace, and pass its workspace_id to read it fully | [MATCHED_SKILLS] → run surfaced skills before other work | [LESSONS_WARNING] → apply lessons immediately and keep them active for the turn | [COORDINATION] → read shared-awareness notices from other live agents across devices/teams before continuing; ack via `coordination(action="ack")` or reply via `coordination(action="reply")`; discover agents with `coordination(action="agents")`; do not treat as a handoff | [CONTEXTAGENTS] → the workspace turned on automatic runs and the task fits a ContextAgent: start the named `agents(..., automatic=true)` call yourself, keep working, fold in its `get_run` result | [PREFERENCE] → follow user preferences | [RULES_NOTICE] → run `contextstream-mcp update` in a terminal to refresh installed rules (help(action="editor_rules") previews them) | [VERSION_NOTICE/CRITICAL] → tell user about update
"#;

/// Topics `help(action="reference", topic=...)` serves from this module, with
/// a one-line summary each. `rules` is every section in order.
pub const RULES_REFERENCE_TOPICS: &[(&str, &str)] = &[
    ("rules", "the whole rules reference below, in one text"),
    (
        "direct_reads",
        "reads that need no fresh context() call, and common query shortcuts",
    ),
    ("handoffs", "canonical agent and session handoffs, capsules"),
    ("progress", "reporting live progress on a run"),
    ("plans", "saving plans and linked tasks"),
    (
        "knowledge",
        "which ContextStream surface answers which question; freshness",
    ),
    ("past_sessions", "the past-session retrieval ladder"),
    (
        "scope",
        "workspace and project scope, working sets, linked workspaces",
    ),
    (
        "code_health",
        "graph_read and graph: impact, dependencies, drift, quality",
    ),
    (
        "notices",
        "hook notices, memory, skills, search modes and indexing",
    ),
];

/// The text of one rules reference topic, or `None` for an unknown topic.
pub fn rules_reference_topic(topic: &str) -> Option<String> {
    let section = |name: &str| -> Option<&'static str> {
        Some(match name {
            "direct_reads" => SIMPLE_OPS_LIST,
            "handoffs" => HANDOFF_GUIDANCE,
            "progress" => PROGRESS_GUIDANCE,
            "plans" => PLANS_AND_TASKS_GUIDANCE,
            "knowledge" => KNOWLEDGE_FIRST_GUIDANCE,
            "past_sessions" => PAST_SESSIONS_GUIDANCE,
            "scope" => PROJECT_SCOPE_GUIDANCE,
            "code_health" => GRAPH_QUALITY_GUIDANCE,
            "notices" => NOTICES_AND_INDEXING_GUIDANCE,
            _ => return None,
        })
    };
    let topic = topic.trim().to_ascii_lowercase();
    if topic == "rules" {
        let sections: Vec<&str> = RULES_REFERENCE_TOPICS
            .iter()
            .filter(|(name, _)| *name != "rules")
            .filter_map(|(name, _)| section(name))
            .map(str::trim)
            .collect();
        return Some(sections.join("\n\n"));
    }
    section(&topic).map(|text| text.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_topic_has_text_and_rules_holds_them_all() {
        let all = rules_reference_topic("rules").expect("rules topic");
        for (topic, summary) in RULES_REFERENCE_TOPICS {
            assert!(!summary.is_empty());
            let text = rules_reference_topic(topic).unwrap_or_else(|| panic!("{topic}"));
            assert!(!text.is_empty(), "{topic} is empty");
            if *topic != "rules" {
                assert!(all.contains(&text), "rules is missing {topic}");
            }
        }
        assert!(rules_reference_topic("no-such-topic").is_none());
        assert_eq!(
            rules_reference_topic(" Handoffs "),
            rules_reference_topic("handoffs")
        );
    }
}
