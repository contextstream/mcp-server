//! Read-only twins of the consolidated tools, for clients that ask their
//! person to confirm every tool call that may write.
//!
//! The Gemini app asks for "Allow" before any tool whose annotations do not
//! say it is read-only ("Gemini requires manual confirmation for any write
//! actions", Google's help on custom apps). `memory`, `workspace`, `project`
//! and `session` put reads and writes behind one `action`, so each carries the
//! annotation of its most dangerous action and every read costs a click. Each
//! twin accepts only its tool's read actions, runs the same handler, and is
//! annotated read-only, like the coach surface's read/write split.
//!
//! The twins are direct tools only (never router operations), listed for
//! every client wherever their tool is: directory reviews (the Claude
//! connector directory, ChatGPT's action control) want reads and writes in
//! separate tools so reads run without confirmation (#330).

use std::sync::Arc;

use async_trait::async_trait;
use mcp_types::{
    tool::{ToolAnnotations, ToolMetadata, ToolResult},
    Error, Result,
};
use serde_json::{json, Value};

use crate::registry::{ToolHandler, ToolRegistry};

/// One twin: its name, the tool it reads through, and that tool's read actions.
pub struct ReadOnlyTwin {
    pub name: &'static str,
    pub tool: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub actions: &'static [&'static str],
    /// The parameters listed beside `action`: the ones its reads use. A call
    /// may still send any other parameter of the tool.
    pub fields: &'static [&'static str],
    /// What a parameter means to a read, where the tool's own text is about
    /// its writes too.
    pub field_texts: &'static [(&'static str, &'static str)],
}

/// Every twin. An action belongs here only when it changes nothing a person
/// could see: no row, claim, transcript or setting is written.
pub const READ_ONLY_TWINS: &[ReadOnlyTwin] = &[
    ReadOnlyTwin {
        name: "memory_read",
        tool: "memory",
        title: "Read Memory",
        description: "Read what ContextStream remembers; changes nothing: search (start here), decisions, docs, tasks, todos, events, knowledge nodes, diagrams, and transcripts of past sessions. Use `memory` only to create, change or delete.",
        actions: &[
            "search",
            "decisions",
            "timeline",
            "summary",
            "get_node",
            "list_nodes",
            "get_event",
            "list_events",
            "get_task",
            "list_tasks",
            "get_todo",
            "list_todos",
            "get_diagram",
            "list_diagrams",
            "get_doc",
            "list_docs",
            "list_transcripts",
            "get_transcript",
            "search_transcripts",
            "search_archive",
            "team_tasks",
            "team_todos",
            "team_diagrams",
            "team_docs",
            "team_discussions",
            "team_transcript_topics",
        ],
        fields: &["category", "client_name", "completed_after", "completed_before", "created_after", "created_before", "diagram_id", "diagram_type", "doc_id", "doc_type", "due_after", "due_before", "event_id", "event_type", "is_personal", "limit", "max_chars", "node_id", "node_type", "offset", "project_id", "query", "scope", "session_id", "since", "sort", "source", "started_after", "started_before", "status", "target_project", "task_id", "task_status", "todo_id", "todo_priority", "todo_status", "transcript_id", "updated_after", "updated_before", "workspace_id"],
        field_texts: &[("event_type", ""), ("is_personal", "Only yours, or only the team's"), ("offset", "Where the page starts; get_doc: the character"), ("scope", "list_todos: all, personal or team"), ("session_id", "list_transcripts"), ("workspace_id", "UUID from init or context; reading tasks needs it")],
    },
    ReadOnlyTwin {
        name: "workspace_read",
        tool: "workspace",
        title: "Read Workspaces",
        description: "Read workspaces; changes nothing: list, get, team_members, sharing (which workspaces share knowledge). Use `workspace` to change one.",
        actions: &["list", "get", "team_members", "sharing"],
        fields: &["limit", "offset", "page", "page_size", "workspace_id"],
        field_texts: &[],
    },
    ReadOnlyTwin {
        name: "project_read",
        tool: "project",
        title: "Read Projects",
        description: "Read projects; changes nothing: list, get, overview, statistics, files, index_status, index_history, team_projects. Use `project` to create, index or change one.",
        actions: &[
            "list",
            "get",
            "overview",
            "statistics",
            "files",
            "index_status",
            "index_history",
            "team_projects",
            // Not `recent_changes`: it reads the server host's own git
            // repository, so the hosted gateway always refuses it (#325).
            // `project(action="recent_changes")` still runs on stdio.
        ],
        fields: &["branch", "limit", "machine_id", "offset", "page", "page_size", "path_pattern", "project_id", "since", "sort_by", "sort_order", "until", "workspace_id"],
        field_texts: &[],
    },
    ReadOnlyTwin {
        name: "session_read",
        tool: "session",
        title: "Read Session History",
        description: "Read lessons, plans, plan loops and their tickets, recaps, past sessions (recall, resume_list) and why a decision was made (decision_trace); changes nothing. Use `session` to capture, update or resume.",
        actions: &[
            "get_lessons",
            "recall",
            "smart_search",
            "user_context",
            "decision_trace",
            "list_recaps",
            "resume_list",
            "get_plan",
            "list_plans",
            "loop_status",
            "list_loops",
            "loop_tickets",
            "list_suggested_rules",
            "suggested_rules_stats",
            "list_coached_rules",
        ],
        fields: &["account_mode", "after", "category", "include_tasks", "limit", "loop_id", "loop_state", "min_confidence", "offset", "plan_id", "project_id", "query", "scope", "session_id", "severity", "status", "target_project", "title", "workspace_id"],
        field_texts: &[("account_mode", ""), ("limit", ""), ("query", "Search words, or a plan's title"), ("scope", "resume_list: project (default) or workspace"), ("session_id", "resume_list: the session_id init returned, so that your own session is left out"), ("status", "Of a plan"), ("title", "Of a plan")],
    },
    ReadOnlyTwin {
        name: "graph_read",
        tool: "graph",
        title: "Read Code & Knowledge Graph",
        description: "Ask the code and knowledge graph; changes nothing. Before a change: impact (what breaks, covering tests, owners; by target_id, file_path or changed_files), dependencies, usages, call_path, pr_brief. Code health: hotspots, health_digest, circular_dependencies, unused_code, complexity_metrics, quality_*. Knowledge: decisions, contradictions, code_drift (retired values still in code), related, path, lineage, entity_search, universal_impact, cross_project, meeting_brief. To find code by its text use `search`.",
        actions: &[
            "dependencies",
            "impact",
            "usages",
            "call_path",
            "related",
            "path",
            "decisions",
            "contradictions",
            "code_drift",
            "circular_dependencies",
            "unused_code",
            "complexity_metrics",
            "quality_trends",
            "quality_history",
            "quality_freshness",
            "lineage",
            "meeting_brief",
            "universal_impact",
            "entity_search",
            "cross_project",
            "health_digest",
            "pr_brief",
            "hotspots",
        ],
        fields: &["agenda", "attendees", "calendar_event_id", "change_type", "changed_files", "direction", "element_name", "element_type", "end_date", "entity_id", "file_path", "include_code", "include_linked_workspaces", "include_transitive", "kind", "limit", "max_depth", "meeting_id", "node_id", "offset", "project_id", "pull_number", "query", "relation_types", "source_id", "source_node_id", "source_type", "start_date", "status", "target_id", "target_kind", "target_node_id", "target_type", "title", "workspace_id"],
        field_texts: &[("entity_id", "lineage, universal_impact"), ("status", "entity_search: active, at_risk, blocked or archived")],
    },
];

/// Whether `name` is one of the read-only twins.
pub fn is_read_only_twin(name: &str) -> bool {
    READ_ONLY_TWINS.iter().any(|twin| twin.name == name)
}

/// Register every twin whose tool this registry serves directly.
pub fn register_read_only_twins(registry: &mut ToolRegistry) {
    for twin in READ_ONLY_TWINS {
        let Some(inner) = registry
            .get_registered(twin.tool)
            .map(|tool| tool.handler.clone())
        else {
            continue;
        };
        registry.register(twin.name, Arc::new(ReadOnlyTwinTool::new(twin, inner)));
    }
}

struct ReadOnlyTwinTool {
    twin: &'static ReadOnlyTwin,
    inner: Arc<dyn ToolHandler>,
    metadata: ToolMetadata,
}

impl ReadOnlyTwinTool {
    fn new(twin: &'static ReadOnlyTwin, inner: Arc<dyn ToolHandler>) -> Self {
        let metadata = ToolMetadata {
            name: twin.name.to_string(),
            title: twin.title.to_string(),
            description: twin.description.to_string(),
            category: inner.metadata().category,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        };
        Self {
            twin,
            inner,
            metadata,
        }
    }
}

/// The tool's own schema with `action` narrowed to its read actions and
/// required, and with the twin's own words for the parameters that mean
/// something narrower to a read. Conditional rules at the root name write
/// actions, so they go. Calls are checked against this schema, which keeps
/// every parameter of the tool; [`listed_schema`] is what a client is shown.
fn twin_schema(twin: &ReadOnlyTwin, tool_schema: &Value) -> Value {
    let mut schema = tool_schema.clone();
    let Some(root) = schema.as_object_mut() else {
        return schema;
    };
    for key in ["allOf", "anyOf", "oneOf", "if", "then", "else"] {
        root.remove(key);
    }
    root.remove("description");
    let properties = root
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    if let Some(properties) = properties {
        for (name, text) in twin.field_texts {
            if let Some(property) = properties.get_mut(*name).and_then(Value::as_object_mut) {
                if text.is_empty() {
                    property.remove("description");
                } else {
                    property.insert("description".to_string(), json!(text));
                }
            }
        }
        properties.insert(
            "action".to_string(),
            json!({"type": "string", "enum": twin.actions}),
        );
    }
    match root.get_mut("required") {
        Some(Value::Array(required)) => {
            if !required.iter().any(|name| name == "action") {
                required.push(json!("action"));
            }
        }
        _ => {
            root.insert("required".to_string(), json!(["action"]));
        }
    }
    schema
}

/// The schema a client is shown for the tool `name`: a twin lists only the
/// parameters its reads use, since what a write takes only distracts there
/// and is paid for in every session. Any other tool's schema is as given.
pub fn listed_schema(name: &str, mut schema: Value) -> Value {
    if let Some(twin) = READ_ONLY_TWINS.iter().find(|twin| twin.name == name) {
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            properties
                .retain(|field, _| field == "action" || twin.fields.contains(&field.as_str()));
        }
    }
    schema
}

/// Remove the `description` of a parameter's schema and of the schemas
/// nested in it. A nested parameter that is itself called `description`
/// stays: only schema keywords are walked, never values or property names.
pub(crate) fn strip_descriptions(schema: &mut Value) {
    let Value::Object(map) = schema else {
        return;
    };
    map.remove("description");
    for (keyword, value) in map.iter_mut() {
        match (keyword.as_str(), value) {
            (
                "properties" | "patternProperties" | "$defs" | "definitions",
                Value::Object(named),
            ) => {
                for nested in named.values_mut() {
                    strip_descriptions(nested);
                }
            }
            ("anyOf" | "oneOf" | "allOf" | "prefixItems", Value::Array(nested)) => {
                for item in nested {
                    strip_descriptions(item);
                }
            }
            ("items" | "additionalProperties" | "not" | "contains", nested) => {
                strip_descriptions(nested)
            }
            _ => {}
        }
    }
}

/// The read action `input` asks the twin for, as the twin lists it. The tool
/// behind a twin trims and lower-cases its action, so `"Search"` and
/// `" search"` read here too: refused before any request, a customer's
/// `memory_read` call failed and had to be repeated (2026-10-30). With no
/// action, `memory_read` given a query searches, the only read a bare query
/// can mean. `Err` says what to pass instead: the twin that reads it, the
/// write tool for a write, or the closest reads.
fn read_action(twin: &ReadOnlyTwin, tool_actions: &[&str], input: &Value) -> Result<&'static str> {
    let given = input.get("action").and_then(Value::as_str).unwrap_or("");
    let asked = given.trim().to_lowercase();
    if let Some(action) = twin.actions.iter().copied().find(|action| *action == asked) {
        return Ok(action);
    }
    let reads = twin.actions.join(", ");
    if asked.is_empty() {
        let has_query = input
            .get("query")
            .and_then(Value::as_str)
            .is_some_and(|query| !query.trim().is_empty());
        if twin.name == "memory_read" && has_query {
            return Ok("search");
        }
        // project_read with no action: the project it names, else the list. A
        // customer's bare project_read failed with "needs an action"
        // (validation:missing_action, 2026-11-02 11:20Z).
        if twin.name == "project_read" {
            let names_project = input
                .get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
            return Ok(if names_project { "get" } else { "list" });
        }
        return Err(Error::Validation(format!(
            "`{}` needs an action: one of {reads}.",
            twin.name
        )));
    }
    if let Some(other) = READ_ONLY_TWINS
        .iter()
        .find(|other| other.name != twin.name && other.actions.contains(&asked.as_str()))
    {
        return Err(Error::Validation(format!(
            "`{}` has no `{asked}`: call {}(action=\"{asked}\").",
            twin.name, other.name
        )));
    }
    if tool_actions.contains(&asked.as_str()) {
        return Err(Error::Validation(format!(
            "`{}` only reads (actions: {reads}). Use `{}` for `{asked}`.",
            twin.name, twin.tool
        )));
    }
    let close = closest_reads(twin, &asked);
    let hint = match close.as_slice() {
        [] => String::new(),
        [only] => format!(" Did you mean `{only}`?"),
        [rest @ .., last] => format!(
            " Did you mean {} or `{last}`?",
            rest.iter()
                .map(|action| format!("`{action}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    Err(Error::Validation(format!(
        "`{}` has no action `{asked}`.{hint} Its actions: {reads}.",
        twin.name
    )))
}

/// Up to three of the twin's reads sharing a word with `asked` (`docs` and
/// `doc` count as one), shortest first.
fn closest_reads(twin: &ReadOnlyTwin, asked: &str) -> Vec<&'static str> {
    fn words(action: &str) -> Vec<&str> {
        action
            .split('_')
            .map(|word| {
                word.strip_suffix('s')
                    .filter(|w| w.len() > 2)
                    .unwrap_or(word)
            })
            .filter(|word| !word.is_empty())
            .collect()
    }
    let asked = words(asked);
    let mut close: Vec<(usize, &'static str)> = twin
        .actions
        .iter()
        .copied()
        .filter_map(|action| {
            let shared = words(action)
                .iter()
                .filter(|word| asked.contains(word))
                .count();
            (shared > 0).then_some((shared, action))
        })
        .collect();
    close.sort_by(|(a_shared, a), (b_shared, b)| {
        b_shared
            .cmp(a_shared)
            .then(a.len().cmp(&b.len()))
            .then(a.cmp(b))
    });
    close
        .into_iter()
        .take(3)
        .map(|(_, action)| action)
        .collect()
}

#[async_trait]
impl ToolHandler for ReadOnlyTwinTool {
    async fn execute(&self, mut input: Value) -> Result<ToolResult> {
        let tool_schema = self.inner.input_schema();
        let tool_actions: Vec<&str> = tool_schema
            .pointer("/properties/action/enum")
            .and_then(Value::as_array)
            .map(|actions| actions.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let action = read_action(self.twin, &tool_actions, &input)?;
        if self.twin.name == "graph_read"
            && action == "code_drift"
            && input.get("refresh").and_then(Value::as_bool) == Some(true)
        {
            return Err(Error::Validation(
                "`graph_read` only reads cached `code_drift` findings. Use `graph(action=\"code_drift\", refresh=true)` to recompute findings."
                    .to_string(),
            ));
        }
        if let Some(object) = input.as_object_mut() {
            object.insert("action".to_string(), Value::String(action.to_string()));
        }
        self.inner.execute(input).await
    }

    fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }

    fn input_schema(&self) -> Value {
        twin_schema(self.twin, &self.inner.input_schema())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_types::tool::ToolCategory;
    use std::sync::Mutex;

    struct Recording {
        metadata: ToolMetadata,
        calls: Mutex<Vec<Value>>,
    }

    impl Recording {
        fn new() -> Self {
            Self {
                metadata: ToolMetadata {
                    name: "memory".to_string(),
                    title: "Memory".to_string(),
                    description: "test".to_string(),
                    category: ToolCategory::Memory,
                    annotations: ToolAnnotations::destructive(),
                    is_pro: false,
                    required_tier: None,
                },
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ToolHandler for Recording {
        async fn execute(&self, input: Value) -> Result<ToolResult> {
            self.calls.lock().unwrap().push(input);
            Ok(ToolResult::text("ok"))
        }
        fn metadata(&self) -> &ToolMetadata {
            &self.metadata
        }
        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["search", "create_doc", "delete_doc"]},
                    "query": {"type": "string"}
                },
                "required": ["action"],
                "allOf": [{"if": {"properties": {"action": {"const": "create_doc"}}},
                           "then": {"required": ["query"]}}]
            })
        }
    }

    #[test]
    fn a_twin_lists_only_what_its_reads_use_and_still_takes_the_rest() {
        let tool_schema = json!({
            "type": "object",
            "description": "the tool",
            "properties": {
                "action": {"type": "string", "enum": ["search", "delete_doc"], "description": "long"},
                "query": {"type": "string", "description": "Search words"},
                "offset": {"type": "integer", "description": "Of the list"},
                "ops": {"type": "array", "description": "update_doc: the edits"}
            }
        });
        let schema = twin_schema(memory_twin(), &tool_schema);
        // What a call is checked against: every parameter of the tool.
        assert_eq!(schema["properties"]["ops"]["type"], "array");
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(memory_twin().actions)
        );
        // The tool's own words, or the twin's where a read means less.
        assert_eq!(schema["properties"]["query"]["description"], "Search words");
        assert_eq!(
            schema["properties"]["offset"]["description"],
            "Where the page starts; get_doc: the character"
        );
        let listed = listed_schema("memory_read", schema.clone());
        let mut fields: Vec<_> = listed["properties"].as_object().unwrap().keys().collect();
        fields.sort_unstable();
        assert_eq!(fields, ["action", "offset", "query"]);
        assert_eq!(listed["required"], json!(["action"]));
        // Any other tool is listed as it is.
        assert_eq!(listed_schema("memory", schema.clone()), schema);
    }

    fn memory_twin() -> &'static ReadOnlyTwin {
        READ_ONLY_TWINS
            .iter()
            .find(|twin| twin.name == "memory_read")
            .expect("memory_read")
    }

    #[tokio::test]
    async fn a_twin_runs_reads_and_refuses_writes() {
        let inner = Arc::new(Recording::new());
        let tool = ReadOnlyTwinTool::new(memory_twin(), inner.clone());
        assert!(tool.metadata().annotations.read_only);
        assert!(!tool.metadata().annotations.destructive);

        tool.execute(json!({"action": "search", "query": "auth"}))
            .await
            .expect("a read runs");
        let refused = tool
            .execute(json!({"action": "create_doc", "title": "x"}))
            .await
            .expect_err("a write is refused");
        assert!(
            refused
                .to_string()
                .contains("Use `memory` for `create_doc`"),
            "{refused}"
        );
        let missing = tool.execute(json!({})).await.expect_err("no action");
        assert!(missing.to_string().contains("needs an action"), "{missing}");
        assert_eq!(
            *inner.calls.lock().unwrap(),
            vec![json!({"action": "search", "query": "auth"})]
        );
    }

    // A customer's bare project_read failed with "needs an action"
    // (validation:missing_action, 2026-11-02 11:20Z).
    #[tokio::test]
    async fn project_read_without_an_action_reads_the_project_it_names_else_lists() {
        let twin = READ_ONLY_TWINS
            .iter()
            .find(|twin| twin.name == "project_read")
            .expect("project_read");
        let inner = Arc::new(Recording::new());
        let tool = ReadOnlyTwinTool::new(twin, inner.clone());
        let project = "00000000-0000-4000-8000-000000000042";
        tool.execute(json!({})).await.expect("a bare call lists");
        tool.execute(json!({"project_id": project}))
            .await
            .expect("a named project is read");
        assert_eq!(
            *inner.calls.lock().unwrap(),
            vec![
                json!({"action": "list"}),
                json!({"action": "get", "project_id": project}),
            ]
        );
    }

    // A customer's memory_read failed before any request (2026-10-30, 09:01Z).
    #[tokio::test]
    async fn a_twin_reads_the_spellings_its_tool_reads_and_says_what_to_pass() {
        let inner = Arc::new(Recording::new());
        let tool = ReadOnlyTwinTool::new(memory_twin(), inner.clone());
        for given in ["Search", " search ", "SEARCH"] {
            tool.execute(json!({"action": given, "query": "IGE-94"}))
                .await
                .unwrap_or_else(|error| panic!("{given:?}: {error}"));
        }
        // A bare query is a search.
        tool.execute(json!({"query": "IGE-94"}))
            .await
            .expect("a bare query searches");
        assert_eq!(
            *inner.calls.lock().unwrap(),
            vec![json!({"action": "search", "query": "IGE-94"}); 4]
        );

        let message = |input: Value| {
            let tool = &tool;
            async move { tool.execute(input).await.expect_err("refused").to_string() }
        };
        let other_twin = message(json!({"action": "recall", "query": "x"})).await;
        assert!(
            other_twin.contains("call session_read(action=\"recall\")"),
            "{other_twin}"
        );
        let unknown = message(json!({"action": "search_docs", "query": "x"})).await;
        assert!(unknown.contains("has no action `search_docs`"), "{unknown}");
        assert!(unknown.contains("Did you mean `search`"), "{unknown}");
        assert!(unknown.contains("`list_docs`"), "{unknown}");
        assert!(!unknown.contains("Use `memory`"), "{unknown}");
        // A real write still points at the write tool.
        let write = message(json!({"action": "Create_Doc", "title": "x"})).await;
        assert!(write.contains("Use `memory` for `create_doc`"), "{write}");
        // No action and nothing to search for.
        let bare = message(json!({})).await;
        assert!(bare.contains("needs an action"), "{bare}");
    }

    #[test]
    fn a_twin_schema_offers_only_read_actions() {
        let inner = Recording::new();
        let schema = twin_schema(memory_twin(), &inner.input_schema());
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(memory_twin().actions)
        );
        assert_eq!(schema["required"], json!(["action"]));
        assert!(schema.get("allOf").is_none());
    }

    #[test]
    fn twins_have_distinct_names_and_short_descriptions() {
        let mut names: Vec<_> = READ_ONLY_TWINS.iter().map(|twin| twin.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), READ_ONLY_TWINS.len());
        for twin in READ_ONLY_TWINS {
            assert!(is_read_only_twin(twin.name));
            assert!(twin.description.chars().count() <= 1024, "{}", twin.name);
            assert!(!twin.actions.is_empty(), "{}", twin.name);
        }
        assert!(!is_read_only_twin("memory"));
        assert!(!is_read_only_twin("graph"));
    }

    struct RecordingGraph {
        metadata: ToolMetadata,
        calls: Mutex<Vec<Value>>,
    }

    impl RecordingGraph {
        fn new() -> Self {
            Self {
                metadata: ToolMetadata {
                    name: "graph".to_string(),
                    title: "Code Graph Analysis".to_string(),
                    description: "test".to_string(),
                    category: ToolCategory::Graph,
                    annotations: ToolAnnotations::write(),
                    is_pro: false,
                    required_tier: None,
                },
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ToolHandler for RecordingGraph {
        async fn execute(&self, input: Value) -> Result<ToolResult> {
            self.calls.lock().unwrap().push(input);
            Ok(ToolResult::text("ok"))
        }
        fn metadata(&self) -> &ToolMetadata {
            &self.metadata
        }
        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "dependencies", "impact", "usages", "call_path",
                            "related", "path", "decisions", "contradictions",
                            "code_drift", "circular_dependencies", "unused_code",
                            "complexity_metrics", "quality_trends", "quality_history",
                            "quality_freshness", "lineage", "meeting_brief",
                            "universal_impact", "entity_search", "ingest", "outbox_status",
                            "outbox_canary", "quality_snapshot", "resolve_contradiction",
                            "resolve_drift", "entity_upsert", "relation_upsert", "event_ingest", "install_domain_pack"
                        ]
                    },
                    "target_id": {"type": "string"},
                    "refresh": {"type": "boolean"}
                },
                "required": ["action"]
            })
        }
    }

    #[tokio::test]
    async fn graph_read_runs_reads_and_refuses_writes_and_refresh() {
        let twin = READ_ONLY_TWINS
            .iter()
            .find(|twin| twin.name == "graph_read")
            .expect("graph_read");
        let inner = Arc::new(RecordingGraph::new());
        let tool = ReadOnlyTwinTool::new(twin, inner.clone());
        assert!(tool.metadata().annotations.read_only);
        assert!(!tool.metadata().annotations.destructive);

        // Pure reads succeed.
        tool.execute(json!({"action": "dependencies", "target_id": "src/lib.rs"}))
            .await
            .expect("dependencies read runs");
        tool.execute(json!({"action": "impact", "target_id": "src/lib.rs"}))
            .await
            .expect("impact read runs");
        let batch = json!({"action": "impact", "changed_files": ["src/lib.rs", "src/test.rs"]});
        tool.execute(batch.clone())
            .await
            .expect("multi-file impact");
        assert_eq!(inner.calls.lock().unwrap().last(), Some(&batch));
        tool.execute(json!({"action": "code_drift"}))
            .await
            .expect("cached code_drift read runs");
        tool.execute(json!({"action": "code_drift", "refresh": false}))
            .await
            .expect("explicit refresh=false code_drift read runs");
        for new_read in [
            "lineage",
            "meeting_brief",
            "universal_impact",
            "entity_search",
            "cross_project",
            "health_digest",
        ] {
            tool.execute(json!({"action": new_read}))
                .await
                .expect(new_read);
        }

        // Write/trigger actions are refused.
        for write_action in [
            "ingest",
            "quality_snapshot",
            "outbox_canary",
            "outbox_status",
            "resolve_contradiction",
            "resolve_drift",
            "entity_upsert",
            "relation_upsert",
            "event_ingest",
            "install_domain_pack",
        ] {
            let err = tool
                .execute(json!({"action": write_action}))
                .await
                .expect_err(write_action);
            assert!(
                err.to_string()
                    .contains(&format!("Use `graph` for `{write_action}`")),
                "{write_action}: {err}"
            );
        }

        // Recomputing code_drift with refresh=true is refused on graph_read.
        let refresh_err = tool
            .execute(json!({"action": "code_drift", "refresh": true}))
            .await
            .expect_err("refresh=true must be refused on graph_read");
        assert!(
            refresh_err.to_string().contains("refresh=true"),
            "{refresh_err}"
        );

        assert_eq!(inner.calls.lock().unwrap().len(), 11);
    }
}
