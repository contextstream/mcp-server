//! MCP server lifecycle management.

use crate::agentic_telemetry::{AgenticTelemetry, AgenticTelemetryInput};
use anyhow::Result;
use mcp_client::{run_with_session_key, ContextStreamClient};
use mcp_session::SessionManager;
use mcp_tools::{domains, ToolRegistry};
use mcp_types::{
    config::ToolSurfaceProfile, decorate_stateless_cacheable_result, decorate_stateless_result,
    has_stateless_protocol_metadata, legacy_initialize_instructions, stateless_discovery_teaching,
    tool::ToolAnnotations, validate_stateless_jsonrpc_envelope, validate_stateless_method_params,
    validate_stateless_request, Config, HarnessId, McpCacheScope, McpProtocolError,
    ReadinessEvidenceSource, SessionKey, StatelessMcpConformance, MCP_PROTOCOL_2026_07_28,
    MCP_TOOLS_LIST_TTL_MS,
};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::BufReader;
use tracing::{debug, info};
use uuid::Uuid;

/// Build and register the full tool registry for the provided config.
pub fn build_registry(
    config: &Config,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new(config);
    registry.set_session_manager(session.clone());
    registry.set_caller_client(client.clone());
    if !config.is_http_transport {
        registry.set_activation_client(client.clone());
    }

    // Retain the legacy wire-compatibility layer as a public no-op. Current
    // hosted products are provided by the MongoDB-free acceleration layer.
    let atlas_layer = crate::atlas::build_atlas_layer();
    debug!(
        atlas_layer = %crate::atlas::layer_summary(&atlas_layer),
        "atlas product layer constructed"
    );
    registry.set_atlas_layer(atlas_layer.clone());

    let acceleration_layer = crate::acceleration::build_acceleration_layer();
    debug!(
        acceleration_layer = %crate::acceleration::layer_summary(&acceleration_layer),
        "acceleration layer constructed"
    );
    registry.set_acceleration_layer(acceleration_layer.clone());

    if registry.is_progressive_mode() {
        if let Err(e) = registry.load_bundle_state() {
            debug!("Failed to load bundle state: {}", e);
        } else {
            let bundles = registry.enabled_bundles();
            if !bundles.is_empty() {
                debug!("Loaded {} enabled bundles: {:?}", bundles.len(), bundles);
            }
        }
    }

    let index_keeper = Arc::new(domains::index_keeper::IndexKeeper::new(
        client.clone(),
        session.clone(),
        atlas_layer,
        acceleration_layer,
    ));

    domains::session::register_session_tools(
        &mut registry,
        client.clone(),
        session.clone(),
        index_keeper.clone(),
    );
    domains::flash::register_flash_tools(&mut registry, client.clone(), session.clone());
    domains::search::register_search_tools(
        &mut registry,
        client.clone(),
        session.clone(),
        index_keeper,
    );
    domains::answer::register_answer_tools(&mut registry, client.clone());
    domains::memory::register_memory_tools(&mut registry, client.clone(), session.clone());
    domains::graph::register_graph_tools(&mut registry, client.clone(), session.clone());
    domains::workspace::register_workspace_tools(&mut registry, client.clone());
    domains::project::register_project_tools(&mut registry, client.clone(), session.clone());
    domains::integrations::register_integration_tools(
        &mut registry,
        client.clone(),
        session.clone(),
    );
    domains::vcs::register_vcs_tools(&mut registry, client.clone(), session.clone());
    // Account connection tool (browser device login, credential status). In
    // full mode it lets a revoked or expired key be repaired from chat.
    // Stdio only: the hosted HTTP gateway keeps bearer auth and never
    // exposes local credential handling.
    if !config.is_http_transport {
        registry.register(
            crate::account_tool::ACCOUNT_TOOL_NAME,
            Arc::new(crate::account_tool::AccountTool::new(
                config,
                crate::account_tool::AccountToolMode::Full,
            )),
        );
    }
    domains::reminder::register_reminder_tools(&mut registry, client.clone());
    domains::coordination::register_coordination_tools(
        &mut registry,
        client.clone(),
        session.clone(),
    );
    // Live run progress: what an agent is doing now, for the people watching.
    // A local server keeps a reported run alive on a timer; the hosted
    // gateway runs none (the tool reads the transport from the client config).
    domains::progress::register_progress_tools(&mut registry, client.clone(), session.clone());
    // Saved questions: a thin client of the API's `/questions` routes, for
    // stdio and the hosted gateway alike. Registered on its surfaces, listed
    // per caller (only for a workspace with saved questions switched on) by
    // `with_slipstream_listing`.
    domains::questions::register_questions_tools(&mut registry, client.clone(), session.clone());
    domains::feed::register_feed_tools(&mut registry, client.clone(), session.clone());
    // Phase 1-3 taxonomy expansion: unified entity CRUD across tickets,
    // handoffs, backlog_views, incidents, releases, experiments, goals,
    // key_results, sprints, reviews, risks.
    domains::entity::register_entity_tools(&mut registry, client.clone(), session.clone());
    domains::media::register_media_tools(&mut registry, client.clone(), session.clone());
    domains::help::register_help_tools(&mut registry, client.clone());
    if config.capsule_enabled {
        domains::capsule::register_capsule_tools(&mut registry, client.clone(), session.clone());
    }
    // Agent Q&A is registered unconditionally and returns a clean unavailable
    // response when its hosted backend is not configured.
    domains::qa::register_qa_tools(&mut registry, client.clone(), session.clone());
    // Slipstream agents: registered everywhere, listed per caller (only for a
    // workspace with agents turned on) by `with_slipstream_listing`.
    domains::slipstream::register_slipstream_tools(&mut registry, client.clone(), session.clone());
    // ContextStudio making: registered everywhere, listed per caller (only for a
    // person Create offers one-prompt making to) by `with_slipstream_listing`.
    domains::studio::register_studio_tools(&mut registry, client.clone(), session.clone());
    // Agent Coach Kit: registered everywhere, visible only on the coach
    // surface (`/coach`, or CONTEXTSTREAM_TOOL_SURFACE_PROFILE=coach).
    domains::coach::register_coach_tools(&mut registry, client.clone());
    // Graph-driven verification (`verify` / `ms_verify`) reads local git status
    // and executes checks against the caller's checkout. Stdio only: the hosted
    // HTTP gateway cannot access the user's local filesystem.
    if !config.is_http_transport {
        domains::remote_checks::register_remote_checks_tools(
            &mut registry,
            Arc::new(client.clone()),
            session.clone(),
        );
    }
    domains::skill::register_skill_tools(&mut registry, client, session.clone());
    // Compatibility chart/job surfaces self-gate when no provider is available.
    domains::charts::register_charts_tools(&mut registry, session.clone());
    domains::atlas_jobs::register_atlas_job_tools(&mut registry, session);
    // Read-only twins of memory, workspace, project and session: registered
    // and listed wherever their tool is (#330).
    domains::read_only::register_read_only_twins(&mut registry);
    // Irreversible actions of memory, project and the other multi-action tools,
    // listed in one destructive tool so the others are not (#330).
    domains::destructive::register_delete_tool(&mut registry);

    registry
}

/// Resolve a single-cell Unicode glyph for a tool name by matching
/// the leading verb prefix. Falls back to ⌬ (benzene ring) for
/// anything that doesn't match — chosen as the ContextStream brand
/// mark because it reads as "structured data" and is visually
/// distinct from the generic ⚙ that opencode hard-codes for MCP
/// tools.
///
/// Emitted to MCP clients as `_meta.contextstream.icon` on both
/// `tools/list` entries and `tools/call` results. Opencode currently
/// ignores it, but VS Code, ContextStream desktop, and any future
/// client that respects MCP icon hints can pick it up directly.
pub(crate) fn contextstream_call_icon(name: &str) -> &'static str {
    // Verb → glyph table. Our tool names land in three shapes:
    //   1. Bare verb:           `search`, `index`, `capture` (rare)
    //   2. Verb-first:          `capture_plan`, `save_plan`
    //   3. Router-prefixed:     `memory_create_doc`, `session_capture_lesson`
    //
    // For (3) the verb is the SECOND underscore-separated token. We scan
    // the first two tokens so the resolver works for all three shapes
    // without listing every full prefix combination.
    const VERB_GLYPHS: &[(&str, &str)] = &[
        ("save", "⊕"),
        ("create", "⊕"),
        ("update", "↻"),
        ("delete", "⊖"),
        ("list", "☰"),
        ("get", "▸"),
        ("search", "⌕"),
        ("recall", "⟲"),
        ("restore", "⟲"),
        ("capture", "★"),
        ("complete", "✓"),
        ("ingest", "⇣"),
        ("import", "⇣"),
        ("export", "⇡"),
        ("index", "⊞"),
        ("run", "▶"),
        ("link", "⟷"),
        ("sync", "⟷"),
    ];
    let mut tokens = name.split('_');
    let first = tokens.next();
    let second = tokens.next();
    for (verb, glyph) in VERB_GLYPHS {
        if first == Some(*verb) || second == Some(*verb) {
            return glyph;
        }
    }
    "⌬"
}

/// Resolve the user-facing label for a tool/action pair.
///
/// `tools/call` injects the returned string as the JSON-RPC result's `title`
/// field so MCP clients (opencode, VS Code, anything reading the result
/// `title`) can render "Saving plan to ContextStream" instead of the bare tool
/// name. `tools/list` uses the same logic to populate
/// `_meta.contextstream.status.in_progress` (overall + per-action map).
pub(crate) fn contextstream_call_title(
    name: &str,
    tool_title: &str,
    read_only: bool,
    arguments: &serde_json::Value,
) -> String {
    let status = contextstream_status_metadata(name, tool_title, read_only);

    // Per-action precision when the schema exposes an `action` parameter.
    if let Some(action) = arguments.get("action").and_then(|v| v.as_str()) {
        if let Some(label) = status
            .get("actions")
            .and_then(|m| m.get(action))
            .and_then(|v| v.as_str())
        {
            return label.to_string();
        }
    }

    // Optional second-axis: `event_type` for session(action=capture)
    // and `entity(kind=ticket, action=create)` etc. Fall through to
    // the tool-level in_progress label when no override matches.
    status
        .get("in_progress")
        .and_then(|v| v.as_str())
        .unwrap_or(tool_title)
        .to_string()
}

fn contextstream_status_metadata(name: &str, title: &str, read_only: bool) -> serde_json::Value {
    let in_progress = match name {
        "init" => "Initializing ContextStream session".to_string(),
        "context" => "Loading ContextStream context".to_string(),
        "search" => "Searching ContextStream index".to_string(),
        "graph" | "graph_read" => "Analyzing ContextStream code graph".to_string(),
        "help" => "Looking up ContextStream help".to_string(),
        "capture_plan" => "Saving plan to ContextStream".to_string(),
        "session_capture_lesson" => "Saving lesson to ContextStream".to_string(),
        "session_remember" => "Saving memory to ContextStream".to_string(),
        "session_capture" => "Saving session note to ContextStream".to_string(),
        "memory" => "Saving in ContextStream memory".to_string(),
        "memory_create_doc" => "Saving doc to ContextStream".to_string(),
        "memory_update_doc" => "Updating doc in ContextStream".to_string(),
        "memory_delete_doc" => "Deleting doc in ContextStream".to_string(),
        "memory_create_task" => "Saving task to ContextStream".to_string(),
        "memory_update_task" => "Updating task in ContextStream".to_string(),
        "memory_create_todo" => "Saving todo to ContextStream".to_string(),
        "memory_complete_todo" => "Completing todo in ContextStream".to_string(),
        "memory_create_event" => "Saving event to ContextStream".to_string(),
        "session" => "Updating ContextStream session".to_string(),
        "entity" => "Updating ContextStream entity".to_string(),
        "reminder" => "Setting reminder in ContextStream".to_string(),
        "progress" => "Reporting progress to ContextStream".to_string(),
        "questions" => "Working on saved questions in ContextStream".to_string(),
        "integration" => "Updating ContextStream integration".to_string(),
        "vcs" => "Linking VCS with ContextStream".to_string(),
        "feed" => "Updating ContextStream feed".to_string(),
        "qa" => "Asking ContextStream Q&A".to_string(),
        "agents" | "slipstream" => "Asking a ContextStream agent".to_string(),
        "studio" => "Working in ContextStudio".to_string(),
        "project" => "Updating ContextStream project".to_string(),
        "workspace" => "Updating ContextStream workspace".to_string(),
        "capsule" => "Saving ContextStream capsule".to_string(),
        "instruct" => "Updating session instructions in ContextStream".to_string(),
        "skill" => "Running ContextStream skill".to_string(),
        "media" => "Saving media in ContextStream".to_string(),
        "chart" | "atlas_chart" => "Rendering ContextStream chart".to_string(),
        "async_job" | "atlas_job" => "Running ContextStream async job".to_string(),
        _ if read_only => format!("Calling ContextStream — {}", title),
        _ => format!("Saving with ContextStream — {}", title),
    };
    let completed = match name {
        "init" => "ContextStream session ready".to_string(),
        "context" => "ContextStream context loaded".to_string(),
        "search" => "ContextStream search complete".to_string(),
        "graph" | "graph_read" => "ContextStream graph analysis complete".to_string(),
        "help" => "ContextStream help complete".to_string(),
        "capture_plan" => "Plan saved to ContextStream".to_string(),
        "session_capture_lesson" => "Lesson saved to ContextStream".to_string(),
        "session_remember" => "Memory saved to ContextStream".to_string(),
        "session_capture" => "Session note saved to ContextStream".to_string(),
        "memory" => "Saved to ContextStream memory".to_string(),
        "memory_create_doc" => "Doc saved to ContextStream".to_string(),
        "memory_update_doc" => "Doc updated in ContextStream".to_string(),
        "memory_delete_doc" => "Doc deleted in ContextStream".to_string(),
        "memory_create_task" => "Task saved to ContextStream".to_string(),
        "memory_update_task" => "Task updated in ContextStream".to_string(),
        "memory_create_todo" => "Todo saved to ContextStream".to_string(),
        "memory_complete_todo" => "Todo completed in ContextStream".to_string(),
        "memory_create_event" => "Event saved to ContextStream".to_string(),
        "session" => "ContextStream session updated".to_string(),
        "entity" => "ContextStream entity updated".to_string(),
        "reminder" => "Reminder saved to ContextStream".to_string(),
        "progress" => "Progress reported to ContextStream".to_string(),
        "questions" => "ContextStream saved questions complete".to_string(),
        "integration" => "ContextStream integration updated".to_string(),
        "vcs" => "VCS linked with ContextStream".to_string(),
        "feed" => "ContextStream feed updated".to_string(),
        "qa" => "ContextStream Q&A complete".to_string(),
        "agents" | "slipstream" => "ContextStream agent answered".to_string(),
        "studio" => "ContextStudio answered".to_string(),
        "project" => "ContextStream project updated".to_string(),
        "workspace" => "ContextStream workspace updated".to_string(),
        "capsule" => "ContextStream capsule saved".to_string(),
        "instruct" => "Session instructions updated".to_string(),
        "skill" => "ContextStream skill complete".to_string(),
        "media" => "Media saved to ContextStream".to_string(),
        "chart" | "atlas_chart" => "ContextStream chart ready".to_string(),
        "async_job" | "atlas_job" => "ContextStream async job complete".to_string(),
        _ if read_only => format!("ContextStream — {} complete", title),
        _ => format!("ContextStream — {} saved", title),
    };
    let mut metadata = serde_json::json!({
        "in_progress": in_progress,
        "completed": completed,
    });

    if name == domains::studio::TOOL_NAME {
        metadata["actions"] = serde_json::json!({
            "plan": "Planning in ContextStudio",
            "make": "Making in ContextStudio",
            "status": "Checking a ContextStudio making",
            "result": "Reading what ContextStudio made",
            "revise": "Planning a revision in ContextStudio",
            "stop": "Stopping a ContextStudio making",
            "library": "Listing ContextStudio makings",
            "brand": "Reading the brand kit",
            "products": "Listing connected products",
            "voices": "Listing ContextStudio voices"
        });
    } else if domains::slipstream::is_tool_name(name) {
        metadata["actions"] = serde_json::json!({
            "find": "Listing ContextStream agents",
            "run": "Running a ContextStream agent",
            "get_run": "Reading an agent run",
            "list_runs": "Listing agent runs",
            "cancel_run": "Cancelling an agent run",
            "settings": "Reading which ContextAgents are on",
            "choose": "Choosing ContextAgents",
            "enable": "Turning ContextAgents on",
            "disable": "Turning ContextAgents off"
        });
    } else if name == "session" {
        metadata["actions"] = serde_json::json!({
            "capture": "Saving session note to ContextStream",
            "capture_lesson": "Saving lesson to ContextStream",
            "remember": "Saving memory to ContextStream",
            "capture_plan": "Saving plan to ContextStream",
            "update_plan": "Updating plan in ContextStream",
            "suggested_rule_action": "Updating suggested rule in ContextStream",
            "recall": "Recalling ContextStream session",
            "ground": "Grounding from ContextStream",
            "get_lessons": "Loading ContextStream lessons",
            "get_plan": "Loading plan from ContextStream",
            "list_plans": "Listing ContextStream plans",
            "start_loop": "Starting plan loop in ContextStream",
            "loop_status": "Loading plan loop from ContextStream",
            "advance_loop": "Advancing plan loop in ContextStream",
            "resolve_gate": "Resolving plan loop gate in ContextStream",
            "abort_loop": "Aborting plan loop in ContextStream",
            "resume_loop": "Resuming plan loop in ContextStream",
            "list_loops": "Listing ContextStream plan loops",
            "attach_ticket": "Attaching ticket to plan loop in ContextStream",
            "detach_ticket": "Detaching ticket from plan loop in ContextStream",
            "loop_tickets": "Listing plan loop tickets in ContextStream",
            "summary": "Loading ContextStream session summary",
            "compress": "Compressing ContextStream session",
            "delta": "Loading ContextStream session delta",
            "smart_search": "Searching ContextStream memory",
            "decision_trace": "Tracing ContextStream decision",
            "restore_context": "Restoring ContextStream context",
            "resume_list": "Listing recent sessions",
            "resume": "Loading resume card",
            "list_suggested_rules": "Listing suggested ContextStream rules",
            "suggested_rules_stats": "Loading ContextStream rule stats",
            "list_coached_rules": "Listing ContextStream coaching rules",
            "add_coached_rule": "Saving coaching rule to ContextStream",
            "user_context": "Loading ContextStream user context",
            "remember_user": "Saving user context to ContextStream"
        });
    } else if name == domains::progress::TOOL_NAME {
        metadata["actions"] = serde_json::json!({
            "report": "Reporting progress to ContextStream",
            "get": "Loading a run from ContextStream",
            "list": "Listing ContextStream runs"
        });
    } else if name == domains::questions::TOOL_NAME {
        metadata["actions"] = serde_json::json!({
            "list": "Listing saved questions",
            "templates": "Listing starter questions",
            "tables": "Listing decision tables",
            "get": "Loading a saved question",
            "create": "Saving a question to ContextStream",
            "version": "Saving a new version of a question",
            "label": "Saving labeled rows for a question",
            "sample": "Picking rows to label",
            "try": "Trying a question on labeled rows",
            "activate": "Letting a question answer on its own",
            "describe": "Reading a list's columns",
            "run": "Asking a question about a list",
            "status": "Checking a run of a question",
            "results": "Reading a run's answers",
            "export": "Exporting a run's answers as CSV",
            "answer": "Answering one row",
            "cancel": "Cancelling a run of a question",
            "resume": "Resuming a run of a question",
            "write_back": "Writing answers back where the list lives",
            "watch": "Reading the nightly watch of saved questions",
            "checks": "Listing a question's checks",
            "take_check": "Taking a check of a question",
            "suggestions": "Reading what to decide next",
            "rank": "Ranking the options for a decision",
            "ranking": "Reading a ranking",
            "rankings": "Listing rankings",
            "choose": "Choosing from a ranking",
            "share": "Sharing a ranking with the project"
        });
    } else if name == "memory" {
        metadata["actions"] = serde_json::json!({
            "create_node": "Saving memory node to ContextStream",
            "update_node": "Updating memory node in ContextStream",
            "delete_node": "Deleting memory node in ContextStream",
            "supersede_node": "Updating memory node in ContextStream",
            "create_event": "Saving event to ContextStream",
            "update_event": "Updating event in ContextStream",
            "delete_event": "Deleting event in ContextStream",
            "distill_event": "Distilling event in ContextStream",
            "import_batch": "Importing batch to ContextStream",
            "create_task": "Saving task to ContextStream",
            "update_task": "Updating task in ContextStream",
            "delete_task": "Deleting task in ContextStream",
            "reorder_tasks": "Updating task order in ContextStream",
            "create_todo": "Saving todo to ContextStream",
            "update_todo": "Updating todo in ContextStream",
            "delete_todo": "Deleting todo in ContextStream",
            "complete_todo": "Completing todo in ContextStream",
            "create_diagram": "Saving diagram to ContextStream",
            "update_diagram": "Updating diagram in ContextStream",
            "delete_diagram": "Deleting diagram in ContextStream",
            "create_doc": "Saving doc to ContextStream",
            "update_doc": "Updating doc in ContextStream",
            "delete_doc": "Deleting doc in ContextStream",
            "create_roadmap": "Saving roadmap to ContextStream",
            "delete_transcript": "Deleting transcript in ContextStream",
            "search": "Searching ContextStream memory",
            "decisions": "Loading ContextStream decisions",
            "timeline": "Loading ContextStream timeline",
            "summary": "Loading ContextStream summary",
            "list_nodes": "Listing ContextStream memory nodes",
            "list_events": "Listing ContextStream events",
            "list_tasks": "Listing ContextStream tasks",
            "list_todos": "Listing ContextStream todos",
            "list_docs": "Listing ContextStream docs",
            "list_diagrams": "Listing ContextStream diagrams",
            "list_transcripts": "Listing ContextStream transcripts",
            "get_node": "Loading ContextStream memory node",
            "get_event": "Loading ContextStream event",
            "get_task": "Loading ContextStream task",
            "get_todo": "Loading ContextStream todo",
            "get_doc": "Loading ContextStream doc",
            "get_diagram": "Loading ContextStream diagram",
            "get_transcript": "Loading ContextStream transcript",
            "search_transcripts": "Searching ContextStream transcripts",
            "search_archive": "Searching ContextStream archive",
            "team_tasks": "Listing team tasks in ContextStream",
            "team_todos": "Listing team todos in ContextStream",
            "team_diagrams": "Listing team diagrams in ContextStream",
            "team_docs": "Listing team docs in ContextStream"
        });
    } else if name == "entity" {
        metadata["actions"] = serde_json::json!({
            "create": "Saving entity to ContextStream",
            "update": "Updating entity in ContextStream",
            "delete": "Deleting entity in ContextStream",
            "list": "Listing ContextStream entities",
            "get": "Loading ContextStream entity"
        });
    } else if name == "skill" {
        metadata["actions"] = serde_json::json!({
            "create": "Saving skill to ContextStream",
            "update": "Updating skill in ContextStream",
            "delete": "Deleting skill in ContextStream",
            "list": "Listing ContextStream skills",
            "get": "Loading ContextStream skill",
            "run": "Running ContextStream skill",
            "import": "Importing skills into ContextStream"
        });
    } else if name == "media" {
        metadata["actions"] = serde_json::json!({
            "index": "Indexing media in ContextStream",
            "upload_url": "Preparing ContextStream media upload URL",
            "complete_upload": "Completing ContextStream media upload",
            "update": "Updating media in ContextStream",
            "delete": "Deleting media in ContextStream",
            "list": "Listing ContextStream media",
            "search": "Searching ContextStream media",
            "status": "Checking ContextStream media status",
            "get_clip": "Extracting clip from ContextStream media"
        });
    } else if name == "reminder" {
        metadata["actions"] = serde_json::json!({
            "create": "Setting reminder in ContextStream",
            "update": "Updating reminder in ContextStream",
            "delete": "Deleting reminder in ContextStream",
            "list": "Listing ContextStream reminders",
            "active": "Loading active ContextStream reminders"
        });
    } else if name == "project" {
        metadata["actions"] = serde_json::json!({
            "create": "Creating ContextStream project",
            "update": "Updating ContextStream project",
            "delete": "Deleting ContextStream project",
            "list": "Listing ContextStream projects",
            "get": "Loading ContextStream project",
            "index": "Indexing ContextStream project",
            "ingest_local": "Ingesting local files into ContextStream",
            "index_status": "Checking ContextStream index status"
        });
    } else if name == "workspace" {
        metadata["actions"] = serde_json::json!({
            "create": "Creating ContextStream workspace",
            "update": "Updating ContextStream workspace",
            "list": "Listing ContextStream workspaces",
            "get": "Loading ContextStream workspace"
        });
    } else if name == "capsule" {
        metadata["actions"] = serde_json::json!({
            "create": "Saving ContextStream capsule",
            "update": "Updating ContextStream capsule",
            "delete": "Deleting ContextStream capsule",
            "list": "Listing ContextStream capsules",
            "get": "Loading ContextStream capsule",
            "export": "Exporting ContextStream capsule",
            "import": "Importing ContextStream capsule"
        });
    } else if name == "integration" {
        metadata["actions"] = serde_json::json!({
            "create": "Saving ContextStream integration",
            "update": "Updating ContextStream integration",
            "delete": "Deleting ContextStream integration",
            "list": "Listing ContextStream integrations",
            "get": "Loading ContextStream integration",
            "test": "Testing ContextStream integration"
        });
    } else if name == "vcs" {
        metadata["actions"] = serde_json::json!({
            "link": "Linking VCS with ContextStream",
            "unlink": "Unlinking VCS from ContextStream",
            "list": "Listing ContextStream VCS links",
            "get": "Loading ContextStream VCS link",
            "search": "Searching VCS in ContextStream",
            "sync": "Syncing VCS with ContextStream"
        });
    } else if name == "feed" {
        metadata["actions"] = serde_json::json!({
            "list": "Listing ContextStream feeds",
            "ensure": "Preparing ContextStream feed",
            "get": "Loading ContextStream feed",
            "update": "Updating ContextStream feed",
            "archive": "Archiving ContextStream feed",
            "items": "Reading ContextStream feed",
            "post": "Posting to ContextStream feed",
            "follow": "Following ContextStream feed",
            "unfollow": "Unfollowing ContextStream feed",
            "read": "Marking ContextStream feed read",
            "share": "Sharing ContextStream feed",
            "unshare": "Revoking ContextStream feed share",
            "feedback": "Rating ContextStream feed item",
            "curate": "Curating ContextStream feed",
            "runs": "Listing ContextStream feed runs",
            "sources": "Updating ContextStream feed sources",
            "ground": "Grounding from ContextStream feeds"
        });
    } else if name == "instruct" {
        metadata["actions"] = serde_json::json!({
            "bootstrap": "Bootstrapping ContextStream session",
            "push": "Pushing instructions to ContextStream",
            "ack": "Acknowledging ContextStream instructions",
            "clear": "Clearing ContextStream instructions",
            "get": "Loading ContextStream instructions",
            "stats": "Loading ContextStream instruction stats",
            "checkpoint": "Checkpointing ContextStream instructions",
            "verify": "Verifying ContextStream instructions"
        });
    }

    metadata
}

/// Version of the ContextStream-owned metadata nested under a tool's `_meta`.
///
/// MCP clients must ignore unknown namespaced metadata, so this can evolve
/// independently while the standard `name`/`description`/`inputSchema`
/// compatibility contract remains stable.
pub(crate) const TOOL_DISCOVERY_METADATA_VERSION: u64 = 1;

fn contextstream_tool_annotations(title: &str, annotations: &ToolAnnotations) -> serde_json::Value {
    serde_json::json!({
        "title": title,
        "readOnlyHint": annotations.read_only,
        "destructiveHint": annotations.destructive,
        "idempotentHint": annotations.idempotent,
        "openWorldHint": annotations.open_world,
    })
}

fn contextstream_tool_extension(
    name: &str,
    title: &str,
    annotations: &ToolAnnotations,
) -> serde_json::Value {
    serde_json::json!({
        "metadataVersion": TOOL_DISCOVERY_METADATA_VERSION,
        "icon": contextstream_call_icon(name),
        "status": contextstream_status_metadata(name, title, annotations.read_only),
        "safety": {
            "requiresConfirmation": annotations.requires_confirmation,
            "longRunning": annotations.long_running,
        }
    })
}

/// The tools every session calls: `init` and `context` to start, `search`
/// for the first look at the code, and the small tool that records a decision
/// or note. Claude Code defers an MCP server's tools behind its ToolSearch
/// tool and loads a schema only when asked; a tool that carries
/// `"anthropic/alwaysLoad": true` in its `_meta` is loaded from the start
/// instead (Claude Code's MCP documentation, "Mark a tool to load upfront").
/// Without it every session spent its first model call on a ToolSearch for
/// the first three, and one near its end, at its largest context, to load the
/// 8,000-token `session` schema for a single capture. Other clients ignore
/// the key.
pub(crate) const ALWAYS_LOADED_TOOLS: [&str; 4] = ["init", "context", "search", "session_capture"];

/// The `_meta` key Claude Code reads to load a tool's schema from the start.
pub(crate) const ALWAYS_LOAD_META_KEY: &str = "anthropic/alwaysLoad";

pub(crate) fn contextstream_tool_list_entry(tool: &mcp_tools::RegisteredTool) -> serde_json::Value {
    let meta = &tool.metadata;
    let mut input_schema = domains::read_only::listed_schema(&meta.name, tool.input_schema.clone());
    // The schema's own description repeats the tool's: said once.
    if !meta.description.is_empty() {
        if let Some(schema) = input_schema.as_object_mut() {
            schema.remove("description");
        }
    }
    let mut entry = serde_json::json!({
        "name": meta.name,
        "title": meta.title,
        "description": meta.description,
        "category": meta.category.as_str(),
        "inputSchema": input_schema,
        "annotations": contextstream_tool_annotations(&meta.title, &meta.annotations),
        "_meta": {
            "contextstream": contextstream_tool_extension(
                &meta.name,
                &meta.title,
                &meta.annotations
            )
        }
    });
    if ALWAYS_LOADED_TOOLS.contains(&meta.name.as_str()) {
        entry["_meta"][ALWAYS_LOAD_META_KEY] = serde_json::Value::Bool(true);
    }
    // Coach tools also declare their OAuth scopes and, for ChatGPT, the
    // component that renders them and the file input they take.
    if let Some((schemes, extra)) = domains::coach::descriptor_extras(&meta.name) {
        entry["securitySchemes"] = schemes;
        if let (Some(serde_json::Value::Object(target)), serde_json::Value::Object(extra)) =
            (entry.get_mut("_meta"), extra)
        {
            target.extend(extra);
        }
    }
    entry
}

fn contextstream_meta_tool_entry(
    name: &str,
    title: &str,
    description: &str,
    input_schema: serde_json::Value,
    annotations: ToolAnnotations,
) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "title": title,
        "description": description,
        "category": "router",
        "inputSchema": mcp_tools::portable_schema::portable_input_schema(&input_schema),
        "annotations": contextstream_tool_annotations(title, &annotations),
        "_meta": {
            "contextstream": contextstream_tool_extension(name, title, &annotations)
        }
    })
}

fn operations_meta_tool() -> serde_json::Value {
    contextstream_meta_tool_entry(
        "operations",
        "List Operations",
        "List available operations. Use execute_operation to run them.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "category": { "type": "string", "description": "Filter by category" },
                "format": { "type": "string", "description": "Output format: grouped, minimal, full" }
            }
        }),
        ToolAnnotations::read_only().closed_world(),
    )
}

pub(crate) fn tool_search_meta_tool() -> serde_json::Value {
    contextstream_meta_tool_entry(
        "tool_search",
        "Search Tools",
        "Search available tools and hidden operations, then call direct tools or use execute_operation for deferred capabilities.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "What capability or task you need" },
                "category": { "type": "string", "description": "Optional category filter" },
                "limit": { "type": "integer", "description": "Maximum results (default 8)" }
            },
            "required": ["query"]
        }),
        ToolAnnotations::read_only().closed_world(),
    )
}

pub(crate) fn execute_operation_meta_tool() -> serde_json::Value {
    contextstream_meta_tool_entry(
        "execute_operation",
        "Execute Operation",
        "Execute a hidden or deferred operation returned by tool_search. The selected operation may modify or delete data, so treat this router as destructive.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Operation name to execute" },
                "arguments": { "type": "object", "description": "Operation arguments" }
            },
            "required": ["name"]
        }),
        ToolAnnotations::destructive(),
    )
}

pub(crate) fn batch_operations_meta_tool() -> serde_json::Value {
    contextstream_meta_tool_entry(
        "batch_operations",
        "Batch Read-Only Operations",
        "Execute multiple independent read-only operations in one call. Rejects write or destructive operations.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "operations": {
                    "type": "array",
                    "description": "Operations to execute",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Tool or operation name" },
                            "arguments": { "type": "object", "description": "Arguments for the tool or operation" }
                        },
                        "required": ["name"]
                    }
                }
            },
            "required": ["operations"]
        }),
        ToolAnnotations::read_only(),
    )
}

pub(crate) fn validate_contextstream_meta_tool_arguments(
    name: &str,
    arguments: &serde_json::Value,
) -> Result<(), McpProtocolError> {
    let invalid = |message: &str| Err(McpProtocolError::invalid_params(message));
    match name {
        "operations" => {
            if arguments
                .get("category")
                .is_some_and(|value| !value.is_string())
            {
                return invalid("operations arguments.category must be a string");
            }
            if arguments
                .get("format")
                .is_some_and(|value| !value.is_string())
            {
                return invalid("operations arguments.format must be a string");
            }
        }
        "tool_search" => {
            if arguments
                .get("query")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|query| query.trim().is_empty())
            {
                return invalid("tool_search arguments.query must be a non-empty string");
            }
            if arguments
                .get("category")
                .is_some_and(|value| !value.is_string())
            {
                return invalid("tool_search arguments.category must be a string");
            }
            if arguments
                .get("limit")
                .is_some_and(|value| !value.is_i64() && !value.is_u64())
            {
                return invalid("tool_search arguments.limit must be an integer");
            }
        }
        "execute_operation" => {
            if arguments
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|name| name.is_empty())
            {
                return invalid("execute_operation arguments.name must be a non-empty string");
            }
            if arguments
                .get("arguments")
                .is_some_and(|value| !value.is_object())
            {
                return invalid("execute_operation arguments.arguments must be an object");
            }
        }
        "batch_operations" => {
            let Some(operations) = arguments
                .get("operations")
                .and_then(|value| value.as_array())
            else {
                return invalid("batch_operations arguments.operations must be an array");
            };
            for operation in operations {
                if operation
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|name| name.is_empty())
                {
                    return invalid("batch_operations entries require a non-empty string name");
                }
                if operation
                    .get("arguments")
                    .is_some_and(|value| !value.is_object())
                {
                    return invalid("batch_operations entry arguments must be an object");
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn requested_category_matches(requested: Option<&str>, actual: &str) -> bool {
    requested
        .map(|requested| {
            requested.eq_ignore_ascii_case(actual)
                || (actual == "router" && requested.eq_ignore_ascii_case("meta"))
        })
        .unwrap_or(true)
}

/// Build the canonical, deterministic `tools/list` array for every transport.
///
/// All standard and namespaced fields originate here. Keeping the legacy
/// v0.5.62 fields (`name`, `description`, `inputSchema`) mandatory while
/// versioning ContextStream's `_meta` block makes additions backward
/// compatible and prevents stdio/HTTP drift.
pub(crate) fn contextstream_tools_list(
    registry: &ToolRegistry,
    category: Option<&str>,
) -> Vec<serde_json::Value> {
    let mut tools: Vec<_> = registry
        .list()
        .into_iter()
        .filter(|tool| requested_category_matches(category, tool.metadata.category.as_str()))
        .map(contextstream_tool_list_entry)
        .collect();

    // The coach and review-credential surfaces have no discovery meta-tools.
    if requested_category_matches(category, "router")
        && !registry.is_coach_surface()
        && !registry.is_review_credential_only()
    {
        if registry.is_router_mode() {
            tools.push(operations_meta_tool());
            tools.push(execute_operation_meta_tool());
        } else if registry.is_openai_agentic_surface() {
            tools.push(tool_search_meta_tool());
            tools.push(execute_operation_meta_tool());
            tools.push(batch_operations_meta_tool());
        }
    }

    tools.sort_by(|left, right| {
        left.get("name")
            .and_then(serde_json::Value::as_str)
            .cmp(&right.get("name").and_then(serde_json::Value::as_str))
    });
    tools
}

/// The notification after which an MCP client lists tools again.
pub(crate) const TOOLS_LIST_CHANGED_NOTIFICATION: &str =
    r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;

/// Add the `agents` tool to a listing when this caller's workspace has agents turned on,
/// with its description and input written from them. The registry's own listing leaves it
/// out (`ToolRegistry::list`), so a workspace without agents, or a caller whose workspace
/// is not known yet, pays no prompt for it. Waits at most
/// `slipstream::LISTING_BUDGET` for the catalog, and records what was shown so a later
/// change can be announced (`slipstream_list_changed_notice`). The other tools listed
/// per caller are added here too: `studio` (`studio_listing_entry`) and `questions`
/// (`questions_listing_entry`).
pub(crate) async fn with_slipstream_listing(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    session: &SessionManager,
    category: Option<&str>,
    tools: &mut Vec<serde_json::Value>,
) {
    // Every answer is read at once: a listing waits for the slowest, not the sum.
    let (slipstream, studio, questions) = tokio::join!(
        slipstream_listing_entry(registry, client, session, category),
        studio_listing_entry(registry, client, category),
        questions_listing_entry(registry, client, session, category),
    );
    for entry in [slipstream, studio, questions].into_iter().flatten() {
        insert_sorted(tools, entry);
    }
}

async fn slipstream_listing_entry(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    session: &SessionManager,
    category: Option<&str>,
) -> Option<serde_json::Value> {
    use domains::slipstream;
    // Not on this surface (router, OpenAI agentic, coach, a light toolset): nothing to add.
    let tool = registry.get(slipstream::TOOL_NAME)?;
    if !requested_category_matches(category, tool.metadata.category.as_str()) {
        return None;
    }
    let gate = slipstream::SlipstreamGate::global();
    let listing = slipstream::listing(
        &gate,
        client,
        session,
        &tool.input_schema,
        slipstream::LISTING_BUDGET,
    )
    .await;
    listing.mark_advertised(&gate);
    if !listing.is_listed() {
        return None;
    }
    let mut entry = contextstream_tool_list_entry(tool);
    listing.apply(&mut entry);
    Some(entry)
}

/// `studio` for a caller Create offers one-prompt making to (`domains::studio::gate`),
/// waiting at most `studio::LISTING_BUDGET` for the catalog; on the ContextStudio surface,
/// always.
async fn studio_listing_entry(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    category: Option<&str>,
) -> Option<serde_json::Value> {
    use domains::studio;
    let tool = registry.get(studio::TOOL_NAME)?;
    if !requested_category_matches(category, tool.metadata.category.as_str()) {
        return None;
    }
    if !registry.is_studio_surface()
        && !studio::listed(
            &studio::StudioGate::global(),
            client,
            studio::LISTING_BUDGET,
        )
        .await
    {
        return None;
    }
    Some(studio_tool_entry(registry, tool))
}

/// `studio` as it is listed: with its whole manual where `help`, which serves
/// it elsewhere, is not listed (the ContextStudio connector, router mode).
fn studio_tool_entry(
    registry: &ToolRegistry,
    tool: &mcp_tools::RegisteredTool,
) -> serde_json::Value {
    let mut entry = contextstream_tool_list_entry(tool);
    if !registry.names().contains(&"help") {
        entry["inputSchema"]["properties"]["action"]["description"] =
            domains::studio::action_with_manual().into();
    }
    entry
}

/// `questions` for a caller whose workspace has saved questions switched on
/// (`domains::questions::gate`), waiting at most `questions::LISTING_BUDGET` for the
/// answer. The API serves its saved-question routes only to the pilot's workspaces, so
/// everyone else pays no prompt for a tool that could only say it is not switched on.
async fn questions_listing_entry(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    session: &SessionManager,
    category: Option<&str>,
) -> Option<serde_json::Value> {
    use domains::questions;
    // Not on this surface (router, OpenAI agentic, coach, studio, a light toolset):
    // nothing to add, and nothing is asked.
    let tool = registry.get(questions::TOOL_NAME)?;
    if !requested_category_matches(category, tool.metadata.category.as_str()) {
        return None;
    }
    if !questions::listed(
        &questions::QuestionsGate::global(),
        client,
        session,
        questions::LISTING_BUDGET,
    )
    .await
    {
        return None;
    }
    Some(contextstream_tool_list_entry(tool))
}

pub(crate) fn insert_sorted(tools: &mut Vec<serde_json::Value>, entry: serde_json::Value) {
    tools.push(entry);
    tools.sort_by(|left, right| {
        left.get("name")
            .and_then(serde_json::Value::as_str)
            .cmp(&right.get("name").and_then(serde_json::Value::as_str))
    });
}

/// After a tool call on stdio: the list-changed notification when what `tools/list` would
/// show of `slipstream` differs from what this client was last shown (init moved the
/// session to another workspace, an agent was turned on or off, Slipstream opened or
/// closed for the workspace).
pub(crate) async fn slipstream_list_changed_notice(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    session: &SessionManager,
) -> Option<&'static str> {
    use domains::slipstream;
    let tool = registry.get(slipstream::TOOL_NAME)?;
    let gate = slipstream::SlipstreamGate::global();
    slipstream::listing_changed(&gate, client, session, &tool.input_schema)
        .await
        .then_some(TOOLS_LIST_CHANGED_NOTIFICATION)
}

/// Whether this surface lists the tools the API defines per caller
/// (`domains::hosted_tools`): the full surfaces, not the router, coach or
/// studio-only ones.
pub(crate) fn lists_hosted_tools(registry: &ToolRegistry) -> bool {
    !registry.is_router_mode()
        && !registry.is_coach_surface()
        && !registry.is_studio_surface()
        && !registry.is_review_credential_only()
}

/// The `tools/list` entries for the tools the API defines for this caller,
/// waiting at most `hosted_tools::LISTING_BUDGET` for their definitions. A name
/// the registry has is never shadowed.
pub(crate) async fn hosted_tools_entries(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    session: &SessionManager,
) -> Vec<serde_json::Value> {
    use domains::hosted_tools;
    if !lists_hosted_tools(registry) {
        return Vec::new();
    }
    hosted_tools::listing_entries(
        &hosted_tools::HostedToolsGate::global(),
        client,
        session,
        hosted_tools::LISTING_BUDGET,
        |name| registry.get(name).is_some(),
    )
    .await
}

/// After a tool call on stdio: the list-changed notification when the tools the
/// API defines for this caller differ from what it was last shown.
pub(crate) async fn hosted_tools_list_changed_notice(
    registry: &ToolRegistry,
    client: &ContextStreamClient,
    session: &SessionManager,
) -> Option<&'static str> {
    use domains::hosted_tools;
    if !lists_hosted_tools(registry) {
        return None;
    }
    hosted_tools::listing_changed(
        &hosted_tools::HostedToolsGate::global(),
        client,
        session,
        |name| registry.get(name).is_some(),
    )
    .await
    .then_some(TOOLS_LIST_CHANGED_NOTIFICATION)
}

/// Run the MCP server with stdio transport.
pub async fn run_server(
    config: Config,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
) -> Result<()> {
    let registry = build_registry(&config, client.clone(), session.clone());
    run_server_with_registry(config, client, session, registry).await
}

/// Run the stdio transport with a caller-supplied registry (the full
/// `build_registry` output).
pub async fn run_server_with_registry(
    config: Config,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    registry: ToolRegistry,
) -> Result<()> {
    run_server_with_registry_mode(config, client, session, registry, false).await
}

/// Run the stdio transport in limited mode (no credentials yet) with the
/// two-tool registry. Once `account` saves credentials the transport swaps in
/// the full stack and, when the client was told at initialize that tools may
/// change, sends `notifications/tools/list_changed`; no reconnect needed.
pub async fn run_limited_server_with_registry(
    config: Config,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    registry: ToolRegistry,
) -> Result<()> {
    run_server_with_registry_mode(config, client, session, registry, true).await
}

async fn run_server_with_registry_mode(
    config: Config,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    registry: ToolRegistry,
    limited: bool,
) -> Result<()> {
    // Record process start time for binary mtime comparison during auto-update exec
    record_process_start();

    // The pinned vocabulary is warmed by the transport loop (see
    // `TokenizerWarmup`): off the handshake's critical path, and only in the
    // rollout modes that consult it. Request paths never load it.

    let tool_count = registry.len();
    let op_count = registry.operation_count();

    if !config.log_level.is_quiet() {
        // Log mode information
        let mode = if registry.is_consolidated_mode() {
            "consolidated"
        } else if registry.is_router_mode() {
            "router"
        } else if registry.is_progressive_mode() {
            "progressive"
        } else {
            "standard"
        };

        if registry.is_router_mode() {
            eprintln!("✓ {} tools, {} operations ({})", tool_count, op_count, mode);
        } else {
            eprintln!("✓ {} tools registered ({})", tool_count, mode);
        }

        // Show enabled bundles in progressive mode
        if registry.is_progressive_mode() {
            let bundles = registry.enabled_bundles();
            if !bundles.is_empty() {
                eprintln!("✓ bundles: {}", bundles.join(", "));
            }
        }

        eprintln!("✓ ready");
    }

    let telemetry = AgenticTelemetry::new(client.clone(), session.clone());

    // The local server decides on or off from the folder it was started in
    // (`active_gate`; started where that says nothing, from its client's one
    // root once known): off there, it lists no tools, refuses every call and
    // starts no background work.
    let started_on =
        crate::active_gate::install(crate::active_gate::LocalActiveGate::from_process())
            .session_is_on();

    // Keep every locally-mapped project's index warm in the background, so an
    // agent's first search hits a fresh index instead of paying a cold
    // re-ingest. Stdio (single-tenant) only — deliberately NOT started on the
    // shared HTTP gateway, which serves many tenants and has no single local
    // filesystem of user projects to enumerate.
    if started_on && (config.api_key.is_some() || config.jwt.is_some()) {
        domains::index_keeper::spawn_keep_warm_daemon(client.clone());
    }

    // Stdio is the only single-user local lane. Install its marker explicitly
    // so missing/lost task-local identity can fail closed instead of being
    // inferred as local by cache code.
    // Guest-trial notices read local credentials: the local stdio server only.
    crate::guest_trial::enable_result_notices();

    run_with_session_key(SessionKey::Local, || async move {
        run_stdio_transport(registry, client, session, telemetry, limited).await
    })
    .await
}

/// What the stdio transport serves with. Limited mode starts with the
/// two-tool stack and swaps in the full one after an account is connected.
struct StdioStack {
    registry: Arc<ToolRegistry>,
    client: Arc<ContextStreamClient>,
    session: Arc<SessionManager>,
    telemetry: AgenticTelemetry,
}

/// The stack shared by the reader loop and the tool-call task. Each request
/// takes the current one; a swap affects the requests after it.
#[derive(Clone)]
struct SharedStack(Arc<std::sync::RwLock<Arc<StdioStack>>>);

impl SharedStack {
    fn new(stack: StdioStack) -> Self {
        Self(Arc::new(std::sync::RwLock::new(Arc::new(stack))))
    }

    fn current(&self) -> Arc<StdioStack> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn replace(&self, stack: StdioStack) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(stack);
    }
}

/// Limited-mode bookkeeping for the live switch to the full tool set.
#[derive(Default)]
struct LimitedSwitch {
    /// The client's initialize params, replayed on the full registry.
    initialize_params: std::sync::Mutex<Option<serde_json::Value>>,
    /// Whether the client was told `tools.listChanged: true`.
    told_list_changed: std::sync::atomic::AtomicBool,
    /// Whether the full stack is serving now.
    switched: std::sync::atomic::AtomicBool,
}

/// Build the full stack from the credentials `account` just saved, exactly as
/// a fresh start with credentials would (`load_config`, client, session,
/// `build_registry`).
async fn build_full_stdio_stack() -> Result<StdioStack> {
    let config = crate::config::load_config()?;
    if config.is_review_credential_only() {
        anyhow::bail!("review-credential configuration cannot switch to the full tool set");
    }
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
    session.register_session_refresh_hook().await;
    let registry = build_registry(&config, client.clone(), session.clone());
    let telemetry = AgenticTelemetry::new(client.clone(), session.clone());
    if config.api_key.is_some() || config.jwt.is_some() {
        domains::index_keeper::spawn_keep_warm_daemon(client.clone());
    }
    Ok(StdioStack {
        registry: Arc::new(registry),
        client: Arc::new(client),
        session,
        telemetry,
    })
}

/// After a limited-mode tool call: if `account` saved credentials, swap in
/// the full stack. Returns whether the client should hear list_changed.
async fn switch_to_full_stack_if_requested(shared: &SharedStack, switch: &LimitedSwitch) -> bool {
    use std::sync::atomic::Ordering;
    if switch.switched.load(Ordering::SeqCst) || !crate::limited_mode::take_full_mode_request() {
        return false;
    }
    let stack = match build_full_stdio_stack().await {
        Ok(stack) => stack,
        Err(error) => {
            // The account result already told the agent how to reconnect.
            debug!(%error, "could not switch to the full tool set in place");
            return false;
        }
    };
    let params = switch
        .initialize_params
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(params) = params.as_ref() {
        stack
            .registry
            .apply_initialize_surface_profile(surface_profile_from_initialize_params(params));
        stack.telemetry.update_initialize_hints(params).await;
    }
    shared.replace(stack);
    switch.switched.store(true, Ordering::SeqCst);
    crate::limited_mode::set_live_tool_swap_available(false);
    info!("account connected; full tool set enabled in place");
    switch.told_list_changed.load(Ordering::SeqCst)
}

/// A limited-mode initialize answer that says tools may change, so the
/// client lists them again after the switch.
fn with_tools_list_changed(response: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(response).ok()?;
    let tools = value.pointer_mut("/result/capabilities/tools")?;
    tools["listChanged"] = serde_json::Value::Bool(true);
    serde_json::to_string(&value).ok()
}

/// Pinned-vocabulary warm-up for exact whole-wire token accounting.
///
/// Only the non-default shadow/enforce rollout modes ever consult the
/// vocabulary, so proxy mode never loads it. Otherwise it loads on a blocking
/// thread once the `initialize` reply has been written, and every later
/// request that can produce a tool result waits for it first. Those modes
/// therefore see a warm tokenizer on exactly the requests they did when it
/// was loaded before serving, without the load delaying the handshake.
enum TokenizerWarmup {
    NotNeeded,
    Pending,
    Loading(tokio::task::JoinHandle<std::time::Duration>),
    Ready,
}

impl TokenizerWarmup {
    fn new() -> Self {
        if mcp_tools::wire_tokens::exact_tokenizer_required() {
            Self::Pending
        } else {
            Self::NotNeeded
        }
    }

    /// Begin loading in the background if it has not started yet.
    fn start(&mut self) {
        if matches!(self, Self::Pending) {
            *self = Self::Loading(tokio::task::spawn_blocking(
                mcp_tools::wire_tokens::warm_o200k,
            ));
        }
    }

    /// Ensure loading has finished (starting it if the client skipped
    /// `initialize`). If loading failed, request paths keep their existing
    /// proxy fallback for a cold vocabulary.
    async fn wait(&mut self) {
        self.start();
        if let Self::Loading(handle) = self {
            if let Err(error) = handle.await {
                tracing::warn!(%error, "MCP whole-wire tokenizer warm-up failed; proxy accounting retained");
            }
            *self = Self::Ready;
        }
    }
}

/// A tool call waiting for the stdio tool-call task, with what the session
/// had negotiated when it arrived.
struct QueuedToolCall {
    request: serde_json::Value,
    params: serde_json::Value,
    client_can_elicit: bool,
    client_protocol: Option<String>,
    /// The name the client gave itself at initialize, when it gave one.
    client_name: Option<String>,
    announces_tool_changes: bool,
    /// Keeps the call in hand until it is answered (`transport::stdio_feed`).
    held: Option<crate::transport::stdio_feed::Held>,
}

/// Run the stdio transport for JSON-RPC.
///
/// A reader task reads the client's lines (see `transport::stdio_peer`): answers to this
/// server's own requests reach the tool call waiting on them, and everything else is
/// handled here in arrival order. Tool calls run one at a time, in arrival order, on their
/// own task, so a call waiting on the API no longer holds up `ping`, `tools/list` or
/// `initialize` behind it (#478). A tool call runs with the client as its peer
/// (`mcp_tools::peer`), so it can report progress when the call carried a progress token
/// and ask the person a question when the client can elicit.
async fn run_stdio_transport(
    registry: ToolRegistry,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    telemetry: AgenticTelemetry,
    limited: bool,
) -> Result<()> {
    use crate::handover::Handshake;
    use crate::transport::stdio_peer::{read_client, ClientLine, LineWriter, StdioPeer};

    // Started as the update of the program before it, in the middle of a
    // session (`handover`): its client says nothing of that session again.
    let taken_over = crate::handover::take();
    let next_request = taken_over
        .as_ref()
        .map_or(1, |note| note.next_request.max(1));
    let said_before = taken_over
        .as_ref()
        .map(|note| note.handshake.lines())
        .unwrap_or_default();
    if let Some(note) = taken_over {
        info!("Going on with the session of the release before this one");
        note.resume(&client, &session).await;
    }

    let writer = Arc::new(LineWriter::new(tokio::io::stdout()));
    let peer = Arc::new(StdioPeer::starting_at(writer.clone(), next_request));
    let (queue, mut incoming) = tokio::sync::mpsc::channel::<ClientLine>(64);
    for line in said_before {
        let _ = queue.send(line).await;
    }
    let handshake = Arc::new(std::sync::Mutex::new(Handshake::default()));
    // Started where the session's folder is unknown, the server learns it
    // from a client that declares roots (`transport::stdio_roots`).
    let roots_changed = Arc::new(tokio::sync::Notify::new());
    let mut client_roots = crate::transport::stdio_roots::ClientRoots::new(roots_changed.clone());
    #[cfg(unix)]
    let (input, in_hand, exchange) = {
        let in_hand = Arc::new(crate::transport::stdio_feed::InHand::default());
        let exchange = crate::handover::Exchange {
            in_hand: in_hand.clone(),
            handshake: handshake.clone(),
            writer: writer.clone(),
            peer: peer.clone(),
        };
        let input = crate::transport::stdio_feed::stdin(in_hand.clone())?;
        (input, Some(in_hand), exchange)
    };
    // Elsewhere an update waits for the next start of the server.
    #[cfg(not(unix))]
    let (input, in_hand) = (tokio::io::stdin(), None);
    tokio::spawn(read_client(
        BufReader::new(input),
        peer.pending(),
        queue,
        roots_changed,
        in_hand,
    ));

    let shared = SharedStack::new(StdioStack {
        registry: Arc::new(registry),
        client: Arc::new(client),
        session,
        telemetry,
    });
    let switch = limited.then(|| Arc::new(LimitedSwitch::default()));
    // The name the client gave itself at initialize, for an `init` this
    // server runs for its session's prompt hook.
    let hook_init_client_name = Arc::new(std::sync::Mutex::new(None::<String>));
    // Opt-in prototype (ticket f2ef22bd, `CONTEXTSTREAM_HOOK_INIT=on`): the
    // prompt hook of this server's Claude Code session has this server run
    // `init` for the session's first message, so the session the hook's note
    // names is this server's, and no second `init` runs before its first call.
    #[cfg(unix)]
    let _hook_init_listener = {
        let shared = shared.clone();
        let client_name = hook_init_client_name.clone();
        crate::hook_handlers::hook_init::serve(move |arguments| {
            let shared = shared.clone();
            let client_name = client_name
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            async move {
                run_with_session_key(SessionKey::Local, || {
                    mcp_tools::client_identity::run_with_client_name(
                        client_name,
                        hook_init_answer(shared, arguments),
                    )
                })
                .await
            }
        })
    };
    let (tool_calls, queued_calls) = tokio::sync::mpsc::channel::<QueuedToolCall>(64);
    // A spawned task does not have the markers of the task that starts it.
    // Without the stdio one (`SessionKey::Local`) every cache of a caller is
    // bypassed: each tool call asked the API for its project, its workspace
    // and its account again.
    let tool_call_task = mcp_client::spawn_lasting_with_task_context(run_stdio_tool_calls(
        queued_calls,
        shared.clone(),
        switch.clone(),
        writer.clone(),
        peer.clone(),
        #[cfg(unix)]
        exchange,
    ));
    let mut tokenizer_warmup = TokenizerWarmup::new();
    // Whether this client was told `tools.listChanged` at initialize.
    let mut announces_tool_changes = false;
    // Whether this client said at initialize that it can ask its person (elicitation),
    // and the protocol revision it asked for (which form fields it can show).
    let mut client_can_elicit = false;
    let mut client_protocol: Option<String> = None;
    // The name the client gave itself at initialize (display data for the
    // tools that say which client an agent runs in; never authorization).
    let mut client_name: Option<String> = None;

    while let Some(line) = incoming.recv().await {
        // `held` keeps the message in hand until this turn of the loop ends,
        // or until the call it is has been answered.
        let ClientLine {
            text: line,
            silent,
            held,
        } = line;
        let stack = shared.current();
        let StdioStack {
            registry,
            client,
            session,
            telemetry,
        } = &*stack;
        // After a live switch from limited mode, a client that was told
        // tools may change hears the full stack's own changes too.
        if let Some(switch) = switch.as_ref() {
            use std::sync::atomic::Ordering;
            if switch.switched.load(Ordering::SeqCst)
                && switch.told_list_changed.load(Ordering::SeqCst)
            {
                announces_tool_changes = !registry.is_review_credential_only()
                    && (registry.get(domains::slipstream::TOOL_NAME).is_some()
                        || lists_hosted_tools(registry));
            }
        }
        // Parse JSON-RPC request
        let request: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let error_response = json_rpc_error(None, -32700, &format!("Parse error: {}", e));
                writer.write_line(&error_response).await?;
                continue;
            }
        };

        let method = request.get("method").and_then(serde_json::Value::as_str);
        let is_initialize = method == Some("initialize");
        let is_tool_call = method == Some("tools/call");
        if method == Some("notifications/cancelled") {
            // The call it names keeps running; it learns that no one waits when it ends.
            if let Some(request_id) = request.pointer("/params/requestId") {
                mcp_tools::peer::note_cancelled(request_id);
            }
        }
        let params = request
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        // Only an initialize-era session was told tools may change (listChanged).
        let legacy_initialize = is_initialize && !has_stateless_protocol_metadata(&params);
        if !is_initialize && !method.is_some_and(|method| method.starts_with("notifications/")) {
            // Anything that can produce a tool result observes a warm
            // vocabulary, exactly as when it was loaded before serving.
            tokenizer_warmup.wait().await;
        }
        if legacy_initialize {
            client_can_elicit = mcp_tools::peer::CallPeer::client_can_elicit(&params);
            // The revision both sides now speak, not just the one asked for.
            client_protocol = Some(
                mcp_types::negotiate_legacy_protocol_version(
                    mcp_tools::peer::CallPeer::initialize_protocol(&params).as_deref(),
                )
                .to_string(),
            );
            client_name = mcp_tools::client_identity::client_name_from_params(&params);
            *hook_init_client_name
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = client_name.clone();
        }
        client_roots.note(method, &params);
        if legacy_initialize || method == Some("notifications/initialized") {
            handshake
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .note(method, &params);
        }
        if is_tool_call || method == Some("tools/list") {
            // A client still naming its roots is waited for, once, so that a
            // session in an off folder lists no tools from the start.
            client_roots.settle(peer.as_ref()).await;
        }
        let notification = method
            .filter(|method| method.starts_with("notifications/"))
            .map(str::to_string);

        if is_tool_call {
            let call = QueuedToolCall {
                request,
                params,
                client_can_elicit,
                client_protocol: client_protocol.clone(),
                client_name: client_name.clone(),
                announces_tool_changes,
                held,
            };
            if tool_calls.send(call).await.is_err() {
                // The tool-call task ended: it could no longer write to the client.
                break;
            }
            continue;
        }

        let wire_observation = mcp_tools::wire_tokens::WireTokenObservation::default();
        let mut response = handle_request(
            registry,
            client,
            session,
            telemetry,
            request,
            wire_observation.clone(),
        )
        .await;

        // Limited mode: say tools may change, so a connect can turn the full
        // tool set on without a reconnect.
        if legacy_initialize {
            if let Some(switch) = switch.as_ref() {
                use std::sync::atomic::Ordering;
                if !switch.switched.load(Ordering::SeqCst) {
                    if let Some(rewritten) = with_tools_list_changed(&response) {
                        response = rewritten;
                        *switch
                            .initialize_params
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some(params.clone());
                        switch.told_list_changed.store(true, Ordering::SeqCst);
                        crate::limited_mode::set_live_tool_swap_available(true);
                    }
                }
            }
        }

        // Don't write empty responses (e.g. for notifications)
        if !response.is_empty() && !silent {
            let mut observed_wire = response.as_bytes().to_vec();
            observed_wire.push(b'\n');
            mcp_tools::wire_tokens::observe_final_wire_bytes(
                &observed_wire,
                &wire_observation,
                "mcp_stdio_final_response",
            );
            writer.write_line(&response).await?;
        }

        if is_initialize {
            // The handshake reply is out; load the vocabulary while the
            // client processes it.
            tokenizer_warmup.start();
        }
        if legacy_initialize {
            announces_tool_changes = !registry.is_review_credential_only()
                && (registry.get(domains::slipstream::TOOL_NAME).is_some()
                    || lists_hosted_tools(registry));
        }
        // Initialized, or its roots changed: ask the client for them.
        client_roots
            .after(notification.as_deref(), peer.as_ref())
            .await;
    }
    debug!("Client disconnected");

    // The calls already read are still answered.
    drop(tool_calls);
    match tool_call_task.await {
        Ok(result) => result,
        Err(error) => Err(error.into()),
    }
}

/// The `init` this stdio server runs for its Claude Code session's prompt hook
/// (`hook_init::serve`): the session's first `init`, run as the server's own,
/// as the auto-init before a first tool call runs it but with the hook's
/// message as `context_hint`. Its structured answer is the hook's note. None
/// when the session is initialized already, the surface has no `init` of its
/// own, or the call fails.
#[cfg(unix)]
async fn hook_init_answer(
    shared: SharedStack,
    arguments: serde_json::Value,
) -> Option<serde_json::Value> {
    let stack = shared.current();
    if stack.registry.is_review_credential_only()
        || stack.registry.is_studio_surface()
        || stack.session.is_initialized().await
        || crate::active_gate::call_is_refused("init", &arguments, None)
    {
        return None;
    }
    let init = stack.registry.get("init")?;
    let answer = init.handler.execute(arguments).await.ok()?;
    if answer.is_error {
        return None;
    }
    answer.structured_content
}

/// The stdio tool-call task: each call in arrival order, its answer written as soon as it is
/// ready, while the reader loop keeps answering everything else (#478).
async fn run_stdio_tool_calls(
    mut calls: tokio::sync::mpsc::Receiver<QueuedToolCall>,
    shared: SharedStack,
    switch: Option<Arc<LimitedSwitch>>,
    writer: Arc<crate::transport::stdio_peer::LineWriter<tokio::io::Stdout>>,
    peer: Arc<crate::transport::stdio_peer::StdioPeer<tokio::io::Stdout>>,
    #[cfg(unix)] exchange: crate::handover::Exchange,
) -> Result<()> {
    #[cfg(unix)]
    let mut update_installed: Option<std::time::Instant> = None;
    loop {
        // An update that was installed in the background takes over between
        // two calls, once nothing of the client is in hand: a call that
        // arrives first is answered first.
        #[cfg(unix)]
        let call = if domains::update_is_installed() {
            let installed = *update_installed.get_or_insert_with(std::time::Instant::now);
            let stack = shared.current();
            tokio::select! {
                biased;
                call = calls.recv() => call,
                () = exchange.run(&stack.client, &stack.session, installed) => {
                    // It could not be started: this program goes on.
                    update_installed = None;
                    continue;
                }
            }
        } else {
            calls.recv().await
        };
        #[cfg(not(unix))]
        let call = calls.recv().await;
        let Some(call) = call else {
            break;
        };
        let stack = shared.current();
        let StdioStack {
            registry,
            client,
            session,
            telemetry,
        } = &*stack;
        let QueuedToolCall {
            request,
            params,
            client_can_elicit,
            client_protocol,
            client_name,
            announces_tool_changes,
            held,
        } = call;
        let wire_observation = mcp_tools::wire_tokens::WireTokenObservation::default();
        let request_id = request.get("id").cloned();
        let handled = handle_request(
            registry,
            client,
            session,
            telemetry,
            request,
            wire_observation.clone(),
        );
        // A tool call can report progress to its client mid-call. An initialize-era
        // session's client is asked questions live (it declared elicitation at initialize);
        // a stateless (2026-07-28) call carries its own capabilities, and a question goes
        // back as its result (`input_required`), answered in the call that follows.
        let stateless = has_stateless_protocol_metadata(&params);
        let mut call_peer = mcp_tools::peer::CallPeer::new(
            peer.clone(),
            mcp_tools::peer::CallPeer::progress_token_of(&params),
            !stateless && client_can_elicit,
        )
        .with_client_protocol(client_protocol.as_deref().filter(|_| !stateless))
        .with_request_id(request_id.as_ref());
        if stateless && mcp_tools::peer::CallPeer::stateless_client_can_elicit(&params) {
            call_peer = call_peer.with_inline_input(&params);
        }
        // A stateless call names its client in its own `_meta`; an
        // initialize-era session named it at initialize.
        let client_name =
            mcp_tools::client_identity::client_name_from_params(&params).or(client_name);
        let host_session = mcp_client::host_session::HostSession::of_call(&params)
            .or_else(|| claude_codes_session(client_name.as_deref()));
        let response = mcp_client::host_session::run_with(
            host_session,
            mcp_client::host_session::run_from(
                mcp_client::host_session::folder_of_call(&params),
                mcp_tools::client_identity::run_with_client_name(
                    client_name,
                    mcp_tools::peer::run_with_call_peer(call_peer, handled),
                ),
            ),
        )
        .await;

        if !response.is_empty() {
            let mut observed_wire = response.as_bytes().to_vec();
            observed_wire.push(b'\n');
            mcp_tools::wire_tokens::observe_final_wire_bytes(
                &observed_wire,
                &wire_observation,
                "mcp_stdio_final_response",
            );
            writer.write_line(&response).await?;
        }

        // Limited mode: `account` saved credentials, so serve the full tool
        // set from now on and tell a client that listens to list it again.
        if let Some(switch) = switch.as_ref() {
            if switch_to_full_stack_if_requested(&shared, switch).await {
                writer.write_line(TOOLS_LIST_CHANGED_NOTIFICATION).await?;
            }
        }

        // A call may have changed what tools/list would show of Slipstream (init moved
        // the session to another workspace, an agent was turned on): say so, and the
        // client lists tools again.
        if announces_tool_changes {
            let notice = match slipstream_list_changed_notice(registry, client, session).await {
                Some(notice) => Some(notice),
                None => hosted_tools_list_changed_notice(registry, client, session).await,
            };
            if let Some(notice) = notice {
                writer.write_line(notice).await?;
            }
        }

        // All that the client is told for this call was written.
        drop(held);

        // Here an update takes effect with the next start of the server only: say so.
        #[cfg(not(unix))]
        if domains::should_exec_after_update() {
            tracing::warn!("In-session update via exec() is only supported on Unix. Restart the MCP process to apply the update.");
        }
    }
    Ok(())
}

/// Captured at process startup to compare against binary mtime after update.
static PROCESS_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Call once at startup to record when this process started.
pub fn record_process_start() {
    PROCESS_START.get_or_init(std::time::Instant::now);
}

/// The binary to exec after an update: on Linux, once the update has renamed
/// the new binary over the running one, current_exe() names
/// "<path> (deleted)", which does not exist; the new file is at `<path>`.
#[cfg(any(unix, test))]
fn binary_to_exec(current_exe: std::path::PathBuf) -> std::path::PathBuf {
    let stripped = current_exe
        .to_string_lossy()
        .strip_suffix(" (deleted)")
        .map(std::path::PathBuf::from);
    stripped.unwrap_or(current_exe)
}

/// Replace the current process with the updated binary.
/// Uses Unix exec() which preserves stdin/stdout file descriptors,
/// keeping the MCP stdio pipe alive across the update. The new program finds
/// `note` in the variable `note_env` (`handover`, the only caller, which knows
/// when this may be done). Returns only when it was not done.
#[cfg(unix)]
pub(crate) fn exec_updated_binary(note_env: &str, note: Option<String>) {
    use std::os::unix::process::CommandExt;

    let binary = match std::env::current_exe() {
        Ok(path) => binary_to_exec(path),
        Err(e) => {
            tracing::warn!("Cannot determine current binary path for exec: {}", e);
            return;
        }
    };

    // Safety: verify the binary on disk was modified after this process started.
    // Prevents unnecessary exec if the update didn't actually replace the binary.
    if let (Ok(meta), Some(started)) = (std::fs::metadata(&binary), PROCESS_START.get()) {
        if let Ok(modified) = meta.modified() {
            // Binary mtime must be more recent than when we booted.
            // Instant doesn't directly convert to SystemTime, so we compute:
            // binary_mtime > (now - elapsed_since_start)
            let elapsed = started.elapsed();
            let threshold = std::time::SystemTime::now() - elapsed;
            if modified <= threshold {
                info!("Binary has not been modified since process start, skipping exec");
                return;
            }
        }
    }

    info!(
        path_chars = binary.as_os_str().len(),
        "Applying in-session update: exec the new binary"
    );

    let mut cmd = std::process::Command::new(&binary);
    cmd.args(std::env::args_os().skip(1));
    if let Some(note) = note {
        cmd.env(note_env, note);
    }
    // exec() replaces this process — this line never returns on success
    let err = cmd.exec();
    // Trying it put SIGPIPE back to ending the process (as the new program
    // expects to find it). This program goes on, and writing to a connection
    // that was closed must stay an error it handles.
    // SAFETY: only the disposition of one signal is set, to what Rust's
    // runtime had set it to when this process started.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    tracing::error!("exec() failed: {}", err);
}

fn harness_from_initialize_params(params: &serde_json::Value) -> Option<HarnessId> {
    params
        .get("clientInfo")
        .or_else(|| params.get("client_info"))
        .and_then(|client| client.get("name"))
        .and_then(serde_json::Value::as_str)
        .and_then(HarnessId::from_client_hint)
}

/// Asks Codex to say with each call which folder it comes from
/// (`mcp_tools::call_folder`): it does so for a server that names this among
/// its capabilities, in the answer to `initialize` or to `server/discover`.
fn ask_codex_for_its_folder(answer: &mut serde_json::Value, params: &serde_json::Value) {
    let name = mcp_tools::client_identity::client_name_from_params(params);
    if name.as_deref().and_then(HarnessId::from_client_hint) == Some(HarnessId::Codex) {
        let asked = mcp_client::host_session::CODEX_SANDBOX;
        answer["capabilities"]["experimental"][asked] = serde_json::json!({});
    }
}

fn grounding_source(tool_name: &str) -> Option<ReadinessEvidenceSource> {
    match tool_name {
        "init" => Some(ReadinessEvidenceSource::InitTool),
        "context" => Some(ReadinessEvidenceSource::ContextTool),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuccessfulRuntimeEvidence {
    Grounded(ReadinessEvidenceSource),
    InferredPractice,
}

fn successful_runtime_evidence(
    tool_name: &str,
    result: &mcp_types::tool::ToolResult,
    resolved_workspace_id: Option<Uuid>,
) -> Option<SuccessfulRuntimeEvidence> {
    if result.is_error || mcp_tools::registry::tool_result_is_access_gate(result) {
        return None;
    }
    if let Some(source) = grounding_source(tool_name) {
        resolved_workspace_id
            .is_some_and(|workspace_id| !workspace_id.is_nil())
            .then_some(SuccessfulRuntimeEvidence::Grounded(source))
    } else if tool_name == "search" {
        Some(SuccessfulRuntimeEvidence::InferredPractice)
    } else {
        None
    }
}

async fn record_successful_runtime_evidence(
    client: &ContextStreamClient,
    session: &SessionManager,
    telemetry: &AgenticTelemetry,
    tool_name: &str,
    result: &mcp_types::tool::ToolResult,
) {
    if !crate::readiness_evidence_writes_enabled() {
        return;
    }
    let Some(harness_id) = telemetry.current_harness_id().await else {
        return;
    };
    let workspace_id = session.state().await.workspace_id;
    let Some(evidence) = successful_runtime_evidence(tool_name, result, workspace_id) else {
        return;
    };
    let outcome = match evidence {
        SuccessfulRuntimeEvidence::Grounded(source) => {
            mcp_client::harness_readiness::record_runtime_grounded(harness_id, source)
        }
        SuccessfulRuntimeEvidence::InferredPractice => {
            mcp_client::harness_readiness::record_inferred_runtime_practice(harness_id)
        }
    };
    match outcome {
        Ok(Some(_)) => client.spawn_harness_readiness_sync(),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                tool = tool_name,
                error = %error,
                "Successful runtime evidence could not be recorded in the local readiness ledger"
            );
        }
    }
}

fn initialize_tool_count(registry: &ToolRegistry) -> usize {
    let mut tool_count = registry.len();
    if registry.is_coach_surface() || registry.is_review_credential_only() {
        return tool_count;
    }
    if registry.is_router_mode() {
        tool_count += 2; // operations + execute_operation
    } else if registry.is_openai_agentic_surface() {
        tool_count += 3; // tool_search + execute_operation + batch_operations
    }
    tool_count
}

fn is_workflow_help_call(tool_name: &str, arguments: &serde_json::Value) -> bool {
    let (operation_name, operation_arguments) = if tool_name == "execute_operation" {
        (
            arguments
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            arguments
                .get("arguments")
                .unwrap_or(&serde_json::Value::Null),
        )
    } else {
        (tool_name, arguments)
    };

    operation_name == "help"
        && operation_arguments
            .get("action")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|action| action.eq_ignore_ascii_case("workflow"))
}

/// Build an initialize-era result for `protocol_version`.
///
/// Runtime callers pass the revision `mcp_types::negotiate_legacy_protocol_version`
/// chose, one this server implements (`MCP_LEGACY_SUPPORTED_VERSIONS`).
/// `instructions` is sent only for a revision that defines it, and only while
/// the protocol-teaching gate is on.
pub(crate) fn build_legacy_initialize_result(
    registry: &ToolRegistry,
    protocol_version: &str,
    params: &serde_json::Value,
) -> serde_json::Value {
    build_legacy_initialize_result_with_teaching(
        registry,
        protocol_version,
        params,
        crate::protocol_harness_teaching_enabled(),
    )
}

/// The initialize result of a local server started in a folder where
/// ContextStream is off: the server's identity and no tools.
pub(crate) fn off_folder_initialize_result(protocol_version: &str) -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": "contextstream-mcp",
            "version": mcp_types::config::VERSION
        },
        "toolCount": 0
    })
}

fn build_legacy_initialize_result_with_teaching(
    registry: &ToolRegistry,
    protocol_version: &str,
    params: &serde_json::Value,
    protocol_teaching_enabled: bool,
) -> serde_json::Value {
    if registry.is_review_credential_only() {
        return build_review_credential_initialize_result(registry, protocol_version);
    }
    if registry.is_coach_surface() {
        return build_coach_initialize_result(registry, protocol_version);
    }
    if registry.is_studio_surface() {
        return build_studio_initialize_result(protocol_version);
    }
    let mut result = serde_json::json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": "contextstream-mcp",
            "version": mcp_types::config::VERSION
        },
        "toolCount": initialize_tool_count(registry)
    });

    if let Some(instructions) = protocol_teaching_enabled
        .then(|| {
            legacy_initialize_instructions(protocol_version, harness_from_initialize_params(params))
        })
        .flatten()
    {
        result
            .as_object_mut()
            .expect("initialize result is always an object")
            .insert(
                "instructions".to_string(),
                serde_json::Value::String(instructions),
            );
    }

    result
}

// ============================================================================
// ContextStudio surface
// ============================================================================

/// The name the ContextStudio connector introduces itself with.
pub(crate) const STUDIO_SERVER_NAME: &str = "contextstudio";

/// `initialize` on the ContextStudio surface: its own identity and a short note on
/// how its one tool is used.
pub(crate) fn build_studio_initialize_result(protocol_version: &str) -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": protocol_version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {
            "name": STUDIO_SERVER_NAME,
            "title": "ContextStudio",
            "version": mcp_types::config::VERSION
        },
        "instructions": "ContextStudio makes films, product explainers, images, sound and music from one plain request, produced from what the team knows. Use the studio tool: plan first (it spends nothing), show the person the plan and its one price, make it only with their go-ahead, then follow status until it ends and show the result.",
        "toolCount": 1
    })
}

// ============================================================================
// Agent Coach Kit surface
// ============================================================================

/// The name the coach surface introduces itself with.
pub(crate) const COACH_SERVER_NAME: &str = "agent-coach-kit";

/// `initialize` on the coach surface: Agent Coach Kit's own identity, its
/// coaching instructions, and the component resource.
pub(crate) fn build_coach_initialize_result(
    registry: &ToolRegistry,
    protocol_version: &str,
) -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "listChanged": false }
        },
        "serverInfo": {
            "name": COACH_SERVER_NAME,
            "title": "Agent Coach Kit",
            "version": mcp_types::config::VERSION
        },
        "instructions": domains::coach::COACH_SERVER_INSTRUCTIONS,
        "toolCount": registry.len()
    })
}

/// `server/discover` on the coach surface.
pub(crate) fn build_coach_stateless_discover_result() -> serde_json::Value {
    let mut result = mcp_types::build_stateless_discover_result(Some(
        domains::coach::COACH_SERVER_INSTRUCTIONS.to_string(),
    ));
    if let Some(capabilities) = result
        .get_mut("capabilities")
        .and_then(serde_json::Value::as_object_mut)
    {
        capabilities.insert(
            "resources".to_string(),
            serde_json::json!({ "listChanged": false }),
        );
    }
    result
}

/// `resources/list` on the coach surface: the ChatGPT component.
pub(crate) fn coach_resources_list() -> serde_json::Value {
    serde_json::json!({ "resources": [domains::coach::widget_resource()] })
}

/// `resources/templates/list` on the coach surface.
pub(crate) fn coach_resource_templates_list() -> serde_json::Value {
    serde_json::json!({ "resourceTemplates": [] })
}

/// `resources/read` on the coach surface, or the JSON-RPC error to answer.
pub(crate) fn coach_resource_read(
    params: &serde_json::Value,
) -> std::result::Result<serde_json::Value, (i32, String)> {
    let uri = params
        .get("uri")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| (-32602, "Missing 'uri' parameter".to_string()))?;
    domains::coach::read_widget_resource(uri)
        .ok_or_else(|| (-32002, format!("Resource not found: {uri}")))
}

/// The finalized adapter is advertised only as one complete, tested unit.
/// Adding a future requirement starts false in [`StatelessMcpConformance`]
/// and therefore fails the discovery-teaching gate until both transports are
/// advanced together.
pub(crate) const MCP_2026_STATELESS_CONFORMANCE: StatelessMcpConformance =
    StatelessMcpConformance {
        server_discover: true,
        no_initialize_or_protocol_sessions: true,
        removed_legacy_core_methods: true,
        per_request_protocol_version: true,
        per_request_client_capabilities: true,
        response_server_identity: true,
        result_type: true,
        cacheable_results: true,
        http_header_routing: true,
    };

pub(crate) fn build_review_credential_initialize_result(
    registry: &ToolRegistry,
    protocol_version: &str,
) -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": { "listChanged": false }
        },
        "serverInfo": {
            "name": "contextstream-mcp",
            "version": mcp_types::config::VERSION
        },
        "instructions": "Review credential session: only the `capsule` tool is available (actions `open` and `review_answer`). Call `capsule(action=\"open\")` to open and verify the review packet, then `capsule(action=\"review_answer\", answer=...)` to submit your review.",
        "toolCount": registry.len()
    })
}

pub(crate) fn build_review_credential_stateless_discover_result() -> serde_json::Value {
    mcp_types::build_stateless_discover_result(Some(
        "Review credential session: only the `capsule` tool is available (actions `open` and `review_answer`)."
            .to_string(),
    ))
}

pub(crate) fn build_contextstream_stateless_discover_result() -> serde_json::Value {
    let teaching = stateless_discovery_teaching(
        MCP_PROTOCOL_2026_07_28,
        MCP_2026_STATELESS_CONFORMANCE,
        // Modern clientInfo is self-reported display/debugging metadata. The
        // 2026 schema says servers SHOULD NOT change behavior based on it, so
        // discovery guidance deliberately uses the client-neutral contract.
        None,
    )
    .expect("the advertised MCP 2026 adapter must remain fully conformant");
    let instructions =
        crate::protocol_harness_teaching_enabled().then_some(teaching.rendered_guidance);
    mcp_types::build_stateless_discover_result(instructions)
}

fn json_rpc_protocol_error(id: Option<serde_json::Value>, error: McpProtocolError) -> String {
    let mut error_object = serde_json::json!({
        "code": error.code,
        "message": error.message,
    });
    if let Some(data) = error.data {
        error_object
            .as_object_mut()
            .expect("protocol errors are objects")
            .insert("data".to_string(), data);
    }
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error_object,
    })
    .to_string()
}

pub(crate) fn decorate_stateless_json_rpc_response(response: String, method: &str) -> String {
    if response.is_empty() {
        return response;
    }

    let Ok(mut envelope) = serde_json::from_str::<serde_json::Value>(&response) else {
        return response;
    };
    let Some(result) = envelope.get_mut("result") else {
        return response;
    };
    let original = std::mem::take(result);
    *result = match method {
        "tools/list" => decorate_stateless_cacheable_result(
            original,
            MCP_TOOLS_LIST_TTL_MS,
            McpCacheScope::Private,
        ),
        _ => decorate_stateless_result(original),
    };
    envelope.to_string()
}

/// One stdio message. A notification (no `id`) is never answered (JSON-RPC 2.0
/// section 4.1), and only `notifications/*` ones are acted on, so a request
/// sent without its id runs nothing. A message that is not a request gets
/// `-32600 Invalid Request` with a short reason.
async fn handle_request(
    registry: &Arc<ToolRegistry>,
    client: &Arc<ContextStreamClient>,
    session: &Arc<SessionManager>,
    telemetry: &AgenticTelemetry,
    request: serde_json::Value,
    wire_observation: mcp_tools::wire_tokens::WireTokenObservation,
) -> String {
    if let Some(batch) = request.as_array() {
        return handle_batch(
            registry,
            client,
            session,
            telemetry,
            batch,
            wire_observation,
        )
        .await;
    }
    let Some(message) = request.as_object() else {
        return json_rpc_error(
            None,
            -32600,
            "Invalid Request: a message must be a JSON-RPC object",
        );
    };
    let id = message.get("id").cloned();
    let method = message.get("method").cloned();
    // The stateless (2026-07-28) contract has no client notifications; its
    // own validation answers a message there without an id with -32600.
    let stateless = method.as_ref().and_then(serde_json::Value::as_str) == Some("server/discover")
        || message
            .get("params")
            .is_some_and(has_stateless_protocol_metadata);
    match (method, id) {
        (Some(serde_json::Value::String(_)), _) if stateless => {
            handle_request_message(
                registry,
                client,
                session,
                telemetry,
                request,
                wire_observation,
            )
            .await
        }
        (Some(serde_json::Value::String(method)), None) => {
            if method.starts_with("notifications/") {
                handle_request_message(
                    registry,
                    client,
                    session,
                    telemetry,
                    request,
                    wire_observation,
                )
                .await;
            } else {
                debug!(method = %method, "stdio: ignored a notification for a method that takes requests");
            }
            String::new()
        }
        (Some(serde_json::Value::String(_)), Some(_)) => {
            handle_request_message(
                registry,
                client,
                session,
                telemetry,
                request,
                wire_observation,
            )
            .await
        }
        (_, None) => String::new(),
        (Some(_), id) => json_rpc_error(id, -32600, "Invalid Request: \"method\" must be a string"),
        (None, id) => json_rpc_error(id, -32600, "Invalid Request: missing \"method\""),
    }
}

/// Why a batch member is refused: a batch holds initialize-era requests,
/// notifications and responses only (2025-03-26: initialize "MUST NOT be part
/// of a JSON-RPC batch"; the stateless revision has no batches).
pub(crate) fn batch_member_refusal(member: &serde_json::Value) -> Option<&'static str> {
    let Some(message) = member.as_object() else {
        return Some("Invalid Request: a batch holds JSON-RPC message objects");
    };
    let method = message.get("method").and_then(serde_json::Value::as_str);
    if method == Some("initialize") {
        return Some("Invalid Request: initialize cannot be part of a batch; send it alone");
    }
    if method == Some("server/discover")
        || message
            .get("params")
            .is_some_and(has_stateless_protocol_metadata)
    {
        return Some(
            "Invalid Request: a stateless (2026-07-28) request cannot be part of a batch; send it alone",
        );
    }
    None
}

/// One stdio JSON-RPC batch. MCP 2025-03-26 requires receiving batches and
/// 2025-06-18 removed them; stdio carries no header that tells the two apart,
/// so any initialize-era batch is taken. Each member is answered as if it came
/// alone and the answers go back as one array, or nothing when every member
/// was a notification or a response (JSON-RPC 2.0 section 6).
async fn handle_batch(
    registry: &Arc<ToolRegistry>,
    client: &Arc<ContextStreamClient>,
    session: &Arc<SessionManager>,
    telemetry: &AgenticTelemetry,
    batch: &[serde_json::Value],
    wire_observation: mcp_tools::wire_tokens::WireTokenObservation,
) -> String {
    if let Some(refusal) = mcp_types::batch_size_refusal(batch.len()) {
        return json_rpc_error(None, -32600, &refusal);
    }
    let mut answers = Vec::new();
    for member in batch {
        let answer = match batch_member_refusal(member) {
            Some(reason) => json_rpc_error(member.get("id").cloned(), -32600, reason),
            // A client's response to a server request needs no answer.
            None if member.get("method").is_none()
                && (member.get("result").is_some() || member.get("error").is_some()) =>
            {
                String::new()
            }
            None => {
                Box::pin(handle_request(
                    registry,
                    client,
                    session,
                    telemetry,
                    member.clone(),
                    wire_observation.clone(),
                ))
                .await
            }
        };
        if !answer.is_empty() {
            answers.push(answer);
        }
    }
    if answers.is_empty() {
        String::new()
    } else {
        format!("[{}]", answers.join(","))
    }
}

/// Handle either the initialize-era wire contract or the finalized stateless
/// contract. Merely carrying a protocol-version metadata key opts the request
/// into strict validation; unsupported/future versions never fall back.
async fn handle_request_message(
    registry: &Arc<ToolRegistry>,
    client: &Arc<ContextStreamClient>,
    session: &Arc<SessionManager>,
    telemetry: &AgenticTelemetry,
    request: serde_json::Value,
    wire_observation: mcp_tools::wire_tokens::WireTokenObservation,
) -> String {
    let jsonrpc = request
        .get("jsonrpc")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let id = request.get("id").cloned();
    let method = request
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let params = request
        .get("params")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    if method == "server/discover" && id.is_none() {
        return json_rpc_error(None, -32600, "server/discover requires a request id");
    }

    let stateless_request = method == "server/discover" || has_stateless_protocol_metadata(&params);
    // A message that names a JSON-RPC version must name 2.0 (#368); stdio still
    // takes one that names none.
    if !stateless_request
        && request
            .get("jsonrpc")
            .is_some_and(|version| version.as_str() != Some("2.0"))
    {
        return json_rpc_error(id, -32600, "Invalid Request: \"jsonrpc\" must be \"2.0\"");
    }
    if stateless_request {
        if let Err(error) =
            validate_stateless_jsonrpc_envelope(jsonrpc, id.as_ref(), method.as_str())
        {
            return json_rpc_protocol_error(id, error);
        }
        if let Err(error) = validate_stateless_request(&params) {
            return json_rpc_protocol_error(id, error);
        }
        if let Err(error) = validate_stateless_method_params(&method, &params) {
            return json_rpc_protocol_error(id, error);
        }
        // The stateless tool surface is the configured server surface, never
        // a profile left behind by an earlier initialize-era client.
        registry.apply_initialize_surface_profile(None);
        if matches!(
            method.as_str(),
            "initialize"
                | "notifications/initialized"
                | "ping"
                | "logging/setLevel"
                | "resources/subscribe"
                | "resources/unsubscribe"
        ) {
            return json_rpc_error(
                id,
                -32601,
                &format!("Method not found: {method} is not part of MCP 2026-07-28"),
            );
        }

        if let Some(answer) = off_folder_answer(session, id.as_ref(), &method, &params).await {
            return decorate_stateless_json_rpc_response(answer, &method);
        }

        if method == "tools/call" {
            let tool_name = params.get("name").and_then(serde_json::Value::as_str);
            // A tool the API defines for this caller is not in the registry: the
            // dispatch finds it, and refuses a name nobody has with a reason.
            let available = tool_name.is_some_and(|name| {
                registry.get(name).is_some()
                    || lists_hosted_tools(registry)
                    || (registry.is_router_mode()
                        && matches!(
                            name,
                            "operations" | "execute_operation" | "batch_operations"
                        ))
                    || (registry.is_openai_agentic_surface()
                        && matches!(
                            name,
                            "tool_search" | "execute_operation" | "batch_operations"
                        ))
            });
            if !available {
                return json_rpc_error(id, -32602, "Unknown or missing tool name");
            }
            if let Err(error) = validate_contextstream_meta_tool_arguments(
                tool_name.expect("available tools/call has a name"),
                params.get("arguments").unwrap_or(&serde_json::Value::Null),
            ) {
                return json_rpc_protocol_error(id, error);
            }
        }
    }

    let response = if stateless_request {
        // The outer stdio transport has a process-local bucket for legacy
        // clients. Modern requests override it with a request-unique bucket
        // and discard that bucket after dispatch, so no tool can rely on
        // hidden cross-request transport state. The key still says that the
        // call is this process's one person: without that, every call asked
        // the API again for what the call before it had just read.
        let transient_key = SessionKey::for_local_call(&format!(
            "stdio-stateless-request:{}",
            Uuid::new_v4().simple()
        ));
        let unsuccessful = client.unsuccessful_requests();
        let response = run_with_session_key(transient_key.clone(), || async {
            let response = handle_request_dispatch(
                registry,
                client,
                session,
                telemetry,
                request,
                wire_observation,
            )
            .await;
            if method == "tools/call" {
                session
                    .note_conversation(session_of_a_context_call(&params, &response))
                    .await;
            }
            response
        })
        .await;
        session.discard_transient_state(&transient_key);
        if method == "tools/call" {
            let refused_by_api = client.unsuccessful_requests() != unsuccessful;
            if may_change_a_session_start(&params) || (refused_by_api && call_failed(&response)) {
                session.forget_start();
            } else if call_failed(&response) {
                session.forget_start_without_scope();
            }
        }
        response
    } else if let Some(answer) = off_folder_answer(session, id.as_ref(), &method, &params).await {
        answer
    } else {
        handle_request_dispatch(
            registry,
            client,
            session,
            telemetry,
            request,
            wire_observation,
        )
        .await
    };
    note_call_answered_for_active_gate(&method, &params, &response);
    if stateless_request {
        decorate_stateless_json_rpc_response(response, &method)
    } else {
        response
    }
}

/// The local server's answer to a tool listing or a tool call from a folder
/// where ContextStream is off (`active_gate`): no tools, and one line for a
/// call. Nothing is read or written for either and no request is sent. None
/// when the request is served as usual.
async fn off_folder_answer(
    session: &Arc<SessionManager>,
    id: Option<&serde_json::Value>,
    method: &str,
    params: &serde_json::Value,
) -> Option<String> {
    let gate = crate::active_gate::current()?;
    match method {
        "tools/list" if !gate.session_is_on() => Some(json_rpc_result(
            id.cloned(),
            crate::active_gate::empty_tools_list(),
        )),
        "tools/call" => {
            // The folder the session's last `init` stored: a call that names
            // none follows it.
            let session_folder = session.state().await.folder_path;
            gate.call_is_refused(
                params
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                params.get("arguments").unwrap_or(&serde_json::Value::Null),
                session_folder.as_deref(),
            )
            .then(|| json_rpc_result(id.cloned(), crate::active_gate::refused_call_result()))
        }
        _ => None,
    }
}

/// Whether the client's roots may still say the session's folder: a local
/// server started where that folder is unknown, which has not had the roots
/// yet, serving a client that declares them (`active_gate`).
fn roots_may_decide(method: Option<&str>, params: &serde_json::Value) -> bool {
    crate::active_gate::current().is_some_and(|gate| gate.reads_roots() && !gate.roots_settled())
        && crate::transport::stdio_roots::declares_roots(method, params)
}

/// Tell the local server's gate how an `init` it let through was answered:
/// one that succeeded for a folder that is on ends the refusals that
/// followed a refused `init` (`LocalActiveGate::note_call_answered`).
fn note_call_answered_for_active_gate(method: &str, params: &serde_json::Value, response: &str) {
    if method != "tools/call" {
        return;
    }
    let Some(gate) = crate::active_gate::current() else {
        return;
    };
    let name = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let arguments = params.get("arguments").unwrap_or(&serde_json::Value::Null);
    if !crate::active_gate::is_init_call(name, arguments) {
        return;
    }
    let succeeded = serde_json::from_str::<serde_json::Value>(response).is_ok_and(|answer| {
        answer.get("result").is_some_and(|result| {
            result.get("isError").and_then(serde_json::Value::as_bool) != Some(true)
        })
    });
    gate.note_call_answered(name, arguments, succeeded);
}

/// Dispatch a validated JSON-RPC request through the existing tool surface.
async fn handle_request_dispatch(
    registry: &Arc<ToolRegistry>,
    client: &Arc<ContextStreamClient>,
    session: &Arc<SessionManager>,
    telemetry: &AgenticTelemetry,
    request: serde_json::Value,
    wire_observation: mcp_tools::wire_tokens::WireTokenObservation,
) -> String {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = request
        .get("params")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    debug!("Handling request: method={}", method);

    match method {
        // Started in an off folder: the server says who it is and nothing
        // else. No guidance for tools it does not list, and no request.
        "server/discover" if crate::active_gate::session_is_off() => {
            json_rpc_result(id, mcp_types::build_stateless_discover_result(None))
        }
        "server/discover" if registry.is_review_credential_only() => {
            json_rpc_result(id, build_review_credential_stateless_discover_result())
        }
        "server/discover" if registry.is_coach_surface() => {
            json_rpc_result(id, build_coach_stateless_discover_result())
        }
        // A local server that does not know its session's folder yet, for a
        // client that declares roots: nothing is read ahead before the roots
        // say whether the folder is on (`transport::stdio_roots`). The listing
        // reads what it needs itself.
        "server/discover" if roots_may_decide(Some(method), &params) => {
            let mut result = build_contextstream_stateless_discover_result();
            ask_codex_for_its_folder(&mut result, &params);
            json_rpc_result(id, result)
        }
        "server/discover" => {
            // A stateless client lists tools right after this, with no initialize: read
            // the studio offer and the saved-questions switch now so that listing finds
            // them ready.
            if registry.get(domains::studio::TOOL_NAME).is_some() {
                domains::studio::prefetch(
                    domains::studio::StudioGate::global(),
                    (**client).clone(),
                );
            }
            if registry.get(domains::questions::TOOL_NAME).is_some() {
                domains::questions::prefetch(
                    domains::questions::QuestionsGate::global(),
                    (**client).clone(),
                    session.clone(),
                );
            }
            let mut result = build_contextstream_stateless_discover_result();
            ask_codex_for_its_folder(&mut result, &params);
            json_rpc_result(id, result)
        }

        "resources/list" if registry.is_coach_surface() => {
            json_rpc_result(id, coach_resources_list())
        }
        "resources/templates/list" if registry.is_coach_surface() => {
            json_rpc_result(id, coach_resource_templates_list())
        }
        "resources/read" if registry.is_coach_surface() => match coach_resource_read(&params) {
            Ok(result) => json_rpc_result(id, result),
            Err((code, message)) => json_rpc_error(id, code, &message),
        },

        "initialize" => {
            // Deterministic per-`initialize`: apply the detected profile, or
            // fall back to the registry default so a prior client's
            // auto-detected narrowing can't persist (global-state bleed).
            registry
                .apply_initialize_surface_profile(surface_profile_from_initialize_params(&params));
            let protocol_version = mcp_types::negotiate_legacy_protocol_version(
                params
                    .get("protocolVersion")
                    .and_then(serde_json::Value::as_str),
            );
            if crate::active_gate::session_is_off() {
                // Started in an off folder: the handshake completes, with no
                // guidance for tools that are not listed, nothing read ahead
                // and nothing recorded.
                return json_rpc_result(id, off_folder_initialize_result(protocol_version));
            }
            let review_cred_only = registry.is_review_credential_only();
            if !review_cred_only {
                telemetry.update_initialize_hints(&params).await;
            }
            let mut result = build_legacy_initialize_result(registry, protocol_version, &params);
            // Stdio can tell the client when the Slipstream listing changes (see
            // `slipstream_list_changed_notice`); read the catalog now so the tools/list that
            // follows finds it ready.
            if !review_cred_only && registry.get(domains::slipstream::TOOL_NAME).is_some() {
                result["capabilities"]["tools"]["listChanged"] = serde_json::Value::Bool(true);
                domains::slipstream::prefetch(
                    domains::slipstream::SlipstreamGate::global(),
                    (**client).clone(),
                    session.clone(),
                );
            }
            if !review_cred_only && registry.get(domains::studio::TOOL_NAME).is_some() {
                domains::studio::prefetch(
                    domains::studio::StudioGate::global(),
                    (**client).clone(),
                );
            }
            if !review_cred_only && registry.get(domains::questions::TOOL_NAME).is_some() {
                domains::questions::prefetch(
                    domains::questions::QuestionsGate::global(),
                    (**client).clone(),
                    session.clone(),
                );
            }
            if !review_cred_only {
                ask_codex_for_its_folder(&mut result, &params);
            }
            if !review_cred_only && lists_hosted_tools(registry) {
                result["capabilities"]["tools"]["listChanged"] = serde_json::Value::Bool(true);
                domains::hosted_tools::prefetch(
                    domains::hosted_tools::HostedToolsGate::global(),
                    (**client).clone(),
                    session.clone(),
                );
            }
            if !review_cred_only && crate::readiness_evidence_writes_enabled() {
                let managed_harness = std::env::var("CONTEXTSTREAM_CLIENT")
                    .ok()
                    .and_then(|value| HarnessId::from_alias(&value));
                let exact_harness =
                    crate::agentic_telemetry::exact_initialize_harness(&params, managed_harness);
                let outcome = match exact_harness {
                    Some(harness_id) => {
                        mcp_client::harness_readiness::record_runtime_connected(harness_id)
                    }
                    None => Ok(None),
                };
                match outcome {
                    Ok(Some(_)) => client.spawn_harness_readiness_sync(),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "MCP initialize succeeded, but local connection evidence could not be recorded"
                        );
                    }
                }
            }
            json_rpc_result(id, result)
        }

        "notifications/initialized" => {
            // Client initialized notification - no response needed for notifications
            String::new()
        }

        "tools/list" => {
            let mut tools = contextstream_tools_list(registry, None);
            if !registry.is_review_credential_only() {
                // The listings read at once: one waits for the slower, not the sum.
                let ((), hosted) = tokio::join!(
                    with_slipstream_listing(registry, client, session, None, &mut tools),
                    hosted_tools_entries(registry, client, session),
                );
                for entry in hosted {
                    insert_sorted(&mut tools, entry);
                }
            }
            json_rpc_result(id, serde_json::json!({ "tools": tools }))
        }

        "tools/call" => {
            // Call a tool
            let Some(tool_name) = params.get("name").and_then(|n| n.as_str()) else {
                return json_rpc_error(
                    id,
                    -32602,
                    "Invalid params: tools/call requires \"name\", the tool to run",
                );
            };
            let review_cred_only = registry.is_review_credential_only();
            if review_cred_only && tool_name != "capsule" {
                return json_rpc_error(id, -32602, &unknown_tool_message(registry, tool_name));
            }
            if let Some(message) = mcp_tools::input_shape::tools_call_arguments_error(
                tool_name,
                params.get("arguments"),
            ) {
                return json_rpc_error(id, -32602, &message);
            }
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let include_workflow_contract = is_workflow_help_call(tool_name, &arguments);

            // Auto-init: if session isn't initialized and this isn't the init tool,
            // automatically trigger session init. This is the biggest difference-maker
            // for editors actually using ContextStream effectively.
            if !review_cred_only
                && tool_name != "init"
                && tool_name != "context"
                && !domains::coach::is_coach_tool(tool_name)
                && !registry.is_studio_surface()
                && !session.is_initialized().await
                && !session.start_recently_unreachable()
            {
                debug!(
                    "Auto-init: session not initialized, triggering init before '{}'",
                    tool_name
                );
                if let Some(init_tool) = registry.get("init") {
                    // Build init params from the tool's arguments if they contain
                    // folder_path, otherwise infer from the process cwd.
                    // Track whether the caller *explicitly* supplied a folder vs.
                    // falling back to the process cwd. We still pass a cwd-derived
                    // folder to init (so session scope can resolve), but a
                    // cwd-derived root must NOT trigger auto-indexing: the cwd may
                    // be $HOME, a home ancestor, `/`, or a sensitive dir.
                    let explicit_folder = arguments
                        .get("folder_path")
                        .or_else(|| arguments.get("path"))
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let explicitly_supplied = explicit_folder.is_some();

                    let own_folder = mcp_client::own_folder(&client.config().await);
                    let folder_path = explicit_folder
                        .or_else(|| Some(own_folder?.to_string_lossy().into_owned()));

                    let auto_index =
                        should_auto_init_index(folder_path.as_deref(), explicitly_supplied);

                    // A call over MCP 2026-07-28 has a session state of its
                    // own. What the last start in this process found holds for
                    // it too, unless the call names a folder.
                    let own_state = mcp_client::get_task_session_key()
                        .is_some_and(|key| key != SessionKey::Local);
                    let reuse = own_state && !explicitly_supplied;
                    let taken_up = reuse && session.take_up_start(folder_path.as_deref()).await;

                    let started = if taken_up {
                        Ok(())
                    } else {
                        let mut init_args = serde_json::json!({
                            "folder_path": folder_path,
                            "auto_index": auto_index
                        });
                        // It goes on with the session that the agent has.
                        if let Some(id) = own_state.then(|| session.conversation()).flatten() {
                            init_args["session_id"] = serde_json::Value::String(id);
                        }
                        // Nobody reads this answer: only the scope is wanted.
                        domains::session::run_unseen_start(init_tool.handler.execute(init_args))
                            .await
                            .map(|_| ())
                    };

                    match started {
                        Ok(()) if taken_up => {}
                        Ok(()) => {
                            debug!("Auto-init completed successfully");
                            session.note_start_reached(true);
                            if reuse {
                                session.keep_start(folder_path.as_deref()).await;
                            }
                        }
                        Err(e) => {
                            debug!("Auto-init failed (non-fatal): {}", e);
                            if matches!(
                                e,
                                mcp_types::Error::Network(_) | mcp_types::Error::Timeout(_)
                            ) {
                                session.note_start_reached(false);
                            }
                        }
                    }
                }
            }

            // Handle router mode meta-operations (never on coach or review-credential surfaces)
            if registry.is_router_mode() && !registry.is_coach_surface() && !review_cred_only {
                match tool_name {
                    "operations" => {
                        return handle_router_operations(id, registry, arguments);
                    }
                    "execute_operation" => {
                        let op_includes_structured = include_workflow_contract
                            || matches!(
                                arguments.get("name").and_then(|v| v.as_str()),
                                Some("verify" | "ms_verify")
                            );
                        let context = mcp_tools::wire_tokens::WireResponseContext::stdio_jsonrpc(
                            id.clone(),
                            None,
                            None,
                        )
                        .with_structured_content(op_includes_structured)
                        .with_observation(wire_observation.clone());
                        return mcp_tools::wire_tokens::run_with_wire_response_context(
                            context,
                            handle_router_execute(
                                id,
                                registry,
                                client,
                                session,
                                arguments,
                                telemetry,
                                registry.tool_surface_profile(),
                            ),
                        )
                        .await;
                    }
                    "batch_operations" => {
                        return handle_batch_operations(
                            id,
                            registry,
                            arguments,
                            telemetry,
                            registry.tool_surface_profile(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }

            if registry.is_openai_agentic_surface() {
                match tool_name {
                    "tool_search" => {
                        return handle_tool_search(
                            id,
                            registry,
                            arguments,
                            telemetry,
                            registry.tool_surface_profile(),
                        )
                        .await;
                    }
                    "execute_operation" => {
                        let op_includes_structured = include_workflow_contract
                            || matches!(
                                arguments.get("name").and_then(|v| v.as_str()),
                                Some("verify" | "ms_verify")
                            );
                        let context = mcp_tools::wire_tokens::WireResponseContext::stdio_jsonrpc(
                            id.clone(),
                            None,
                            None,
                        )
                        .with_structured_content(op_includes_structured)
                        .with_observation(wire_observation.clone());
                        return mcp_tools::wire_tokens::run_with_wire_response_context(
                            context,
                            handle_router_execute(
                                id,
                                registry,
                                client,
                                session,
                                arguments,
                                telemetry,
                                registry.tool_surface_profile(),
                            ),
                        )
                        .await;
                    }
                    "batch_operations" => {
                        return handle_batch_operations(
                            id,
                            registry,
                            arguments,
                            telemetry,
                            registry.tool_surface_profile(),
                        )
                        .await;
                    }
                    _ => {}
                }

                if registry.get(tool_name).is_none() && registry.get_operation(tool_name).is_some()
                {
                    telemetry
                        .emit_hidden_direct_call_blocked(
                            registry.tool_surface_profile(),
                            tool_name,
                            AgenticTelemetryInput::from_arguments(&arguments),
                        )
                        .await;
                    return json_rpc_result(
                        id,
                        serde_json::json!({
                            "content": [{
                                "type": "text",
                                "text": format!(
                                    "[ERROR] '{}' is hidden on the adaptive surface. Call tool_search(query=\"...\") first, then execute_operation(name=\"{}\", arguments={{...}}).",
                                    tool_name,
                                    tool_name
                                )
                            }],
                            "isError": true
                        }),
                    );
                }
            }

            // A tool the API defines for this caller runs through its transport.
            let hosted_tool = if registry.get(tool_name).is_none() && lists_hosted_tools(registry) {
                domains::hosted_tools::find(
                    &domains::hosted_tools::HostedToolsGate::global(),
                    client,
                    session,
                    tool_name,
                )
                .await
            } else {
                None
            };

            // A hosted tool's result carries its own structured part (how the run went), which
            // a program is meant to read; review-credential `capsule` responses also carry
            // structured verdict/validation problems when returned, and `verify` / `ms_verify`
            // carries structured tier/escalation/commands diagnostics. The structured parts of the
            // other tools stay off this wire. A coding agent's client gets the text of a check
            // alone (`text_answers::for_a_model`): some of them show their model nothing else
            // where an answer has fields.
            let include_structured = include_workflow_contract
                || hosted_tool.is_some()
                || (review_cred_only && tool_name == "capsule")
                || matches!(tool_name, "verify" | "ms_verify");

            // MCP lists an unknown tool as a protocol error (#368).
            if registry.get(tool_name).is_none() && hosted_tool.is_none() {
                return json_rpc_error(id, -32602, &unknown_tool_message(registry, tool_name));
            }

            let call_title = registry.get(tool_name).map(|tool| {
                contextstream_call_title(
                    &tool.metadata.name,
                    &tool.metadata.title,
                    tool.metadata.annotations.read_only,
                    &arguments,
                )
            });

            let wire_context = mcp_tools::wire_tokens::WireResponseContext::stdio_jsonrpc(
                id.clone(),
                call_title.clone(),
                Some(contextstream_call_icon(tool_name).to_string()),
            )
            .with_structured_content(include_structured)
            .with_observation(wire_observation);
            let tool_call_outcome =
                mcp_tools::wire_tokens::run_with_wire_response_context(wire_context, async {
                    match &hosted_tool {
                        Some(tool) => {
                            Ok(domains::hosted_tools::run(client, session, tool, arguments).await)
                        }
                        None => registry.execute(tool_name, arguments).await,
                    }
                })
                .await;
            match tool_call_outcome {
                Ok(result) => {
                    if !review_cred_only {
                        record_successful_runtime_evidence(
                            client, session, telemetry, tool_name, &result,
                        )
                        .await;
                    }
                    let context = mcp_tools::wire_tokens::WireResponseContext::stdio_jsonrpc(
                        id.clone(),
                        call_title.clone(),
                        Some(contextstream_call_icon(tool_name).to_string()),
                    )
                    .with_structured_content(include_structured);
                    let mut payload =
                        mcp_tools::wire_tokens::tool_result_payload(&result, &context);
                    with_input_required(&mut payload);
                    // A guest trial: its limits become the upgrade result, and at
                    // most one short trial notice rides along (local stdio only).
                    if !review_cred_only {
                        crate::guest_trial::decorate_tool_result(
                            client,
                            &mcp_client::auth::api_base(),
                            tool_name,
                            &mut payload,
                        )
                        .await;
                    }
                    if !review_cred_only {
                        crate::hook_handlers::mid_run_notices::attach_to_tool_result(
                            &mut payload,
                            tool_name,
                            client,
                            session,
                        )
                        .await;
                    }
                    json_rpc_result(id, payload)
                }
                Err(e) => {
                    // A guest trial's credit or project limit becomes the upgrade
                    // result (local stdio only; never echoes the server's text).
                    let guest_limit = if review_cred_only {
                        None
                    } else {
                        crate::guest_trial::limit_result_for_error(
                            &e,
                            &mcp_client::auth::api_base(),
                        )
                        .await
                    };
                    let mut result = if let Some(payload) = guest_limit {
                        payload
                    } else {
                        match &e {
                            mcp_types::Error::InsufficientCredits {
                                required,
                                available,
                                ..
                            } => {
                                let rich = mcp_types::tool::ToolResult::credits_exhausted(
                                    *required, *available,
                                );
                                let content: Vec<serde_json::Value> = rich.content.iter().map(|c| match c {
                                mcp_types::tool::ContentItem::Text { text } => serde_json::json!({"type": "text", "text": text}),
                                mcp_types::tool::ContentItem::Image { data, mime_type } => serde_json::json!({"type": "image", "data": data, "mimeType": mime_type}),
                                mcp_types::tool::ContentItem::Resource { uri, mime_type } => {
                                    let mut r = serde_json::json!({"type": "resource", "uri": uri});
                                    if let Some(mt) = mime_type { r["mimeType"] = serde_json::json!(mt); }
                                    r
                                }
                                link @ mcp_types::tool::ContentItem::ResourceLink { .. } => {
                                    serde_json::to_value(link).unwrap_or_default()
                                }
                            }).collect();
                                serde_json::json!({
                                    "content": content,
                                    "isError": true
                                })
                            }
                            _ => {
                                if e.is_non_blocking_parser_error() {
                                    tracing::debug!(
                                        error = %e,
                                        "suppressed non-blocking ParserError in stdio tool response"
                                    );
                                }
                                serde_json::json!({
                                    "content": [{
                                        "type": "text",
                                        "text": format!("[ERROR] {}", e.user_facing_message())
                                    }],
                                    "isError": true
                                })
                            }
                        }
                    };
                    if let Some(title) = call_title.as_ref() {
                        result["title"] = serde_json::Value::String(title.clone());
                        result["_meta"] = serde_json::json!({
                            "contextstream": {
                                "title": title,
                                "icon": contextstream_call_icon(tool_name),
                            }
                        });
                    }
                    json_rpc_result(id, result)
                }
            }
        }

        "ping" => json_rpc_result(id, serde_json::json!({})),

        _ => {
            // Unknown method
            if method.starts_with("notifications/") {
                // Notifications don't need responses
                String::new()
            } else {
                json_rpc_error(id, -32601, &format!("Method not found: {}", method))
            }
        }
    }
}

/// A stateless call that ended with a question for the person carries it as its result
/// (`resultType: "input_required"`, `inputRequests`, `requestState`; see `mcp_tools::peer`).
pub(crate) fn with_input_required(payload: &mut serde_json::Value) {
    let Some(question) = mcp_tools::peer::current().and_then(|peer| peer.take_input_required())
    else {
        return;
    };
    if let (Some(target), serde_json::Value::Object(fields)) = (payload.as_object_mut(), question) {
        target.extend(fields);
    }
}

/// Decide whether the stdio auto-init should enable background auto-indexing.
///
/// P0 ingestion-containment (defense-in-depth): auto-indexing is only enabled
/// when the caller *explicitly* supplied a folder (via `folder_path`/`path`)
/// AND that folder clears the ingest-containment guard. A folder derived from
/// the process cwd (`explicitly_supplied == false`) may be `$HOME`, a home
/// ancestor, `/`, or a sensitive dir, so it always yields `auto_index: false`.
/// The ingest layer re-checks the root; the operator env opt-in
/// (`CONTEXTSTREAM_ALLOW_BROAD_INGEST=1`) relaxes the guard.
fn should_auto_init_index(folder_path: Option<&str>, explicitly_supplied: bool) -> bool {
    if !explicitly_supplied {
        return false;
    }
    match folder_path {
        Some(path) => mcp_client::validate_ingest_root(
            std::path::Path::new(path),
            &mcp_client::IngestRootOptions::from_env(),
        )
        .is_ok(),
        None => false,
    }
}

fn surface_profile_from_initialize_params(
    params: &serde_json::Value,
) -> Option<ToolSurfaceProfile> {
    // Explicit opt-in always wins (e.g. the agentic eval passes
    // `tool_surface_profile` in the initialize params; Copilot uses the
    // CONTEXTSTREAM_TOOL_SURFACE_PROFILE env / header).
    let explicit = params
        .get("tool_surface_profile")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<ToolSurfaceProfile>().ok());
    if explicit.is_some() {
        return explicit;
    }

    // Infer the surface ONLY from the client/provider *identity*, never from
    // the model name. The model a client runs (e.g. `gpt-5`, `gpt-5.5`,
    // `gpt-5-codex`) does not determine whether its MCP transport can drive
    // the full tool surface. Codex/Fugu run gpt-5* models but are ordinary
    // full-surface clients; matching the `model` field against `"gpt-5"`
    // previously narrowed them to the 13-tool adaptive surface and hid
    // `search`/`memory`/`project`/etc behind discovery meta-tools, so direct
    // calls failed with "unsupported call: <tool>".
    let combined = [
        params.get("client_name").and_then(|v| v.as_str()),
        params.get("provider").and_then(|v| v.as_str()),
        params
            .get("clientInfo")
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();

    if combined.contains("chatgpt") || combined.contains("openai") || combined.contains("responses")
    {
        Some(ToolSurfaceProfile::OpenaiAgentic)
    } else {
        None
    }
}

fn json_rpc_result(id: Option<serde_json::Value>, result: serde_json::Value) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
    .to_string()
}

/// Whether this tool may choose or change the scope, the account or its mode,
/// so that a session started after it finds something else than one before it.
fn may_change_a_session_start(params: &serde_json::Value) -> bool {
    matches!(
        params
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
        "init"
            | "account"
            | "workspace"
            | "project"
            | "delete"
            | "execute_operation"
            | "batch_operations"
    )
}

/// The session a `context` call named as the agent's own, once it was
/// answered. What `init` opens is in the state of its call.
fn session_of_a_context_call<'a>(params: &'a serde_json::Value, response: &str) -> Option<&'a str> {
    let is_context = params.get("name").and_then(serde_json::Value::as_str) == Some("context");
    let named = params.pointer("/arguments/session_id")?.as_str()?;
    (is_context && !call_failed(response)).then_some(named)
}

/// The session of the Claude Code that this server was started by, which its
/// calls do not name. `None` for another client.
fn claude_codes_session(
    client_name: Option<&str>,
) -> Option<mcp_client::host_session::HostSession> {
    let client = client_name.and_then(HarnessId::from_client_hint);
    (client == Some(HarnessId::ClaudeCode))
        .then(crate::hook_handlers::process_session::of_this_process)
        .flatten()
}

/// Whether a tools/call was answered with an error, of the protocol or of the
/// tool.
fn call_failed(response: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(response).map_or(true, |response| {
        response.get("error").is_some()
            || response.pointer("/result/isError") == Some(&serde_json::Value::Bool(true))
    })
}

/// What a tools/call naming a tool this session does not have is told: MCP
/// lists unknown tools as protocol errors (-32602), and the answer says where
/// the tools are and which listed names are close (#368).
pub(crate) fn unknown_tool_message(registry: &ToolRegistry, name: &str) -> String {
    let wanted = name.trim().to_ascii_lowercase();
    let mut close: Vec<&str> = registry
        .names()
        .into_iter()
        .filter(|candidate| {
            let candidate = candidate.to_ascii_lowercase();
            wanted.len() >= 3
                && candidate.len() >= 3
                && (candidate.contains(&wanted) || wanted.contains(&candidate))
        })
        .collect();
    // Names that go on from what was typed come first (`memory_create` →
    // `memory_create_doc`), then names it holds (`memory`).
    close.sort_unstable_by_key(|candidate| {
        (
            !candidate.to_ascii_lowercase().starts_with(&wanted),
            *candidate,
        )
    });
    close.truncate(3);
    let mut message = format!("Unknown tool: {name}. tools/list shows the tools this session has.");
    if !close.is_empty() {
        let names: Vec<String> = close.iter().map(|name| format!("`{name}`")).collect();
        message.push_str(&format!(" Did you mean {}?", names.join(", ")));
    }
    message
}

fn json_rpc_error(id: Option<serde_json::Value>, code: i32, message: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
    .to_string()
}

// ============================================================================
// Router Mode Handlers
// ============================================================================

/// Handle router mode `operations` call.
fn handle_router_operations(
    id: Option<serde_json::Value>,
    registry: &Arc<ToolRegistry>,
    arguments: serde_json::Value,
) -> String {
    let category = arguments.get("category").and_then(|c| c.as_str());
    let format = arguments
        .get("format")
        .and_then(|f| f.as_str())
        .unwrap_or("grouped");

    let operations = registry.list_operations();

    // Filter by category if specified
    let filtered: Vec<_> = operations
        .iter()
        .filter(|op| {
            if let Some(cat) = category {
                op.metadata.category.as_str().eq_ignore_ascii_case(cat)
            } else {
                true
            }
        })
        .collect();

    let result = match format {
        "minimal" => {
            let names: Vec<&str> = filtered
                .iter()
                .map(|op| op.metadata.name.as_str())
                .collect();
            serde_json::json!({
                "operations": names,
                "count": names.len()
            })
        }
        "full" => {
            let ops: Vec<serde_json::Value> = filtered
                .iter()
                .map(|op| {
                    serde_json::json!({
                        "name": op.metadata.name,
                        "description": op.metadata.description,
                        "category": op.metadata.category.as_str(),
                        "inputSchema": op.input_schema
                    })
                })
                .collect();
            serde_json::json!({
                "operations": ops,
                "count": ops.len()
            })
        }
        _ => {
            // Grouped by category
            let mut groups: std::collections::HashMap<String, Vec<serde_json::Value>> =
                std::collections::HashMap::new();

            for op in &filtered {
                let cat = op.metadata.category.as_str().to_string();
                groups.entry(cat).or_default().push(serde_json::json!({
                    "name": op.metadata.name,
                    "description": op.metadata.description
                }));
            }

            serde_json::json!({
                "operations": groups,
                "count": filtered.len()
            })
        }
    };

    let text = serde_json::to_string_pretty(&result).unwrap_or_default();
    json_rpc_result(
        id,
        serde_json::json!({
            "content": [{
                "type": "text",
                "text": text
            }],
            "isError": false
        }),
    )
}

async fn handle_tool_search(
    id: Option<serde_json::Value>,
    registry: &Arc<ToolRegistry>,
    arguments: serde_json::Value,
    telemetry: &AgenticTelemetry,
    surface_profile: ToolSurfaceProfile,
) -> String {
    let started = Instant::now();
    let telemetry_input = AgenticTelemetryInput::from_arguments(&arguments);
    let query = match arguments.get("query").and_then(|q| q.as_str()) {
        Some(query) if !query.trim().is_empty() => query.trim(),
        _ => {
            return json_rpc_result(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": "[ERROR] Missing 'query' parameter"
                    }],
                    "isError": true
                }),
            );
        }
    };

    let category = arguments.get("category").and_then(|c| c.as_str());
    let limit = arguments
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(8);

    let matches = registry.search_catalog(query, category, limit);
    telemetry
        .emit_tool_search(
            surface_profile,
            query,
            matches.len(),
            started.elapsed(),
            telemetry_input,
        )
        .await;
    let text = serde_json::to_string_pretty(&serde_json::json!({
        "query": query,
        "count": matches.len(),
        "matches": matches
    }))
    .unwrap_or_default();

    json_rpc_result(
        id,
        serde_json::json!({
            "content": [{
                "type": "text",
                "text": text
            }],
            "isError": false
        }),
    )
}

async fn handle_batch_operations(
    id: Option<serde_json::Value>,
    registry: &Arc<ToolRegistry>,
    arguments: serde_json::Value,
    telemetry: &AgenticTelemetry,
    surface_profile: ToolSurfaceProfile,
) -> String {
    let started = Instant::now();
    let telemetry_input = AgenticTelemetryInput::from_arguments(&arguments);
    let operations = match arguments.get("operations").and_then(|ops| ops.as_array()) {
        Some(ops) if !ops.is_empty() => ops,
        _ => {
            return json_rpc_result(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": "[ERROR] Missing or empty 'operations' array"
                    }],
                    "isError": true
                }),
            );
        }
    };

    if let Some(name) = batch_operation_requiring_direct_wire_accounting(&arguments) {
        let metric_operation = match name {
            "context" => "context",
            _ => "search",
        };
        metrics::counter!(
            "mcp_wire_tokenizer_batch_rejected_total",
            "transport" => "stdio",
            "operation" => metric_operation,
        )
        .increment(1);
        return json_rpc_result(
            id,
            serde_json::json!({
                "content": [{
                    "type": "text",
                    "text": batch_wire_accounting_rejection_message(name)
                }],
                "isError": true
            }),
        );
    }

    let mut results = Vec::with_capacity(operations.len());
    let mut operation_names = Vec::with_capacity(operations.len());
    for op in operations {
        let Some(name) = op.get("name").and_then(|v| v.as_str()) else {
            return json_rpc_result(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": "[ERROR] Each operation requires a 'name'"
                    }],
                    "isError": true
                }),
            );
        };
        operation_names.push(name.to_string());

        let args = op
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        if let Some(tool) = registry.get(name) {
            if !tool.metadata.annotations.read_only || tool.metadata.annotations.destructive {
                return json_rpc_result(
                    id,
                    serde_json::json!({
                        "content": [{
                            "type": "text",
                            "text": format!("[ERROR] '{}' is not eligible for batch_operations because it is not read-only.", name)
                        }],
                        "isError": true
                    }),
                );
            }
            match tool.handler.execute(args).await {
                Ok(result) => results.push(serde_json::json!({
                    "name": name,
                    "call_mode": "direct",
                    "result": result
                })),
                Err(err) => {
                    telemetry
                        .emit_batch_operations(
                            surface_profile,
                            &operation_names,
                            started.elapsed(),
                            results.len(),
                            telemetry_input.clone(),
                        )
                        .await;
                    if err.is_non_blocking_parser_error() {
                        tracing::debug!(
                            error = %err,
                            "suppressed non-blocking ParserError in stdio batch response"
                        );
                    }
                    return json_rpc_result(
                        id,
                        serde_json::json!({
                            "content": [{
                                "type": "text",
                                "text": format!("[ERROR] {} failed: {}", name, err.user_facing_message())
                            }],
                            "isError": true
                        }),
                    );
                }
            }
        } else if let Some(operation) = registry.get_operation(name) {
            if !operation.metadata.annotations.read_only
                || operation.metadata.annotations.destructive
            {
                return json_rpc_result(
                    id,
                    serde_json::json!({
                        "content": [{
                            "type": "text",
                            "text": format!("[ERROR] '{}' is not eligible for batch_operations because it is not read-only.", name)
                        }],
                        "isError": true
                    }),
                );
            }
            match registry.execute_operation(name, args).await {
                Ok(result) => results.push(serde_json::json!({
                    "name": name,
                    "call_mode": "execute_operation",
                    "result": result
                })),
                Err(err) => {
                    telemetry
                        .emit_batch_operations(
                            surface_profile,
                            &operation_names,
                            started.elapsed(),
                            results.len(),
                            telemetry_input.clone(),
                        )
                        .await;
                    if err.is_non_blocking_parser_error() {
                        tracing::debug!(
                            error = %err,
                            "suppressed non-blocking ParserError in stdio batch response"
                        );
                    }
                    return json_rpc_result(
                        id,
                        serde_json::json!({
                            "content": [{
                                "type": "text",
                                "text": format!("[ERROR] {} failed: {}", name, err.user_facing_message())
                            }],
                            "isError": true
                        }),
                    );
                }
            }
        } else {
            return json_rpc_result(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": format!("[ERROR] Unknown tool or operation: {}", name)
                    }],
                    "isError": true
                }),
            );
        }
    }

    telemetry
        .emit_batch_operations(
            surface_profile,
            &operation_names,
            started.elapsed(),
            results.len(),
            telemetry_input,
        )
        .await;
    json_rpc_result(
        id,
        serde_json::json!({
            "content": [{
                "type": "text",
                "text": format!("Executed {} batched read-only operations.", results.len())
            }],
            "structuredContent": {
                "count": results.len(),
                "results": results
            },
            "isError": false
        }),
    )
}

/// Context/search own per-call semantic budgets and exact-token rollout
/// decisions. Combining either inside `batch_operations` has no unambiguous
/// single target for the outer response, so fail closed before any operation
/// executes. Direct calls and `execute_operation` both install a concrete wire
/// transport and remain supported.
pub(crate) fn batch_operation_requiring_direct_wire_accounting(
    arguments: &serde_json::Value,
) -> Option<&str> {
    arguments
        .get("operations")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|operation| operation.get("name").and_then(serde_json::Value::as_str))
        .find(|name| matches!(*name, "context" | "search"))
}

pub(crate) fn batch_wire_accounting_rejection_message(name: &str) -> String {
    format!(
        "[ERROR] '{name}' requires a direct tool call (or execute_operation) so ContextStream can enforce one exact whole-wire token budget; it is not eligible for batch_operations."
    )
}

/// Handle router mode `execute_operation` call.
async fn handle_router_execute(
    id: Option<serde_json::Value>,
    registry: &Arc<ToolRegistry>,
    client: &ContextStreamClient,
    session: &SessionManager,
    arguments: serde_json::Value,
    telemetry: &AgenticTelemetry,
    surface_profile: ToolSurfaceProfile,
) -> String {
    let started = Instant::now();
    let telemetry_input = AgenticTelemetryInput::from_arguments(&arguments);
    let op_name = match arguments.get("name").and_then(|n| n.as_str()) {
        Some(n) => n,
        None => {
            return json_rpc_result(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": "[ERROR] Missing 'name' parameter"
                    }],
                    "isError": true
                }),
            );
        }
    };

    let op_args = arguments
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let query = op_args
        .get("query")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    match registry.execute_operation(op_name, op_args).await {
        Ok(result) => {
            record_successful_runtime_evidence(client, session, telemetry, op_name, &result).await;
            telemetry
                .emit_execute_operation(
                    surface_profile,
                    op_name,
                    query.as_deref(),
                    started.elapsed(),
                    Some(&result),
                    telemetry_input,
                )
                .await;
            let context = mcp_tools::wire_tokens::current_wire_response_context();
            json_rpc_result(
                id,
                mcp_tools::wire_tokens::tool_result_payload(&result, &context),
            )
        }
        Err(e) => {
            telemetry
                .emit_execute_operation(
                    surface_profile,
                    op_name,
                    query.as_deref(),
                    started.elapsed(),
                    None,
                    telemetry_input,
                )
                .await;
            if e.is_non_blocking_parser_error() {
                tracing::debug!(
                    error = %e,
                    "suppressed non-blocking ParserError in stdio execute_operation response"
                );
            }
            json_rpc_result(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": format!("[ERROR] {}", e.user_facing_message())
                    }],
                    "isError": true
                }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exec_after_an_update_runs_the_file_on_disk_not_the_replaced_one() {
        // On Linux, once the update has renamed the new binary over the running
        // one, current_exe() names "<path> (deleted)", which does not exist.
        assert_eq!(
            binary_to_exec(std::path::PathBuf::from(
                "/home/user/.local/bin/contextstream-mcp (deleted)"
            )),
            std::path::PathBuf::from("/home/user/.local/bin/contextstream-mcp")
        );
        assert_eq!(
            binary_to_exec(std::path::PathBuf::from("/opt/cs/contextstream-mcp")),
            std::path::PathBuf::from("/opt/cs/contextstream-mcp")
        );
    }
    use mcp_types::MCP_PROTOCOL_2024_11_05;

    #[test]
    fn limited_initialize_answer_says_tools_may_change() {
        let response = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"tools":{"listChanged":false}},"protocolVersion":"2024-11-05"}}"#;
        let rewritten = with_tools_list_changed(response).expect("an initialize answer");
        let value: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(
            value["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
        assert_eq!(value["result"]["protocolVersion"], "2024-11-05");
        // Anything else is left alone.
        assert!(with_tools_list_changed(r#"{"jsonrpc":"2.0","id":1,"error":{}}"#).is_none());
    }

    #[test]
    fn a_switch_is_only_made_when_account_asked_for_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let config = Config {
            api_key: None,
            jwt: None,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = crate::limited_mode::build_limited_registry(&config, session.clone());
        let telemetry = AgenticTelemetry::new(client.clone(), session.clone());
        let shared = SharedStack::new(StdioStack {
            registry: Arc::new(registry),
            client: Arc::new(client),
            session,
            telemetry,
        });
        let switch = LimitedSwitch::default();
        let _ = crate::limited_mode::take_full_mode_request();
        assert!(!rt.block_on(switch_to_full_stack_if_requested(&shared, &switch)));
        assert!(!switch.switched.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(shared.current().registry.len(), 2);
    }

    fn test_registry(mut config: Config) -> ToolRegistry {
        config.api_key = Some("test-api-key".to_string());
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        build_registry(&config, client, session)
    }

    fn tool_by_name<'a>(tools: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
    }

    #[test]
    fn only_real_successes_are_eligible_for_runtime_readiness() {
        use mcp_types::tool::ToolResult;

        assert_eq!(
            successful_runtime_evidence(
                "init",
                &ToolResult::text("initialized"),
                Some(Uuid::parse_str("00000000-0000-4000-8000-000000000042").unwrap())
            ),
            Some(SuccessfulRuntimeEvidence::Grounded(
                ReadinessEvidenceSource::InitTool
            ))
        );
        assert_eq!(
            successful_runtime_evidence("init", &ToolResult::text("initialized"), None),
            None,
            "verified grounding requires a resolved caller-partitioned session scope"
        );
        assert_eq!(
            successful_runtime_evidence(
                "context",
                &ToolResult::text("grounded"),
                Some(Uuid::nil())
            ),
            None,
            "a nil scope identifier is not grounding evidence"
        );
        assert_eq!(
            successful_runtime_evidence(
                "context",
                &ToolResult::text("[AUTH_REQUIRED] Authentication required"),
                Some(Uuid::new_v4())
            ),
            None
        );
        assert_eq!(
            successful_runtime_evidence(
                "search",
                &ToolResult::text("[SETUP_REQUIRED] Run setup first"),
                Some(Uuid::new_v4())
            ),
            None
        );
        assert_eq!(
            successful_runtime_evidence("search", &ToolResult::text("Found 3 results"), None),
            Some(SuccessfulRuntimeEvidence::InferredPractice)
        );
        assert_eq!(
            successful_runtime_evidence(
                "tool_search",
                &ToolResult::text("Found 3 tools"),
                Some(Uuid::new_v4())
            ),
            None,
            "catalog discovery is not evidence of code-search-first behavior"
        );
        assert_eq!(
            successful_runtime_evidence(
                "search",
                &ToolResult::error("backend unavailable"),
                Some(Uuid::new_v4())
            ),
            None
        );
    }

    const V0_5_62_BROAD_TOOL_NAMES: &[&str] = &[
        "account",
        // `slipstream` is listed per caller (with_slipstream_listing), so it is
        // not in the registry's own listing.
        "answer",
        "capsule",
        "capture_plan",
        "context",
        "coordination",
        // #330: the irreversible actions of the multi-action tools.
        "delete",
        "entity",
        "feed",
        "graph",
        "graph_read",
        "help",
        "init",
        "instruct",
        "integration",
        "media",
        "memory",
        "memory_complete_todo",
        "memory_create_doc",
        "memory_create_event",
        "memory_create_task",
        "memory_create_todo",
        // Wave 3b: the typed decisions read alias joined the consolidated
        // surface. It was already registered but unreachable in the default
        // (consolidated) mode, so no client loses a tool by this addition.
        "memory_decisions",
        "memory_delete_doc",
        // #330: the read-only twins are listed for every client, so reads run
        // without confirmation. Additions only; no tool is removed.
        "memory_read",
        "memory_update_doc",
        "memory_update_task",
        // Live run progress (plan loops contract v1.3): a new tool; no
        // existing tool changes for it.
        "progress",
        "project",
        "project_read",
        "qa",
        // `questions` is listed per caller (questions_listing_entry: only where
        // saved questions are switched on for the caller's workspace), so it is
        // not in the registry's own listing.
        "reminder",
        "search",
        "session",
        "session_capture",
        "session_capture_lesson",
        "session_read",
        "session_remember",
        "skill",
        "vcs",
        "verify",
        "workspace",
        "workspace_read",
    ];

    const V0_5_62_ROUTER_TOOL_NAMES: &[&str] = &["account", "execute_operation", "operations"];

    const V0_5_62_OPENAI_AGENTIC_TOOL_NAMES: &[&str] = &[
        "answer",
        "batch_operations",
        "capsule",
        "context",
        "delete",
        "execute_operation",
        "graph_read",
        "help",
        "init",
        "instruct",
        "media",
        "memory",
        "memory_read",
        "project",
        "project_read",
        "search",
        "session",
        "session_read",
        "tool_search",
        "workspace",
        "workspace_read",
    ];

    // SHA-256 of each v0.5.62 broad-surface input schema after recursively
    // removing prose-only `description` fields and canonicalizing object key
    // order. This keeps copy improvements compatible while detecting removed
    // parameters, changed types/required fields, and enum drift.
    // Current broad-tool input contracts. Most entries remain the v0.5.62
    // baseline; entries intentionally advance when an additive, versioned
    // input capability is added. They also advanced when the portable schema
    // stopped advertising boolean `additionalProperties` (Gemini SDK and
    // OpenAPI `parameters` compatibility); no parameter, type or enum moved.
    const EXPECTED_BROAD_SCHEMA_CONTRACTS: &[(&str, &str)] = &[
        (
            "account",
            "bcc1734e7d02906eebda146b502e0c27065acb2186e4599d2de959a45d994b15",
        ),
        (
            "answer",
            "ec32ea69a7dc93013c520ade4df538f8b13cdf4bf0012253cb27ec39053940af",
        ),
        (
            // #330: the irreversible actions of capsule, entity, feed, instruct,
            // media, memory, project, qa, session, skill, vcs and workspace left
            // their action enums for `delete` (#334: the old names are refused,
            // and parameters only those actions took left with them).
            // Live Capsule: actions live and live_read, with live_read's page,
            // path, start_line, end_line, query, kind, item_id and unlock_key.
            // Review Capsule: actions review_answer, review_answers,
            // review_credential, plus review, part, answer, reviewer,
            // allow_answer, expires_in_hours and max_answers. Action schedule
            // and its cron and refresh_shares are no longer offered (nothing
            // runs capsule schedules).
            "capsule",
            "5f801761e980fea4995e1336610ef5c2fb716eda8ca9dbf8cc35e84d81a3e00b",
        ),
        (
            "capture_plan",
            "cf9587bd213efc36da69376cd37efaa8ce6aecca63d2d402aa5bc56bad0cef6d",
        ),
        (
            "context",
            "9a5d33c91956c863976d4644f0fe59b3065905bab2fb138bb3c84bb066ef97db",
        ),
        (
            // Advanced in Wave 4b: `kind` became a validated enum
            // (decision|constraint|warning|insight|blocker|request|handoff|note)
            // so an invalid kind fails client-side instead of round-tripping.
            // Coordination v2: action=reply with `message`, and `metadata`
            // (git branch/commit) on check_in as judge evidence.
            // Coordination v3: additive actions (agents, set_title, register,
            // messages, send, route_preview, read) and cross-device / role /
            // smart-routing / team-policy / member-preference fields.
            // Then action=queue: the cards people gave the agent.
            "coordination",
            "5ee7529d0256137194aaa42917bbe3bf3af91507ed5c4fa82a2a0ea5d39ae4b2",
        ),
        (
            // The delete surface includes contact, audience, segment and template erasure.
            "delete",
            "0d1dfd3a54dd5ab1205539a3034e80234901de27eb2de41e04585325a4215782",
        ),
        (
            // Advanced for tickets 2c0e695e and 9e5c9232: `target_project`
            // (a project name) was added, and `kind` lost `discussion`, which
            // mapped to an API route that never existed, so every call failed.
            "entity",
            "46ebf5d32e9ef66d931303dd0aea9b9da01bb9b5d156e77f8154355ce2204860",
        ),
        (
            "feed",
            "ff8a4876fecdbfa7732d298a19c788ac2f42f2d149bdfa3c65aa85a25f2aa942",
        ),
        (
            // Wave 4 additive action: `pr_brief` (`changed_files`, `pull_number`).
            // Wave 5 additive action: `hotspots` (risk-weighted code & knowledge hotspots).
            // Wave 9 additive write action: `resolve_contradiction` (`relation_id`, `resolution`, `reason`, `trigger_drift_scan`).
            // Wave 10 additive write action: `resolve_drift` (`finding_id`, `status` or `resolution`).
            // Additive optional `is_personal` (entity_upsert's visibility).
            "graph",
            "dc10c15bda3572b0b10639f1c6e09ff09441fc543cb57e86e01554cff2f457be",
        ),
        (
            // Read-only twin of `graph` (readOnlyHint: true) exposing pure-read
            // code, knowledge, lineage, meeting_brief, universal_impact, entity_search,
            // cross_project, health_digest, pr_brief & hotspots actions without approval
            // prompts and refusing `code_drift` refresh=true, `resolve_contradiction`, and `resolve_drift`.
            // Carries the tool's additive optional `is_personal` (read by no read action).
            "graph_read",
            "81d067ac030a3077bb01b7b953bed15ef49ceb8b0343f3b7372636e9a6138edc",
        ),
        (
            // Advanced when the `feeds` bundle joined the `bundle` enum, and
            // again when `reference` joined `action` with its `topic`
            // parameter (additive; every earlier value is still accepted).
            "help",
            "fcdb98d27bdbe43e4fba432a0c3665fea21f96d0abacef750288ee60b2f7b400",
        ),
        (
            "init",
            "1e39a5f053c429effeece07a41e269d3915c3944d7480636c3b126ca53732bb3",
        ),
        (
            "instruct",
            "86a3a4c9b1fd4c2ba58711cf0979c2ddec7ede49ad3716d3eec229a303e1aa27",
        ),
        (
            // Additive: connected-app actions (apps, find, read,
            // capabilities, edit), their fields (session_id is the id init
            // returned, for clients that keep no state), and the runtime
            // providers (microsoft, google_workspace, dropbox, box).
            "integration",
            "fa584db2acb26aa9f26584b17e8e2bf3369c2107803054b3da68c4099dc52d4f",
        ),
        (
            // Additive: hosted client-side upload actions (upload_url,
            // complete_upload), update action, and optional upload/update
            // fields (filename, size_bytes, mime_type, title, description,
            // is_personal). Every earlier action and field remains accepted.
            "media",
            "8f2495c8243d79e33dd93ba8b3af9f48fb61fd6dfb769ae7187d4d91315424b6",
        ),
        (
            // Advanced in Wave 3b: additive typed-decision inputs (sort,
            // status, since, offset, source, rationale, alternatives,
            // confidence, supersedes, decision_id, decision_action,
            // successor_id) plus the `create_decision` / `decision_action`
            // enum values. Every earlier field and action still accepted.
            // Later: `decision_action` also takes `kept` and `broken`, with
            // the `url` of the pull request the report is about.
            "memory",
            "10bce93b16f10b94ef89a6591cb77687026ef0d3560fb12a7fd87cde9254e134",
        ),
        (
            "memory_complete_todo",
            "6f551cea8459b8cc674ac3462e5e88d2dff0050f4f00acad7400bb7059fb7c23",
        ),
        (
            "memory_create_doc",
            "2dd3282d3c74b74e7d86645454630f90ae712d533b2ed0a2b6f6827d3a169252",
        ),
        (
            "memory_create_event",
            "743397fbdca79341bbd446d447057053643b03c597695d45c26a6c1f70740acd",
        ),
        (
            "memory_create_task",
            "4dc2bd200c782baf7806ed136467b825963371f5c273d5462665d22d2c190248",
        ),
        (
            "memory_create_todo",
            "b4f7e55f82c743d0d1b400800c070e055bff4ffe84bc38e979af11e6d4a190c6",
        ),
        (
            // New row in Wave 3b: `memory_decisions` was registered but
            // unreachable in consolidated mode; it now reaches the surface.
            "memory_decisions",
            "0eadd6ef4f7be8ce02d07eda664ec31c66c5127aa94492fbcd30a6cd5639a08b",
        ),
        (
            "memory_delete_doc",
            "a7e9172ec0cb3d3f14889a92bf1d0c196d7d345647a04b3b7964e46485a5a7c1",
        ),
        (
            // New rows for #330: the read-only twins are listed for every client.
            "memory_read",
            "b3c8a20513aa0973e32ec803415fa78d193da97c0bf391eb213e68c038fcec25",
        ),
        (
            // Advanced for `is_personal` on doc updates (ticket 4454bb26):
            // optional boolean only; without it the schema matches the
            // previous contract (is_personal_only_adds_to_memory_update_doc_schema).
            "memory_update_doc",
            "f693c7901065cfcb2ed392d2c85ff90816270986d070932ba0562d04af07c123",
        ),
        (
            "memory_update_task",
            "afbb3233e8a5d08967ea18f4c6da6e9ee2d0f36e492a6faf12348c69ccbee025",
        ),
        (
            // New row for plan loops contract v1.3: the live progress tool
            // (report, get, list). No argument is required.
            "progress",
            "a1401865aa6858088725fda8f5d200f87d0d563d1929e8e87e5c1c661c7f8039",
        ),
        (
            // Additive: action=working_set with `add`, `remove` and `clear`
            // (related projects for cross-project work). Every earlier field
            // and action still accepted. Additive: `offset` for list (#381).
            "project",
            "9cbec6447e03f50e67f9b84fe3590dd4506cce905859d6198fc7390f9bb55d6d",
        ),
        (
            // #325: without `recent_changes`, which the hosted gateway refuses.
            // Additive: `offset` for list (#381).
            "project_read",
            "0ff0c97b3a5b7cc9d81e7f7d6b31efb9d0cb79886fa85ff96531d59731105e45",
        ),
        (
            "qa",
            "e4716ffb4e7f26147df700a3d38cd799139bfccc36958a7825e115c60bf18098",
        ),
        (
            // New row for saved questions: the `questions` tool; `action` is
            // required. Advanced for `export`, write-back's `attribute`,
            // `templates`, a trial's `model`, a run's `document`, the
            // nightly watch (`watch`, `checks`, `take_check` with `check_id`)
            // and the decision tables (`tables`); additive only
            // (later_inputs_only_add_to_the_questions_schema).
            "questions",
            "1a663a2946cf6d92e9e2fc76d44689455c7e8866e999d6064d0dfbb150f202b9",
        ),
        (
            "reminder",
            "fd547c393406f274c9b25aab9c626f569904febf4d1e5cb3902372d30764df94",
        ),
        (
            "search",
            "35f2a4daf9aebfbd96033da85e20345a0fc06c594515b008d4929c49441fcdc6",
        ),
        (
            // Advanced in Wave 3b: additive inputs (successor_id, rationale,
            // alternatives, scope, confidence, supersedes) plus the
            // `supersede_lesson` action value. Additive only.
            // Advanced for plan loops (contract v1.2): seven loop actions and
            // their inputs. Additive only: without them it is Wave 3b's
            // contract (plan_loop_inputs_only_add_to_the_session_schemas).
            // Advanced for the tickets on a loop (contract v1.3):
            // attach_ticket, detach_ticket, loop_tickets and their inputs
            // (ticket_id, create), and `channel` for start_loop. Additive
            // only: without them it is the v1.2 contract
            // (loop_ticket_inputs_only_add_to_the_session_schemas).
            // Advanced for `is_personal` on the captures, which the API
            // accepts and the tool dropped. Additive only
            // (is_personal_only_adds_to_the_capture_schemas).
            // Advanced for a team as a loop ticket's assignee: `team` joins
            // `create.assignees[].entity_type`, as the API takes it. Additive
            // only (a_team_assignee_only_adds_to_the_loop_ticket_schemas).
            "session",
            "8a4b30126d8332181735686dbcc1dd5e8d9b09395577b75a5f616f27e5315c12",
        ),
        (
            // Advanced for `is_personal`, as for `session`, then for
            // `rationale` and `alternatives`. Additive only
            // (a_reason_only_adds_to_the_session_capture_schema).
            "session_capture",
            "997d0fbfde728875695e6c5a2a078ebab674ffaef15054bf93469de8cf47d381",
        ),
        (
            // Advanced for `is_personal`, as for `session`.
            "session_capture_lesson",
            "3ffb8d6de86ad71bf96f1375c38d269c633899a2837833922f6f420d7d1db0b3",
        ),
        (
            // Advanced for plan loops: loop_status and list_loops, and the
            // loop inputs. Additive only, as for `session`.
            // Advanced for the tickets on a loop: loop_tickets and the two
            // ticket inputs, and `channel`. Additive only, as for `session`.
            // Advanced for `is_personal`, which a twin lists as its tool does.
            // Advanced for the `team` assignee type, as for `session`.
            "session_read",
            "2146249e48fbbeef30b06f38aad8413e797848730890ab835a68fb838329d73d",
        ),
        (
            "session_remember",
            "ce9f7f241962d6a22bb010c063ae74a13ddcc7e02106f0cd6e8bfba0aca7f0e4",
        ),
        (
            "skill",
            "34721b108bf4f8c4a19912de3374c61d3d223df713e1d723ed0f8a0751381083",
        ),
        (
            "vcs",
            "7c3fb5e6aedda38da89c1384c341d4d05dbd15ba7445439f4301836170aea3a6",
        ),
        (
            // Phase 2.1 graph-driven smart target selection (`verify` / `ms_verify`).
            "verify",
            "98912a239d56b151b8789985dea72b5c5469a8b2647be8fe6b1706561ad454d9",
        ),
        (
            "workspace",
            "f2f1783f5d0202bfe5c6954c5bef641e091e66e87c04438a3c370f7639723bdc",
        ),
        (
            "workspace_read",
            "9c9ff0e005c9455a45d050c1127eac156f74553b5e80e7fc1655522e779fca34",
        ),
    ];

    fn listed_names(tools: &[serde_json::Value]) -> Vec<&str> {
        tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect()
    }

    /// The registry's listing with `questions` as `questions_listing_entry` adds it for
    /// a caller whose workspace has saved questions switched on, on the surfaces that
    /// serve it.
    fn tools_with_questions(registry: &ToolRegistry) -> Vec<serde_json::Value> {
        let mut tools = contextstream_tools_list(registry, None);
        if let Some(tool) = registry.get(domains::questions::TOOL_NAME) {
            insert_sorted(&mut tools, contextstream_tool_list_entry(tool));
        }
        tools
    }

    fn canonical_schema_contract(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(object) => {
                let mut entries: Vec<_> = object
                    .iter()
                    .filter(|(key, _)| key.as_str() != "description")
                    .collect();
                entries.sort_by_key(|(key, _)| *key);

                let mut canonical = serde_json::Map::new();
                for (key, value) in entries {
                    canonical.insert(key.clone(), canonical_schema_contract(value));
                }
                serde_json::Value::Object(canonical)
            }
            serde_json::Value::Array(values) => {
                serde_json::Value::Array(values.iter().map(canonical_schema_contract).collect())
            }
            scalar => scalar.clone(),
        }
    }

    fn schema_contract_hash(schema: &serde_json::Value) -> String {
        use sha2::{Digest, Sha256};
        use std::fmt::Write;

        let canonical = canonical_schema_contract(schema);
        let digest = Sha256::digest(
            serde_json::to_vec(&canonical).expect("canonical schema must serialize"),
        );
        let mut encoded = String::with_capacity(digest.len() * 2);
        for byte in digest {
            write!(&mut encoded, "{byte:02x}").expect("writing to a string cannot fail");
        }
        encoded
    }

    #[test]
    fn initialize_teaching_is_legacy_revision_gated_and_client_aware() {
        let registry = test_registry(Config::default());
        let codex = serde_json::json!({
            "clientInfo": {
                "name": "codex-cli",
                "version": "1.2.3"
            }
        });

        let current = build_legacy_initialize_result_with_teaching(
            &registry,
            MCP_PROTOCOL_2024_11_05,
            &codex,
            true,
        );
        assert_eq!(current["protocolVersion"], MCP_PROTOCOL_2024_11_05);
        assert!(
            current.get("instructions").is_none(),
            "2024 initialize must not emit an undefined instructions field"
        );

        let supported = build_legacy_initialize_result_with_teaching(
            &registry,
            mcp_types::MCP_PROTOCOL_2025_06_18,
            &codex,
            true,
        );
        let instructions = supported["instructions"]
            .as_str()
            .expect("2025 legacy instructions");
        assert!(instructions.contains(mcp_types::HARNESS_TEACHING_VERSION));
        assert!(instructions.contains("`init("));
        assert!(!instructions.contains("mcp__contextstream__"));

        let claude = build_legacy_initialize_result_with_teaching(
            &registry,
            mcp_types::MCP_PROTOCOL_2025_03_26,
            &serde_json::json!({"clientInfo": {"name": "Claude-Code/1.0"}}),
            true,
        );
        assert!(claude["instructions"]
            .as_str()
            .is_some_and(|value| value.contains("mcp__contextstream__init")));

        let stateless = build_legacy_initialize_result_with_teaching(
            &registry,
            mcp_types::MCP_PROTOCOL_2026_07_28,
            &serde_json::json!({"clientInfo": {"name": "unknown-wrapper"}}),
            true,
        );
        assert!(
            stateless.get("instructions").is_none(),
            "the stateless revision is not a legacy initialize variant"
        );

        let rollback = build_legacy_initialize_result_with_teaching(
            &registry,
            mcp_types::MCP_PROTOCOL_2025_06_18,
            &codex,
            false,
        );
        assert!(
            rollback.get("instructions").is_none(),
            "the protocol teaching rollback gate must remove only instructions"
        );
        assert_eq!(rollback["toolCount"], supported["toolCount"]);
        assert_eq!(rollback["capabilities"], supported["capabilities"]);
    }

    #[test]
    fn surface_name_manifests_match_the_v0_5_62_compatibility_baseline() {
        let broad = contextstream_tools_list(&test_registry(Config::default()), None);
        let broad_names = listed_names(&broad);
        if broad_names != V0_5_62_BROAD_TOOL_NAMES {
            // Printed so a deliberate baseline update can be copied verbatim.
            eprintln!("BROAD_TOOL_NAMES actual = {broad_names:#?}");
        }
        assert_eq!(broad_names, V0_5_62_BROAD_TOOL_NAMES);

        let router = contextstream_tools_list(
            &test_registry(Config {
                router_mode: true,
                ..Config::default()
            }),
            None,
        );
        assert_eq!(listed_names(&router), V0_5_62_ROUTER_TOOL_NAMES);

        let openai = contextstream_tools_list(
            &test_registry(Config {
                tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                ..Config::default()
            }),
            None,
        );
        assert_eq!(listed_names(&openai), V0_5_62_OPENAI_AGENTIC_TOOL_NAMES);
    }

    #[test]
    fn read_only_twins_are_listed_for_every_client_and_offer_only_real_reads() {
        // #330: reads in their own read-only tools, for every client.
        let registry = test_registry(Config::default());
        let tools = contextstream_tools_list(&registry, None);
        let openai = contextstream_tools_list(
            &test_registry(Config {
                tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                ..Config::default()
            }),
            None,
        );
        let openai_names = listed_names(&openai);
        let (mut twins_bytes, mut tools_bytes) = (0, 0);
        for twin in domains::read_only::READ_ONLY_TWINS {
            assert!(
                openai_names.contains(&twin.name),
                "{} is not on the OpenAI surface",
                twin.name
            );
            let entry = tool_by_name(&tools, twin.name);
            assert_eq!(
                entry["annotations"]["destructiveHint"],
                serde_json::json!(false)
            );
            assert_eq!(
                entry["annotations"]["readOnlyHint"],
                serde_json::json!(true)
            );
            assert!(
                mcp_tools::portable_schema::portable_schema_violations(&entry["inputSchema"])
                    .is_empty(),
                "{}",
                twin.name
            );
            assert_eq!(
                entry["inputSchema"]["properties"]["action"]["enum"],
                serde_json::json!(twin.actions)
            );
            // A twin carries its tool's parameters without their prose (#330
            // retest: copied prose made the four twins 25 KB).
            let twin_bytes = entry["inputSchema"].to_string().len();
            let tool_bytes = tool_by_name(&tools, twin.tool)["inputSchema"]
                .to_string()
                .len();
            eprintln!(
                "{}: {twin_bytes} bytes, {}: {tool_bytes} bytes",
                twin.name, twin.tool
            );
            assert!(twin_bytes < tool_bytes, "{}", twin.name);
            twins_bytes += twin_bytes;
            tools_bytes += tool_bytes;
            let tool_actions = tool_by_name(&tools, twin.tool)["inputSchema"]["properties"]
                ["action"]["enum"]
                .as_array()
                .expect("action enum")
                .clone();
            for action in twin.actions {
                assert!(
                    tool_actions.contains(&serde_json::json!(action)),
                    "{}: `{action}` is not a `{}` action",
                    twin.name,
                    twin.tool
                );
            }
        }
        assert!(
            twins_bytes * 2 < tools_bytes,
            "the twins' schemas are {twins_bytes} bytes, their tools' {tools_bytes}"
        );
        // Never an operation: the adaptive surface's catalog stays as it was.
        for twin in domains::read_only::READ_ONLY_TWINS {
            assert!(registry.get_operation(twin.name).is_none(), "{}", twin.name);
        }
    }

    #[test]
    fn an_unknown_tool_says_where_the_tools_are_and_which_names_are_close() {
        let registry = test_registry(Config::default());
        let message = unknown_tool_message(&registry, "no_such_tool");
        assert_eq!(
            message,
            "Unknown tool: no_such_tool. tools/list shows the tools this session has."
        );
        let message = unknown_tool_message(&registry, "memory_create");
        assert!(
            message.contains("Did you mean `memory_create_"),
            "{message}"
        );
    }

    #[test]
    fn broad_input_schemas_match_the_expected_structural_contract() {
        // `questions` is listed per caller; its contract is that of the entry a
        // caller whose workspace has saved questions switched on gets.
        let registry = test_registry(Config::default());
        let tools = schemas_of_calls(&registry, tools_with_questions(&registry));
        let actual: Vec<_> = tools
            .iter()
            .map(|tool| {
                (
                    tool["name"].as_str().expect("tool name"),
                    schema_contract_hash(&tool["inputSchema"]),
                )
            })
            .collect();
        let expected: Vec<_> = EXPECTED_BROAD_SCHEMA_CONTRACTS
            .iter()
            .map(|(name, hash)| (*name, (*hash).to_string()))
            .collect();
        if actual != expected {
            // Printed so a deliberate baseline update can be copied verbatim.
            for (name, hash) in &actual {
                if !expected.iter().any(|(n, h)| n == name && h == hash) {
                    eprintln!("SCHEMA_CONTRACT changed: (\"{name}\", \"{hash}\"),");
                }
            }
        }
        assert_eq!(actual, expected);
    }

    /// The tool list with the schemas calls are checked against. A read-only
    /// twin is listed with the parameters its reads use, and still takes every
    /// parameter it took before that (2026-12-24): the contracts below hold
    /// what a client may send, so they are read here, not off the listing.
    fn tools_with_the_schemas_of_calls() -> Vec<serde_json::Value> {
        let registry = test_registry(Config::default());
        schemas_of_calls(&registry, contextstream_tools_list(&registry, None))
    }

    fn schemas_of_calls(
        registry: &ToolRegistry,
        mut tools: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        for twin in domains::read_only::READ_ONLY_TWINS {
            let tool = tools.iter_mut().find(|tool| tool["name"] == twin.name);
            tool.expect(twin.name)["inputSchema"] =
                registry.get(twin.name).unwrap().input_schema.clone();
        }
        tools
    }

    #[test]
    fn impact_only_added_an_optional_file_path_to_both_graph_tools() {
        let tools = tools_with_the_schemas_of_calls();
        for (name, previous) in [
            (
                "graph",
                "6395212cb08564702f1aafc15d7a6b3a1a958a1b6668668366d1c1d3bf692ef7",
            ),
            (
                "graph_read",
                "3bf8e71b9868d6534460b1162bb66db68900897466fcdebb513750a73e173543",
            ),
        ] {
            let mut schema = tool_by_name(&tools, name)["inputSchema"].clone();
            let path = schema["properties"]
                .as_object_mut()
                .unwrap()
                .remove("file_path")
                .expect("impact accepts file_path");
            assert_eq!(path["type"], "string");
            assert_eq!(schema_contract_hash(&schema), previous, "{name}");
        }
    }

    #[test]
    fn remember_only_added_who_may_read_it() {
        let tools = contextstream_tools_list(&test_registry(Config::default()), None);
        let mut schema = tool_by_name(&tools, "session_remember")["inputSchema"].clone();
        let audience = schema["properties"]
            .as_object_mut()
            .expect("schema properties")
            .remove("is_personal")
            .expect("remember lists is_personal");
        assert_eq!(audience["type"], "boolean");
        assert_eq!(
            schema_contract_hash(&schema),
            "c0c5eda46edfcdb58a7782525dcd97026ba20783da91ec4c123691ea1673bcaf"
        );
    }

    /// The contract of `search` before the compact answer (MCP 1.0.136).
    const SEARCH_CONTRACT_BEFORE_EXPLAIN: &str =
        "72b6dc57fa1afead49d7515ed2a1480a59e868a6cd90dae8d04817090c927d38";

    /// The compact answer added one optional argument to `search`, `explain`,
    /// and changed nothing else of its input: without it the schema is the
    /// contract it was.
    #[test]
    fn the_compact_answer_only_added_explain_to_the_search_schema() {
        let tools = contextstream_tools_list(&test_registry(Config::default()), None);
        let mut schema = tool_by_name(&tools, "search")["inputSchema"].clone();
        let explain = schema["properties"]
            .as_object_mut()
            .expect("schema properties")
            .remove("explain")
            .expect("search lists explain");
        assert_eq!(explain["type"], "boolean");
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        assert!(
            !required.iter().any(|name| name == "explain"),
            "{required:?}"
        );
        assert_eq!(
            schema_contract_hash(&schema),
            SEARCH_CONTRACT_BEFORE_EXPLAIN
        );
    }

    /// The plan loop actions and parameters of contract v1.2.
    const LOOP_ACTIONS: &[&str] = &[
        "start_loop",
        "loop_status",
        "advance_loop",
        "resolve_gate",
        "abort_loop",
        "resume_loop",
        "list_loops",
    ];
    const LOOP_PARAMS: &[&str] = &[
        "loop_id",
        "gate_id",
        "step_id",
        "summary",
        "outcome",
        "note",
        "step_ids",
        "reason",
        "max_iterations",
        "review_policy",
        "review_every_n",
        "gates",
        "report_cadence_minutes",
        "audience",
        "after",
        "loop_state",
    ];
    /// What contract v1.3 (tickets on a loop) added to them.
    const LOOP_TICKET_ACTIONS: &[&str] = &["attach_ticket", "detach_ticket", "loop_tickets"];
    const LOOP_TICKET_PARAMS: &[&str] = &["ticket_id", "create", "channel"];
    /// What the captures' visibility added to `session` and its twin after
    /// contract v1.3: the earlier contracts are compared without it.
    const CAPTURE_VISIBILITY_PARAMS: &[&str] = &["is_personal"];

    /// The contract hash of `name`'s listed schema without `actions` and
    /// `params`, each of which it must list today.
    fn schema_contract_without(
        tools: &[serde_json::Value],
        name: &str,
        actions: &[&str],
        params: &[&str],
    ) -> String {
        let mut schema = tool_by_name(tools, name)["inputSchema"].clone();
        let properties = schema["properties"]
            .as_object_mut()
            .expect("schema properties");
        for param in params {
            assert!(properties.remove(*param).is_some(), "{name}: {param}");
        }
        let listed = properties["action"]["enum"]
            .as_array_mut()
            .expect("action enum");
        let before = listed.len();
        listed.retain(|action| !actions.contains(&action.as_str().unwrap_or_default()));
        // The read-only twin lists only the reads among them.
        assert!(listed.len() < before, "{name} lists none of {actions:?}");
        schema_contract_hash(&schema)
    }

    /// Earlier session contracts predate the account's remote check settings.
    /// The shared input schema adds two optional booleans, and only the writable
    /// tool can dispatch the action.
    fn tools_before_remote_checks() -> Vec<serde_json::Value> {
        let mut tools = tools_with_the_schemas_of_calls();
        for tool in &mut tools {
            let writable = tool["name"] == "session";
            if !writable && tool["name"] != "session_read" {
                continue;
            }
            let props = tool["inputSchema"]["properties"].as_object_mut().unwrap();
            for field in ["enabled", "more_engines"] {
                assert_eq!(props.remove(field).unwrap()["type"], "boolean");
            }
            let actions = props.get_mut("action").unwrap()["enum"]
                .as_array_mut()
                .unwrap();
            assert_eq!(actions.iter().any(|a| a == "remote_checks"), writable);
            actions.retain(|a| a != "remote_checks");
        }
        tools
    }

    /// `tools` as they were before a team could have a loop's new ticket:
    /// without `team` in the `create.assignees[].entity_type` of `session`
    /// and `session_read`.
    fn before_team_assignees(mut tools: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        for tool in &mut tools {
            if tool["name"] != "session" && tool["name"] != "session_read" {
                continue;
            }
            let last = tool["inputSchema"]["properties"]["create"]["properties"]["assignees"]
                ["items"]["properties"]["entity_type"]["enum"]
                .as_array_mut()
                .expect("assignee entity types")
                .pop();
            assert_eq!(last, Some(serde_json::json!("team")), "{}", tool["name"]);
        }
        tools
    }

    /// The tool list as it was before `session_capture` took the reason for
    /// a decision: without its optional `rationale` and `alternatives`.
    fn before_capture_reason(mut tools: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        for tool in &mut tools {
            if tool["name"] != "session_capture" {
                continue;
            }
            let properties = tool["inputSchema"]["properties"]
                .as_object_mut()
                .expect("schema properties");
            let rationale = properties.remove("rationale").expect("rationale");
            assert_eq!(rationale["type"], "string");
            let alternatives = properties.remove("alternatives").expect("alternatives");
            assert_eq!(alternatives["type"], "array");
            assert_eq!(alternatives["items"]["type"], "string");
        }
        tools
    }

    #[test]
    fn a_reason_only_adds_to_the_session_capture_schema() {
        // `session_capture` had no field for why a decision was made.
        // `rationale` and `alternatives` are optional; without them its
        // schema is exactly the contract it had before.
        let listed = contextstream_tools_list(&test_registry(Config::default()), None);
        let required = tool_by_name(&listed, "session_capture")["inputSchema"]["required"].clone();
        assert_eq!(required, serde_json::json!(["title", "content"]));
        let tools = before_capture_reason(listed);
        assert_eq!(
            schema_contract_hash(&tool_by_name(&tools, "session_capture")["inputSchema"]),
            "9a0a89688b0e4360483fc450c6c50df793d99344084e0f46bc76f662bbe74a88"
        );
    }

    #[test]
    fn a_team_assignee_only_adds_to_the_loop_ticket_schemas() {
        // The API takes entity_type team for a ticket's assignees, so a
        // loop's new ticket can name one: one more value in
        // `create.assignees[].entity_type`. Without it both schemas are
        // exactly the contracts they had before.
        let tools = before_team_assignees(tools_with_the_schemas_of_calls());
        for (name, before) in [
            (
                "session",
                "33c854921599cc43aac6915a0d557f5c9cea5d63b96c56d212a456c0902397ef",
            ),
            (
                "session_read",
                "6fcd7a4a8dccdcd04a7137cc68afdc22beb165d66af13c5106252e429c9ba979",
            ),
        ] {
            assert_eq!(
                schema_contract_hash(&tool_by_name(&tools, name)["inputSchema"]),
                before,
                "{name}"
            );
        }
    }

    #[test]
    fn loop_ticket_inputs_only_add_to_the_session_schemas() {
        // Contract v1.3 added three ticket actions and three parameters to
        // `session` (`ticket_id`, `create`, and `channel` for where a loop's
        // own events are announced), and the read `loop_tickets` to
        // `session_read`. Without them both schemas are exactly the
        // contracts plan loops v1.2 gave them, so every loop action, every
        // plan action and every other parameter is unchanged.
        let tools = tools_before_remote_checks();
        let params: Vec<&str> = LOOP_TICKET_PARAMS
            .iter()
            .chain(CAPTURE_VISIBILITY_PARAMS)
            .copied()
            .collect();
        for (name, before) in [
            (
                "session",
                "a7eba49505de3148bc5157b1cf6d59e91a9d4353c944e661e0635dd8bdc4858f",
            ),
            (
                "session_read",
                "0cb5d5497838e3b0999995e58f327a85e41420b7fea63c8e3a7bdd7f7c5d378c",
            ),
        ] {
            assert_eq!(
                schema_contract_without(&tools, name, LOOP_TICKET_ACTIONS, &params),
                before,
                "{name}"
            );
        }
        // `session` lists all three; the twin lists the read and no write.
        let actions_of = |name: &str| -> Vec<String> {
            tool_by_name(&tools, name)["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .expect("action enum")
                .iter()
                .filter_map(|action| action.as_str().map(str::to_string))
                .collect()
        };
        for action in LOOP_TICKET_ACTIONS {
            assert!(
                actions_of("session").contains(&action.to_string()),
                "{action}"
            );
        }
        let read = actions_of("session_read");
        assert!(read.contains(&"loop_tickets".to_string()));
        assert!(!read.contains(&"attach_ticket".to_string()));
        assert!(!read.contains(&"detach_ticket".to_string()));
    }

    #[test]
    fn plan_loop_inputs_only_add_to_the_session_schemas() {
        // The plan loop actions (contract v1.2, and the tickets of v1.3)
        // added actions and parameters to `session` and `session_read`.
        // Without them both schemas are exactly the contracts they had
        // before (Wave 3b's), so the plan actions and every other parameter
        // are unchanged.
        let actions: Vec<&str> = LOOP_ACTIONS
            .iter()
            .chain(LOOP_TICKET_ACTIONS)
            .copied()
            .collect();
        let params: Vec<&str> = LOOP_PARAMS
            .iter()
            .chain(LOOP_TICKET_PARAMS)
            .chain(CAPTURE_VISIBILITY_PARAMS)
            .copied()
            .collect();
        let tools = tools_before_remote_checks();
        for (name, before) in [
            (
                "session",
                "59e16ae4e5764294d3d60cccf017996e3f3dcfea62dbb38bf4b3b4eda2af0db1",
            ),
            (
                "session_read",
                "f1a5d49e80171b683738f5bc40cb1b2feb939869ad5d52a965e238ae0b4689e5",
            ),
        ] {
            assert_eq!(
                schema_contract_without(&tools, name, &actions, &params),
                before,
                "{name}"
            );
        }
    }

    #[test]
    fn is_personal_only_adds_to_the_capture_schemas() {
        // The captures (capture, capture_lesson, a typed decision) dropped
        // an agent's is_personal although the API takes it. Advertising it
        // added one optional boolean; without it each schema is exactly the
        // contract it had before.
        let tools = before_capture_reason(before_team_assignees(tools_before_remote_checks()));
        for (name, before) in [
            (
                "session",
                "991725fa0e81b80a5cc9821373571fe5d7ceb5071bf4cd4faf4a921cf8391a9e",
            ),
            (
                "session_capture",
                "f71dde4140dc8ddb7f0a234aa6b0753245183a983039ee079a37037df1220b53",
            ),
            (
                "session_capture_lesson",
                "e14ad74849d35160cb0ebfb04a92cf6b90598c9ae1d1bf78ec28901b109c8c66",
            ),
            (
                "session_read",
                "988bdcf3a414ff68870b4f0cee738455171e985214f91538baef17e5a89153f0",
            ),
        ] {
            let mut schema = tool_by_name(&tools, name)["inputSchema"].clone();
            let properties = schema["properties"]
                .as_object_mut()
                .expect("schema properties");
            let is_personal = properties.remove("is_personal").expect(name);
            assert_eq!(is_personal["type"], "boolean", "{name}");
            assert_eq!(schema_contract_hash(&schema), before, "{name}");
        }
    }

    #[test]
    fn is_personal_only_adds_to_memory_update_doc_schema() {
        // Ticket 4454bb26: memory_update_doc now advertises optional boolean
        // `is_personal` so a personal doc can be made team-visible without
        // creating a copy. Removing it restores the prior contract hash.
        let tools = tools_before_remote_checks();
        let mut schema = tool_by_name(&tools, "memory_update_doc")["inputSchema"].clone();
        let properties = schema["properties"]
            .as_object_mut()
            .expect("schema properties");
        let is_personal = properties.remove("is_personal").expect("memory_update_doc");
        assert_eq!(is_personal["type"], "boolean");
        assert_eq!(
            schema_contract_hash(&schema),
            "309cc52b1a02a6376007278fbbedb60f8110a3901167b8c032080b366b7acd5e"
        );
    }

    #[test]
    fn delivery_inputs_only_add_to_the_progress_schema() {
        // The way back from a person (what they answered or wrote to a run)
        // added two actions, `reply` and `decline`, and their three
        // parameters to `progress`. Without them the schema is exactly the
        // contract v1.3 gave it, so a report, a read and every other
        // parameter are unchanged, and still nothing is required.
        // What a person may choose from (`waiting.options`, `waiting.recommended`)
        // came later and is taken out the same way.
        let mut tools = contextstream_tools_list(&test_registry(Config::default()), None);
        for tool in tools.iter_mut().filter(|tool| tool["name"] == "progress") {
            let waiting = tool["inputSchema"]["properties"]["waiting"]["properties"]
                .as_object_mut()
                .expect("waiting properties");
            for (input, kind) in [("options", "array"), ("recommended", "string")] {
                assert_eq!(waiting.remove(input).expect(input)["type"], kind, "{input}");
            }
        }
        assert_eq!(
            schema_contract_without(
                &tools,
                "progress",
                &["reply", "decline"],
                &["delivery_id", "note", "reason"],
            ),
            "69c1b73f6eb4c40a97d45f84da1fc29cdafcd198a131765024902e84042a74a1"
        );
        let progress = tool_by_name(&tools, "progress");
        assert!(progress["inputSchema"].get("required").is_none());
        for param in ["delivery_id", "note", "reason"] {
            assert_eq!(
                progress["inputSchema"]["properties"][param]["type"], "string",
                "{param}"
            );
        }
    }

    #[test]
    fn the_progress_tool_is_listed_for_every_client_and_asks_for_nothing() {
        // A new tool of contract v1.3. It is on the default surface, so a
        // client lists it without asking; no argument is required (a call
        // with only a step is a report); and it is a write that destroys
        // nothing and needs no confirmation.
        let tools = contextstream_tools_list(&test_registry(Config::default()), None);
        let progress = tool_by_name(&tools, "progress");
        assert!(progress["inputSchema"].get("required").is_none());
        assert_eq!(
            progress["inputSchema"]["properties"]["action"]["enum"],
            serde_json::json!(["report", "get", "list", "reply", "decline"])
        );
        assert_eq!(progress["annotations"]["readOnlyHint"], false);
        assert_eq!(progress["annotations"]["destructiveHint"], false);
        assert_eq!(progress["annotations"]["idempotentHint"], true);
        assert_eq!(
            progress["_meta"]["contextstream"]["safety"]["requiresConfirmation"],
            false
        );
        assert_eq!(
            progress["_meta"]["contextstream"]["status"]["actions"]["report"],
            "Reporting progress to ContextStream"
        );
        let description = progress["description"].as_str().expect("description");
        assert!(description.chars().count() <= PORTABLE_DESCRIPTION_LIMIT);
        assert!(description.contains("people watch agents' runs"));
        // The compact OpenAI surface keeps its size: the tool is reached
        // there through tool_search and execute_operation.
        let compact = contextstream_tools_list(
            &test_registry(Config {
                tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                ..Config::default()
            }),
            None,
        );
        assert!(!listed_names(&compact).contains(&"progress"));
        // A call's title follows its action; a call without one reports.
        assert_eq!(
            contextstream_call_title(
                "progress",
                "Report Live Progress",
                false,
                &serde_json::json!({"action": "list"})
            ),
            "Listing ContextStream runs"
        );
        assert_eq!(
            contextstream_call_title(
                "progress",
                "Report Live Progress",
                false,
                &serde_json::json!({"step": "Running the tests"})
            ),
            "Reporting progress to ContextStream"
        );
    }

    #[test]
    fn later_inputs_only_add_to_the_questions_schema() {
        // A run as a CSV (`export`), the contact property an audience's
        // answers go under (`attribute`), the starter templates (`templates`),
        // who answers a trial (`model`), a requirement check's `document`,
        // the nightly watch (`watch`, `checks`, `take_check` and its
        // `check_id`), the decision tables (`tables`) and the rankings (`rank`
        // to `share`, with their inputs) came after the tool's first contract. Without them the schema is exactly that contract, so
        // every other action and parameter is unchanged.
        let tools = tools_with_questions(&test_registry(Config::default()));
        assert_eq!(
            schema_contract_without(
                &tools,
                "questions",
                &[
                    "export",
                    "templates",
                    "tables",
                    "watch",
                    "checks",
                    "take_check",
                    "suggestions",
                    "rank",
                    "ranking",
                    "rankings",
                    "choose",
                    "share"
                ],
                &[
                    "attribute",
                    "model",
                    "document",
                    "check_id",
                    "ranking_id",
                    "project_id",
                    "question",
                    "options",
                    "for_all",
                    "title",
                    "why",
                    "team",
                    "review_on",
                    "expected"
                ]
            ),
            "ce91789331c82c91d5f63f43295062ed24121d308c7b19a68f3f1ad72feaa2b5"
        );
    }

    #[test]
    fn the_questions_tool_is_in_the_standard_toolset_only() {
        // Saved questions: on the default (standard) surface and the hosted
        // gateway's complete one, not on the light toolset or the compact
        // OpenAI surface, where it is reached through tool_search. Where it is
        // served it is listed per caller (questions_listing_entry): only for a
        // workspace with saved questions switched on, never in the registry's
        // own listing. A write that destroys nothing and asks for a person's
        // confirmation (a run spends credits).
        let registry = test_registry(Config::default());
        for query in [
            "decision tables",
            "use my saved question as a rubric in this skill",
        ] {
            let hits = registry.search_catalog(query, None, 1);
            assert_eq!(hits[0]["name"], "questions", "{query}: {hits:?}");
        }
        let decisions = registry.search_catalog("project decisions", None, 1);
        assert_ne!(decisions[0]["name"], "questions");
        assert!(!listed_names(&contextstream_tools_list(&registry, None)).contains(&"questions"));
        let tools = tools_with_questions(&registry);
        let questions = tool_by_name(&tools, "questions");
        assert_eq!(
            questions["inputSchema"]["required"],
            serde_json::json!(["action"])
        );
        assert_eq!(
            questions["inputSchema"]["properties"]["action"]["enum"],
            serde_json::json!([
                "list",
                "templates",
                "tables",
                "get",
                "create",
                "version",
                "label",
                "sample",
                "try",
                "activate",
                "describe",
                "run",
                "status",
                "results",
                "export",
                "answer",
                "cancel",
                "resume",
                "write_back",
                "watch",
                "checks",
                "take_check",
                "suggestions",
                "rank",
                "ranking",
                "rankings",
                "choose",
                "share"
            ])
        );
        assert_eq!(questions["annotations"]["readOnlyHint"], false);
        assert_eq!(questions["annotations"]["destructiveHint"], false);
        assert_eq!(
            questions["_meta"]["contextstream"]["safety"]["requiresConfirmation"],
            true
        );
        let description = questions["description"].as_str().expect("description");
        assert!(description.chars().count() <= PORTABLE_DESCRIPTION_LIMIT);
        let hosted = test_registry(Config {
            toolset: mcp_types::config::Toolset::Complete,
            ..Config::default()
        });
        assert!(!listed_names(&contextstream_tools_list(&hosted, None)).contains(&"questions"));
        assert!(listed_names(&tools_with_questions(&hosted)).contains(&"questions"));
        for config in [
            Config {
                toolset: mcp_types::config::Toolset::Light,
                ..Config::default()
            },
            Config {
                tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                ..Config::default()
            },
        ] {
            // Not served there: the per-caller listing has nothing to add.
            let registry = test_registry(config);
            assert!(registry.get(domains::questions::TOOL_NAME).is_none());
            assert!(!listed_names(&tools_with_questions(&registry)).contains(&"questions"));
        }
        // A call's title follows its action.
        assert_eq!(
            contextstream_call_title(
                "questions",
                "Saved Questions",
                false,
                &serde_json::json!({"action": "run"})
            ),
            "Asking a question about a list"
        );
        assert_eq!(
            contextstream_call_title(
                "questions",
                "Saved Questions",
                false,
                &serde_json::json!({"action": "export"})
            ),
            "Exporting a run's answers as CSV"
        );
        // `attribute` names the contact property an audience's answers go
        // under.
        assert_eq!(
            questions["inputSchema"]["properties"]["attribute"]["type"],
            "string"
        );
        // A run's `document` (a requirement check), and the check of the
        // nightly watch a person takes, which is a write.
        assert_eq!(
            questions["inputSchema"]["properties"]["document"]["type"],
            "object"
        );
        assert_eq!(
            questions["inputSchema"]["properties"]["check_id"]["type"],
            "string"
        );
        assert_eq!(
            contextstream_call_title(
                "questions",
                "Saved Questions",
                false,
                &serde_json::json!({"action": "take_check"})
            ),
            "Taking a check of a question"
        );
        assert_eq!(
            contextstream_call_title(
                "questions",
                "Saved Questions",
                false,
                &serde_json::json!({"action": "rank"})
            ),
            "Ranking the options for a decision"
        );
    }

    /// Every surface a client can be configured into, including the hosted
    /// gateway's `complete` toolset and the worst case with integration tools
    /// forced visible.
    /// OpenAI-compatible Chat Completions endpoints reject function
    /// descriptions longer than this, and several harnesses route through
    /// them. Longer guidance belongs on the tool's main parameter via
    /// `mcp_tools::schema::with_full_reference`.
    const PORTABLE_DESCRIPTION_LIMIT: usize = 1024;

    fn every_tool_surface_config() -> Vec<(String, Config)> {
        let mut configs = Vec::new();
        for toolset in [
            mcp_types::config::Toolset::Light,
            mcp_types::config::Toolset::Standard,
            mcp_types::config::Toolset::Complete,
            mcp_types::config::Toolset::Lean,
        ] {
            for consolidated_mode in [true, false] {
                for (router_mode, tool_surface_profile) in [
                    (false, ToolSurfaceProfile::Default),
                    (true, ToolSurfaceProfile::Default),
                    (false, ToolSurfaceProfile::OpenaiAgentic),
                ] {
                    for auto_hide_integrations in [true, false] {
                        configs.push((
                            format!(
                                "{toolset:?} consolidated={consolidated_mode} router={router_mode} \
                                 profile={} auto_hide={auto_hide_integrations}",
                                tool_surface_profile.as_str()
                            ),
                            Config {
                                toolset,
                                consolidated_mode,
                                router_mode,
                                tool_surface_profile,
                                auto_hide_integrations,
                                ..Config::default()
                            },
                        ));
                    }
                }
            }
        }
        configs
    }

    /// Model providers reject a whole request when any one tool is invalid,
    /// so every advertised tool must fit the strictest common limits:
    /// Moonshot's schema dialect (Kimi), GLM's 128-function cap and
    /// `^[a-zA-Z0-9_-]{1,64}$` names (checked with the `mcp__contextstream__`
    /// prefix harnesses add), and Gemini's 63-character tool names.
    #[test]
    fn every_advertised_tool_is_portable_across_model_providers() {
        const HARNESS_PREFIX: &str = "mcp__contextstream__";
        const MAX_PREFIXED_NAME: usize = 63;
        const MAX_TOOLS: usize = 100;

        let mut failures = Vec::new();
        for (label, config) in every_tool_surface_config() {
            // With `questions`, as a caller whose workspace has saved questions
            // switched on gets it.
            let tools = tools_with_questions(&test_registry(config));
            if tools.len() > MAX_TOOLS {
                failures.push(format!(
                    "{label}: {} tools exceeds {MAX_TOOLS}",
                    tools.len()
                ));
            }
            for tool in &tools {
                let name = tool["name"].as_str().expect("tool name");
                let valid_charset = name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
                if !valid_charset {
                    failures.push(format!("{label}: `{name}` has a non-portable name"));
                }
                if HARNESS_PREFIX.len() + name.len() > MAX_PREFIXED_NAME {
                    failures.push(format!("{label}: `{HARNESS_PREFIX}{name}` is too long"));
                }
                let description_chars = tool["description"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .count();
                if description_chars > PORTABLE_DESCRIPTION_LIMIT {
                    failures.push(format!(
                        "{label}: `{name}` description has {description_chars} chars \
                         (limit {PORTABLE_DESCRIPTION_LIMIT})"
                    ));
                }
                for violation in
                    mcp_tools::portable_schema::portable_schema_violations(&tool["inputSchema"])
                {
                    failures.push(format!("{label}: `{name}` {violation}"));
                }
            }
        }
        failures.dedup();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The tools whose complete reference left the tool list (#319: about
    /// 32 KB that every session of a client without deferred loading paid for)
    /// name the help topic that serves it, on every surface that lists them,
    /// and `help` is listed there too.
    #[tokio::test]
    async fn abridged_tools_name_the_help_topic_that_serves_their_reference() {
        for (label, config) in every_tool_surface_config() {
            let registry = test_registry(config);
            let mut tools = contextstream_tools_list(&registry, None);
            // Listed per caller, as these entries.
            for name in ["questions", "agents"] {
                tools.extend(registry.get(name).map(contextstream_tool_list_entry));
            }
            let studio = registry
                .get("studio")
                .map(|tool| studio_tool_entry(&registry, tool));
            let has_help = tools.iter().any(|tool| tool["name"] == "help");
            match studio {
                Some(studio) if !has_help => {
                    let action = &studio["inputSchema"]["properties"]["action"];
                    let manual = action["description"].as_str().unwrap_or_default();
                    assert!(manual.contains("- email_diagnostics:"), "{label}: {manual}");
                    assert!(!manual.contains("help("), "{label}: {manual}");
                }
                studio => tools.extend(studio),
            }
            let listed = |name: &str| tools.iter().find(|tool| tool["name"] == name);
            for (name, topic, says) in [
                ("studio", "studio", "email_diagnostics"),
                ("questions", "questions", "write_back"),
                ("agents", "agents", "list_runs"),
                ("capsule", "capsule", "Review Capsule"),
                ("entity", "entity", "description_append"),
                ("integration", "integration", "query_database"),
                ("memory", "memory", "list_transcripts"),
                ("progress", "progress_tool", "run_key"),
                ("project", "project", "index_status"),
                ("qa", "qa", "save_kb"),
                ("session", "session", "start_loop"),
            ] {
                let Some(tool) = listed(name) else { continue };
                let action = tool["inputSchema"]["properties"]["action"]["description"]
                    .as_str()
                    .unwrap_or_default();
                let call = format!("help(action=\"reference\", topic=\"{topic}\")");
                assert!(action.contains(&call), "{label}: `{name}` names no topic");
                assert!(listed("help").is_some(), "{label}: `{name}` without `help`");
                let answer = registry
                    .get("help")
                    .expect("help")
                    .handler
                    .execute(serde_json::json!({ "action": "reference", "topic": topic }))
                    .await
                    .expect("reference");
                let answer = serde_json::to_string(&answer).expect("json");
                assert!(answer.contains(says), "{label}: topic {topic} lacks {says}");
            }
        }
    }

    /// #319: a client that loads every schema (most do) sends this with each of
    /// its model's calls. It grew from 157 KB to 220 KB in two months without a
    /// check; a new tool or a longer text now has to make room, or raise the
    /// budget on purpose. The texts of 2026-12-24 (118 KB) were kept because
    /// agents did 38 tasks at least as well with them as with the longer ones:
    /// a text that grows should show the task it helps with.
    #[test]
    fn each_toolset_stays_within_its_tool_list_budget() {
        use mcp_types::config::Toolset;
        let mut over = Vec::new();
        for (toolset, budget) in [
            (Toolset::Light, 65_000),
            (Toolset::Lean, 85_000),
            (Toolset::Standard, 122_000),
            (Toolset::Complete, 122_000),
        ] {
            let registry = test_registry(Config {
                toolset,
                ..Config::default()
            });
            let tools = contextstream_tools_list(&registry, None);
            // What a model reads; `_meta` and annotations are for the client.
            let read: usize = tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool["name"],
                        "description": tool["description"],
                        "inputSchema": tool["inputSchema"],
                    })
                    .to_string()
                    .len()
                })
                .sum();
            println!("{toolset:?}: {} tools, {read} bytes", tools.len());
            // Listed only for the callers they are offered to, so the list
            // above has none of them: `studio` alone brought 27 KB, 11 KB of
            // it its manual, and nothing noticed.
            for (name, budget) in [
                (domains::studio::TOOL_NAME, 17_000),
                (domains::questions::TOOL_NAME, 8_500),
                (domains::slipstream::TOOL_NAME, 4_500),
            ] {
                let Some(tool) = registry.get(name) else {
                    continue;
                };
                let entry = contextstream_tool_list_entry(tool);
                let read = serde_json::json!({
                    "name": entry["name"],
                    "description": entry["description"],
                    "inputSchema": entry["inputSchema"],
                })
                .to_string()
                .len();
                println!("{toolset:?}: {name} {read} bytes");
                if read > budget {
                    over.push(format!("{toolset:?}: {name} {read} bytes, budget {budget}"));
                }
            }
            if read > budget {
                over.push(format!("{toolset:?}: {read} bytes, budget {budget}"));
            }
        }
        assert!(over.is_empty(), "{}", over.join("\n"));
    }

    /// A read-only twin lists the parameters its reads use, by name: each must
    /// be one its tool takes, or the listing silently loses it.
    #[test]
    fn a_read_only_twin_lists_parameters_its_tool_takes() {
        let registry = test_registry(Config::default());
        let listed = contextstream_tools_list(&registry, None);
        let properties = |name: &str| {
            let tool = listed.iter().find(|tool| tool["name"] == name);
            tool.expect(name)["inputSchema"]["properties"]
                .as_object()
                .expect("properties")
                .clone()
        };
        for twin in domains::read_only::READ_ONLY_TWINS {
            let of_tool = registry.get(twin.tool).expect(twin.tool);
            for field in twin.fields {
                assert!(
                    of_tool.input_schema["properties"].get(*field).is_some(),
                    "{}: {field}",
                    twin.name
                );
            }
            for (field, _) in twin.field_texts {
                assert!(twin.fields.contains(field), "{}: {field}", twin.name);
            }
            let listed = properties(twin.name);
            assert_eq!(listed.len(), twin.fields.len() + 1, "{}", twin.name);
            // A call may still send the others: they are checked as its tool's are.
            let taken = &registry.get(twin.name).expect(twin.name).input_schema["properties"];
            assert!(
                taken.as_object().unwrap().len() > listed.len(),
                "{}",
                twin.name
            );
        }
    }

    /// Writes the advertised tool surfaces to `$CONTEXTSTREAM_DUMP_TOOLS_TO`
    /// for `testing/providers/check_tool_schemas.py`, which replays them
    /// against real model providers. Manual: run with `--ignored`.
    #[test]
    #[ignore = "manual: feeds the live provider schema check"]
    fn dump_advertised_tools_for_provider_check() {
        let Some(path) = std::env::var_os("CONTEXTSTREAM_DUMP_TOOLS_TO") else {
            return;
        };
        // With `questions`, as a caller whose workspace has saved questions switched on
        // gets it.
        let surface = |config: Config| tools_with_questions(&test_registry(config));
        let surfaces = serde_json::json!({
            // What the hosted gateway serves (complete toolset, consolidated).
            "hosted": surface(Config {
                toolset: mcp_types::config::Toolset::Complete,
                ..Config::default()
            }),
            "standard": surface(Config::default()),
            "compact": surface(Config {
                tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                ..Config::default()
            }),
            "router": surface(Config {
                router_mode: true,
                ..Config::default()
            }),
        });
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&surfaces).expect("serialize surfaces"),
        )
        .expect("write tool surfaces");
    }

    /// Ticket f2ef22bd: the lean toolset (opt-in, `CONTEXTSTREAM_TOOLSET=lean`
    /// or the header `X-ContextStream-Toolset: lean`) lists what an agent's
    /// session calls. Claude Code lists the name of every tool it does not
    /// load in each model call: 41 names in the measured sessions of the hosted
    /// `complete` toolset.
    #[test]
    fn the_lean_toolset_lists_what_a_session_calls() {
        let lean = |consolidated_mode: bool| {
            listed_names(&contextstream_tools_list(
                &test_registry(Config {
                    toolset: mcp_types::config::Toolset::Lean,
                    consolidated_mode,
                    ..Config::default()
                }),
                None,
            ))
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        };
        let complete = listed_names(&contextstream_tools_list(
            &test_registry(Config {
                toolset: mcp_types::config::Toolset::Complete,
                consolidated_mode: true,
                ..Config::default()
            }),
            None,
        ))
        .len();
        for consolidated_mode in [true, false] {
            let names = lean(consolidated_mode);
            for always in ALWAYS_LOADED_TOOLS {
                assert!(
                    names.iter().any(|name| name == always),
                    "{always}: {names:?}"
                );
            }
            for needed in [
                "memory_read",
                "session_read",
                "memory",
                "session",
                "entity",
                "capture_plan",
                // The rules ask for live progress reports.
                "progress",
                "graph_read",
                "help",
            ] {
                assert!(
                    names.iter().any(|name| name == needed),
                    "{needed}: {names:?}"
                );
            }
            assert!(names.len() <= 22, "{} tools: {names:?}", names.len());
            println!(
                "lean (consolidated {consolidated_mode}): {} tools, complete: {complete}: {names:?}",
                names.len()
            );
        }
        assert!(complete > 30, "{complete}");
        assert_eq!("lean".parse(), Ok(mcp_types::config::Toolset::Lean));
    }

    /// The definition of each tool loaded from the start (name, description
    /// and input schema, as `tools/list` sends them) is read again by every
    /// model call of every session. Each has a budget in o200k tokens for the
    /// whole definition and for its description; 1.0.140's sizes are beside
    /// them. Printed with `--nocapture`.
    #[test]
    fn each_always_loaded_tool_definition_stays_within_its_token_budget() {
        // (tool, definition budget, description budget). 1.0.140 had
        // search 805 / 127, session_capture 462 / 14, context 396 / 34 and
        // init 395 / 43; init has since gained `detail`, and its two include
        // arguments say what leaving them out does. 1.0.151 had context 395
        // and init 425; their arguments only a program passes are now named
        // without a description (ticket f2ef22bd).
        const BUDGETS: [(&str, usize, usize); 4] = [
            ("context", 320, 36),
            ("init", 380, 45),
            // 1.0.151's search was 714; its rarely passed arguments are now
            // named without a description and its mode text names what
            // changes the choice of mode (ticket f2ef22bd).
            ("search", 600, 90),
            // Its description names what belongs in `entity`: agents saved a
            // release here because this tool was loaded and `entity` was not.
            // The definition is smaller than it was without them (450 allowed).
            ("session_capture", 430, 44),
        ];
        let tokens = |text: &str| {
            mcp_tools::wire_tokens::warm_o200k();
            mcp_tools::wire_tokens::measure_utf8(text.as_bytes(), "tool_definition_budget")
                .expect("the o200k tokenizer is warm")
                .exact_tokens
        };
        let registry = test_registry(Config::default());
        let tools = contextstream_tools_list(&registry, None);
        assert_eq!(
            BUDGETS.map(|(name, _, _)| name).to_vec(),
            {
                let mut loaded = ALWAYS_LOADED_TOOLS.to_vec();
                loaded.sort_unstable();
                loaded
            },
            "every always-loaded tool has a budget"
        );
        let mut over = Vec::new();
        let mut total = 0;
        for (name, definition_budget, description_budget) in BUDGETS {
            let tool = tool_by_name(&tools, name);
            let definition = serde_json::json!({
                "name": tool["name"],
                "description": tool["description"],
                "inputSchema": tool["inputSchema"],
            })
            .to_string();
            let definition_tokens = tokens(&definition);
            let description_tokens = tokens(tool["description"].as_str().expect("description"));
            total += definition_tokens;
            println!(
                "{name}: definition {definition_tokens} o200k tokens ({} bytes), description {description_tokens}\n{definition}",
                definition.len()
            );
            if definition_tokens > definition_budget {
                over.push(format!(
                    "{name}: definition {definition_tokens} tokens, budget {definition_budget}"
                ));
            }
            if description_tokens > description_budget {
                over.push(format!(
                    "{name}: description {description_tokens} tokens, budget {description_budget}"
                ));
            }
        }
        println!("always-loaded tool definitions: {total} o200k tokens");
        assert!(over.is_empty(), "{}", over.join("\n"));
    }

    #[test]
    fn the_tools_every_session_starts_with_are_loaded_without_a_tool_search() {
        let registry = test_registry(Config::default());
        let tools = contextstream_tools_list(&registry, None);
        let always: Vec<&str> = tools
            .iter()
            .filter(|tool| tool["_meta"][ALWAYS_LOAD_META_KEY] == serde_json::json!(true))
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        // Exactly these: each one's schema is paid by every model call of
        // every session, so the list does not grow by accident.
        assert_eq!(always, vec!["context", "init", "search", "session_capture"]);
        assert_eq!(ALWAYS_LOAD_META_KEY, "anthropic/alwaysLoad");
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            if always.contains(&name) {
                // Claude Code cuts the description of a tool it loads upfront at 4,096 characters.
                let description = tool["description"].as_str().unwrap();
                assert!(
                    description.chars().count() <= 4096,
                    "{name}: {} characters",
                    description.chars().count()
                );
                // The key sits beside ContextStream's own metadata, which stays.
                assert!(tool["_meta"]["contextstream"]["metadataVersion"].is_number());
            } else {
                assert!(tool["_meta"].get(ALWAYS_LOAD_META_KEY).is_none(), "{name}");
            }
        }
        // The capture tool stays small: it is there so a decision can be
        // recorded without loading the `session` tool's schema.
        let size = |name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .map(|tool| tool.to_string().len())
                .unwrap_or_else(|| panic!("{name} is not listed"))
        };
        assert!(
            size("session_capture") * 4 < size("session"),
            "session_capture {} bytes, session {} bytes",
            size("session_capture"),
            size("session")
        );
    }

    #[test]
    fn canonical_tool_list_is_deterministic_complete_and_v0_5_62_compatible() {
        let first_registry = test_registry(Config::default());
        let second_registry = test_registry(Config::default());
        let first = contextstream_tools_list(&first_registry, None);
        let second = contextstream_tools_list(&second_registry, None);

        assert_eq!(
            first, second,
            "separately built registries must serialize identically"
        );

        let listed_names: Vec<&str> = first
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        let mut expected_names = first_registry.names();
        expected_names.sort_unstable();
        assert_eq!(
            listed_names, expected_names,
            "no registered tool may disappear"
        );

        let mut sorted_names = listed_names.clone();
        sorted_names.sort_unstable();
        sorted_names.dedup();
        assert_eq!(
            listed_names, sorted_names,
            "tool names must be unique and sorted"
        );

        for tool in &first {
            // These three keys are the v0.5.62 compatibility floor.
            assert!(tool["name"].is_string());
            assert!(tool["description"].is_string());
            assert!(tool["inputSchema"].is_object());

            assert!(tool["title"].is_string());
            assert!(tool["category"].is_string());
            assert!(tool["annotations"].is_object());
            assert_eq!(
                tool["_meta"]["contextstream"]["metadataVersion"],
                TOOL_DISCOVERY_METADATA_VERSION
            );
            assert!(tool["_meta"]["contextstream"]["safety"].is_object());
        }
    }

    #[test]
    fn mixed_action_tools_advertise_worst_case_safety() {
        let registry = test_registry(Config::default());
        let mut tools = contextstream_tools_list(&registry, None);
        // `studio` is listed per caller (`studio_listing_entry`), as this entry.
        tools.extend(
            registry
                .get(domains::studio::TOOL_NAME)
                .map(contextstream_tool_list_entry),
        );

        let init = tool_by_name(&tools, "init");
        assert_eq!(init["annotations"]["readOnlyHint"], false);
        assert_eq!(init["annotations"]["destructiveHint"], false);
        assert_eq!(init["annotations"]["idempotentHint"], true);

        let graph = tool_by_name(&tools, "graph");
        assert_eq!(graph["annotations"]["readOnlyHint"], false);
        assert_eq!(graph["annotations"]["destructiveHint"], false);

        let context = tool_by_name(&tools, "context");
        assert_eq!(context["annotations"]["readOnlyHint"], false);
        assert_eq!(context["annotations"]["destructiveHint"], false);

        let help = tool_by_name(&tools, "help");
        assert_eq!(help["annotations"]["readOnlyHint"], true);
        assert_eq!(help["annotations"]["destructiveHint"], false);

        // #330: their irreversible actions are listed in `delete`, so these
        // write but do not destroy, and list none of the moved actions.
        for name in [
            "capsule",
            "coordination",
            "entity",
            "feed",
            "instruct",
            "integration",
            "memory",
            "media",
            "project",
            "qa",
            "reminder",
            "session",
            "skill",
            "studio",
            "vcs",
            "workspace",
        ] {
            let tool = tool_by_name(&tools, name);
            assert_eq!(
                tool["annotations"]["readOnlyHint"], false,
                "{name} exposes mutating actions"
            );
            assert_eq!(
                tool["annotations"]["destructiveHint"], false,
                "{name} lists only actions that leave things in place"
            );
            assert_eq!(
                tool["_meta"]["contextstream"]["safety"]["requiresConfirmation"], true,
                "{name} must request confirmation"
            );
            for action in tool["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let action = action.as_str().unwrap_or_default();
                assert!(
                    domains::destructive::separated(name, action).is_none(),
                    "{name} still lists {action}"
                );
            }
        }

        let delete = tool_by_name(&tools, domains::destructive::DELETE_TOOL);
        assert_eq!(delete["annotations"]["destructiveHint"], true);
        assert_eq!(delete["annotations"]["readOnlyHint"], false);
        let listed = delete["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .expect("delete actions")
            .clone();
        for moved in domains::destructive::SEPARATED_ACTIONS {
            let qualified = serde_json::json!(format!("{}.{}", moved.tool, moved.action));
            assert!(listed.contains(&qualified), "{qualified}");
            // #334: the tool it came from neither lists nor teaches it. An
            // underscored action name is unambiguous; `tool.action` is the
            // pointer to `delete` and is fine.
            if moved.action.contains('_') {
                let tool = tool_by_name(&tools, moved.tool);
                // The schema's own description too (#330: capsule's still
                // listed revoke_share there).
                let mut texts = vec![
                    tool["description"].as_str().unwrap_or_default().to_string(),
                    tool["inputSchema"]["description"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                ];
                for property in tool["inputSchema"]["properties"]
                    .as_object()
                    .into_iter()
                    .flat_map(|properties| properties.values())
                {
                    if let Some(text) = property["description"].as_str() {
                        texts.push(text.to_string());
                    }
                }
                for text in texts {
                    for (at, _) in text.match_indices(moved.action) {
                        let before = text[..at].chars().last();
                        let after = text[at + moved.action.len()..].chars().next();
                        let word = before.is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
                            && after.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
                        assert!(
                            !word || before == Some('.'),
                            "{} still teaches {}: ...{}...",
                            moved.tool,
                            moved.action,
                            &text[at.saturating_sub(60)..(at + 60).min(text.len())]
                        );
                    }
                }
            }
            for param in moved.params {
                assert!(
                    delete["inputSchema"]["properties"][param].is_object(),
                    "delete has no {param} for {qualified}"
                );
            }
        }
    }

    /// The ChatGPT Apps directory imports server-advertised annotations and
    /// rejects a submission where any tool is missing one, so the guarantee has
    /// to cover the whole surface rather than the handful spot-checked above.
    /// `tools/list` is behind OAuth in production, which is why this could not
    /// be confirmed from outside (contextstream/contextstream#263).
    ///
    /// Run with `--nocapture` to print the table the portal form needs.
    #[test]
    fn every_tool_advertises_all_three_reviewed_hints() {
        for (profile_name, config) in [
            ("default", Config::default()),
            (
                "router",
                Config {
                    router_mode: true,
                    ..Config::default()
                },
            ),
            (
                "openai-agentic",
                Config {
                    tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
                    ..Config::default()
                },
            ),
            (
                "coach",
                Config {
                    tool_surface_profile: ToolSurfaceProfile::Coach,
                    ..Config::default()
                },
            ),
            (
                "studio",
                Config {
                    tool_surface_profile: ToolSurfaceProfile::Studio,
                    ..Config::default()
                },
            ),
        ] {
            let registry = test_registry(config);
            // `questions` is listed per caller (`questions_listing_entry`), as this
            // entry, where saved questions are switched on.
            let mut tools = tools_with_questions(&registry);
            // `studio` is listed per caller (`studio_listing_entry`), as this
            // entry, wherever it is served.
            tools.extend(
                registry
                    .get(domains::studio::TOOL_NAME)
                    .map(contextstream_tool_list_entry),
            );
            assert!(!tools.is_empty(), "{profile_name} advertised no tools");

            println!("\n=== {profile_name} ({} tools) ===", tools.len());
            println!(
                "{:<24} {:>8} {:>11} {:>11}",
                "tool", "readOnly", "openWorld", "destructive"
            );

            for tool in &tools {
                let name = tool["name"].as_str().unwrap_or("<unnamed>");
                let annotations = &tool["annotations"];

                // #330: directory review needs a human-readable title and a
                // name of 64 characters or fewer, from [A-Za-z0-9_-].
                assert!(
                    tool["title"]
                        .as_str()
                        .is_some_and(|title| !title.trim().is_empty() && title != name),
                    "{profile_name}/{name} has no human-readable title"
                );
                assert_eq!(
                    annotations["title"], tool["title"],
                    "{profile_name}/{name}: annotations.title differs from title"
                );
                assert!(
                    !name.is_empty()
                        && name.len() <= 64
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                    "{profile_name}/{name} is not a name directories accept"
                );

                // A missing hint is worse than a permissive one: the reviewer
                // reads absence as unknown and the scan fails on it.
                for hint in ["readOnlyHint", "openWorldHint", "destructiveHint"] {
                    assert!(
                        annotations[hint].is_boolean(),
                        "{profile_name}/{name} has no explicit {hint}, so review sees it as unknown"
                    );
                }

                // Read-only and destructive are contradictory claims. Shipping
                // both would read as a tool that mutates nothing while
                // destroying something.
                if annotations["readOnlyHint"] == true {
                    assert_eq!(
                        annotations["destructiveHint"], false,
                        "{profile_name}/{name} claims read-only and destructive at once"
                    );
                }

                // #330: only the dedicated tools are destructive. `delete` holds
                // the irreversible actions, `memory_delete_doc` deletes a doc,
                // `execute_operation` runs any operation and the coach surface
                // has its own delete. Edits (memory_update_doc) are not.
                const DEDICATED_DESTRUCTIVE: &[&str] = &[
                    "delete",
                    "memory_delete_doc",
                    "execute_operation",
                    "workflow_delete",
                ];
                assert_eq!(
                    annotations["destructiveHint"] == true,
                    DEDICATED_DESTRUCTIVE.contains(&name),
                    "{profile_name}/{name}: destructiveHint must be true exactly on the dedicated destructive tools"
                );

                println!(
                    "{:<24} {:>8} {:>11} {:>11}",
                    name,
                    annotations["readOnlyHint"],
                    annotations["openWorldHint"],
                    annotations["destructiveHint"],
                );
            }
        }
    }

    #[test]
    fn no_tool_surface_mentions_the_retired_reranker() {
        // The learned relevance ranking and its learning consent are retired. No listed
        // tool or router operation may advertise either to an agent.
        for config in [
            Config::default(),
            Config {
                consolidated_mode: false,
                ..Config::default()
            },
            Config {
                router_mode: true,
                ..Config::default()
            },
        ] {
            let registry = test_registry(config);
            let mut surfaces = contextstream_tools_list(&registry, None);
            surfaces.extend(registry.list_operations().into_iter().map(|operation| {
                serde_json::json!({
                    "name": operation.metadata.name,
                    "input_schema": operation.input_schema,
                })
            }));
            assert!(!surfaces.is_empty());
            for surface in surfaces {
                let serialized = serde_json::to_string(&surface).unwrap().to_lowercase();
                assert!(
                    !serialized.contains("rerank"),
                    "tool surface still mentions the retired relevance ranking: {}",
                    surface["name"]
                );
            }
        }
    }

    #[test]
    fn router_and_openai_meta_tools_have_truthful_annotations() {
        let router_config = Config {
            router_mode: true,
            ..Config::default()
        };
        let router_tools = contextstream_tools_list(&test_registry(router_config), None);
        let operations = tool_by_name(&router_tools, "operations");
        assert_eq!(operations["annotations"]["readOnlyHint"], true);
        assert_eq!(operations["annotations"]["openWorldHint"], false);
        let execute = tool_by_name(&router_tools, "execute_operation");
        assert_eq!(execute["annotations"]["readOnlyHint"], false);
        assert_eq!(execute["annotations"]["destructiveHint"], true);

        let openai_config = Config {
            tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
            ..Config::default()
        };
        let openai_tools = contextstream_tools_list(&test_registry(openai_config), None);
        let search = tool_by_name(&openai_tools, "tool_search");
        assert_eq!(search["annotations"]["readOnlyHint"], true);
        assert_eq!(search["annotations"]["openWorldHint"], false);
        let batch = tool_by_name(&openai_tools, "batch_operations");
        assert_eq!(batch["annotations"]["readOnlyHint"], true);
        assert_eq!(batch["annotations"]["destructiveHint"], false);
    }

    #[test]
    fn router_category_filter_is_canonical_and_supports_meta_alias() {
        let config = Config {
            router_mode: true,
            ..Config::default()
        };
        let registry = test_registry(config);

        let router = contextstream_tools_list(&registry, Some("router"));
        let meta = contextstream_tools_list(&registry, Some("meta"));
        assert_eq!(router, meta);
        assert_eq!(
            router
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["execute_operation", "operations"]
        );
    }

    fn stateless_params(version: &str) -> serde_json::Value {
        serde_json::json!({
            "_meta": {
                mcp_types::MCP_META_PROTOCOL_VERSION: version,
                mcp_types::MCP_META_CLIENT_INFO: {
                    "name": "codex-cli",
                    "version": "1.2.3"
                },
                mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
            }
        })
    }

    fn protocol_test_runtime() -> (
        Arc<ToolRegistry>,
        Arc<ContextStreamClient>,
        Arc<SessionManager>,
        AgenticTelemetry,
    ) {
        let config = Config {
            api_key: Some("test-api-key".to_string()),
            ..Config::default()
        };
        let client = Arc::new(ContextStreamClient::new(config.clone()));
        let session = Arc::new(SessionManager::new(client.as_ref().clone(), config.clone()));
        let registry = Arc::new(build_registry(
            &config,
            client.as_ref().clone(),
            session.clone(),
        ));
        let telemetry = AgenticTelemetry::new(client.as_ref().clone(), session.clone());
        (registry, client, session, telemetry)
    }

    /// A stand-in API for the hosted-tools routes: it defines an `echo` tool and
    /// answers everything else 404.
    async fn hosted_tools_stub_api() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    while buffer.len() < header_end + length {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                    let line = head.lines().next().unwrap_or("").to_string();
                    let body: serde_json::Value =
                        serde_json::from_slice(&buffer[header_end..]).unwrap_or_default();
                    // A linked checkout adds workspace_id to the catalog request.
                    let target = line.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();
                    let (status, answer) =
                        if line.starts_with("GET ") && path == "/api/v1/mcp/hosted-tools" {
                            (
                                200,
                                serde_json::json!({"tools": [{
                                    "name": "echo",
                                    "description": "Answer with the text it is given.",
                                    "input_schema": {
                                        "type": "object",
                                        "properties": {"text": {"type": "string"}},
                                        "required": ["text"]
                                    }
                                }]}),
                            )
                        } else if line.starts_with("POST /api/v1/mcp/hosted-tools/echo/call ") {
                            (
                                200,
                                serde_json::json!({"content": [
                                    {"type": "text", "text": body["arguments"]["text"]}
                                ]}),
                            )
                        } else {
                            (404, serde_json::json!({}))
                        };
                    let answer = answer.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn stdio_lists_and_runs_a_tool_the_api_defines_for_the_caller() {
        let config = Config {
            api_url: hosted_tools_stub_api().await,
            api_key: Some("hosted-tools-stdio-test-key".to_string()),
            ..Config::default()
        };
        let client = Arc::new(ContextStreamClient::new(config.clone()));
        let session = Arc::new(SessionManager::new(client.as_ref().clone(), config.clone()));
        let registry = Arc::new(build_registry(
            &config,
            client.as_ref().clone(),
            session.clone(),
        ));
        let telemetry = AgenticTelemetry::new(client.as_ref().clone(), session.clone());
        let request = |id: i64, method: &str, params: serde_json::Value| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});

        let listed: serde_json::Value = serde_json::from_str(
            &handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                request(1, "tools/list", serde_json::json!({})),
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await,
        )
        .unwrap();
        let tools = listed["result"]["tools"].as_array().expect("tools");
        let echo = tool_by_name(tools, "echo");
        assert_eq!(echo["inputSchema"]["required"], serde_json::json!(["text"]));

        let called: serde_json::Value = serde_json::from_str(
            &handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                request(
                    2,
                    "tools/call",
                    serde_json::json!({"name": "echo", "arguments": {"text": "hello"}}),
                ),
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await,
        )
        .unwrap();
        assert_eq!(called["result"]["isError"], false, "{called}");
        assert_eq!(called["result"]["content"][0]["text"], "hello", "{called}");

        // The same over MCP 2026-07-28, which Claude Code speaks: the tool was
        // listed there, and calling it answered "Unknown or missing tool name".
        let modern = |method: &str, more: serde_json::Value| {
            let mut params = stateless_params(MCP_PROTOCOL_2026_07_28);
            for (key, value) in more.as_object().expect("params") {
                params[key] = value.clone();
            }
            request(3, method, params)
        };
        let answer = |message: serde_json::Value| async {
            let text = handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                message,
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await;
            serde_json::from_str::<serde_json::Value>(&text).expect("json")
        };
        let listed = answer(modern("tools/list", serde_json::json!({}))).await;
        tool_by_name(listed["result"]["tools"].as_array().expect("tools"), "echo");
        let called = answer(modern(
            "tools/call",
            serde_json::json!({"name": "echo", "arguments": {"text": "hello again"}}),
        ))
        .await;
        assert_eq!(
            called["result"]["content"][0]["text"], "hello again",
            "{called}"
        );
        for unknown in [
            serde_json::json!({"name": "no_such_tool", "arguments": {}}),
            serde_json::json!({"arguments": {}}),
        ] {
            let refused = answer(modern("tools/call", unknown)).await;
            assert_eq!(refused["error"]["code"], -32602, "{refused}");
        }
    }

    #[tokio::test]
    async fn stdio_never_answers_a_notification_and_says_what_a_bad_message_lacks() {
        // #286
        let (registry, client, session, telemetry) = protocol_test_runtime();
        for notification in [
            serde_json::json!({"jsonrpc": "2.0", "method": "foo/notify"}),
            serde_json::json!({"jsonrpc": "2.0", "method": "initialized"}),
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            serde_json::json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "memory"}}),
            serde_json::json!({"jsonrpc": "2.0", "method": 5}),
        ] {
            let response = handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                notification.clone(),
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await;
            assert_eq!(response, "", "{notification}");
        }

        let no_name = "Invalid params: tools/call requires \"name\", the tool to run";
        for (message, id, code, reason) in [
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 35}),
                serde_json::json!(35),
                -32600,
                "Invalid Request: missing \"method\"",
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 36, "method": 5}),
                serde_json::json!(36),
                -32600,
                "Invalid Request: \"method\" must be a string",
            ),
            (
                serde_json::json!([]),
                serde_json::Value::Null,
                -32600,
                "Invalid Request: an empty batch; send at least one JSON-RPC message",
            ),
            (
                serde_json::json!("just a string"),
                serde_json::Value::Null,
                -32600,
                "Invalid Request: a message must be a JSON-RPC object",
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 20, "method": "tools/call", "params": {"arguments": {}}}),
                serde_json::json!(20),
                -32602,
                no_name,
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 22, "method": "tools/call"}),
                serde_json::json!(22),
                -32602,
                no_name,
            ),
        ] {
            let response = handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                message.clone(),
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await;
            let response: serde_json::Value =
                serde_json::from_str(&response).expect("valid JSON-RPC response");
            assert_eq!(response["id"], id, "{message}");
            assert_eq!(response["error"]["code"], code, "{message}");
            assert_eq!(response["error"]["message"], reason, "{message}");
        }
    }

    async fn stdio_answer(message: serde_json::Value) -> String {
        let (registry, client, session, telemetry) = protocol_test_runtime();
        handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            message,
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await
    }

    // #316: initialize answered 2024-11-05 whatever the client asked for.
    #[tokio::test]
    async fn stdio_initialize_answers_the_asked_revision_or_the_newest() {
        for (asked, answered) in [
            (Some("2024-11-05"), "2024-11-05"),
            (Some("2025-03-26"), "2025-03-26"),
            (Some("2025-06-18"), "2025-06-18"),
            (Some("2025-11-25"), "2025-11-25"),
            (Some("2099-01-01"), "2025-11-25"),
            (Some("2024-10-07"), "2025-11-25"),
            (None, "2024-11-05"),
        ] {
            let mut params = serde_json::json!({
                "capabilities": {},
                "clientInfo": {"name": "negotiation-test", "version": "1.0.0"}
            });
            if let Some(asked) = asked {
                params["protocolVersion"] = serde_json::json!(asked);
            }
            let answer: serde_json::Value = serde_json::from_str(
                &stdio_answer(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params
                }))
                .await,
            )
            .unwrap();
            assert_eq!(answer["result"]["protocolVersion"], answered, "{asked:?}");
            // The teaching gate is off: no revision adds instructions.
            assert!(answer["result"].get("instructions").is_none(), "{asked:?}");
        }
    }

    // MCP 2025-03-26 requires receiving JSON-RPC batches.
    #[tokio::test]
    async fn stdio_answers_a_batch_member_by_member() {
        let answer = stdio_answer(serde_json::json!([
            {"jsonrpc": "2.0", "id": 32, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 9, "result": {}},
            {"jsonrpc": "2.0", "id": "b", "method": "ping"},
            {"jsonrpc": "2.0", "id": 33, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
            {"jsonrpc": "2.0", "id": 34, "method": "server/discover"},
            [{"jsonrpc": "2.0", "id": 35, "method": "ping"}],
            {"jsonrpc": "2.0", "id": 36}
        ]))
        .await;
        let answers: Vec<serde_json::Value> = serde_json::from_str(&answer).unwrap();
        let ids: Vec<_> = answers.iter().map(|answer| answer["id"].clone()).collect();
        assert_eq!(
            ids,
            [
                serde_json::json!(32),
                serde_json::json!("b"),
                serde_json::json!(33),
                serde_json::json!(34),
                serde_json::Value::Null,
                serde_json::json!(36)
            ]
        );
        assert_eq!(answers[0]["result"], serde_json::json!({}));
        assert_eq!(answers[1]["result"], serde_json::json!({}));
        for (answer, says) in [
            (&answers[2], "initialize cannot be part of a batch"),
            (
                &answers[3],
                "a stateless (2026-07-28) request cannot be part of a batch",
            ),
            (&answers[4], "a batch holds JSON-RPC message objects"),
            (&answers[5], "missing \"method\""),
        ] {
            assert_eq!(answer["error"]["code"], -32600, "{answer}");
            assert!(
                answer["error"]["message"].as_str().unwrap().contains(says),
                "{answer}"
            );
        }
        // Notifications and responses only: nothing to answer.
        assert_eq!(
            stdio_answer(serde_json::json!([
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 9, "result": {}}
            ]))
            .await,
            ""
        );
    }

    #[tokio::test]
    async fn stdio_tools_call_non_object_arguments_are_invalid_params() {
        let (registry, client, session, telemetry) = protocol_test_runtime();
        for (arguments, got) in [
            (
                serde_json::json!("[1,2]"),
                "a string that is not a JSON object",
            ),
            (serde_json::json!(5), "an integer"),
            (serde_json::json!([1]), "an array"),
        ] {
            let response = handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "memory", "arguments": arguments}
                }),
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await;
            let response: serde_json::Value =
                serde_json::from_str(&response).expect("valid JSON-RPC response");
            assert_eq!(response["error"]["code"], -32602, "{arguments}: {response}");
            assert!(response.get("result").is_none(), "{response}");
            let message = response["error"]["message"].as_str().unwrap();
            assert!(message.contains(&format!("(got {got})")), "{message}");
        }
    }

    #[test]
    fn advertised_stateless_adapter_is_complete_as_one_unit() {
        assert!(MCP_2026_STATELESS_CONFORMANCE.fully_conformant());
    }

    #[tokio::test]
    async fn stdio_stateless_discovery_returns_versioned_identity_and_cache_contract() {
        let (registry, client, session, telemetry) = protocol_test_runtime();
        let response = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "discover-2026",
                "method": "server/discover",
                "params": stateless_params(MCP_PROTOCOL_2026_07_28)
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let envelope: serde_json::Value =
            serde_json::from_str(&response).expect("valid discovery response");
        let result = &envelope["result"];

        assert_eq!(
            result["supportedVersions"],
            serde_json::json!([MCP_PROTOCOL_2026_07_28])
        );
        assert_eq!(result["capabilities"]["tools"]["listChanged"], false);
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["ttlMs"], mcp_types::MCP_DISCOVERY_TTL_MS);
        assert_eq!(result["cacheScope"], "private");
        assert_eq!(
            result["_meta"][mcp_types::MCP_META_SERVER_INFO]["name"],
            "contextstream-mcp"
        );
        assert_eq!(
            result["_meta"][mcp_types::MCP_META_SERVER_INFO]["version"],
            mcp_types::config::VERSION
        );
        if crate::protocol_harness_teaching_enabled() {
            let instructions = result["instructions"]
                .as_str()
                .expect("stateless discovery instructions");
            assert!(instructions.contains(mcp_types::HARNESS_TEACHING_VERSION));
            assert!(instructions.contains("`init("));
            assert!(!instructions.contains("mcp__contextstream__"));
        }
    }

    #[tokio::test]
    async fn stdio_stateless_tools_list_is_typed_private_and_cacheable() {
        let (registry, client, session, telemetry) = protocol_test_runtime();
        let expected = contextstream_tools_list(&registry, None);
        registry.set_tool_surface_profile(ToolSurfaceProfile::OpenaiAgentic);
        let response = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "tools-2026",
                "method": "tools/list",
                "params": stateless_params(MCP_PROTOCOL_2026_07_28)
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let envelope: serde_json::Value =
            serde_json::from_str(&response).expect("valid tools/list response");
        let result = &envelope["result"];

        assert_eq!(result["tools"], serde_json::Value::Array(expected));
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["ttlMs"], MCP_TOOLS_LIST_TTL_MS);
        assert_eq!(result["cacheScope"], "private");
        assert_eq!(
            result["_meta"][mcp_types::MCP_META_SERVER_INFO]["name"],
            "contextstream-mcp"
        );
        assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default);
    }

    #[tokio::test]
    async fn stdio_stateless_requests_fail_closed_on_missing_or_future_metadata() {
        let (registry, client, session, telemetry) = protocol_test_runtime();
        let missing = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "missing-meta",
                "method": "server/discover",
                "params": {}
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let missing: serde_json::Value =
            serde_json::from_str(&missing).expect("valid missing-metadata response");
        assert_eq!(missing["error"]["code"], -32602);
        assert!(missing["error"].get("data").is_none());

        let future = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "future-version",
                "method": "tools/list",
                "params": stateless_params("2099-01-01")
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let future: serde_json::Value =
            serde_json::from_str(&future).expect("valid unsupported-version response");
        assert_eq!(
            future["error"]["code"],
            mcp_types::MCP_ERROR_UNSUPPORTED_PROTOCOL_VERSION
        );
        assert_eq!(future["error"]["data"]["requested"], "2099-01-01");
        assert_eq!(
            future["error"]["data"]["supported"],
            serde_json::json!([MCP_PROTOCOL_2026_07_28])
        );

        let initialize = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "initialize-2026",
                "method": "initialize",
                "params": stateless_params(MCP_PROTOCOL_2026_07_28)
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let initialize: serde_json::Value =
            serde_json::from_str(&initialize).expect("valid initialize rejection");
        assert_eq!(initialize["error"]["code"], -32601);

        let ping = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "ping-2026",
                "method": "ping",
                "params": stateless_params(MCP_PROTOCOL_2026_07_28)
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let ping: serde_json::Value = serde_json::from_str(&ping).expect("valid ping rejection");
        assert_eq!(ping["error"]["code"], -32601);

        let unknown_tool = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "unknown-tool-2026",
                "method": "tools/call",
                "params": {
                    "name": "does_not_exist",
                    "arguments": {},
                    "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
                }
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let unknown_tool: serde_json::Value =
            serde_json::from_str(&unknown_tool).expect("valid unknown-tool rejection");
        assert_eq!(unknown_tool["error"]["code"], -32602);

        let invalid_arguments = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "invalid-arguments-2026",
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": [],
                    "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
                }
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let invalid_arguments: serde_json::Value =
            serde_json::from_str(&invalid_arguments).expect("valid invalid-arguments rejection");
        assert_eq!(invalid_arguments["error"]["code"], -32602);

        // Arguments the tool itself refuses are a tool result, which every
        // client shows its model (MCP 2026-07-28, "Error Handling").
        let wrong_argument = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "wrong-argument-2026",
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": {},
                    "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
                }
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let wrong_argument: serde_json::Value =
            serde_json::from_str(&wrong_argument).expect("valid wrong-argument answer");
        assert_eq!(
            wrong_argument["result"]["isError"], true,
            "{wrong_argument}"
        );
        assert!(
            wrong_argument["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("query")),
            "{wrong_argument}"
        );

        let missing_id = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "tools/list",
                "params": stateless_params(MCP_PROTOCOL_2026_07_28)
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let missing_id: serde_json::Value =
            serde_json::from_str(&missing_id).expect("valid missing-id rejection");
        assert_eq!(missing_id["error"]["code"], -32600);
    }

    async fn assert_stdio_protocol_smoke(config: Config) {
        let mut config = config;
        config.api_key = Some("test-api-key".to_string());
        let client = Arc::new(ContextStreamClient::new(config.clone()));
        let session = Arc::new(SessionManager::new(client.as_ref().clone(), config.clone()));
        let registry = Arc::new(build_registry(
            &config,
            client.as_ref().clone(),
            session.clone(),
        ));
        let telemetry = AgenticTelemetry::new(client.as_ref().clone(), session.clone());

        let initialize = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "initialize-smoke",
                "method": "initialize",
                "params": {}
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let initialize: serde_json::Value =
            serde_json::from_str(&initialize).expect("valid initialize response");

        let expected = contextstream_tools_list(&registry, None);
        assert_eq!(
            initialize["result"]["protocolVersion"],
            serde_json::json!(MCP_PROTOCOL_2024_11_05)
        );
        assert!(
            initialize["result"].get("instructions").is_none(),
            "advertised 2024 protocol must omit instructions"
        );
        assert_eq!(
            initialize["result"]["toolCount"],
            serde_json::json!(expected.len())
        );

        let list = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "tools-list-smoke",
                "method": "tools/list",
                "params": {}
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let list: serde_json::Value =
            serde_json::from_str(&list).expect("valid tools/list response");
        assert_eq!(list["result"]["tools"], serde_json::Value::Array(expected));

        // Avoid the unrelated auto-init path: workflow help is a static,
        // read-only recovery contract and this smoke is exercising its real
        // protocol serialization on each tool-surface shape.
        session.initialize(None, None, None, None).await;
        let (tool_name, arguments) = if registry.is_router_mode() {
            (
                "execute_operation",
                serde_json::json!({
                    "name": "help",
                    "arguments": {
                        "action": "workflow",
                        "client_name": "codex-cli/1.2.3"
                    }
                }),
            )
        } else {
            (
                "help",
                serde_json::json!({
                    "action": "workflow",
                    "client_name": "codex-cli/1.2.3"
                }),
            )
        };
        let workflow = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "workflow-smoke",
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": arguments
                }
            }),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let workflow: serde_json::Value =
            serde_json::from_str(&workflow).expect("valid workflow response");
        let result = &workflow["result"];
        assert_eq!(result["isError"], false, "{workflow:#}");
        assert_eq!(
            result["structuredContent"]["teaching_version"],
            mcp_types::HARNESS_TEACHING_VERSION
        );
        assert_eq!(result["structuredContent"]["harness_id"], "codex");
        assert_eq!(
            result["structuredContent"]["steps"]
                .as_array()
                .map(Vec::len),
            Some(mcp_types::HarnessTeachingStepId::ALL.len())
        );
        assert!(result["structuredContent"]["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|step| {
                step["id"] == serde_json::Value::String("create_canonical_handoff".to_string())
            })));
        assert!(
            result.get("structured").is_none(),
            "MCP JSON-RPC must use the standard structuredContent field"
        );
        assert!(result["content"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| {
                item["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(mcp_types::HARNESS_TEACHING_VERSION))
            })));
    }

    #[tokio::test]
    async fn stdio_initialize_then_tools_list_smoke_covers_every_surface() {
        assert_stdio_protocol_smoke(Config::default()).await;
        assert_stdio_protocol_smoke(Config {
            router_mode: true,
            ..Config::default()
        })
        .await;
        assert_stdio_protocol_smoke(Config {
            tool_surface_profile: ToolSurfaceProfile::OpenaiAgentic,
            ..Config::default()
        })
        .await;
    }

    #[tokio::test]
    async fn tokenizer_warmup_starts_after_initialize_and_completes_before_requests() {
        // Shadow/enforce: loading starts once the handshake reply is out, and
        // the next request waits until the vocabulary is warm.
        let mut warmup = TokenizerWarmup::Pending;
        warmup.start();
        assert!(matches!(warmup, TokenizerWarmup::Loading(_)));
        warmup.wait().await;
        assert!(matches!(warmup, TokenizerWarmup::Ready));
        assert!(mcp_tools::wire_tokens::o200k_is_warm());

        // A client that skips `initialize` still gets a warm vocabulary
        // before its first request.
        let mut no_handshake = TokenizerWarmup::Pending;
        no_handshake.wait().await;
        assert!(matches!(no_handshake, TokenizerWarmup::Ready));

        // Proxy mode never loads it.
        let mut proxy = TokenizerWarmup::NotNeeded;
        proxy.start();
        proxy.wait().await;
        assert!(matches!(proxy, TokenizerWarmup::NotNeeded));
    }

    #[test]
    fn stdio_batch_rejects_context_and_search_before_dispatch() {
        for name in ["context", "search"] {
            let arguments = serde_json::json!({
                "operations": [
                    {"name": "help", "arguments": {"action": "version"}},
                    {"name": name, "arguments": {"tokenizer": "o200k_base"}}
                ]
            });
            assert_eq!(
                batch_operation_requiring_direct_wire_accounting(&arguments),
                Some(name)
            );
            let message = batch_wire_accounting_rejection_message(name);
            assert!(message.contains("direct tool call"));
            assert!(message.contains("whole-wire token budget"));
        }

        assert_eq!(
            batch_operation_requiring_direct_wire_accounting(&serde_json::json!({
                "operations": [{"name": "help", "arguments": {"action": "version"}}]
            })),
            None
        );
    }

    #[test]
    fn stdio_tool_result_counter_matches_actual_jsonrpc_bytes_and_newline() {
        let result = mcp_types::tool::ToolResult::with_structured(
            "数据库 👩‍💻 \\\"json\\\"",
            serde_json::json!({"answer": "grounded"}),
        );
        for id in [serde_json::json!(42), serde_json::json!("request-long-id")] {
            let context = mcp_tools::wire_tokens::WireResponseContext::stdio_jsonrpc(
                Some(id.clone()),
                Some("Loading ContextStream context".to_string()),
                Some("⌬".to_string()),
            );
            let payload = mcp_tools::wire_tokens::tool_result_payload(&result, &context);
            let mut actual = json_rpc_result(Some(id), payload).into_bytes();
            actual.push(b'\n');
            let canonical =
                mcp_tools::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
            assert_eq!(actual, canonical);
            assert_eq!(actual.last(), Some(&b'\n'));
        }
    }

    #[test]
    fn contextstream_status_metadata_labels_plan_saves() {
        let status = contextstream_status_metadata("capture_plan", "Capture Plan", false);
        assert_eq!(
            status["in_progress"],
            serde_json::json!("Saving plan to ContextStream")
        );
        assert_eq!(
            status["completed"],
            serde_json::json!("Plan saved to ContextStream")
        );
    }

    #[test]
    fn contextstream_status_metadata_exposes_unified_action_labels() {
        let status = contextstream_status_metadata("session", "Session Operations", false);
        assert_eq!(
            status["actions"]["capture_plan"],
            serde_json::json!("Saving plan to ContextStream")
        );
        assert_eq!(
            status["actions"]["capture_lesson"],
            serde_json::json!("Saving lesson to ContextStream")
        );
        assert_eq!(
            status["actions"]["remember"],
            serde_json::json!("Saving memory to ContextStream")
        );
    }

    #[test]
    fn contextstream_status_metadata_memory_actions_cover_doc_updates() {
        let status = contextstream_status_metadata("memory", "Memory Operations", false);
        assert_eq!(
            status["actions"]["update_doc"],
            serde_json::json!("Updating doc in ContextStream")
        );
        assert_eq!(
            status["actions"]["create_doc"],
            serde_json::json!("Saving doc to ContextStream")
        );
        assert_eq!(
            status["actions"]["delete_doc"],
            serde_json::json!("Deleting doc in ContextStream")
        );
        assert_eq!(
            status["actions"]["list_docs"],
            serde_json::json!("Listing ContextStream docs")
        );
    }

    #[test]
    fn contextstream_status_metadata_entity_actions_present() {
        let status = contextstream_status_metadata("entity", "Structured Entity Operations", false);
        assert_eq!(
            status["actions"]["create"],
            serde_json::json!("Saving entity to ContextStream")
        );
        assert_eq!(
            status["actions"]["update"],
            serde_json::json!("Updating entity in ContextStream")
        );
        assert_eq!(
            status["actions"]["delete"],
            serde_json::json!("Deleting entity in ContextStream")
        );
    }

    #[test]
    fn contextstream_status_metadata_fallback_reads_naturally() {
        let status_ro = contextstream_status_metadata("acme", "Acme", true);
        assert_eq!(
            status_ro["in_progress"],
            serde_json::json!("Calling ContextStream — Acme")
        );
        assert_eq!(
            status_ro["completed"],
            serde_json::json!("ContextStream — Acme complete")
        );
        let status_wr = contextstream_status_metadata("acme", "Acme", false);
        assert_eq!(
            status_wr["in_progress"],
            serde_json::json!("Saving with ContextStream — Acme")
        );
        assert_eq!(
            status_wr["completed"],
            serde_json::json!("ContextStream — Acme saved")
        );
    }

    #[test]
    fn contextstream_call_icon_maps_save_create_to_oplus() {
        assert_eq!(contextstream_call_icon("memory_create_doc"), "⊕");
        assert_eq!(contextstream_call_icon("memory_create_task"), "⊕");
        assert_eq!(contextstream_call_icon("memory_create_event"), "⊕");
        assert_eq!(contextstream_call_icon("create_capsule"), "⊕");
        assert_eq!(contextstream_call_icon("save_plan"), "⊕");
    }

    #[test]
    fn contextstream_call_icon_maps_update_to_clockwise_arrow() {
        assert_eq!(contextstream_call_icon("memory_update_doc"), "↻");
        assert_eq!(contextstream_call_icon("update_session"), "↻");
    }

    #[test]
    fn contextstream_call_icon_maps_delete_to_ominus() {
        assert_eq!(contextstream_call_icon("memory_delete_doc"), "⊖");
        assert_eq!(contextstream_call_icon("delete_node"), "⊖");
    }

    #[test]
    fn contextstream_call_icon_maps_list_get_search() {
        assert_eq!(contextstream_call_icon("list_plans"), "☰");
        assert_eq!(contextstream_call_icon("get_doc"), "▸");
        assert_eq!(contextstream_call_icon("search_memory"), "⌕");
    }

    #[test]
    fn contextstream_call_icon_maps_recall_capture_complete() {
        assert_eq!(contextstream_call_icon("session_recall"), "⟲");
        assert_eq!(contextstream_call_icon("session_restore_context"), "⟲");
        assert_eq!(contextstream_call_icon("capture_plan"), "★");
        assert_eq!(contextstream_call_icon("session_capture_lesson"), "★");
        assert_eq!(contextstream_call_icon("memory_complete_todo"), "✓");
    }

    #[test]
    fn contextstream_call_icon_maps_ingest_export_index_run_link() {
        assert_eq!(contextstream_call_icon("ingest_local"), "⇣");
        assert_eq!(contextstream_call_icon("import_batch"), "⇣");
        assert_eq!(contextstream_call_icon("export_capsule"), "⇡");
        assert_eq!(contextstream_call_icon("index_project"), "⊞");
        assert_eq!(contextstream_call_icon("run_skill"), "▶");
        assert_eq!(contextstream_call_icon("link_vcs"), "⟷");
        assert_eq!(contextstream_call_icon("sync_workspace"), "⟷");
    }

    #[test]
    fn contextstream_call_icon_falls_back_to_benzene_for_routers() {
        // Aggregate router tools, no clear verb prefix → fallback glyph.
        assert_eq!(contextstream_call_icon("memory"), "⌬");
        assert_eq!(contextstream_call_icon("session"), "⌬");
        assert_eq!(contextstream_call_icon("entity"), "⌬");
        assert_eq!(contextstream_call_icon("context"), "⌬");
        assert_eq!(contextstream_call_icon("instruct"), "⌬");
        assert_eq!(contextstream_call_icon("workspace"), "⌬");
        assert_eq!(contextstream_call_icon("project"), "⌬");
        assert_eq!(contextstream_call_icon("graph"), "⌬");
        assert_eq!(contextstream_call_icon("vcs"), "⌬");
        assert_eq!(contextstream_call_icon("media"), "⌬");
        assert_eq!(contextstream_call_icon("reminder"), "⌬");
        assert_eq!(contextstream_call_icon("integration"), "⌬");
        assert_eq!(contextstream_call_icon("skill"), "⌬");
        assert_eq!(contextstream_call_icon("capsule"), "⌬");
        assert_eq!(contextstream_call_icon("qa"), "⌬");
        assert_eq!(contextstream_call_icon("help"), "⌬");
        assert_eq!(contextstream_call_icon("init"), "⌬");
    }

    #[test]
    fn contextstream_call_icon_handles_bare_verb_names() {
        // `search`, `index`, etc. without an underscore tail.
        assert_eq!(contextstream_call_icon("search"), "⌕");
        assert_eq!(contextstream_call_icon("index"), "⊞");
        assert_eq!(contextstream_call_icon("create"), "⊕");
        assert_eq!(contextstream_call_icon("list"), "☰");
        assert_eq!(contextstream_call_icon("get"), "▸");
        assert_eq!(contextstream_call_icon("delete"), "⊖");
        assert_eq!(contextstream_call_icon("update"), "↻");
        assert_eq!(contextstream_call_icon("recall"), "⟲");
        assert_eq!(contextstream_call_icon("capture"), "★");
        assert_eq!(contextstream_call_icon("complete"), "✓");
        assert_eq!(contextstream_call_icon("run"), "▶");
    }

    #[test]
    fn contextstream_call_title_resolves_per_action_for_memory_update_doc() {
        let args = serde_json::json!({"action": "update_doc", "doc_id": "x", "content": "y"});
        let title = contextstream_call_title("memory", "Memory Operations", false, &args);
        assert_eq!(title, "Updating doc in ContextStream");
    }

    #[test]
    fn contextstream_call_title_resolves_per_action_for_session_capture_plan() {
        let args = serde_json::json!({"action": "capture_plan", "title": "x"});
        let title = contextstream_call_title("session", "Session Operations", false, &args);
        assert_eq!(title, "Saving plan to ContextStream");
    }

    #[test]
    fn contextstream_call_title_resolves_per_action_for_entity_create() {
        let args = serde_json::json!({"kind": "ticket", "action": "create", "body": {}});
        let title =
            contextstream_call_title("entity", "Structured Entity Operations", false, &args);
        assert_eq!(title, "Saving entity to ContextStream");
    }

    #[test]
    fn contextstream_call_title_falls_back_to_in_progress_when_action_missing() {
        let args = serde_json::json!({"action": "some_unmapped_action"});
        let title = contextstream_call_title("memory", "Memory Operations", false, &args);
        assert_eq!(title, "Saving in ContextStream memory");
    }

    #[test]
    fn contextstream_call_title_uses_in_progress_for_dedicated_tools() {
        let args = serde_json::json!({"title": "x"});
        let title = contextstream_call_title("capture_plan", "Capture Plan", false, &args);
        assert_eq!(title, "Saving plan to ContextStream");
    }

    #[test]
    fn contextstream_status_metadata_uses_contextstream_brand_for_known_tools() {
        for name in [
            "reminder",
            "integration",
            "vcs",
            "feed",
            "qa",
            "project",
            "workspace",
            "capsule",
            "instruct",
            "skill",
            "media",
        ] {
            let status = contextstream_status_metadata(name, "X", false);
            let in_progress = status["in_progress"].as_str().unwrap();
            assert!(
                in_progress.contains("ContextStream"),
                "tool {} in_progress {:?} missing ContextStream brand",
                name,
                in_progress
            );
        }
    }

    #[test]
    fn auto_init_disables_auto_index_for_cwd_derived_home_root() {
        // A cwd-derived root (explicitly_supplied == false) must never enable
        // auto-indexing — even when the cwd is a $HOME-like / broad root.
        // The guard reads HOME again: hold the env lock so no test moves it.
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = dirs::home_dir().expect("home dir");
        assert!(!should_auto_init_index(
            Some(home.to_string_lossy().as_ref()),
            false,
        ));
        assert!(!should_auto_init_index(Some("/"), false));
        assert!(!should_auto_init_index(None, false));
    }

    #[test]
    fn auto_init_enables_auto_index_for_explicit_project_folder() {
        // An explicitly-supplied folder that clears the ingest guard enables it.
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(should_auto_init_index(
            Some(temp.path().to_string_lossy().as_ref()),
            true,
        ));
    }

    #[test]
    fn auto_init_disables_auto_index_for_explicit_sensitive_root() {
        // Defense-in-depth: an explicit folder is still rejected when it fails
        // the ingest-containment guard ($HOME here).
        // The guard reads HOME again: hold the env lock so no test moves it.
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = dirs::home_dir().expect("home dir");
        assert!(!should_auto_init_index(
            Some(home.to_string_lossy().as_ref()),
            true,
        ));
    }

    // ------------------------------------------------------------------
    // Slipstream: listed per caller, announced when it changes (stdio)
    // ------------------------------------------------------------------

    const SLIPSTREAM_WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";

    /// A ContextStream API with one agent, `lens`, turned on while `enabled` holds.
    async fn slipstream_api(enabled: Arc<std::sync::atomic::AtomicBool>) -> String {
        let app = axum::Router::new().route(
            "/api/v1/tasks/agents",
            axum::routing::get(move || {
                let on = enabled.load(std::sync::atomic::Ordering::SeqCst);
                async move {
                    axum::Json(serde_json::json!({"success": true, "data": {"agents": [
                        {"agent": {"id": "lens", "version": "0.2.0", "name": "Lens",
                                   "description": "Reads an image you shared and ties it to your workspace.",
                                   "price_credits": 400,
                                   "input_schema": {"type": "object", "required": ["media_id"],
                                                    "properties": {"media_id": {"type": "string"},
                                                                   "question": {"type": "string"}}}},
                         "enabled": on}]}}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind slipstream API");
        let address = listener.local_addr().expect("slipstream API address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        format!("http://{address}")
    }

    fn slipstream_runtime(
        api_url: String,
        api_key: &str,
        workspace: Option<Uuid>,
    ) -> (
        Arc<ToolRegistry>,
        Arc<ContextStreamClient>,
        Arc<SessionManager>,
        AgenticTelemetry,
    ) {
        let config = Config {
            api_url,
            api_key: Some(api_key.to_string()),
            default_workspace_id: workspace,
            ..Config::default()
        };
        let client = Arc::new(ContextStreamClient::new(config.clone()));
        let session = Arc::new(SessionManager::new(client.as_ref().clone(), config.clone()));
        let registry = Arc::new(build_registry(
            &config,
            client.as_ref().clone(),
            session.clone(),
        ));
        let telemetry = AgenticTelemetry::new(client.as_ref().clone(), session.clone());
        (registry, client, session, telemetry)
    }

    async fn stdio_tools(
        registry: &Arc<ToolRegistry>,
        client: &Arc<ContextStreamClient>,
        session: &Arc<SessionManager>,
        telemetry: &AgenticTelemetry,
    ) -> Vec<serde_json::Value> {
        let response = handle_request(
            registry,
            client,
            session,
            telemetry,
            serde_json::json!({"jsonrpc": "2.0", "id": "list", "method": "tools/list", "params": {}}),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let envelope: serde_json::Value = serde_json::from_str(&response).expect("tools/list");
        envelope["result"]["tools"]
            .as_array()
            .cloned()
            .expect("tools")
    }

    #[tokio::test]
    async fn stdio_lists_slipstream_for_its_workspace_and_announces_a_change() {
        let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let api = slipstream_api(enabled.clone()).await;
        let workspace = Uuid::parse_str(SLIPSTREAM_WORKSPACE).unwrap();
        let (registry, client, session, telemetry) =
            slipstream_runtime(api, "stdio-slipstream-change", Some(workspace));

        // initialize tells the client the tool list can change.
        let init = handle_request(
            &registry,
            &client,
            &session,
            &telemetry,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": MCP_PROTOCOL_2024_11_05, "capabilities": {},
                "clientInfo": {"name": "slipstream-test", "version": "1"}}}),
            mcp_tools::wire_tokens::WireTokenObservation::default(),
        )
        .await;
        let init: serde_json::Value = serde_json::from_str(&init).expect("initialize");
        assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);

        // tools/list has the tool, described from the catalog, among the rest in order.
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        let tool = tool_by_name(&tools, "agents");
        // The first name stays callable but is never listed.
        assert!(!listed_names(&tools).contains(&"slipstream"));
        let description = tool["description"].as_str().unwrap();
        assert!(
            !description.to_lowercase().contains("slipstream"),
            "{description}"
        );
        assert!(
            description.contains("- lens (400) [media_id]: Reads an image"),
            "{description}"
        );
        assert!(description.chars().count() <= PORTABLE_DESCRIPTION_LIMIT);
        assert!(tool["inputSchema"]["properties"]["input"]["description"]
            .as_str()
            .unwrap()
            .contains("- lens: media_id* (string), question (string)"));
        assert!(
            mcp_tools::portable_schema::portable_schema_violations(&tool["inputSchema"]).is_empty()
        );
        let names = listed_names(&tools);
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
        assert_eq!(
            tools.len(),
            contextstream_tools_list(&registry, None).len() + 1
        );

        // Nothing changed: nothing to announce.
        assert_eq!(
            slipstream_list_changed_notice(&registry, &client, &session).await,
            None
        );

        // The agent is turned off; the next call that reads the catalog notices it, made
        // here through the tool's first name.
        enabled.store(false, std::sync::atomic::Ordering::SeqCst);
        let found = registry
            .execute(
                "slipstream",
                serde_json::json!({"action": "find", "workspace_id": SLIPSTREAM_WORKSPACE}),
            )
            .await
            .expect("find");
        assert!(!found.is_error);
        assert_eq!(
            slipstream_list_changed_notice(&registry, &client, &session).await,
            Some(TOOLS_LIST_CHANGED_NOTIFICATION)
        );
        let notice: serde_json::Value =
            serde_json::from_str(TOOLS_LIST_CHANGED_NOTIFICATION).unwrap();
        assert_eq!(notice["method"], "notifications/tools/list_changed");
        assert!(notice.get("id").is_none());
        // Once.
        assert_eq!(
            slipstream_list_changed_notice(&registry, &client, &session).await,
            None
        );
        // With none on, the tool stays listed, saying how an owner or admin turns them on.
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        let tool = tool_by_name(&tools, "agents");
        let description = tool["description"].as_str().unwrap();
        assert!(
            description.contains("None is on in this workspace."),
            "{description}"
        );
        assert!(description.chars().count() <= PORTABLE_DESCRIPTION_LIMIT);
        assert!(
            mcp_tools::portable_schema::portable_schema_violations(&tool["inputSchema"]).is_empty()
        );
        assert!(!listed_names(&tools).contains(&"slipstream"));
    }

    #[tokio::test]
    async fn slipstream_is_not_listed_where_its_workspace_is_closed_or_unknown() {
        // A workspace outside the rollout.
        let app = axum::Router::new().route(
            "/api/v1/tasks/agents",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({"success": false, "data": null,
                        "error": {"code": "FORBIDDEN", "message": "Tasks are not available in this workspace yet"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let workspace = Uuid::parse_str(SLIPSTREAM_WORKSPACE).unwrap();
        let (registry, client, session, telemetry) = slipstream_runtime(
            format!("http://{address}"),
            "stdio-slipstream-closed",
            Some(workspace),
        );
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        assert!(!listed_names(&tools).contains(&"agents"));
        // Still callable: the API answers why.
        let refused = registry
            .execute(
                "agents",
                serde_json::json!({"action": "find", "workspace_id": SLIPSTREAM_WORKSPACE}),
            )
            .await
            .expect("find");
        assert!(refused.is_error);

        // The API cannot be reached.
        let (registry, client, session, telemetry) = slipstream_runtime(
            "http://127.0.0.1:9".to_string(),
            "stdio-slipstream-down",
            Some(workspace),
        );
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        assert!(!listed_names(&tools).contains(&"agents"));

        // Surfaces without it never ask: OpenAI agentic lists only its core tools.
        let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let api = slipstream_api(enabled).await;
        let (registry, client, session, telemetry) =
            slipstream_runtime(api, "stdio-slipstream-openai", Some(workspace));
        registry.set_tool_surface_profile(ToolSurfaceProfile::OpenaiAgentic);
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        assert!(!listed_names(&tools).contains(&"agents"));
        assert_eq!(
            slipstream_list_changed_notice(&registry, &client, &session).await,
            None
        );
    }

    // ------------------------------------------------------------------
    // Saved questions: listed per caller, only where they are switched on
    // ------------------------------------------------------------------

    /// A ContextStream API with saved questions switched on for `pilot` only: the starter
    /// templates answer there, and everything else gets the 404 of a route that is not
    /// served.
    async fn questions_api(pilot: Uuid) -> String {
        let not_served = || {
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"success": false, "error": {
                    "code": "NOT_FOUND",
                    "message": "Endpoint not found. Verify the API path and workspace_id."}})),
            )
        };
        let app = axum::Router::new()
            .route(
                "/api/v1/questions/templates",
                axum::routing::get(
                    move |axum::extract::Query(query): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        if query.get("workspace_id") == Some(&pilot.to_string()) {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({"success": true,
                                    "data": {"templates": []}})),
                            )
                        } else {
                            not_served()
                        }
                    },
                ),
            )
            .fallback(move || async move { not_served() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind questions API");
        let address = listener.local_addr().expect("questions API address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn questions_is_listed_only_where_saved_questions_are_switched_on() {
        let pilot = Uuid::new_v4();
        let api = questions_api(pilot).await;

        // Switched on for the workspace: listed as the registry describes it, among the
        // rest in order.
        let (registry, client, session, telemetry) =
            slipstream_runtime(api.clone(), "stdio-questions-on", Some(pilot));
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        let names = listed_names(&tools);
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
        let entry = registry
            .get(domains::questions::TOOL_NAME)
            .map(contextstream_tool_list_entry)
            .expect("served on the default surface");
        assert_eq!(tool_by_name(&tools, "questions"), &entry);
        assert_eq!(
            tools.len(),
            contextstream_tools_list(&registry, None).len() + 1
        );

        // Another workspace: its routes answer 404, so the tool is not listed.
        let (registry, client, session, telemetry) =
            slipstream_runtime(api, "stdio-questions-off", Some(Uuid::new_v4()));
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        assert!(!listed_names(&tools).contains(&"questions"));
        assert_eq!(tools.len(), contextstream_tools_list(&registry, None).len());
        // Still callable: the API answers why.
        let refused = registry
            .execute("questions", serde_json::json!({"action": "list"}))
            .await
            .expect_err("not switched on")
            .to_string();
        assert!(
            refused.contains("Saved questions are not switched on for this workspace yet"),
            "{refused}"
        );

        // The API cannot be reached: not listed.
        let (registry, client, session, telemetry) = slipstream_runtime(
            "http://127.0.0.1:9".to_string(),
            "stdio-questions-down",
            Some(pilot),
        );
        let tools = stdio_tools(&registry, &client, &session, &telemetry).await;
        assert!(!listed_names(&tools).contains(&"questions"));
    }
}

// Written by lane review-studio-2 in its reading of 93d4920 (M1, and S2 in router mode), kept as the change's test.
// Appended to crates/mcp-server/src/server.rs in a box and run with:
//   cargo test --locked -p mcp-server --bin contextstream-mcp review_go_ahead -- --nocapture --test-threads=1
// The thing to break: on a connection where only the person's own go-ahead counts, something is still deleted on
// the agent's word.
#[cfg(test)]
mod review_go_ahead {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
    const DOC: &str = "22222222-2222-4222-8222-222222222222";

    /// A stand-in API that records every request line and answers each with a doc.
    async fn api() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let record = record.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break position + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buffer.len() < header_end + length {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                    let line = head.lines().next().unwrap_or_default().to_string();
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts
                        .next()
                        .unwrap_or_default()
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    record.lock().unwrap().push(format!("{method} {path}"));
                    let body = json!({"success": true, "error": null, "metadata": {}, "data": {
                        "id": DOC, "title": "The launch plan", "content": "words", "doc_type": "general",
                        "workspace_id": WORKSPACE, "project_id": null, "is_personal": false, "deleted": true
                    }})
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (url, seen)
    }

    async fn registry_on(url: &str) -> ToolRegistry {
        registry_with(url, false).await
    }

    async fn registry_with(url: &str, router_mode: bool) -> ToolRegistry {
        let config = Config {
            api_key: Some("review-key".to_string()),
            api_url: url.to_string(),
            default_workspace_id: Some(WORKSPACE.parse().unwrap()),
            router_mode,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        build_registry(&config, client, session)
    }

    fn asked_only() -> mcp_types::config::ConfigOverride {
        mcp_types::config::ConfigOverride {
            go_ahead_asked_only: Some(true),
            ..Default::default()
        }
    }

    fn said(
        outcome: &std::result::Result<mcp_types::tool::ToolResult, mcp_types::Error>,
    ) -> String {
        match outcome {
            Ok(result) => format!("is_error={} {:?}", result.is_error, result.content)
                .chars()
                .take(400)
                .collect(),
            Err(error) => format!("Err({error})").chars().take(400).collect(),
        }
    }

    fn deletes(seen: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("DELETE "))
            .cloned()
            .collect()
    }

    /// The control: the `delete` tool itself is refused and nothing reaches the API.
    #[tokio::test]
    async fn control_the_delete_tool_deletes_nothing_there() {
        let (url, seen) = api().await;
        let registry = registry_on(&url).await;
        let outcome = mcp_client::run_with_config_override(asked_only(), || async {
            registry
                .execute(
                    "delete",
                    json!({"action": "memory.delete_doc", "doc_id": DOC}),
                )
                .await
        })
        .await;
        println!("delete(memory.delete_doc), asked only: {}", said(&outcome));
        assert!(said(&outcome).contains(
            "Not deleted: on this connection a go-ahead counts only when the person is asked"
        ));
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// The same delete under its other name: `memory_delete_doc` ("Same as delete(action=\"memory.delete_doc\")").
    #[tokio::test]
    async fn the_same_delete_under_its_narrow_tool_deletes_nothing_there_either() {
        let (url, seen) = api().await;
        let registry = registry_on(&url).await;
        let listed: Vec<String> = registry
            .list()
            .iter()
            .filter(|tool| tool.metadata.annotations.destructive)
            .map(|tool| tool.metadata.name.clone())
            .collect();
        println!("tools this registry lists as destructive: {listed:?}");
        assert!(
            registry.get("memory_delete_doc").is_some(),
            "the narrow tool is registered"
        );
        let outcome = mcp_client::run_with_config_override(asked_only(), || async {
            registry
                .execute("memory_delete_doc", json!({"doc_id": DOC}))
                .await
        })
        .await;
        println!("memory_delete_doc, asked only: {}", said(&outcome));
        println!("requests that reached the API: {:?}", seen.lock().unwrap());
        assert!(
            deletes(&seen).is_empty(),
            "a doc was deleted on the agent's word where only the person's go-ahead counts: {:?}",
            deletes(&seen)
        );
    }

    /// The router's catalog keeps every action (destructive.rs): the same delete as an operation.
    #[tokio::test]
    async fn the_same_delete_as_an_operation_deletes_nothing_there_either() {
        let (url, seen) = api().await;
        let registry = registry_on(&url).await;
        let outcome = mcp_client::run_with_config_override(asked_only(), || async {
            registry
                .execute_operation("memory", json!({"action": "delete_doc", "doc_id": DOC}))
                .await
        })
        .await;
        println!(
            "execute_operation(memory, delete_doc), asked only: {}",
            said(&outcome)
        );
        println!("requests that reached the API: {:?}", seen.lock().unwrap());
        assert!(
            deletes(&seen).is_empty(),
            "a doc was deleted through the operations catalog on the agent's word: {:?}",
            deletes(&seen)
        );
    }

    /// Off, nothing changes: the narrow tool deletes as before (what the stub shows when the setting is absent).
    #[tokio::test]
    async fn without_the_setting_the_narrow_tool_deletes_as_before() {
        let (url, seen) = api().await;
        let registry = registry_on(&url).await;
        let outcome = registry
            .execute("memory_delete_doc", json!({"doc_id": DOC}))
            .await;
        println!("memory_delete_doc, setting absent: {}", said(&outcome));
        println!("requests that reached the API: {:?}", seen.lock().unwrap());
        assert_eq!(deletes(&seen).len(), 1, "{:?}", seen.lock().unwrap());
        let _: Option<Value> = None;
    }

    /// In router mode the operations catalog keeps every action (destructive.rs): the same delete as an operation is
    /// refused there too, and nothing reaches the API (the reader's S2 on 93d4920).
    #[tokio::test]
    async fn in_router_mode_the_same_delete_as_an_operation_deletes_nothing_there() {
        let (url, seen) = api().await;
        let registry = registry_with(&url, true).await;
        assert!(registry.is_router_mode());
        assert!(
            registry.get_operation("memory").is_some(),
            "router mode keeps the memory operation"
        );
        let outcome = mcp_client::run_with_config_override(asked_only(), || async {
            registry
                .execute_operation("memory", json!({"action": "delete_doc", "doc_id": DOC}))
                .await
        })
        .await;
        println!(
            "router mode, execute_operation(memory, delete_doc), asked only: {}",
            said(&outcome)
        );
        assert!(said(&outcome).contains(
            "Not deleted: on this connection a go-ahead counts only when the person is asked"
        ));
        assert!(deletes(&seen).is_empty(), "{:?}", seen.lock().unwrap());
        // Off, the same operation deletes as before.
        let outcome = registry
            .execute_operation("memory", json!({"action": "delete_doc", "doc_id": DOC}))
            .await;
        println!("router mode, setting absent: {}", said(&outcome));
        assert_eq!(deletes(&seen).len(), 1, "{:?}", seen.lock().unwrap());
    }

    // The checks run `cargo` here, which finds its toolchain through HOME:
    // hold the env lock so no test moves HOME meanwhile.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn stdio_tools_call_preserves_structured_content_for_verify_and_ms_verify() {
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"verify_wire_smoke\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "#[test]\nfn smoke() { assert_eq!(2 + 2, 4); }\n",
        )
        .unwrap();

        let (url, _) = api().await;
        let config = Config {
            api_url: url,
            api_key: Some("test-api-key".to_string()),
            ..Config::default()
        };
        let raw_client = ContextStreamClient::new(config.clone());
        let client = Arc::new(raw_client.clone());
        let session = Arc::new(SessionManager::new(raw_client.clone(), config.clone()));
        let registry = Arc::new(build_registry(&config, raw_client.clone(), session.clone()));
        let telemetry = AgenticTelemetry::new(raw_client, session.clone());

        for tool_name in ["verify", "ms_verify"] {
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": {
                        "scope": "full",
                        "cwd": temp.path().to_string_lossy()
                    }
                }
            });
            let raw_resp = handle_request(
                &registry,
                &client,
                &session,
                &telemetry,
                req,
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            )
            .await;
            let resp: serde_json::Value =
                serde_json::from_str(&raw_resp).expect("jsonrpc response");
            let structured = resp["result"]["structuredContent"]
                .as_object()
                .unwrap_or_else(|| panic!("missing structuredContent for {tool_name}: {resp}"));
            assert_eq!(structured["tier"], "full");
            assert_eq!(structured["scope"], "full");
            assert_eq!(structured["passed"], true);
        }
    }

    #[test]
    fn http_transport_omits_verify_and_ms_verify_tools() {
        let stdio_config = Config {
            is_http_transport: false,
            ..Config::default()
        };
        let stdio_client = ContextStreamClient::new(stdio_config.clone());
        let stdio_session = Arc::new(SessionManager::new(
            stdio_client.clone(),
            stdio_config.clone(),
        ));
        let stdio_registry = build_registry(&stdio_config, stdio_client, stdio_session);
        assert!(stdio_registry.get("verify").is_some());
        assert!(stdio_registry.get("ms_verify").is_some());

        let http_config = Config {
            is_http_transport: true,
            ..Config::default()
        };
        let http_client = ContextStreamClient::new(http_config.clone());
        let http_session = Arc::new(SessionManager::new(
            http_client.clone(),
            http_config.clone(),
        ));
        let http_registry = build_registry(&http_config, http_client, http_session);
        assert!(http_registry.get("verify").is_none());
        assert!(http_registry.get("ms_verify").is_none());
    }
}

/// On/off by folder on the local (stdio) server: it decides from the folder
/// it was started in and from a folder a call names. Every test has its own
/// temporary home; none reads the real one.
#[cfg(test)]
mod off_folder_tests {
    use super::*;
    use crate::active_gate::{run_with_gate, LocalActiveGate};
    use mcp_client::folder_active::OFF_FOLDER_REFUSAL;
    use mcp_session::active::{
        ActiveContext, ActiveEntry, ActiveFile, ActiveSetting, ActiveState, ACTIVE_FILE_NAME,
    };
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Requests = Arc<Mutex<Vec<(String, Value)>>>;

    /// An API that records every request that reaches it. Session init is
    /// answered as a workspace with no project; anything else 404.
    async fn recording_api() -> (String, Requests) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests: Requests = Arc::default();
        let recorded = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    while buffer.len() < header_end + length {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                    let line = head.lines().next().unwrap_or_default();
                    let mut words = line.split_whitespace();
                    let line = format!(
                        "{} {}",
                        words.next().unwrap_or_default(),
                        words.next().unwrap_or_default()
                    );
                    let body: Value =
                        serde_json::from_slice(&buffer[header_end..]).unwrap_or_default();
                    let revoked = |(line, _): &(String, Value)| line == KEY_REVOKED;
                    let (status, answer) = if recorded.lock().unwrap().iter().any(revoked) {
                        (
                            401,
                            json!({"error": "Unauthorized: this API key was revoked"}),
                        )
                    } else if line.starts_with("POST /api/v1/session/init") {
                        (
                            200,
                            json!({"success": true, "error": null, "metadata": {}, "data": {
                                "workspace_id": WORKSPACE,
                                "session_id": "api-session",
                                "workspace": {"id": WORKSPACE, "name": "Engineering"},
                            }}),
                        )
                    } else if line.starts_with("POST /api/v1/activation/events") {
                        // The account's first call, reported until it is taken.
                        (200, json!({"success": true, "data": {}}))
                    } else if line.starts_with("GET /api/v1/docs") {
                        (
                            200,
                            json!({"success": true, "data": {"items": [], "total": 0}}),
                        )
                    } else if line.starts_with("GET /api/v1/coordination/inbox") {
                        (
                            200,
                            json!({"success": true, "data": {"notices": [{
                                "id": "55555555-5555-4555-8555-555555555555",
                                "status": "pending", "urgency": "blocking",
                                "reason": "Stop the deploy",
                            }]}}),
                        )
                    } else {
                        (404, json!({"error": "not found"}))
                    };
                    recorded.lock().unwrap().push((line, body));
                    let answer = answer.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (url, requests)
    }

    const WORKSPACE: &str = "44444444-4444-4444-8444-444444444444";
    /// Put among the recorded requests, it makes the API refuse the key.
    const KEY_REVOKED: &str = "the key was revoked";

    struct Runtime {
        registry: Arc<ToolRegistry>,
        client: Arc<ContextStreamClient>,
        session: Arc<SessionManager>,
        telemetry: AgenticTelemetry,
    }

    fn runtime(api_url: &str) -> Runtime {
        let config = Config {
            api_url: api_url.to_string(),
            api_key: Some("off-folder-stdio-test-key".to_string()),
            default_workspace_id: Some(WORKSPACE.parse().unwrap()),
            ..Config::default()
        };
        let client = Arc::new(ContextStreamClient::new(config.clone()));
        let session = Arc::new(SessionManager::new(client.as_ref().clone(), config.clone()));
        let registry = Arc::new(build_registry(
            &config,
            client.as_ref().clone(),
            session.clone(),
        ));
        let telemetry = AgenticTelemetry::new(client.as_ref().clone(), session.clone());
        Runtime {
            registry,
            client,
            session,
            telemetry,
        }
    }

    impl Runtime {
        async fn answer(&self, request: Value) -> String {
            // On the heap, as the stdio loop has it: the future is large, and a
            // test with many calls would hold it on its thread's stack.
            Box::pin(handle_request(
                &self.registry,
                &self.client,
                &self.session,
                &self.telemetry,
                request,
                mcp_tools::wire_tokens::WireTokenObservation::default(),
            ))
            .await
        }

        async fn value(&self, request: Value) -> Value {
            serde_json::from_str(&self.answer(request).await).expect("a JSON-RPC answer")
        }
    }

    /// A temporary home and folders beside it.
    struct Machine {
        _base: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let base = tempfile::tempdir().expect("tempdir");
            let root = std::fs::canonicalize(base.path()).expect("canonical base");
            let home = root.join("home");
            std::fs::create_dir_all(home.join(".contextstream")).expect("home");
            Self {
                _base: base,
                root,
                home,
            }
        }

        fn folder(&self, name: &str) -> PathBuf {
            let folder = self.root.join(name);
            std::fs::create_dir_all(&folder).expect("folder");
            folder
        }

        fn write(&self, setting: Option<ActiveSetting>, folders: Vec<ActiveEntry>) {
            let file = ActiveFile {
                active: setting,
                folders,
                ..ActiveFile::default()
            };
            std::fs::write(
                self.home.join(".contextstream").join(ACTIVE_FILE_NAME),
                serde_json::to_string(&file).unwrap(),
            )
            .unwrap();
        }

        fn started_in(&self, folder: &Path) -> LocalActiveGate {
            LocalActiveGate::new(
                Some(folder.to_path_buf()),
                ActiveContext {
                    env_value: None,
                    home: Some(self.home.clone()),
                },
            )
        }
    }

    fn text(path: &Path) -> String {
        path.to_string_lossy().to_string()
    }

    fn stateless_meta() -> Value {
        json!({
            mcp_types::MCP_META_PROTOCOL_VERSION: MCP_PROTOCOL_2026_07_28,
            mcp_types::MCP_META_CLIENT_INFO: {"name": "claude-code", "version": "2.1.351"},
            mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
        })
    }

    fn legacy(id: i64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    fn stateless(id: i64, method: &str, mut params: Value) -> Value {
        params["_meta"] = stateless_meta();
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    fn init_arguments(folder: &Path) -> Value {
        json!({
            "folder_path": text(folder),
            "auto_update": false,
            "auto_index": false,
            "include_recent_memory": false,
            "include_decisions": false,
        })
    }

    fn init_bodies(requests: &Requests) -> Vec<Value> {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| line.starts_with("POST /api/v1/session/init"))
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn assert_refused(answer: &Value) {
        assert!(answer.get("error").is_none(), "{answer}");
        assert_eq!(answer["result"]["isError"], true, "{answer}");
        assert_eq!(
            answer["result"]["content"],
            json!([{"type": "text", "text": OFF_FOLDER_REFUSAL}]),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn started_in_an_off_folder_it_lists_no_tools_and_refuses_init_without_a_request() {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        machine.write(Some(ActiveSetting::Projects), Vec::new());
        let off = machine.folder("scratch");
        let runtime = runtime(&api_url);

        run_with_gate(machine.started_in(&off), || async {
            // The handshake completes and says nothing about tools.
            let initialized = runtime
                .value(legacy(
                    1,
                    "initialize",
                    json!({"protocolVersion": "2025-06-18", "capabilities": {},
                           "clientInfo": {"name": "claude-code", "version": "2.1.351"}}),
                ))
                .await;
            assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
            assert_eq!(
                initialized["result"]["serverInfo"]["name"],
                "contextstream-mcp"
            );
            assert!(initialized["result"].get("instructions").is_none());
            assert_eq!(initialized["result"]["toolCount"], 0);
            let discovered = runtime
                .value(stateless(2, "server/discover", json!({})))
                .await;
            assert!(discovered["result"]["supportedVersions"].is_array());
            assert!(discovered["result"].get("instructions").is_none());

            // Both generations: no tools.
            let listed = runtime.value(legacy(3, "tools/list", json!({}))).await;
            assert_eq!(listed["result"], json!({"tools": []}));
            let listed = runtime.value(stateless(4, "tools/list", json!({}))).await;
            assert_eq!(listed["result"]["tools"], json!([]));
            assert_eq!(listed["result"]["resultType"], "complete");
            assert_eq!(listed["result"]["cacheScope"], "private");

            // Both generations: init is refused with the one line, and so is
            // every other call, with or without a folder named.
            for (id, name, arguments) in [
                (5, "init", init_arguments(&off)),
                (6, "init", json!({})),
                (7, "search", json!({"query": "anything"})),
                (8, "no_such_tool", json!({})),
            ] {
                let call = json!({"name": name, "arguments": arguments});
                assert_refused(&runtime.value(legacy(id, "tools/call", call.clone())).await);
                let answer = runtime.value(stateless(id + 10, "tools/call", call)).await;
                assert_refused(&answer);
                assert_eq!(answer["result"]["resultType"], "complete");
            }
        })
        .await;

        // Nothing was read or written: no request left the process.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            requests.lock().unwrap().is_empty(),
            "{:?}",
            requests.lock().unwrap()
        );
        assert!(!runtime.session.is_initialized().await);
    }

    /// What a call costs once the session is started, over both protocols:
    /// the request it is about. It was 13 requests over MCP 2026-07-28.
    #[tokio::test]
    async fn a_call_after_the_first_makes_one_request_over_both_protocols() {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        let on = machine.folder("project");
        let runtime = runtime(&api_url);
        let settled = || async {
            // What the start sends in the background arrives first.
            let mut before = usize::MAX;
            while before != requests.lock().unwrap().len() {
                before = requests.lock().unwrap().len();
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            std::mem::take(&mut *requests.lock().unwrap())
        };
        run_with_gate(machine.started_in(&on), || async {
            for (label, request) in [
                ("initialize-era", legacy as fn(i64, &str, Value) -> Value),
                ("2026-07-28", stateless),
            ] {
                let list = |id| {
                    request(
                        id,
                        "tools/call",
                        json!({"name": "memory_read", "arguments": {"action": "list_docs"}}),
                    )
                };
                let first = runtime.value(list(1)).await;
                assert_ne!(first["result"]["isError"], true, "{label}: {first}");
                let started: Vec<_> = settled().await.into_iter().map(|(line, _)| line).collect();
                assert!(
                    started.iter().any(|line| line.contains("/session/init")),
                    "{label}: {started:?}"
                );
                // Nobody reads the start's answer, so it takes no notice from
                // the agent.
                assert!(
                    !started.iter().any(
                        |line| line.contains("/coordination/inbox") || line.contains("deliver")
                    ),
                    "{label}: {started:?}"
                );
                for id in 2..5 {
                    let answer = runtime.value(list(id)).await;
                    assert_ne!(answer["result"]["isError"], true, "{label}: {answer}");
                    let made: Vec<_> = settled().await.into_iter().map(|(line, _)| line).collect();
                    assert_eq!(made.len(), 1, "{label}, call {id}: {made:?}");
                    assert!(made[0].starts_with("GET /api/v1/docs"), "{made:?}");
                }
            }

            // An init the agent asked for shows it its notices.
            let init = runtime
                .value(stateless(
                    9,
                    "tools/call",
                    json!({"name": "init", "arguments": init_arguments(&on)}),
                ))
                .await;
            assert!(init.to_string().contains("Stop the deploy"), "{init}");
        })
        .await;
    }

    /// Each call over MCP 2026-07-28 has a session state of its own. It used
    /// to start a session of its own as well: a dozen requests before every
    /// call Claude Code made (2026-12-24).
    #[tokio::test]
    async fn stateless_calls_share_one_session_start_until_something_decides_otherwise() {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        let on = machine.folder("project");
        let runtime = runtime(&api_url);
        let call = |id: i64, name: &str, arguments: Value| {
            stateless(
                id,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
        };
        let manual = || json!({"action": "reference", "topic": "search"});

        run_with_gate(machine.started_in(&on), || async {
            let first = runtime.value(call(1, "help", manual())).await;
            assert_ne!(first["result"]["isError"], true, "{first}");
            assert_eq!(init_bodies(&requests).len(), 1, "the first call starts it");
            let goes_on_with = || init_bodies(&requests).pop().unwrap()["session_id"].clone();
            assert_eq!(goes_on_with(), Value::Null, "a session of its own");
            let sessions = runtime.session.session_count();
            let second = runtime.value(call(2, "help", manual())).await;
            runtime.value(call(3, "help", manual())).await;
            assert_eq!(init_bodies(&requests).len(), 1, "the next calls do not");
            assert_eq!(first["result"]["content"], second["result"]["content"]);
            assert_eq!(
                runtime.session.session_count(),
                sessions,
                "no call leaves a state behind"
            );

            // A call that names a folder is about that folder.
            let mut elsewhere = manual();
            elsewhere["folder_path"] = json!(text(&machine.folder("other")));
            runtime.value(call(4, "help", elsewhere)).await;
            assert_eq!(init_bodies(&requests).len(), 2, "another folder");
            assert_eq!(goes_on_with(), "api-session", "and the same session");

            // `init` may have chosen another scope.
            runtime.value(call(5, "init", init_arguments(&on))).await;
            assert_eq!(goes_on_with(), Value::Null, "the agent's init names none");
            let after_init = init_bodies(&requests).len();
            runtime.value(call(6, "help", manual())).await;
            assert_eq!(init_bodies(&requests).len(), after_init + 1, "after init");
            assert_eq!(goes_on_with(), "api-session", "what the agent has");
            runtime.value(call(7, "help", manual())).await;
            assert_eq!(init_bodies(&requests).len(), after_init + 1);

            // A failure can mean that access was withdrawn.
            let failed = runtime
                .value(call(8, "memory_read", json!({"action": "list_diagrams"})))
                .await;
            assert_eq!(failed["result"]["isError"], true, "{failed}");
            assert_eq!(init_bodies(&requests).len(), after_init + 1);
            runtime.value(call(9, "help", manual())).await;
            assert_eq!(
                init_bodies(&requests).len(),
                after_init + 2,
                "after a failure"
            );

            // Another default workspace, as setup or a tool can choose one.
            runtime
                .client
                .set_defaults(Some(uuid::Uuid::new_v4()), None)
                .await;
            runtime.value(call(10, "help", manual())).await;
            assert_eq!(
                init_bodies(&requests).len(),
                after_init + 3,
                "another scope"
            );

            // The session that a failed `context` call names is nobody's.
            let turn = json!({"user_message": "Rename the cart", "session_id": "made-up"});
            let refused = runtime.value(call(13, "context", turn)).await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
            runtime.value(call(14, "help", manual())).await;
            assert_eq!(goes_on_with(), "api-session");

            // A revoked key is refused by the very next call: what was kept
            // answers nothing itself.
            let docs = || json!({"action": "list_docs"});
            let allowed = runtime.value(call(11, "memory_read", docs())).await;
            assert_ne!(allowed["result"]["isError"], true, "{allowed}");
            let revoked = (KEY_REVOKED.to_string(), Value::Null);
            requests.lock().unwrap().push(revoked);
            let refused = runtime.value(call(12, "memory_read", docs())).await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
        })
        .await;
    }

    /// A wrong argument used to cost the next call a session start of its own
    /// as well, although the API had refused nothing.
    #[tokio::test]
    async fn a_call_refused_for_its_arguments_leaves_the_session_start_to_the_next() {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        let on = machine.folder("project");
        let runtime = runtime(&api_url);
        let call = |id: i64, name: &str, arguments: Value| {
            stateless(
                id,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
        };
        let docs = || json!({"action": "list_docs"});
        // Refused here, and refused after the API answered with an empty list.
        let wrong = || {
            [
                json!({"action": "get_doc"}),
                json!({"action": "get_doc", "doc_id": "7"}),
            ]
        };
        let settled = || async {
            let mut before = usize::MAX;
            while before != requests.lock().unwrap().len() {
                before = requests.lock().unwrap().len();
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        };

        run_with_gate(machine.started_in(&on), || async {
            // The session has a workspace but no project: the person may make
            // one because of the refusal, so the next call looks again.
            runtime.value(call(1, "memory_read", docs())).await;
            settled().await;
            let [refused, _] = wrong();
            let answer = runtime.value(call(2, "memory_read", refused)).await;
            assert_eq!(answer["result"]["isError"], true, "{answer}");
            assert_eq!(init_bodies(&requests).len(), 1);
            runtime.value(call(3, "memory_read", docs())).await;
            assert_eq!(init_bodies(&requests).len(), 2, "no project yet");

            let project = uuid::Uuid::new_v4();
            runtime
                .client
                .set_defaults(Some(WORKSPACE.parse().unwrap()), Some(project))
                .await;
            runtime.value(call(4, "memory_read", docs())).await;
            settled().await;
            let started = init_bodies(&requests).len();
            assert_eq!(started, 3, "another project");
            for (id, arguments) in (5..).step_by(2).zip(wrong()) {
                let refused = runtime.value(call(id, "memory_read", arguments)).await;
                assert_eq!(refused["result"]["isError"], true, "{refused}");
                let next = runtime.value(call(id + 1, "memory_read", docs())).await;
                assert_ne!(next["result"]["isError"], true, "{next}");
                assert_eq!(init_bodies(&requests).len(), started, "{refused}");
            }

            // Refused by the API: the next call starts anew.
            let refused = runtime
                .value(call(20, "memory_read", json!({"action": "list_diagrams"})))
                .await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
            runtime.value(call(21, "memory_read", docs())).await;
            assert_eq!(init_bodies(&requests).len(), started + 1);
        })
        .await;
    }

    #[tokio::test]
    async fn started_in_an_on_folder_its_answers_are_unchanged() {
        let (api_url, _requests) = recording_api().await;
        let machine = Machine::new();
        let on = machine.folder("project");
        let runtime = runtime(&api_url);
        let requests = || {
            vec![
                legacy(
                    1,
                    "initialize",
                    json!({"protocolVersion": "2025-06-18", "capabilities": {},
                           "clientInfo": {"name": "claude-code", "version": "2.1.351"}}),
                ),
                legacy(2, "tools/list", json!({})),
                stateless(3, "server/discover", json!({})),
                stateless(4, "tools/list", json!({})),
                legacy(
                    5,
                    "tools/call",
                    json!({"name": "no_such_tool", "arguments": {}}),
                ),
            ]
        };

        // Without any gate: the server of before the setting existed.
        let mut before = Vec::new();
        for request in requests() {
            before.push(runtime.answer(request).await);
        }
        assert!(before[1].contains("\"name\":\"init\""), "the full list");

        // Nothing set on the machine, and the setting written as `everywhere`.
        for setting in [None, Some(ActiveSetting::Everywhere)] {
            if setting.is_some() {
                machine.write(setting, Vec::new());
            }
            let after = run_with_gate(machine.started_in(&on), || async {
                let mut after = Vec::new();
                for request in requests() {
                    after.push(runtime.answer(request).await);
                }
                after
            })
            .await;
            assert_eq!(after, before, "{setting:?}: byte for byte");
        }
    }

    #[tokio::test]
    async fn a_call_that_names_an_off_folder_is_refused_and_one_that_names_an_on_folder_runs() {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        let on = machine.folder("project");
        let off = machine.folder("client-work");
        machine.write(None, vec![ActiveEntry::path(text(&off), ActiveState::Off)]);
        let runtime = runtime(&api_url);

        run_with_gate(machine.started_in(&on), || async {
            let refused = runtime
                .value(legacy(
                    1,
                    "tools/call",
                    json!({"name": "init", "arguments": init_arguments(&off)}),
                ))
                .await;
            assert_refused(&refused);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(
                requests.lock().unwrap().is_empty(),
                "{:?}",
                requests.lock().unwrap()
            );

            // The same call for the on folder reaches the API, with the
            // request of before: the setting is unset, so nothing is stated.
            let answered = runtime
                .value(legacy(
                    2,
                    "tools/call",
                    json!({"name": "init", "arguments": init_arguments(&on)}),
                ))
                .await;
            assert!(
                !answered.to_string().contains(OFF_FOLDER_REFUSAL),
                "{answered}"
            );
        })
        .await;
        let bodies = init_bodies(&requests);
        assert_eq!(bodies.len(), 1, "{:?}", requests.lock().unwrap());
        assert_eq!(bodies[0]["folder_path"], text(&on));
        assert!(
            bodies[0].get("skip_project_creation").is_none(),
            "{}",
            bodies[0]
        );
    }

    /// A client that starts the server from the home folder (no folder of
    /// its own). The folders here are on through entries of their own: an
    /// init of a linked folder resolves a project and records the link under
    /// the process's home folder, which no test may touch. A linked folder is
    /// covered where nothing is written
    /// (`active_gate::tests::started_in_the_home_folder_under_projects_each_init_is_judged_by_its_folder`).
    #[tokio::test]
    async fn started_in_the_home_folder_under_projects_it_lists_tools_and_follows_the_sessions_init(
    ) {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        let on = machine.folder("project");
        let also_on = machine.folder("site");
        let off = machine.folder("notes");
        machine.write(
            Some(ActiveSetting::Projects),
            vec![
                ActiveEntry::path(text(&on), ActiveState::On),
                ActiveEntry::path(text(&also_on), ActiveState::On),
            ],
        );
        let runtime = runtime(&api_url);
        // A call that names no folder and needs nothing from the API.
        let folderless = |id: i64| {
            legacy(
                id,
                "tools/call",
                json!({"name": "no_such_tool", "arguments": {}}),
            )
        };
        let init = |id: i64, folder: &Path| {
            legacy(
                id,
                "tools/call",
                json!({"name": "init", "arguments": init_arguments(folder)}),
            )
        };
        let refused = |answer: &Value| answer.to_string().contains(OFF_FOLDER_REFUSAL);

        // What a server answers with no gate at all. Its own runtime: a call
        // before any init makes the server run one for the folder of the
        // process, which here is not the folder the gate was told.
        let (ungated_api, _ungated_requests) = recording_api().await;
        let ungated = self::runtime(&ungated_api);
        let mut before = Vec::new();
        for request in [
            legacy(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
            ),
            legacy(2, "tools/list", json!({})),
            stateless(3, "server/discover", json!({})),
            stateless(4, "tools/list", json!({})),
            folderless(5),
        ] {
            before.push(ungated.answer(request).await);
        }

        run_with_gate(machine.started_in(&machine.home), || async {
            // The folder is unknown: the handshake, the listing and a call
            // that names no folder are those of before.
            let mut after = Vec::new();
            for request in [
                legacy(
                    1,
                    "initialize",
                    json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
                ),
                legacy(2, "tools/list", json!({})),
                stateless(3, "server/discover", json!({})),
                stateless(4, "tools/list", json!({})),
                folderless(5),
            ] {
                after.push(runtime.answer(request).await);
            }
            assert_eq!(after, before, "byte for byte");

            // An init that names a folder that is on is served.
            assert!(!refused(&runtime.value(init(10, &on)).await));
            assert!(!refused(&runtime.value(folderless(11)).await));

            // An init that names an off folder is refused, and then a call
            // that names no folder is refused too. Neither sends anything.
            // (Counted as what a call sends; the handshake's own read-ahead
            // of listings is the server's, as before.)
            let posted = || {
                requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(line, _)| line.starts_with("POST "))
                    .count()
            };
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let sent = posted();
            assert_refused(&runtime.value(init(12, &off)).await);
            assert_refused(&runtime.value(folderless(13)).await);
            assert_refused(
                &runtime
                    .value(stateless(
                        14,
                        "tools/call",
                        json!({"name": "search", "arguments": {"query": "x"}}),
                    ))
                    .await,
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert_eq!(posted(), sent);

            // An init for a folder that is on succeeds: calls that name no
            // folder are served again.
            assert!(!refused(&runtime.value(init(15, &also_on)).await));
            assert!(!refused(&runtime.value(folderless(16)).await));
        })
        .await;
        // The two inits that were served reached the API; the refused one
        // did not.
        let folders: Vec<Value> = init_bodies(&requests)
            .iter()
            .map(|body| body["folder_path"].clone())
            .collect();
        assert!(folders.contains(&json!(text(&on))), "{folders:?}");
        assert!(folders.contains(&json!(text(&also_on))), "{folders:?}");
        assert!(!folders.contains(&json!(text(&off))), "{folders:?}");
    }

    #[tokio::test]
    async fn under_projects_init_says_creating_is_allowed_for_a_folder_turned_on_by_its_own_entry()
    {
        let (api_url, requests) = recording_api().await;
        let machine = Machine::new();
        let asked = machine.folder("new-idea");
        machine.write(
            Some(ActiveSetting::Projects),
            vec![ActiveEntry::path(text(&asked), ActiveState::On)],
        );
        let runtime = runtime(&api_url);

        run_with_gate(machine.started_in(&asked), || async {
            let listed = runtime.value(legacy(1, "tools/list", json!({}))).await;
            assert!(
                listed["result"]["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "init")),
                "an on folder lists the tools"
            );
            runtime
                .value(legacy(
                    2,
                    "tools/call",
                    json!({"name": "init", "arguments": init_arguments(&asked)}),
                ))
                .await;
        })
        .await;
        let bodies = init_bodies(&requests);
        assert_eq!(bodies.len(), 1, "{:?}", requests.lock().unwrap());
        assert_eq!(bodies[0]["skip_project_creation"], false, "{}", bodies[0]);
    }
}
