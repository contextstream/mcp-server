//! Every tool that takes "an id or a title" resolves it by the rule in
//! [`super::lookup`]. These tests drive the tools against a mock of the hosted
//! API and check what reaches it: an action that removes or retires a record
//! goes out only for an id or an exact title, and anything else comes back as
//! a candidate list with nothing written.

use super::entity::EntityTool;
use super::memory::MemoryTool;
use super::parity_eval_tests::{client_and_session, route, scope_routes, text_of, MockApi, Route};
use super::session::SessionTool;
use super::skill::SkillTool;
use crate::registry::ToolHandler;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::tool::ToolResult;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

struct Api {
    mock: MockApi,
    ws: Uuid,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
}

impl Api {
    async fn start(routes: Vec<Route>) -> Self {
        Self::start_with(|_| routes).await
    }

    /// For routes that carry the workspace id in their path.
    async fn start_with(routes: impl FnOnce(Uuid) -> Vec<Route>) -> Self {
        let ws = Uuid::new_v4();
        let mut all = scope_routes(ws, None);
        all.extend(routes(ws));
        let mock = MockApi::start(all).await;
        let (client, session) = client_and_session(&mock.base_url, ws, None);
        session.initialize(Some(ws), None, None, None).await;
        Self {
            mock,
            ws,
            client,
            session,
        }
    }

    fn memory(&self) -> MemoryTool {
        MemoryTool::new(
            self.client.clone(),
            self.session.clone(),
            mcp_types::atlas_layer::noop_layer(),
        )
    }

    fn session_tool(&self) -> SessionTool {
        SessionTool::new(
            self.client.clone(),
            self.session.clone(),
            mcp_types::atlas_layer::noop_layer(),
        )
    }

    fn entity(&self) -> EntityTool {
        EntityTool::new(self.client.clone(), self.session.clone())
    }

    fn skill(&self) -> SkillTool {
        SkillTool::new(self.client.clone(), self.session.clone())
    }

    /// Request lines that would change data: everything but a GET.
    fn writes(&self) -> Vec<String> {
        self.mock
            .requests()
            .into_iter()
            .filter(|line| !line.starts_with("GET "))
            .collect()
    }

    fn saw(&self, needle: &str) -> bool {
        self.mock.saw(needle)
    }
}

fn no_writes() -> Vec<String> {
    Vec::new()
}

/// The call was refused: an error result that says why and lists exactly
/// `expected`, in the text and in the structured result.
fn assert_refused(result: &ToolResult, reason: &str, expected: &[Uuid]) {
    let text = text_of(result);
    assert!(
        result.is_error,
        "a refused action must not read as success: {text}"
    );
    assert!(text.starts_with("[CANDIDATES] "), "{text}");
    let structured = result
        .structured_content
        .as_ref()
        .expect("structured candidates");
    assert_eq!(structured["resolved"], false, "{text}");
    assert_eq!(structured["reason"], reason, "{text}");
    let mut listed: Vec<String> = structured["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .map(|candidate| candidate["id"].as_str().expect("candidate id").to_string())
        .collect();
    let mut wanted: Vec<String> = expected.iter().map(Uuid::to_string).collect();
    listed.sort();
    wanted.sort();
    assert_eq!(listed, wanted, "{text}");
    for id in &wanted {
        assert!(text.contains(id), "{text}");
    }
}

fn items(list: Value) -> Value {
    json!({ "items": list })
}

// ---------------------------------------------------------------------------
// Docs: the reported case
// ---------------------------------------------------------------------------

fn doc_routes(runbook: Uuid) -> Vec<Route> {
    vec![
        route(
            "GET",
            "/api/v1/docs?",
            200,
            items(json!([
                {"id": runbook, "title": "Deploy runbook", "doc_type": "runbook"},
                {"id": Uuid::new_v4(), "title": "Billing export", "doc_type": "general"}
            ])),
        ),
        route(
            "GET",
            "/api/v1/docs/",
            200,
            json!({"id": runbook, "title": "Deploy runbook", "content": "Steps."}),
        ),
        route(
            "PATCH",
            "/api/v1/docs/",
            200,
            json!({"id": runbook, "title": "Deploy runbook"}),
        ),
        route("DELETE", "/api/v1/docs/", 200, json!({"deleted": true})),
    ]
}

#[tokio::test]
async fn delete_doc_by_a_partial_title_deletes_nothing_and_returns_the_candidates() {
    // One doc mentions "deploy"; none is called "deploy notes". This call
    // used to delete "Deploy runbook".
    let runbook = Uuid::new_v4();
    let api = Api::start(doc_routes(runbook)).await;

    let result = api
        .memory()
        .execute(json!({"action": "delete_doc", "doc_id": "deploy notes", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");

    assert_refused(&result, "not_exact", &[runbook]);
    let text = text_of(&result);
    assert!(text.starts_with(
        "[CANDIDATES] \"deploy notes\" is not the id or the exact title of any doc; nothing was deleted."
    ));
    assert!(text.contains(&format!("1. **Deploy runbook** (id: {runbook})")));
    assert!(text.ends_with("Retry: delete(action=\"memory.delete_doc\", doc_id=\"<id>\")"));
    assert_eq!(api.writes(), no_writes());
}

#[tokio::test]
async fn delete_doc_by_exact_title_or_id_deletes_that_doc() {
    let runbook = Uuid::new_v4();
    for reference in ["deploy RUNBOOK".to_string(), runbook.to_string()] {
        let api = Api::start(doc_routes(runbook)).await;
        let result = api
            .memory()
            .execute(json!({"action": "delete_doc", "doc_id": reference, "workspace_id": api.ws}))
            .await
            .expect("delete");
        assert!(!result.is_error);
        assert_eq!(text_of(&result), "Doc deleted successfully.");
        assert_eq!(
            api.writes(),
            vec![format!("DELETE /api/v1/docs/{runbook} HTTP/1.1")]
        );
    }
}

#[tokio::test]
async fn delete_doc_refuses_each_grade_below_an_exact_title() {
    let runbook = Uuid::new_v4();
    let api = Api::start(doc_routes(runbook)).await;
    // The same words with punctuation, the title wrapped in a request, and a
    // single word of it: none of them is the title.
    for reference in ["deploy-runbook", "the deploy runbook doc", "runbook"] {
        let result = api
            .memory()
            .execute(json!({"action": "delete_doc", "doc_id": reference, "workspace_id": api.ws}))
            .await
            .expect("a candidate answer");
        assert_refused(&result, "not_exact", &[runbook]);
    }
    assert_eq!(api.writes(), no_writes());
}

#[tokio::test]
async fn delete_doc_with_two_docs_of_that_title_returns_both() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/docs?",
            200,
            items(json!([
                {"id": first, "title": "Deploy runbook", "doc_type": "runbook"},
                {"id": second, "title": "deploy runbook", "doc_type": "general"},
                {"id": Uuid::new_v4(), "title": "Deploy runbook for staging", "doc_type": "runbook"}
            ])),
        ),
        route("DELETE", "/api/v1/docs/", 200, json!({"deleted": true})),
    ])
    .await;

    let result = api
        .memory()
        .execute(
            json!({"action": "delete_doc", "doc_id": "Deploy runbook", "workspace_id": api.ws}),
        )
        .await
        .expect("a candidate answer");

    assert_refused(&result, "duplicate_title", &[first, second]);
    assert!(text_of(&result)
        .starts_with("[CANDIDATES] 2 docs are titled \"Deploy runbook\"; nothing was deleted."));
    assert_eq!(api.writes(), no_writes());
}

#[tokio::test]
async fn update_doc_resolves_one_clear_title_and_says_which_doc_it_took() {
    let runbook = Uuid::new_v4();
    let api = Api::start(doc_routes(runbook)).await;

    // Some words only: nothing is written.
    let result = api
        .memory()
        .execute(json!({"action": "update_doc", "doc_id": "deploy notes", "content": "x", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "partial_match", &[runbook]);
    assert_eq!(api.writes(), no_writes());

    // The title wrapped in a request: one doc, named in text and structure.
    let result = api
        .memory()
        .execute(json!({"action": "update_doc", "doc_id": "the deploy runbook doc", "content": "x", "workspace_id": api.ws}))
        .await
        .expect("update");
    assert!(!result.is_error);
    assert!(text_of(&result).starts_with(&format!(
        "Resolved \"the deploy runbook doc\" to doc **Deploy runbook** (id: {runbook}).\n\nDoc updated: {runbook}"
    )));
    assert!(text_of(&result).contains("(1 characters now).\nProgress: completed."));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["lookup_resolution"],
        json!({
            "lookup": "the deploy runbook doc",
            "resolved_id": runbook,
            "resolved_title": "Deploy runbook",
            "match": "same_words",
        })
    );
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/docs/{runbook} HTTP/1.1")]
    );
}

#[tokio::test]
async fn get_doc_opens_one_clear_title_and_lists_the_matches_otherwise() {
    let runbook = Uuid::new_v4();
    let api = Api::start(doc_routes(runbook)).await;
    let result = api
        .memory()
        .execute(json!({"action": "get_doc", "doc_id": "deploy", "workspace_id": api.ws}))
        .await
        .expect("get_doc");
    assert!(text_of(&result).starts_with(&format!(
        "Resolved doc query \"deploy\" to doc ID {runbook}."
    )));
    assert!(api.saw(&format!("GET /api/v1/docs/{runbook} ")));

    // Two titles hold the word: the match list, in the shape it always had.
    let checklist = Uuid::new_v4();
    let api = Api::start(vec![route(
        "GET",
        "/api/v1/docs?",
        200,
        items(json!([
            {"id": runbook, "title": "Deploy runbook", "doc_type": "runbook"},
            {"id": checklist, "title": "Deploy checklist", "doc_type": "general"}
        ])),
    )])
    .await;
    let result = api
        .memory()
        .execute(json!({"action": "get_doc", "doc_id": "deploy", "workspace_id": api.ws}))
        .await
        .expect("get_doc");
    assert!(!result.is_error);
    assert!(text_of(&result).starts_with("Found 2 docs matching \"deploy\":"));
    let structured = result.structured_content.as_ref().unwrap();
    assert_eq!(structured["query"], "deploy");
    assert_eq!(structured["matches"].as_array().map(Vec::len), Some(2));
    assert!(!api.saw("GET /api/v1/docs/"));
}

// ---------------------------------------------------------------------------
// Nodes and events
// ---------------------------------------------------------------------------

fn node_routes(ws: Uuid, nodes: Value) -> Vec<Route> {
    vec![
        route(
            "GET",
            &format!("/api/v1/memory/nodes/workspace/{ws}"),
            200,
            items(nodes),
        ),
        route(
            "GET",
            "/api/v1/memory/nodes/",
            200,
            json!({"id": Uuid::new_v4(), "title": "Ledger database choice", "node_type": "Decision"}),
        ),
        route(
            "PUT",
            "/api/v1/memory/nodes/",
            200,
            json!({"updated": true}),
        ),
        route(
            "DELETE",
            "/api/v1/memory/nodes/",
            200,
            json!({"deleted": true}),
        ),
    ]
}

#[tokio::test]
async fn delete_node_needs_an_exact_title() {
    let ledger = Uuid::new_v4();
    let nodes = json!([
        {"id": ledger, "title": "Ledger database choice", "node_type": "Decision"},
        {"id": Uuid::new_v4(), "summary": "Unrelated caching note", "node_type": "Note"}
    ]);
    let api = Api::start_with(|ws| node_routes(ws, nodes)).await;

    let result = api
        .memory()
        .execute(
            json!({"action": "delete_node", "node_id": "ledger database", "workspace_id": api.ws}),
        )
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[ledger]);
    assert!(
        text_of(&result).contains("delete_all=true deletes every record whose title is exactly")
    );
    assert_eq!(api.writes(), no_writes());

    let result = api
        .memory()
        .execute(json!({"action": "delete_node", "node_id": "LEDGER database choice", "workspace_id": api.ws}))
        .await
        .expect("delete");
    assert_eq!(text_of(&result), "Node deleted successfully.");
    assert_eq!(
        api.writes(),
        vec![format!("DELETE /api/v1/memory/nodes/{ledger} HTTP/1.1")]
    );
}

#[tokio::test]
async fn delete_all_removes_every_exact_title_and_nothing_else() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let related = Uuid::new_v4();
    let nodes = json!([
        {"id": first, "title": "Infrastructure is AWS only"},
        {"id": second, "title": "infrastructure is AWS ONLY"},
        {"id": related, "title": "Infrastructure is AWS only, for now"}
    ]);
    let api = Api::start_with(|ws| node_routes(ws, nodes)).await;

    // Without delete_all two exact titles are a tie.
    let result = api
        .memory()
        .execute(json!({"action": "delete_node", "node_id": "Infrastructure is AWS only", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "duplicate_title", &[first, second]);
    assert_eq!(api.writes(), no_writes());

    // A bulk delete never widens to a title that merely contains the text.
    let error = api
        .memory()
        .execute(json!({"action": "delete_node", "node_id": "Infrastructure", "delete_all": true, "workspace_id": api.ws}))
        .await
        .expect_err("no exact title");
    assert!(error.to_string().contains("No exact node matches"));
    assert_eq!(api.writes(), no_writes());

    let result = api
        .memory()
        .execute(json!({"action": "delete_node", "node_id": "Infrastructure is AWS only", "delete_all": true, "workspace_id": api.ws}))
        .await
        .expect("bulk delete");
    assert_eq!(result.structured_content.as_ref().unwrap()["deleted"], 2);
    let mut writes = api.writes();
    writes.sort();
    let mut expected = vec![
        format!("DELETE /api/v1/memory/nodes/{first} HTTP/1.1"),
        format!("DELETE /api/v1/memory/nodes/{second} HTTP/1.1"),
    ];
    expected.sort();
    assert_eq!(writes, expected);
}

#[tokio::test]
async fn get_node_and_update_node_take_one_clear_title_and_refuse_a_tie() {
    let choice = Uuid::new_v4();
    let rollout = Uuid::new_v4();
    let nodes = json!([
        {"id": choice, "title": "Ledger database choice"},
        {"id": rollout, "title": "Ledger database rollout"}
    ]);
    let api = Api::start_with(|ws| node_routes(ws, nodes)).await;

    for action in ["get_node", "update_node"] {
        let result = api
            .memory()
            .execute(json!({"action": action, "node_id": "ledger database", "content": "x", "workspace_id": api.ws}))
            .await
            .expect("a candidate answer");
        assert_refused(&result, "ambiguous", &[choice, rollout]);
    }
    assert_eq!(api.writes(), no_writes());

    let result = api
        .memory()
        .execute(json!({"action": "update_node", "node_id": "database rollout", "content": "x", "workspace_id": api.ws}))
        .await
        .expect("update");
    assert!(text_of(&result).starts_with(&format!(
        "Resolved \"database rollout\" to node **Ledger database rollout** (id: {rollout})."
    )));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["lookup_resolution"]["resolved_id"],
        json!(rollout)
    );
    assert_eq!(
        api.writes(),
        vec![format!("PUT /api/v1/memory/nodes/{rollout} HTTP/1.1")]
    );
}

#[tokio::test]
async fn delete_event_needs_an_exact_title_and_never_matches_type_or_content() {
    let retro = Uuid::new_v4();
    let untitled = Uuid::new_v4();
    let api = Api::start_with(|ws| {
        vec![
            route(
                "GET",
                &format!("/api/v1/memory/events/workspace/{ws}"),
                200,
                items(json!([
                    {"id": retro, "title": "Deploy retro", "event_type": "note"},
                    {"id": untitled, "event_type": "decision", "content": "deploy notes"}
                ])),
            ),
            route(
                "DELETE",
                "/api/v1/memory/events/",
                200,
                json!({"deleted": true}),
            ),
        ]
    })
    .await;

    let result = api
        .memory()
        .execute(json!({"action": "delete_event", "event_id": "deploy", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[retro]);

    // An event without a title used to answer to its type and its content,
    // so "decision" named it, and delete_all removed every such event.
    for delete_all in [false, true] {
        for reference in ["decision", "deploy notes"] {
            let outcome = api
                .memory()
                .execute(json!({"action": "delete_event", "event_id": reference, "delete_all": delete_all, "workspace_id": api.ws}))
                .await;
            let refused = match outcome {
                Err(_) => true,
                Ok(result) => result.is_error,
            };
            assert!(refused, "{reference:?} with delete_all={delete_all}");
        }
    }
    assert_eq!(api.writes(), no_writes());

    api.memory()
        .execute(
            json!({"action": "delete_event", "event_id": "deploy RETRO", "workspace_id": api.ws}),
        )
        .await
        .expect("delete");
    assert_eq!(
        api.writes(),
        vec![format!("DELETE /api/v1/memory/events/{retro} HTTP/1.1")]
    );
}

// ---------------------------------------------------------------------------
// Tasks, todos, diagrams
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deleting_or_closing_a_task_needs_an_exact_title() {
    let task = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/tasks?",
            200,
            items(json!([
                {"id": task, "title": "Wire the shared resolver", "status": "pending"},
                {"id": Uuid::new_v4(), "title": "Write release notes", "status": "pending"}
            ])),
        ),
        route(
            "GET",
            "/api/v1/tasks/",
            200,
            json!({"id": task, "title": "Wire the shared resolver", "status": "pending"}),
        ),
        route(
            "PATCH",
            "/api/v1/tasks/",
            200,
            json!({"id": task, "status": "in_progress"}),
        ),
        route("DELETE", "/api/v1/tasks/", 200, json!({"deleted": true})),
    ])
    .await;
    let call = |extra: Value| {
        let mut input = json!({"task_id": "resolver", "workspace_id": api.ws});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        input
    };

    let result = api
        .memory()
        .execute(call(json!({"action": "delete_task"})))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[task]);

    for status in ["completed", "cancelled"] {
        let result = api
            .memory()
            .execute(call(
                json!({"action": "update_task", "task_status": status}),
            ))
            .await
            .expect("a candidate answer");
        assert_refused(&result, "not_exact", &[task]);
        assert!(text_of(&result).contains("retires the record"));
    }
    assert_eq!(api.writes(), no_writes());

    // A status that keeps the task open is an ordinary edit.
    let result = api
        .memory()
        .execute(call(
            json!({"action": "update_task", "task_status": "in_progress"}),
        ))
        .await
        .expect("update");
    assert!(text_of(&result).starts_with(&format!(
        "Resolved \"resolver\" to task **Wire the shared resolver** (id: {task})."
    )));
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/tasks/{task} HTTP/1.1")]
    );

    // The exact title closes it.
    let result = api
        .memory()
        .execute(json!({"action": "update_task", "task_id": "wire the shared RESOLVER", "task_status": "completed", "workspace_id": api.ws}))
        .await
        .expect("update");
    assert!(!result.is_error);
    assert_eq!(api.writes().len(), 2);
}

#[tokio::test]
async fn deleting_or_completing_a_todo_needs_an_exact_title() {
    let todo = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/todos?",
            200,
            items(json!([{"id": todo, "title": "Renew the TLS certificate", "status": "pending"}])),
        ),
        route(
            "PATCH",
            "/api/v1/todos/",
            200,
            json!({"id": todo, "status": "completed"}),
        ),
        route(
            "POST",
            "/api/v1/todos/",
            200,
            json!({"id": todo, "status": "completed"}),
        ),
        route("DELETE", "/api/v1/todos/", 200, json!({"deleted": true})),
    ])
    .await;

    for input in [
        json!({"action": "delete_todo"}),
        json!({"action": "complete_todo"}),
        json!({"action": "update_todo", "todo_status": "completed"}),
    ] {
        let mut input = input;
        input["todo_id"] = json!("tls certificate");
        input["workspace_id"] = json!(api.ws);
        let result = api
            .memory()
            .execute(input)
            .await
            .expect("a candidate answer");
        assert_refused(&result, "not_exact", &[todo]);
    }
    assert_eq!(api.writes(), no_writes());

    // update_todo used to look the todo up among todos that already had the
    // new status and priority, so a pending todo could not be completed by
    // title at all.
    api.memory()
        .execute(json!({"action": "update_todo", "todo_id": "renew the TLS certificate", "todo_status": "completed", "todo_priority": "high", "workspace_id": api.ws}))
        .await
        .expect("update");
    let lookups: Vec<String> = api
        .mock
        .requests()
        .into_iter()
        .filter(|line| line.starts_with("GET /api/v1/todos?"))
        .collect();
    let last = lookups.last().expect("the todo was looked up");
    assert!(!last.contains("status="), "{last}");
    assert!(!last.contains("priority="), "{last}");
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/todos/{todo} HTTP/1.1")]
    );

    api.memory()
        .execute(json!({"action": "complete_todo", "todo_id": "Renew the TLS certificate", "workspace_id": api.ws}))
        .await
        .expect("complete");
    assert!(api.saw(&format!("POST /api/v1/todos/{todo}/complete ")));
}

#[tokio::test]
async fn delete_diagram_needs_an_exact_title() {
    let diagram = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/diagrams?",
            200,
            items(json!([{"id": diagram, "title": "Auth handoff sequence", "diagram_type": "sequence"}])),
        ),
        route(
            "DELETE",
            "/api/v1/diagrams/",
            200,
            json!({"deleted": true}),
        ),
    ])
    .await;

    let result = api
        .memory()
        .execute(json!({"action": "delete_diagram", "diagram_id": "auth handoff", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[diagram]);
    assert_eq!(api.writes(), no_writes());

    api.memory()
        .execute(json!({"action": "delete_diagram", "diagram_id": "auth handoff sequence", "workspace_id": api.ws}))
        .await
        .expect("delete");
    assert_eq!(
        api.writes(),
        vec![format!("DELETE /api/v1/diagrams/{diagram} HTTP/1.1")]
    );
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

fn decision_routes(old: Uuid, new: Uuid) -> Vec<Route> {
    vec![
        route(
            "GET",
            "/api/v1/memory/decisions?",
            200,
            json!({
                "items": [
                    {"id": old, "title": "Use Postgres for the ledger", "status": "active"},
                    {"id": new, "title": "Use Postgres 16 for the ledger", "status": "active"}
                ],
                "total": 2,
                "degraded": [],
                "schema_version": "decisions.v1"
            }),
        ),
        route(
            "POST",
            "/api/v1/memory/decisions",
            200,
            json!({"applied": true, "id": Uuid::new_v4(), "decision": {"id": new, "title": "Use Postgres 16 for the ledger", "status": "verified"}, "degraded": []}),
        ),
    ]
}

#[tokio::test]
async fn retiring_a_decision_needs_exact_references_for_it_and_its_successor() {
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let api = Api::start(decision_routes(old, new)).await;
    let act = |input: Value| {
        let mut input = input;
        input["action"] = json!("decision_action");
        input["workspace_id"] = json!(api.ws);
        input
    };

    // Each action that retires the decision refuses a title that is not exact.
    for action in ["supersede", "invalidate", "choose_successor"] {
        let result = api
            .memory()
            .execute(act(json!({"decision_id": "postgres ledger", "decision_action": action, "successor_id": new})))
            .await
            .expect("a candidate answer");
        assert_refused(&result, "not_exact", &[old, new]);
    }

    // The decision is exact, its successor is not: still nothing happens.
    let result = api
        .memory()
        .execute(act(json!({"decision_id": "use postgres for the ledger", "decision_action": "supersede", "successor_id": "postgres 16"})))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[old, new]);
    assert!(text_of(&result).contains("successor_id=\"<id>\""));
    assert_eq!(api.writes(), no_writes());

    // Both exact: the action is sent.
    api.memory()
        .execute(act(json!({"decision_id": "use postgres for the ledger", "decision_action": "supersede", "successor_id": "Use Postgres 16 for the ledger"})))
        .await
        .expect("supersede");
    assert_eq!(
        api.writes(),
        vec![format!(
            "POST /api/v1/memory/decisions/{old}/actions HTTP/1.1"
        )]
    );
}

#[tokio::test]
async fn a_lone_partial_match_does_not_invalidate_a_decision() {
    // With nothing to tie with, part of a title used to be enough to act on.
    let decision = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/memory/decisions?",
            200,
            json!({
                "items": [{"id": decision, "title": "Use Postgres for the ledger", "status": "active"}],
                "total": 1,
                "degraded": [],
                "schema_version": "decisions.v1"
            }),
        ),
        route(
            "POST",
            "/api/v1/memory/decisions",
            200,
            json!({"applied": true, "decision": {"id": decision, "status": "superseded"}, "degraded": []}),
        ),
    ])
    .await;

    let result = api
        .memory()
        .execute(json!({"action": "decision_action", "decision_id": "postgres", "decision_action": "invalidate", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");

    assert_refused(&result, "not_exact", &[decision]);
    assert!(text_of(&result).contains("nothing was invalidated."));
    assert_eq!(api.writes(), no_writes());
}

#[tokio::test]
async fn reviewing_a_decision_takes_one_clear_title() {
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let api = Api::start(decision_routes(old, new)).await;

    // verify and dispute stamp a review status; they do not retire.
    let result = api
        .memory()
        .execute(json!({"action": "decision_action", "decision_id": "postgres 16", "decision_action": "verify", "workspace_id": api.ws}))
        .await
        .expect("verify");
    assert!(text_of(&result).starts_with(&format!(
        "Resolved \"postgres 16\" to decision **Use Postgres 16 for the ledger** (id: {new})."
    )));
    assert_eq!(
        api.writes(),
        vec![format!(
            "POST /api/v1/memory/decisions/{new}/actions HTTP/1.1"
        )]
    );

    // Two decisions hold both words: a tie, even for a review.
    let result = api
        .memory()
        .execute(json!({"action": "decision_action", "decision_id": "postgres ledger", "decision_action": "dispute", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "ambiguous", &[old, new]);
    assert_eq!(api.writes().len(), 1);
}

#[tokio::test]
async fn create_decision_does_not_supersede_a_guess() {
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let api = Api::start(decision_routes(old, new)).await;

    let result = api
        .memory()
        .execute(json!({
            "action": "create_decision",
            "title": "Move the ledger to Postgres 17",
            "content": "Postgres 17 for the ledger.",
            "supersedes": "postgres 16",
            "workspace_id": api.ws
        }))
        .await
        .expect("a candidate answer");

    assert_refused(&result, "not_exact", &[old, new]);
    assert!(text_of(&result).contains("nothing was superseded. The new decision was not recorded."));
    assert_eq!(api.writes(), no_writes());
}

/// `session(action="capture", event_type="decision")` answers a `supersedes`
/// that names no single decision with candidates, an `isError` result that
/// telemetry counted as a bare `tool_result`: it now says it is a reference to
/// correct, and which argument holds it.
#[tokio::test]
async fn a_decision_capture_whose_supersedes_names_no_one_decision_says_which_argument() {
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let api = Api::start(decision_routes(old, new)).await;

    let result = api
        .session_tool()
        .execute(json!({
            "action": "capture",
            "event_type": "decision",
            "title": "Move the ledger to Postgres 17",
            "content": "Postgres 17 for the ledger.",
            "rationale": "Logical replication slots survive failover.",
            "supersedes": "postgres 16",
            "workspace_id": api.ws
        }))
        .await
        .expect("a candidate answer");

    assert_refused(&result, "not_exact", &[old, new]);
    assert_eq!(
        crate::registry::error_result_class(&result),
        Some((
            "validation:ambiguous_reference",
            Some("supersedes".to_string())
        ))
    );
    assert_eq!(api.writes(), no_writes());
}

// ---------------------------------------------------------------------------
// Lessons
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deleting_or_superseding_a_lesson_needs_an_exact_title() {
    let lesson = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/lessons?",
            200,
            items(json!([{"id": lesson, "title": "Quote shell paths", "severity": "high"}])),
        ),
        route(
            "POST",
            "/api/v1/lessons/",
            200,
            json!({"successor_id": Uuid::new_v4()}),
        ),
        route("DELETE", "/api/v1/lessons/", 200, json!({"deleted": true})),
    ])
    .await;

    let result = api
        .session_tool()
        .execute(
            json!({"action": "delete_lesson", "lesson_id": "shell paths", "workspace_id": api.ws}),
        )
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[lesson]);

    let result = api
        .session_tool()
        .execute(json!({"action": "supersede_lesson", "lesson_id": "shell paths", "title": "Quote every shell path", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[lesson]);

    // The lesson is exact, its successor is not.
    let result = api
        .session_tool()
        .execute(json!({"action": "supersede_lesson", "lesson_id": "quote shell paths", "successor_id": "shell", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[lesson]);
    assert!(text_of(&result).contains("successor_id=\"<id>\""));
    assert_eq!(api.writes(), no_writes());

    let result = api
        .session_tool()
        .execute(json!({"action": "delete_lesson", "lesson_id": "quote shell PATHS", "workspace_id": api.ws}))
        .await
        .expect("delete");
    assert_eq!(text_of(&result), format!("Lesson deleted: {lesson}."));
    assert_eq!(
        api.writes(),
        vec![format!("DELETE /api/v1/lessons/{lesson} HTTP/1.1")]
    );
}

// ---------------------------------------------------------------------------
// Plans: the path that accepted any positive score
// ---------------------------------------------------------------------------

fn plan_routes(plans: Value, opened: Uuid) -> Vec<Route> {
    vec![
        route("GET", "/api/v1/plans?", 200, plans),
        route(
            "GET",
            "/api/v1/plans/",
            200,
            json!({"id": opened, "title": "Quality and dependency workflow redesign", "status": "active", "tasks": []}),
        ),
        route(
            "PATCH",
            "/api/v1/plans/",
            200,
            json!({"id": opened, "title": "Quality and dependency workflow redesign"}),
        ),
    ]
}

#[tokio::test]
async fn a_plan_is_not_updated_or_opened_on_a_partial_overlap() {
    // One plan shares two of the three words. Any positive score used to be
    // enough to open it, and to update it.
    let plan = Uuid::new_v4();
    let plans = json!([{
        "id": plan,
        "title": "Quality and dependency workflow redesign",
        "content": "Plan for the Code Health dashboard",
        "status": "active"
    }]);
    let api = Api::start(plan_routes(plans, plan)).await;

    let result = api
        .session_tool()
        .execute(json!({"action": "update_plan", "plan_id": "dashboard quality work", "description": "x", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "partial_match", &[plan]);
    assert!(text_of(&result).contains(&format!("(id: {plan}) [active] (0.0%)")));
    assert_eq!(api.writes(), no_writes());

    let result = api
        .session_tool()
        .execute(json!({"action": "get_plan", "query": "dashboard quality work", "workspace_id": api.ws}))
        .await
        .expect("get_plan");
    assert!(!result.is_error);
    let structured = result.structured_content.as_ref().unwrap();
    assert_eq!(structured["plan_resolution"]["mode"], "no_match_candidates");
    assert_eq!(
        structured["plan_resolution"]["candidates"][0]["id"],
        json!(plan)
    );
    assert!(!api.saw(&format!("GET /api/v1/plans/{plan}")));
}

#[tokio::test]
async fn a_plan_is_updated_by_one_clear_title_and_retired_only_by_an_exact_one() {
    let plan = Uuid::new_v4();
    let plans = json!([{
        "id": plan,
        "title": "Quality and dependency workflow redesign",
        "status": "active"
    }]);
    let api = Api::start(plan_routes(plans, plan)).await;

    // Every word is in the title, but archiving retires the plan.
    for status in ["archived", "completed", "abandoned"] {
        let result = api
            .session_tool()
            .execute(json!({"action": "update_plan", "plan_id": "quality workflow", "status": status, "workspace_id": api.ws}))
            .await
            .expect("a candidate answer");
        assert_refused(&result, "not_exact", &[plan]);
        assert!(text_of(&result).contains("retires the record"));
    }
    assert_eq!(api.writes(), no_writes());

    // The same reference is enough for an edit, and the plan it took is named.
    let result = api
        .session_tool()
        .execute(json!({"action": "update_plan", "plan_id": "quality workflow", "description": "x", "workspace_id": api.ws}))
        .await
        .expect("update");
    assert!(text_of(&result).starts_with(&format!(
        "Resolved \"quality workflow\" to plan **Quality and dependency workflow redesign** (id: {plan})."
    )));

    // The exact title archives it.
    let result = api
        .session_tool()
        .execute(json!({"action": "update_plan", "plan_id": "quality and dependency workflow REDESIGN", "status": "archived", "workspace_id": api.ws}))
        .await
        .expect("update");
    assert!(!result.is_error);
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/plans/{plan} HTTP/1.1"); 2]
    );
}

#[tokio::test]
async fn two_plans_with_the_same_title_are_both_returned() {
    let finished = Uuid::new_v4();
    let current = Uuid::new_v4();
    let plans = json!([
        {"id": finished, "title": "Release cutover", "status": "completed", "updated_at": "2026-05-13T12:00:00Z"},
        {"id": current, "title": "Release cutover", "status": "active", "updated_at": "2026-05-14T12:00:00Z"}
    ]);
    let api = Api::start(plan_routes(plans, current)).await;

    let result = api
        .session_tool()
        .execute(json!({"action": "update_plan", "plan_id": "Release cutover", "description": "x", "workspace_id": api.ws}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "duplicate_title", &[finished, current]);
    assert_eq!(api.writes(), no_writes());

    // The newest active plan used to win this tie.
    let result = api
        .session_tool()
        .execute(json!({"action": "get_plan", "query": "Release cutover", "workspace_id": api.ws}))
        .await
        .expect("get_plan");
    let resolution = &result.structured_content.as_ref().unwrap()["plan_resolution"];
    assert_eq!(resolution["mode"], "ambiguous_candidates");
    assert_eq!(resolution["reason"], "duplicate_title");
    assert_eq!(resolution["candidate_count"], 2);
    assert!(text_of(&result).starts_with("2 plans are titled 'Release cutover'; none was opened."));
    assert!(!api.saw("GET /api/v1/plans/"));
}

// ---------------------------------------------------------------------------
// Entities
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deleting_an_entity_or_changing_its_status_needs_an_exact_title() {
    let ticket = Uuid::new_v4();
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/tickets?",
            200,
            items(json!([{"id": ticket, "title": "Fix replication lag", "kind": "bug", "status": "open"}])),
        ),
        route(
            "PATCH",
            "/api/v1/tickets/",
            200,
            json!({"id": ticket, "title": "Fix replication lag", "kind": "bug", "status": "open"}),
        ),
        route(
            "DELETE",
            "/api/v1/tickets/",
            200,
            json!({"deleted": true}),
        ),
    ])
    .await;

    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "delete", "id": "replication lag"}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[ticket]);
    assert!(text_of(&result)
        .ends_with("Retry: delete(action=\"entity.delete\", kind=\"ticket\", id=\"<id>\")"));

    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "update", "id": "replication lag", "body": {"status": "closed"}}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "not_exact", &[ticket]);
    assert!(
        text_of(&result).contains("An update that sets a status needs an id or the exact title")
    );
    assert_eq!(api.writes(), no_writes());

    // An edit that leaves the status alone takes one clear title.
    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "update", "id": "replication lag", "body": {"description": "x"}}))
        .await
        .expect("update");
    assert!(text_of(&result).starts_with(&format!(
        "Resolved \"replication lag\" to ticket **Fix replication lag** (id: {ticket})."
    )));
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/tickets/{ticket} HTTP/1.1")]
    );

    api.entity()
        .execute(json!({"kind": "ticket", "action": "delete", "id": "fix replication LAG"}))
        .await
        .expect("delete");
    assert!(api.saw(&format!("DELETE /api/v1/tickets/{ticket} ")));
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deleting_or_archiving_a_skill_needs_its_exact_name_or_title() {
    let skill = Uuid::new_v4();
    let listed = json!({"id": skill, "name": "deploy-checker", "title": "Deploy checker", "scope": "personal", "status": "active"});
    let routes = || {
        vec![
            route(
                "GET",
                "/api/v1/skills?",
                200,
                items(json!([listed.clone()])),
            ),
            // A lone semantic match used to be enough to act on.
            route("POST", "/api/v1/skills/match", 200, json!([listed.clone()])),
            route("PATCH", "/api/v1/skills/", 200, json!({"version": 2})),
            route("DELETE", "/api/v1/skills/", 200, json!({"deleted": true})),
        ]
    };
    let api = Api::start(routes()).await;

    for input in [
        json!({"action": "delete", "name": "deploy"}),
        json!({"action": "supersede", "name": "deploy"}),
        json!({"action": "update", "name": "deploy", "status": "archived"}),
    ] {
        let result = api
            .skill()
            .execute(input)
            .await
            .expect("a candidate answer");
        assert_refused(&result, "not_exact", &[skill]);
        assert!(text_of(&result).contains("(deploy-checker) [personal|active]"));
    }
    assert_eq!(api.writes(), no_writes());

    // The name and the title are both the skill's own.
    for (reference, expected) in [
        (
            "deploy-checker",
            format!("DELETE /api/v1/skills/{skill} HTTP/1.1"),
        ),
        (
            "Deploy Checker",
            format!("DELETE /api/v1/skills/{skill} HTTP/1.1"),
        ),
    ] {
        let api = Api::start(routes()).await;
        let result = api
            .skill()
            .execute(json!({"action": "delete", "name": reference}))
            .await
            .expect("delete");
        assert!(!result.is_error);
        assert_eq!(api.writes(), vec![expected]);
    }

    // A skill listed without a name is shown as "?", which names nothing.
    let nameless = Api::start(vec![
        route(
            "GET",
            "/api/v1/skills?",
            200,
            items(json!([{"id": skill, "scope": "personal", "status": "active"}])),
        ),
        route("DELETE", "/api/v1/skills/", 200, json!({"deleted": true})),
    ])
    .await;
    let outcome = nameless
        .skill()
        .execute(json!({"action": "delete", "name": "?"}))
        .await;
    assert!(outcome.is_err(), "a placeholder must not resolve");
    assert_eq!(nameless.writes(), no_writes());

    let api = Api::start(routes()).await;
    api.skill()
        .execute(json!({"action": "supersede", "name": "deploy-checker", "superseded_by": "release-checker"}))
        .await
        .expect("supersede");
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/skills/{skill} HTTP/1.1")]
    );
}

// ---------------------------------------------------------------------------
// An id the API does not know
// ---------------------------------------------------------------------------

/// A customer's `update_task` (2026-11-03) named a task by an id the
/// workspace's task list did not hold. The id went to the API as given, the
/// API answered 404, and the agent read only "HTTP error (404): Not found:
/// Content not found". An id that names nothing is now said the way a title
/// that names nothing is: which argument, and how to find the ids.
#[tokio::test]
async fn an_id_the_api_does_not_know_is_refused_as_naming_nothing() {
    let missing = Uuid::new_v4();
    let api = Api::start_with(|ws| {
        let mut routes = vec![
            route("GET", "/api/v1/tasks?", 200, items(json!([]))),
            route("GET", "/api/v1/todos?", 200, items(json!([]))),
            route("GET", "/api/v1/diagrams?", 200, items(json!([]))),
            route(
                "GET",
                &format!("/api/v1/memory/nodes/workspace/{ws}"),
                200,
                items(json!([])),
            ),
        ];
        for path in [
            "/api/v1/tasks/",
            "/api/v1/todos/",
            "/api/v1/diagrams/",
            "/api/v1/memory/nodes/",
        ] {
            for method in ["GET", "PATCH", "PUT", "POST", "DELETE"] {
                routes.push(route(
                    method,
                    path,
                    404,
                    json!({"error": "Not found: Content not found"}),
                ));
            }
        }
        routes
    })
    .await;

    let cases = [
        ("task_id", "tasks", json!({"action": "get_task"})),
        (
            "task_id",
            "tasks",
            json!({"action": "update_task", "task_status": "completed"}),
        ),
        (
            "task_id",
            "tasks",
            json!({"action": "update_task", "title": "Renamed"}),
        ),
        ("task_id", "tasks", json!({"action": "delete_task"})),
        ("todo_id", "todos", json!({"action": "get_todo"})),
        (
            "todo_id",
            "todos",
            json!({"action": "update_todo", "title": "Renamed"}),
        ),
        ("todo_id", "todos", json!({"action": "delete_todo"})),
        ("todo_id", "todos", json!({"action": "complete_todo"})),
        ("diagram_id", "diagrams", json!({"action": "get_diagram"})),
        (
            "diagram_id",
            "diagrams",
            json!({"action": "update_diagram", "title": "Renamed"}),
        ),
        (
            "diagram_id",
            "diagrams",
            json!({"action": "delete_diagram"}),
        ),
        ("node_id", "nodes", json!({"action": "get_node"})),
        (
            "node_id",
            "nodes",
            json!({"action": "update_node", "title": "Renamed"}),
        ),
        ("node_id", "nodes", json!({"action": "delete_node"})),
    ];
    let schema = api.memory().input_schema();
    for (param, plural, mut input) in cases {
        input[param] = json!(missing);
        input["workspace_id"] = json!(api.ws);
        let error = api
            .memory()
            .execute(input.clone())
            .await
            .expect_err("an id that names nothing is refused");
        assert!(
            matches!(
                error,
                mcp_types::Error::Refused {
                    reason: mcp_types::ValidationReason::ReferenceNotFound,
                    ..
                }
            ),
            "{input}: {error}"
        );
        let text = error.to_string();
        assert!(text.contains(&missing.to_string()), "{input}: {text}");
        assert!(
            text.contains(&format!("memory(action=\"list_{plural}\")")),
            "{input}: {text}"
        );
        assert_eq!(
            crate::registry::refused_argument(&schema, &text).as_deref(),
            Some(param),
            "{input}: {text}"
        );
    }
}

/// A customer's memory_read get_doc (2026-11-03) named a doc that doesn't
/// exist and was told "No doc found matching ...", which named no argument,
/// so the gateway's telemetry couldn't say which one. A doc id the API
/// doesn't know went further: get_doc, update_doc and delete_doc answered
/// only "HTTP error (404)". Both now say what the tasks' lookups say.
#[tokio::test]
async fn a_doc_reference_that_names_nothing_names_doc_id() {
    let missing = Uuid::new_v4();
    let api = Api::start({
        let mut routes = vec![
            route("GET", "/api/v1/docs?", 200, items(json!([]))),
            route("POST", "/api/v1/docs/search", 200, items(json!([]))),
        ];
        for method in ["GET", "PATCH", "PUT", "DELETE"] {
            routes.push(route(
                method,
                "/api/v1/docs/",
                404,
                json!({"error": "Not found: Content not found"}),
            ));
        }
        routes
    })
    .await;
    let schema = api.memory().input_schema();
    for input in [
        json!({"action": "get_doc", "doc_id": "quarterly billing export"}),
        json!({"action": "get_doc", "doc_id": missing}),
        json!({"action": "update_doc", "doc_id": missing, "title": "Renamed"}),
        json!({"action": "delete_doc", "doc_id": missing}),
    ] {
        let mut input = input;
        input["workspace_id"] = json!(api.ws);
        let error = api
            .memory()
            .execute(input.clone())
            .await
            .expect_err("a doc reference that names nothing is refused");
        let text = error.to_string();
        assert!(
            matches!(
                error,
                mcp_types::Error::Refused {
                    reason: mcp_types::ValidationReason::ReferenceNotFound,
                    ..
                }
            ),
            "{input}: {text}"
        );
        assert!(
            text.contains("memory(action=\"list_docs\")"),
            "{input}: {text}"
        );
        assert_eq!(
            crate::registry::refused_argument(&schema, &text).as_deref(),
            Some("doc_id"),
            "{input}: {text}"
        );
    }
}

// ---------------------------------------------------------------------------
// A whole id
// ---------------------------------------------------------------------------

/// A whole id names its record by itself, so the record is all the API is
/// asked for. A hundred records used to be listed first, which decided
/// nothing and needed a workspace.
#[tokio::test]
async fn a_whole_id_is_not_looked_up_in_a_listing() {
    let id = Uuid::new_v4();
    let record = json!({"id": id, "title": "Ledger", "summary": "Ledger", "node_type": "fact",
                        "event_type": "note", "status": "pending", "content": "The ledger moved."});
    let mut routes = Vec::new();
    for path in [
        "memory/nodes",
        "memory/events",
        "tasks",
        "todos",
        "diagrams",
    ] {
        for method in ["GET", "PATCH", "PUT", "POST", "DELETE"] {
            routes.push(route(
                method,
                &format!("/api/v1/{path}/{id}"),
                200,
                record.clone(),
            ));
        }
    }
    let api = Api::start(routes).await;
    for (kind, path, actions) in [
        ("node", "memory/nodes", &["get", "update", "delete"][..]),
        ("event", "memory/events", &["get", "update", "delete"][..]),
        ("task", "tasks", &["get", "update", "delete"][..]),
        (
            "todo",
            "todos",
            &["get", "update", "complete", "delete"][..],
        ),
        ("diagram", "diagrams", &["get", "update", "delete"][..]),
    ] {
        for action in actions {
            let mut call = json!({"action": format!("{action}_{kind}"), "workspace_id": api.ws});
            call[format!("{kind}_id")] = json!(id);
            if *action == "update" {
                call["title"] = json!("The ledger");
            }
            let before = api.mock.requests().len();
            let result = api
                .memory()
                .execute(call)
                .await
                .unwrap_or_else(|error| panic!("{action}_{kind}: {error}"));
            assert!(!result.is_error, "{action}_{kind}: {}", text_of(&result));
            let asked = api.mock.requests().split_off(before);
            assert!(
                matches!(asked.as_slice(), [one] if one.contains(&format!("/api/v1/{path}/{id}"))),
                "{action}_{kind} asked for {asked:?}"
            );
        }
    }
}

/// A bulk delete says how many records it found, so it lists them also when
/// it is given a whole id.
#[tokio::test]
async fn a_bulk_delete_by_a_whole_id_still_counts_what_it_found() {
    let node = Uuid::new_v4();
    let api = Api::start_with(|ws| {
        node_routes(
            ws,
            json!([{"id": node, "title": "Ledger", "node_type": "fact"}]),
        )
    })
    .await;
    let result = api
        .memory()
        .execute(
            json!({"action": "delete_node", "node_id": node, "delete_all": true,
                        "workspace_id": api.ws}),
        )
        .await
        .expect("the node is deleted");
    assert_eq!(result.structured_content.as_ref().unwrap()["deleted"], 1);
    assert!(api.saw(&format!("DELETE /api/v1/memory/nodes/{node}")));
}

// ---------------------------------------------------------------------------
// A read getter handed another kind's id (2026-11-24: coordination items read
// as nodes, events or docs; nodes and events swapped)
// ---------------------------------------------------------------------------

/// Empty listings for the getters that list before they fetch.
fn empty_listings(ws: Uuid) -> Vec<Route> {
    vec![
        route(
            "GET",
            &format!("/api/v1/memory/nodes/workspace/{ws}"),
            200,
            items(json!([])),
        ),
        route("GET", "/api/v1/tasks?", 200, items(json!([]))),
        route("GET", "/api/v1/todos?", 200, items(json!([]))),
    ]
}

#[tokio::test]
async fn get_node_with_a_coordination_items_id_shows_the_item_and_names_its_call() {
    let item = Uuid::new_v4();
    let api = Api::start_with(|ws| {
        let mut routes = empty_listings(ws);
        routes.push(route(
            "GET",
            &format!("/api/v1/coordinations/{item}"),
            200,
            json!({"data": {
                "id": item, "kind": "decision", "status": "active",
                "title": "MCP Release GO: Wave 10",
                "summary": "Wave 10 is verified and pushed; release from latest main.",
                "why_it_matters": "Closes the drift resolution loop.",
                "linked_artifacts": [{"kind": "commit", "id": "820c74d"}]
            }}),
        ));
        routes
    })
    .await;

    let result = api
        .memory()
        .execute(json!({"action": "get_node", "node_id": item.to_string(), "workspace_id": api.ws}))
        .await
        .expect("the item, not an error");

    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(
        text.starts_with(&format!(
            "`{item}` is not a node: it is a coordination item, which coordination(action=\"get\", id=\"{item}\") reads. Here it is."
        )),
        "{text}"
    );
    assert!(text.contains("Coordination item"), "{text}");
    assert!(
        text.contains("(decision, active): MCP Release GO: Wave 10"),
        "{text}"
    );
    assert!(
        text.contains("Wave 10 is verified and pushed; release from latest main."),
        "{text}"
    );
    assert!(
        text.contains("Why it matters: Closes the drift resolution loop."),
        "{text}"
    );
    assert!(text.contains("Linked: commit 820c74d"), "{text}");
    let structured = result.structured_content.as_ref().expect("structured");
    assert_eq!(structured["asked_kind"], "node");
    assert_eq!(structured["kind"], "coordination_item");
}

#[tokio::test]
async fn get_task_with_a_knowledge_nodes_id_shows_the_node() {
    let node = Uuid::new_v4();
    let api = Api::start_with(|ws| {
        let mut routes = empty_listings(ws);
        routes.push(route(
            "GET",
            &format!("/api/v1/memory/nodes/{node}"),
            200,
            json!({"id": node, "node_type": "decision", "summary": "OpenAI is a routing provider", "details": "Sent on the Responses wire."}),
        ));
        routes
    })
    .await;

    let result = api
        .memory()
        .execute(json!({"action": "get_task", "task_id": node.to_string(), "workspace_id": api.ws}))
        .await
        .expect("the node, not an error");

    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(
        text.starts_with(&format!(
            "`{node}` is not a task: it is a knowledge node, which memory(action=\"get_node\", node_id=\"{node}\") reads."
        )),
        "{text}"
    );
    assert!(text.contains("OpenAI is a routing provider"), "{text}");
}

#[tokio::test]
async fn get_event_with_a_nodes_id_shows_the_node_instead_of_not_found() {
    let node = Uuid::new_v4();
    let api = Api::start_with(|ws| {
        let mut routes = empty_listings(ws);
        routes.push(route(
            "GET",
            &format!("/api/v1/memory/events/workspace/{ws}"),
            200,
            items(json!([])),
        ));
        routes.push(route(
            "GET",
            &format!("/api/v1/memory/nodes/{node}"),
            200,
            json!({"id": node, "node_type": "fact", "summary": "Wave 9 backfills succeeded"}),
        ));
        routes
    })
    .await;

    let result = api
        .memory()
        .execute(
            json!({"action": "get_event", "event_id": node.to_string(), "workspace_id": api.ws}),
        )
        .await
        .expect("the node");

    let text = text_of(&result);
    assert!(
        text.starts_with(&format!("`{node}` is not an event: it is a knowledge node")),
        "{text}"
    );
    assert_eq!(result.structured_content.as_ref().unwrap()["kind"], "node");
}

#[tokio::test]
async fn an_id_that_is_nothing_is_still_refused_as_not_found() {
    let nothing = Uuid::new_v4();
    let api = Api::start_with(empty_listings).await;

    for (action, param, plural) in [
        ("get_node", "node_id", "nodes"),
        ("get_task", "task_id", "tasks"),
        ("get_todo", "todo_id", "todos"),
        ("get_doc", "doc_id", "docs"),
    ] {
        let outcome = api
            .memory()
            .execute(json!({"action": action, param: nothing.to_string(), "workspace_id": api.ws}))
            .await;
        let message = match outcome {
            Ok(result) => {
                assert!(result.is_error, "{action}: {}", text_of(&result));
                text_of(&result)
            }
            Err(error) => error.to_string(),
        };
        assert!(
            message.contains(&format!(
                "No {plural} found matching `{param}` \"{nothing}\""
            )),
            "{action}: {message}"
        );
    }
}

// ---------------------------------------------------------------------------
// The start of an id, by one rule in every tool (an agent repeated a ticket
// lookup by the 8 characters it was shown, and entity never looked it up)
// ---------------------------------------------------------------------------

const TICKET_A: Uuid = Uuid::from_u128(0x4444abcd_0000_4000_8000_000000000001);
const TICKET_B: Uuid = Uuid::from_u128(0x4444abcd_0000_4000_8000_000000000002);
const TICKET_C: Uuid = Uuid::from_u128(0x5555abcd_0000_4000_8000_000000000003);

fn ticket_routes() -> Vec<Route> {
    let rotated =
        json!({"id": TICKET_C, "title": "Rotate the keys", "kind": "chore", "status": "resolved"});
    vec![
        route(
            "GET",
            "/api/v1/tickets?",
            200,
            items(json!([
                {"id": TICKET_A, "title": "Fix replication lag", "kind": "bug", "status": "open"},
                {"id": TICKET_B, "title": "Retry the export", "kind": "task", "status": "open"},
                rotated.clone(),
            ])),
        ),
        route("GET", "/api/v1/tickets/", 200, rotated.clone()),
        route("PATCH", "/api/v1/tickets/", 200, rotated),
        route("DELETE", "/api/v1/tickets/", 200, json!({"deleted": true})),
    ]
}

#[tokio::test]
async fn entity_reads_and_updates_a_ticket_by_the_start_of_its_id() {
    let api = Api::start(ticket_routes()).await;

    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "get", "id": "5555abcd"}))
        .await
        .expect("get by the start of an id");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(api.saw(&format!("GET /api/v1/tickets/{TICKET_C} ")));
    // No title holds an id: the listing is read unfiltered, closed tickets
    // included, and the id matched among what the caller can see.
    let listing = api
        .mock
        .requests()
        .into_iter()
        .find(|line| line.starts_with("GET /api/v1/tickets?"))
        .expect("the tickets were listed");
    assert!(!listing.contains("query="), "{listing}");
    assert!(listing.contains("include_closed=true"), "{listing}");

    api.entity()
        .execute(json!({"kind": "ticket", "action": "update", "id": "5555ABCD", "body": {"description": "x"}}))
        .await
        .expect("update by the start of an id");
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/tickets/{TICKET_C} HTTP/1.1")]
    );
}

#[tokio::test]
async fn entity_answers_the_start_of_several_ids_or_a_removal_with_candidates() {
    let api = Api::start(ticket_routes()).await;
    for input in [
        json!({"kind": "ticket", "action": "get", "id": "4444abcd"}),
        json!({"kind": "ticket", "action": "update", "id": "4444abcd", "body": {"description": "x"}}),
    ] {
        let result = api
            .entity()
            .execute(input.clone())
            .await
            .expect("a candidate answer");
        assert_refused(&result, "id_prefix", &[TICKET_A, TICKET_B]);
        assert!(text_of(&result).contains("2 tickets have an id starting with \"4444abcd\""));
    }
    // A delete, and an update that retires the ticket, need the whole id.
    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "delete", "id": "5555abcd"}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "id_prefix", &[TICKET_C]);
    assert!(text_of(&result).contains("this action needs the whole id"));
    assert!(text_of(&result)
        .ends_with("Retry: delete(action=\"entity.delete\", kind=\"ticket\", id=\"<id>\")"));
    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "update", "id": "5555abcd", "body": {"status": "closed"}}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "id_prefix", &[TICKET_C]);
    assert_eq!(api.writes(), no_writes());
}

/// One full page of tickets none of which starts with a prefix a test asks for.
fn page_of_other_tickets(page: u128, total_pages: usize) -> Value {
    let tickets: Vec<Value> = (0..100u128)
        .map(|n| {
            let id = Uuid::from_u128(
                0x1000_0000_0000_4000_8000_0000_0000_0000 + (page << 16) + n,
            );
            json!({"id": id, "title": format!("Ticket {page}-{n}"), "kind": "task", "status": "open"})
        })
        .collect();
    json!({"items": tickets, "total": total_pages * 100, "page": page, "per_page": 100, "total_pages": total_pages})
}

fn listings(api: &Api) -> Vec<String> {
    api.mock
        .requests()
        .into_iter()
        .filter(|line| line.starts_with("GET /api/v1/tickets?"))
        .collect()
}

/// The reported case: a workspace of 2,640 tickets was read to its 500th, so
/// `85dfc136` (the 1,753rd) and `9e8f8883` (the 1,967th) were answered "none
/// of the tickets listed for you starts with it". An API that does not filter
/// by `id_prefix` returns every ticket, and all of its pages are read.
#[tokio::test]
async fn entity_finds_a_ticket_on_a_late_page_by_the_start_of_its_id() {
    let late =
        json!({"id": TICKET_C, "title": "Rotate the keys", "kind": "chore", "status": "resolved"});
    let mut last_page = page_of_other_tickets(9, 9);
    last_page["items"] = json!([late.clone()]);
    let mut routes = vec![route("GET", "&page=9 ", 200, last_page)];
    routes.extend([
        // Every other page, the first included: full, and none matches.
        route("GET", "/api/v1/tickets?", 200, page_of_other_tickets(1, 9)),
        route("GET", "/api/v1/tickets/", 200, late.clone()),
        route("PATCH", "/api/v1/tickets/", 200, late),
    ]);
    let api = Api::start(routes).await;

    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "get", "id": "5555abcd"}))
        .await
        .expect("get by the start of an id on the ninth page");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(api.saw(&format!("GET /api/v1/tickets/{TICKET_C} ")));

    let listings = listings(&api);
    // The API is asked for the id first; the pages after it are read as they
    // are, closed tickets included, each once.
    assert!(listings[0].contains("id_prefix=5555abcd"), "{listings:?}");
    assert_eq!(listings.len(), 9, "{listings:?}");
    for page in 2..=9 {
        let wanted = format!("&page={page} ");
        let asked: Vec<&String> = listings
            .iter()
            .filter(|line| line.contains(&wanted))
            .collect();
        assert_eq!(asked.len(), 1, "page {page}: {listings:?}");
        assert!(asked[0].contains("include_closed=true"), "{}", asked[0]);
        assert!(asked[0].contains("per_page=100"), "{}", asked[0]);
        assert!(!asked[0].contains("id_prefix="), "{}", asked[0]);
    }

    api.entity()
        .execute(json!({"kind": "ticket", "action": "update", "id": "5555abcd", "body": {"description": "x"}}))
        .await
        .expect("update by the start of an id on the ninth page");
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/tickets/{TICKET_C} HTTP/1.1")]
    );
}

/// An API that filters by `id_prefix` answers with the matching tickets alone:
/// one request, however many tickets the workspace has.
#[tokio::test]
async fn entity_reads_one_listing_when_the_api_filters_by_the_start_of_an_id() {
    let found =
        json!({"id": TICKET_C, "title": "Rotate the keys", "kind": "chore", "status": "resolved"});
    let api = Api::start(vec![
        route(
            "GET",
            "id_prefix=5555abcd",
            200,
            json!({"items": [found.clone()], "total": 1, "page": 1, "per_page": 100, "total_pages": 1}),
        ),
        route(
            "GET",
            "id_prefix=4444abcd",
            200,
            json!({"items": [
                {"id": TICKET_A, "title": "Fix replication lag", "kind": "bug", "status": "open"},
                {"id": TICKET_B, "title": "Retry the export", "kind": "task", "status": "open"},
            ], "total": 2, "page": 1, "per_page": 100, "total_pages": 1}),
        ),
        route("GET", "/api/v1/tickets?", 200, page_of_other_tickets(1, 27)),
        route("GET", "/api/v1/tickets/", 200, found),
    ])
    .await;

    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "get", "id": "5555ABCD"}))
        .await
        .expect("get by the start of an id");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(api.saw(&format!("GET /api/v1/tickets/{TICKET_C} ")));
    let asked = listings(&api);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("id_prefix=5555abcd"), "{}", asked[0]);
    assert!(asked[0].contains("include_closed=true"), "{}", asked[0]);

    // Two tickets the API returns for one prefix are still a choice.
    let result = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "get", "id": "4444abcd"}))
        .await
        .expect("a candidate answer");
    assert_refused(&result, "id_prefix", &[TICKET_A, TICKET_B]);
}

/// A workspace whose tickets were all read and none starts with the reference
/// is told so; one with more tickets than this server reads is told how many
/// were read, not that none exists.
#[tokio::test]
async fn entity_says_how_far_it_read_when_no_ticket_starts_with_an_id() {
    let api = Api::start(vec![route(
        "GET",
        "/api/v1/tickets?",
        200,
        page_of_other_tickets(1, 3),
    )])
    .await;
    let error = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "get", "id": "abcdef12"}))
        .await
        .expect_err("no ticket starts with abcdef12");
    let text = error.to_string();
    assert!(
        text.contains("none of the tickets listed for you starts with it"),
        "{text}"
    );
    // Three pages by id, then the reference as a title.
    let asked = listings(&api);
    assert_eq!(
        asked.iter().filter(|line| !line.contains("query=")).count(),
        3,
        "{asked:?}"
    );

    let api = Api::start(vec![route(
        "GET",
        "/api/v1/tickets?",
        200,
        page_of_other_tickets(1, 250),
    )])
    .await;
    let schema = api.entity().input_schema();
    let error = api
        .entity()
        .execute(json!({"kind": "ticket", "action": "get", "id": "abcdef12"}))
        .await
        .expect_err("not among the tickets read");
    assert_eq!(
        error.validation_reason(),
        Some(mcp_types::ValidationReason::ReferenceNotFound),
        "{error}"
    );
    let text = error.to_string();
    assert!(
        text.contains("No tickets found matching `id` \"abcdef12\" among the first 10000 tickets listed for you; there are more"),
        "{text}"
    );
    assert!(
        text.contains(
            "Pass the whole 36-character id, as entity(kind=\"ticket\", action=\"list\") shows it."
        ),
        "{text}"
    );
    assert!(!text.contains("none of the tickets"), "{text}");
    assert_eq!(
        crate::registry::refused_argument(&schema, &text).as_deref(),
        Some("id"),
        "{text}"
    );
    assert_eq!(listings(&api).len(), 100);
}

/// A title made of hex digits (a release named for its date) has the shape of
/// the start of an id. No id starts with it, so it is looked up as a title.
#[tokio::test]
async fn entity_reads_a_release_whose_version_looks_like_the_start_of_an_id() {
    let release = Uuid::from_u128(0x8888abcd_0000_4000_8000_000000000001);
    let body = json!({"id": release, "version": "20261203", "status": "released"});
    let api = Api::start(vec![
        route(
            "GET",
            "/api/v1/releases?",
            200,
            items(json!([body.clone()])),
        ),
        route("GET", "/api/v1/releases/", 200, body),
    ])
    .await;
    let result = api
        .entity()
        .execute(json!({"kind": "release", "action": "get", "id": "20261203"}))
        .await
        .expect("get a release by its version");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(api.saw(&format!("GET /api/v1/releases/{release} ")));
    assert!(api.saw("query=20261203"));
}

/// Telemetry recorded these refusals against `kind`: the message named
/// `kind=` in its listing call before it named the argument that was wrong.
#[tokio::test]
async fn entity_names_id_when_an_id_names_no_ticket_on_get_and_update() {
    let api = Api::start(ticket_routes()).await;
    let schema = api.entity().input_schema();
    for input in [
        json!({"kind": "ticket", "action": "get", "id": "abcdef12"}),
        json!({"kind": "ticket", "action": "update", "id": "abcdef12", "body": {"description": "x"}}),
        json!({"kind": "ticket", "action": "get", "id": "quarterly billing ledger"}),
        json!({"kind": "ticket", "action": "update", "id": "quarterly billing ledger", "body": {"description": "x"}}),
    ] {
        let error = api
            .entity()
            .execute(input.clone())
            .await
            .expect_err("a reference that names nothing is refused");
        assert!(
            matches!(
                error,
                mcp_types::Error::Refused {
                    reason: mcp_types::ValidationReason::ReferenceNotFound,
                    ..
                }
            ),
            "{input}: {error}"
        );
        let text = error.to_string();
        assert_eq!(
            crate::registry::refused_argument(&schema, &text).as_deref(),
            Some("id"),
            "{input}: {text}"
        );
        assert!(
            text.contains("Sending this call again will get this same answer."),
            "{input}: {text}"
        );
        assert!(
            text.contains("entity(kind=\"ticket\", action=\"list\")"),
            "{input}: {text}"
        );
        // Only a value shaped like an id is sent to other kinds' tools.
        assert_eq!(
            text.contains("coordination(action=\"get\", id=...)"),
            input["id"] == "abcdef12",
            "{input}: {text}"
        );
        assert!(
            !text.contains("entity(kind=\"ticket\", action=\"get\""),
            "{input}: {text}"
        );
    }
    assert_eq!(api.writes(), no_writes());
}

/// A workspace files tickets under several projects, and an agent working in
/// one quotes the ids of tickets filed in another: those lookups were answered
/// `reference_not_found` from the session's own project alone.
#[tokio::test]
async fn entity_finds_a_ticket_of_another_project_in_the_workspace() {
    const ELSEWHERE: Uuid = Uuid::from_u128(0x6666abcd_0000_4000_8000_000000000004);
    let ws = Uuid::new_v4();
    let project = Uuid::new_v4();
    let elsewhere = json!({"id": ELSEWHERE, "title": "Name the refused filter", "kind": "bug", "status": "open"});
    let mut routes = scope_routes(ws, Some(project));
    routes.extend([
        route(
            "GET",
            &format!("project_id={project}"),
            200,
            items(json!([
                {"id": TICKET_A, "title": "Fix replication lag", "kind": "bug", "status": "open"},
            ])),
        ),
        route(
            "GET",
            "/api/v1/tickets?",
            200,
            items(json!([
                {"id": TICKET_A, "title": "Fix replication lag", "kind": "bug", "status": "open"},
                elsewhere.clone(),
            ])),
        ),
        route("GET", "/api/v1/tickets/", 200, elsewhere.clone()),
        route("PATCH", "/api/v1/tickets/", 200, elsewhere),
    ]);
    let mock = MockApi::start(routes).await;
    let (client, session) = client_and_session(&mock.base_url, ws, Some(project));
    session
        .initialize(Some(ws), Some(project), None, None)
        .await;
    let entity = EntityTool::new(client, session);

    for input in [
        json!({"kind": "ticket", "action": "get", "id": "6666abcd"}),
        json!({"kind": "ticket", "action": "get", "id": "Name the refused filter"}),
        json!({"kind": "ticket", "action": "update", "id": "6666abcd", "body": {"description": "x"}}),
    ] {
        let result = entity
            .execute(input.clone())
            .await
            .unwrap_or_else(|error| panic!("{input}: {error}"));
        assert!(!result.is_error, "{input}: {}", text_of(&result));
    }
    assert!(mock.saw(&format!("GET /api/v1/tickets/{ELSEWHERE} ")));
    assert!(mock.saw(&format!("PATCH /api/v1/tickets/{ELSEWHERE} ")));
    // The second listing is the workspace's: no project filter.
    assert!(mock
        .requests()
        .iter()
        .any(|line| line.starts_with("GET /api/v1/tickets?")
            && line.contains(&format!("workspace_id={ws}"))
            && !line.contains("project_id=")));

    // A project the caller names is the only one looked in.
    let error = entity
        .execute(
            json!({"kind": "ticket", "action": "get", "id": "6666abcd", "project_id": project}),
        )
        .await
        .expect_err("not in the named project");
    assert_eq!(
        error.validation_reason(),
        Some(mcp_types::ValidationReason::ReferenceNotFound),
        "{error}"
    );
}

/// A stateless hosted call has session state of its own, empty, and its
/// connection names the workspace. memory's node actions took the workspace
/// from the session alone and were refused "workspace_id is required", while
/// entity (and memory's own event actions) took the connection's.
#[tokio::test]
async fn memory_node_actions_take_the_connections_workspace() {
    let ws = Uuid::new_v4();
    let node = Uuid::from_u128(0x9999abcd_0000_4000_8000_000000000001);
    let mock = MockApi::start(node_routes(
        ws,
        json!([{"id": node, "title": "Ledger database choice", "node_type": "decision"}]),
    ))
    .await;
    let config = mcp_types::Config {
        api_url: mock.base_url.clone(),
        api_key: Some("test-key".to_string()),
        ..Default::default()
    };
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    let memory = MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let connection = mcp_types::AuthOverride {
        api_key: Some("test-key".to_string()),
        workspace_id: Some(ws),
        ..Default::default()
    };
    let result = mcp_client::run_with_auth_override(connection, || async {
        memory
            .execute(json!({"action": "get_node", "node_id": "9999abcd"}))
            .await
    })
    .await
    .expect("get_node in the connection's workspace");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(mock.saw(&format!("GET /api/v1/memory/nodes/workspace/{ws}")));
    assert!(mock.saw(&format!("GET /api/v1/memory/nodes/{node}")));
}

#[tokio::test]
async fn a_memory_event_the_start_of_no_id_names_the_tools_for_other_kinds() {
    let api = Api::start_with(|ws| {
        vec![route(
            "GET",
            &format!("/api/v1/memory/events/workspace/{ws}"),
            200,
            items(json!([{"id": Uuid::new_v4(), "title": "Deploy retro"}])),
        )]
    })
    .await;
    let schema = api.memory().input_schema();
    let error = api
        .memory()
        .execute(json!({"action": "get_event", "event_id": "abcdef12", "workspace_id": api.ws}))
        .await
        .expect_err("no event starts with abcdef12");
    let text = error.to_string();
    assert_eq!(
        crate::registry::refused_argument(&schema, &text).as_deref(),
        Some("event_id"),
        "{text}"
    );
    for part in [
        "it looks like the start of an id, and none of the events listed for you starts with it",
        "Sending this call again will get this same answer.",
        "Pass the whole 36-character id, as memory(action=\"list_events\") shows it.",
        "coordination(action=\"get\", id=...) for a coordination item or notice",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("get_event"), "{text}");
}

/// The newest hundred records of a listing, none of which starts with the ids
/// the tests below ask for.
fn a_hundred_others(title: &str) -> Value {
    Value::Array(
        (0..100u128)
            .map(|n| {
                json!({
                    "id": Uuid::from_u128(0x1000_0000_0000_4000_8000_0000_0000_0000 + n),
                    "title": format!("{title} {n}"),
                    "node_type": "fact",
                })
            })
            .collect(),
    )
}

/// The reported case, for memory: `memory(action="get_event", event_id="ed61c27e")`
/// was answered "none of the events listed for you starts with it" for an
/// event the caller can read, because the event was not among the newest
/// hundred. The API's listings take `id_prefix` and return the records whose
/// id starts with it, so an older event or node is found by the start of its
/// id, whichever project it is in.
#[tokio::test]
async fn an_event_and_a_node_past_the_newest_hundred_are_found_by_the_start_of_their_ids() {
    let event = Uuid::from_u128(0xed61c27e_0000_4000_8000_000000000001);
    let node = Uuid::from_u128(0x6e4c0a9e_0000_4000_8000_000000000001);
    let api = Api::start_with(|ws| {
        vec![
            // An API that filters: only the ids that start with the prefix.
            route(
                "GET",
                "id_prefix=ed61c27e",
                200,
                items(json!([{"id": event, "title": "Gateway deadline"}])),
            ),
            route(
                "GET",
                "id_prefix=6e4c0a9e",
                200,
                items(json!([{"id": node, "title": "Ledger database choice", "node_type": "decision"}])),
            ),
            route(
                "GET",
                &format!("/api/v1/memory/events/workspace/{ws}"),
                200,
                items(a_hundred_others("Event")),
            ),
            route(
                "GET",
                &format!("/api/v1/memory/nodes/workspace/{ws}"),
                200,
                items(a_hundred_others("Node")),
            ),
            route(
                "GET",
                &format!("/api/v1/memory/events/{event}"),
                200,
                json!({"id": event, "title": "Gateway deadline", "content": "States its deadline on every attempt.", "event_type": "decision"}),
            ),
            route(
                "GET",
                &format!("/api/v1/memory/nodes/{node}"),
                200,
                json!({"id": node, "title": "Ledger database choice", "node_type": "decision", "content": "Postgres."}),
            ),
        ]
    })
    .await;

    for (written, action, argument, record, title, listing) in [
        (
            "ed61c27e",
            "get_event",
            "event_id",
            event,
            "Gateway deadline",
            "events",
        ),
        (
            "ED61C27E-0000",
            "get_event",
            "event_id",
            event,
            "Gateway deadline",
            "events",
        ),
        (
            "6e4c0a9e",
            "get_node",
            "node_id",
            node,
            "Ledger database choice",
            "nodes",
        ),
        (
            "6e4c0a9e0000",
            "get_node",
            "node_id",
            node,
            "Ledger database choice",
            "nodes",
        ),
    ] {
        let result = api
            .memory()
            .execute(json!({"action": action, argument: written, "workspace_id": api.ws}))
            .await
            .unwrap_or_else(|error| panic!("{action} {written}: {error}"));
        let text = text_of(&result);
        assert!(!result.is_error, "{written}: {text}");
        assert!(text.contains(title), "{written}: {text}");
        assert!(
            api.saw(&format!("GET /api/v1/memory/{listing}/{record}")),
            "{written}: the record is read by its whole id"
        );
    }
    // The prefix goes out as the API reads it: lower case, with an id's dashes.
    let asked: Vec<String> = api
        .mock
        .requests()
        .into_iter()
        .filter(|line| line.contains("id_prefix="))
        .collect();
    assert_eq!(asked.len(), 4, "{asked:?}");
    for (line, prefix) in asked.iter().zip([
        "id_prefix=ed61c27e",
        "id_prefix=ed61c27e-0000",
        "id_prefix=6e4c0a9e",
        "id_prefix=6e4c0a9e-0000",
    ]) {
        assert!(
            line.split(['?', '&', ' ']).any(|part| part == prefix),
            "{prefix}: {line}"
        );
        // The whole workspace: a short id names its record in any project.
        assert!(!line.contains("project_id="), "{line}");
    }
    assert_eq!(api.writes(), no_writes());
}

/// An API that does not filter by `id_prefix` answers with its newest records.
/// The server sees that (an id it got does not start with the reference) and
/// matches against the newest hundred of its usual listing, as before: a
/// record among them is found, and one that is not gets the answer that says
/// what to pass.
#[tokio::test]
async fn an_api_that_does_not_filter_by_id_prefix_is_matched_among_its_newest_records() {
    let newest = Uuid::from_u128(0xed61c27e_0000_4000_8000_000000000002);
    let api = Api::start_with(|ws| {
        let mut events = a_hundred_others("Event");
        events.as_array_mut().expect("events")[99] =
            json!({"id": newest, "title": "Newest hundredth"});
        vec![
            route(
                "GET",
                &format!("/api/v1/memory/events/workspace/{ws}"),
                200,
                items(events),
            ),
            route(
                "GET",
                &format!("/api/v1/memory/events/{newest}"),
                200,
                json!({"id": newest, "title": "Newest hundredth", "content": "c", "event_type": "note"}),
            ),
        ]
    })
    .await;

    let found = api
        .memory()
        .execute(json!({"action": "get_event", "event_id": "ed61c27e", "workspace_id": api.ws}))
        .await
        .expect("an event among the newest hundred");
    assert!(!found.is_error, "{}", text_of(&found));
    assert!(api.saw(&format!("GET /api/v1/memory/events/{newest}")));

    let error = api
        .memory()
        .execute(json!({"action": "get_event", "event_id": "abcdef12", "workspace_id": api.ws}))
        .await
        .expect_err("no event of the newest hundred starts with abcdef12");
    let text = error.to_string();
    assert!(
        text.contains("none of the events listed for you starts with it"),
        "{text}"
    );
    assert!(text.contains("Pass the whole 36-character id"), "{text}");
}

#[tokio::test]
async fn a_doc_and_a_plan_are_found_by_the_start_of_their_ids() {
    let runbook = Uuid::from_u128(0x7777abcd_0000_4000_8000_000000000001);
    let api = Api::start(doc_routes(runbook)).await;
    let result = api
        .memory()
        .execute(json!({"action": "get_doc", "doc_id": "7777abcd", "workspace_id": api.ws}))
        .await
        .expect("get_doc by the start of an id");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(api.saw(&format!("GET /api/v1/docs/{runbook}")));
    api.memory()
        .execute(json!({"action": "update_doc", "doc_id": "7777abcd", "content": "x", "workspace_id": api.ws}))
        .await
        .expect("update_doc by the start of an id");
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/docs/{runbook} HTTP/1.1")]
    );

    let plan = Uuid::from_u128(0x8888abcd_0000_4000_8000_000000000001);
    let plans = json!([{"id": plan, "title": "Quality and dependency workflow redesign", "status": "active"}]);
    let api = Api::start(plan_routes(plans, plan)).await;
    api.session_tool()
        .execute(json!({"action": "update_plan", "plan_id": "8888abcd", "description": "x", "workspace_id": api.ws}))
        .await
        .expect("update_plan by the start of an id");
    assert_eq!(
        api.writes(),
        vec![format!("PATCH /api/v1/plans/{plan} HTTP/1.1")]
    );
    let listing = api
        .mock
        .requests()
        .into_iter()
        .find(|line| line.starts_with("GET /api/v1/plans?"))
        .expect("the plans were listed");
    assert!(!listing.contains("query="), "{listing}");
}
