//! Every write action that takes `is_personal` must put the caller's value in
//! the request it sends. A dropped value leaves the API to its own rule for an
//! item whose visibility nobody stated, so an item meant to stay personal could
//! be saved for the whole team.

use crate::domains::graph::GraphTool;
use crate::domains::memory::{CreateMemoryNodeTool, MemoryTool};
use crate::registry::ToolHandler;
use crate::testing::TestFixtures;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::tool::{ContentItem, ToolResult};
use mcp_types::ExecutionMode;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
pub(super) const PROJECT: &str = "44444444-4444-4444-8444-444444444444";
pub(super) const CREATED: &str = "33333333-3333-4333-8333-333333333333";

/// What the mock API answers a write with, beside the created item's id.
#[derive(Clone, Default)]
pub(super) struct Api {
    /// Fields added to the created item, as the API would return them.
    pub(super) stored: Value,
    /// A route answered with 404, as an older API without it would.
    pub(super) missing: Option<&'static str>,
}

/// Answers every request with a created item until the client goes quiet;
/// returns each request's line and JSON body.
pub(super) fn serve(
    listener: tokio::net::TcpListener,
    api: Api,
) -> tokio::task::JoinHandle<Vec<(String, Value)>> {
    tokio::spawn(async move {
        let mut requests = Vec::new();
        while let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await
        {
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
            let (head_end, length) = loop {
                let read = socket.read(&mut buffer).await.expect("read request");
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length || read == 0 {
                        break (end, length);
                    }
                } else if read == 0 {
                    break (request.len(), 0);
                }
            };
            let text = String::from_utf8_lossy(&request).to_string();
            let line = text.lines().next().unwrap_or_default().to_string();
            let body_start = (head_end + 4).min(request.len());
            let body_end = (body_start + length).min(request.len());
            let body =
                serde_json::from_slice(&request[body_start..body_end]).unwrap_or(Value::Null);
            let not_found = api.missing.is_some_and(|route| line.contains(route));
            requests.push((line, body));
            let mut item = json!({
                "id": CREATED, "title": "created", "summary": "created", "name": "created",
                "event_type": "note", "content": "Body", "status": "pending",
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "occurred_at": "2026-01-01T00:00:00Z", "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "items": []
            });
            if let (Some(item), Some(stored)) = (item.as_object_mut(), api.stored.as_object()) {
                item.extend(stored.clone());
            }
            let (status, reply) = if not_found {
                ("404 Not Found", json!({"error": "not found"}).to_string())
            } else {
                ("200 OK", json!({"success": true, "data": item}).to_string())
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        }
        requests
    })
}

/// A client and a session on WORKSPACE against a mock API. The session is in
/// personal mode, the default for an individual account.
pub(super) async fn personal_mode_session() -> (
    ContextStreamClient,
    Arc<SessionManager>,
    tokio::net::TcpListener,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    config.api_key = Some("test-key".to_string());
    config.default_project_id = None;
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    session
        .initialize(Some(WORKSPACE.parse().unwrap()), None, None, None)
        .await;
    assert_eq!(
        session.active_execution_mode().await,
        ExecutionMode::Personal
    );
    (client, session, listener)
}

pub(super) fn text_of(result: &ToolResult) -> String {
    match &result.content[0] {
        ContentItem::Text { text } => text.clone(),
        other => panic!("expected text, got {other:?}"),
    }
}

/// Runs one memory call against the mock API; returns the tool's answer and
/// the body of the one write whose request line contains `route`.
async fn memory_write(call: Value, route: &str, api: Api) -> (String, Value) {
    let (client, session, listener) = personal_mode_session().await;
    let tool = MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let server = serve(listener, api);
    let result = tool.execute(call).await.expect("the call succeeds");
    let requests = server.await.expect("server");
    (text_of(&result), one_write(&requests, route))
}

pub(super) fn one_write(requests: &[(String, Value)], route: &str) -> Value {
    let writes: Vec<&Value> = requests
        .iter()
        .filter(|(line, _)| !line.starts_with("GET ") && line.contains(route))
        .map(|(_, body)| body)
        .collect();
    assert_eq!(writes.len(), 1, "{route}: {requests:?}");
    writes[0].clone()
}

fn with_is_personal(mut call: Value, is_personal: Option<bool>) -> Value {
    if let Some(is_personal) = is_personal {
        call["is_personal"] = json!(is_personal);
    }
    call
}

fn decision() -> Value {
    json!({"action": "create_decision", "title": "Keep the ledger in Postgres",
           "content": "One store for the ledger.", "rationale": "Transactions",
           "workspace_id": WORKSPACE, "project_id": PROJECT})
}

#[tokio::test]
async fn create_decision_sends_the_callers_is_personal() {
    for is_personal in [true, false] {
        let (_, body) = memory_write(
            with_is_personal(decision(), Some(is_personal)),
            "/api/v1/memory/decisions",
            Api::default(),
        )
        .await;
        assert_eq!(body["is_personal"], json!(is_personal), "{body}");
    }
}

#[tokio::test]
async fn create_decision_in_personal_mode_is_personal_unless_the_caller_says_otherwise() {
    // The account mode's default stands in for a caller who said nothing, as
    // it does for a doc, a todo, a task and an event.
    let (_, body) = memory_write(decision(), "/api/v1/memory/decisions", Api::default()).await;
    assert_eq!(body["is_personal"], json!(true), "{body}");
}

#[tokio::test]
async fn create_decision_keeps_is_personal_on_the_events_route() {
    // An API without the typed route stores the decision as an event: the
    // same visibility goes there.
    for is_personal in [true, false] {
        let (text, body) = memory_write(
            with_is_personal(decision(), Some(is_personal)),
            "/api/v1/memory/events",
            Api {
                missing: Some("/memory/decisions"),
                ..Api::default()
            },
        )
        .await;
        assert!(text.contains("[PARTIAL]"), "{text}");
        assert_eq!(body["is_personal"], json!(is_personal), "{body}");
    }
}

#[tokio::test]
async fn create_decision_says_the_visibility_the_api_stored() {
    let stored = |is_personal: Value| Api {
        stored: json!({"is_personal": is_personal}),
        ..Api::default()
    };
    // What the API stored, not what was asked for.
    let (text, _) = memory_write(
        with_is_personal(decision(), Some(true)),
        "/api/v1/memory/decisions",
        stored(json!(false)),
    )
    .await;
    assert!(
        text.contains("Visibility: team (everyone in the workspace can see it)."),
        "{text}"
    );
    let (text, _) = memory_write(
        with_is_personal(decision(), Some(false)),
        "/api/v1/memory/decisions",
        stored(json!(true)),
    )
    .await;
    assert!(
        text.contains("Visibility: personal (only you can see it)."),
        "{text}"
    );
    // The same when the answer carries it on the decision inside.
    let (text, _) = memory_write(
        with_is_personal(decision(), Some(false)),
        "/api/v1/memory/decisions",
        Api {
            stored: json!({"decision": {"is_personal": true}}),
            ..Api::default()
        },
    )
    .await;
    assert!(
        text.contains("Visibility: personal (only you can see it)."),
        "{text}"
    );
    // And on the events route of an API without the typed one.
    let (text, _) = memory_write(
        with_is_personal(decision(), Some(true)),
        "/api/v1/memory/events",
        Api {
            stored: json!({"is_personal": true}),
            missing: Some("/memory/decisions"),
        },
    )
    .await;
    assert!(
        text.contains("Visibility: personal (only you can see it)."),
        "{text}"
    );
    // An API that does not say: nothing is claimed.
    let (text, _) = memory_write(
        with_is_personal(decision(), Some(true)),
        "/api/v1/memory/decisions",
        Api::default(),
    )
    .await;
    assert!(!text.contains("Visibility:"), "{text}");
    let (text, _) = memory_write(
        with_is_personal(decision(), Some(true)),
        "/api/v1/memory/decisions",
        stored(Value::Null),
    )
    .await;
    assert!(!text.contains("Visibility:"), "{text}");
}

/// Each create of the memory tool that takes `is_personal`, with the route it
/// writes to.
fn memory_creates() -> Vec<(Value, &'static str)> {
    vec![
        (
            json!({"action": "create_event", "event_type": "note", "title": "Note",
                   "content": "Body"}),
            "/api/v1/memory/events",
        ),
        (
            json!({"action": "create_task", "title": "Task", "content": "Body"}),
            "/api/v1/tasks",
        ),
        (
            json!({"action": "create_todo", "title": "Todo"}),
            "/api/v1/todos",
        ),
        (
            json!({"action": "create_diagram", "title": "Diagram", "diagram_type": "flowchart",
                   "content": "flowchart TD; A-->B"}),
            "/api/v1/diagrams",
        ),
        (
            json!({"action": "create_doc", "title": "Doc", "content": "Body"}),
            "/api/v1/docs",
        ),
        (
            json!({"action": "create_roadmap", "title": "Roadmap"}),
            "/api/v1/docs/roadmap",
        ),
    ]
}

#[tokio::test]
async fn every_memory_create_sends_the_callers_is_personal() {
    for (call, route) in memory_creates() {
        for is_personal in [true, false] {
            let mut call = with_is_personal(call.clone(), Some(is_personal));
            call["workspace_id"] = json!(WORKSPACE);
            call["project_id"] = json!(PROJECT);
            let (_, body) = memory_write(call.clone(), route, Api::default()).await;
            assert_eq!(body["is_personal"], json!(is_personal), "{call}: {body}");
        }
    }
}

fn node() -> Value {
    json!({"action": "create_node", "node_type": "fact", "title": "The ledger is in Postgres",
           "content": "One store.", "workspace_id": WORKSPACE, "project_id": PROJECT})
}

#[tokio::test]
async fn create_node_sends_the_callers_is_personal() {
    // A knowledge node's visibility is `is_personal` in its `context`.
    for is_personal in [true, false] {
        let (_, body) = memory_write(
            with_is_personal(node(), Some(is_personal)),
            "/api/v1/memory/nodes",
            Api::default(),
        )
        .await;
        assert_eq!(body["context"]["is_personal"], json!(is_personal), "{body}");
    }
    // Personal mode's default, as for every other create of this tool.
    let (_, body) = memory_write(node(), "/api/v1/memory/nodes", Api::default()).await;
    assert_eq!(body["context"]["is_personal"], json!(true), "{body}");
    // `create`, the older name of create_node, sends it too.
    let mut legacy = with_is_personal(node(), Some(false));
    legacy["action"] = json!("create");
    let (_, body) = memory_write(legacy, "/api/v1/memory/nodes", Api::default()).await;
    assert_eq!(body["context"]["is_personal"], json!(false), "{body}");
}

#[tokio::test]
async fn memory_create_node_sends_is_personal_only_when_given() {
    let call = |is_personal: Option<bool>| {
        let mut call = with_is_personal(node(), is_personal);
        call.as_object_mut().expect("object").remove("action");
        call
    };
    let posted = |call: Value| async move {
        let (client, session, listener) = personal_mode_session().await;
        let tool = CreateMemoryNodeTool::new(client, session);
        let server = serve(listener, Api::default());
        tool.execute(call).await.expect("the call succeeds");
        one_write(&server.await.expect("server"), "/api/v1/memory/nodes")
    };
    for is_personal in [true, false] {
        let body = posted(call(Some(is_personal))).await;
        assert_eq!(body["context"]["is_personal"], json!(is_personal), "{body}");
    }
    let body = posted(call(None)).await;
    assert!(body.get("context").is_none(), "{body}");
}

#[tokio::test]
async fn import_batch_states_is_personal_on_each_event_that_has_none() {
    let call = |is_personal: Option<bool>| {
        with_is_personal(
            json!({"action": "import_batch", "workspace_id": WORKSPACE, "project_id": PROJECT,
            "events": [
                {"event_type": "note", "title": "One", "content": "Body"},
                {"event_type": "note", "title": "Two", "content": "Body",
                 "is_personal": false}
            ]}),
            is_personal,
        )
    };
    let (_, body) = memory_write(
        call(Some(true)),
        "/api/v1/memory/events/ingest",
        Api::default(),
    )
    .await;
    assert_eq!(body["events"][0]["is_personal"], json!(true), "{body}");
    // An event that states its own keeps it.
    assert_eq!(body["events"][1]["is_personal"], json!(false), "{body}");
    assert!(body.get("is_personal").is_none(), "{body}");

    let (_, body) = memory_write(
        call(Some(false)),
        "/api/v1/memory/events/ingest",
        Api::default(),
    )
    .await;
    assert_eq!(body["events"][0]["is_personal"], json!(false), "{body}");

    // Personal mode's default, as for create_event.
    let (_, body) = memory_write(call(None), "/api/v1/memory/events/ingest", Api::default()).await;
    assert_eq!(body["events"][0]["is_personal"], json!(true), "{body}");
    assert_eq!(body["events"][1]["is_personal"], json!(false), "{body}");
}

fn entity() -> Value {
    json!({"action": "entity_upsert", "kind": "feature", "canonical_name": "Ledger export",
           "workspace_id": WORKSPACE, "project_id": PROJECT})
}

/// Runs one graph call against the mock API in a personal-mode session;
/// returns the body of the one write whose request line contains `route`.
async fn graph_write(call: Value, route: &str) -> Value {
    let (client, session, listener) = personal_mode_session().await;
    let tool = GraphTool::with_session(client, session);
    let server = serve(listener, Api::default());
    tool.execute(call).await.expect("the call succeeds");
    one_write(&server.await.expect("server"), route)
}

#[tokio::test]
async fn entity_upsert_sends_the_callers_is_personal() {
    for is_personal in [true, false] {
        let body = graph_write(
            with_is_personal(entity(), Some(is_personal)),
            "/api/v1/graph/entities",
        )
        .await;
        assert_eq!(body["is_personal"], json!(is_personal), "{body}");
    }
}

#[tokio::test]
async fn entity_upsert_in_personal_mode_is_personal_when_the_caller_says_nothing() {
    let body = graph_write(entity(), "/api/v1/graph/entities").await;
    assert_eq!(body["is_personal"], json!(true), "{body}");
}

// The session's mode is the default for every write, a stated value always
// wins, and no write becomes readable by more people than it is on main
// (ticket c77f955c). The tools below send exactly what main sends; only the
// captures change, further down.

/// The session a write is made from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Personal,
    Team,
    /// Team context disabled by an account mismatch.
    Degraded,
}

const MODES: [Mode; 3] = [Mode::Personal, Mode::Team, Mode::Degraded];

/// The tool a write goes through.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Through {
    Memory,
    Plan,
    Entity,
    Graph,
}

struct Write {
    name: &'static str,
    through: Through,
    call: Value,
    /// Part of the request line of the write.
    route: &'static str,
    /// Where the request body carries the visibility (a JSON pointer).
    at: &'static str,
}

fn scoped(mut call: Value) -> Value {
    call["workspace_id"] = json!(WORKSPACE);
    call["project_id"] = json!(PROJECT);
    call
}

fn entity_create(kind: &str, body: Value) -> Value {
    scoped(json!({"kind": kind, "action": "create", "body": body}))
}

/// Every write that takes the session mode's default.
fn every_write() -> Vec<Write> {
    let memory = |name, call: Value, route| Write {
        name,
        through: Through::Memory,
        call: scoped(call),
        route,
        at: "/is_personal",
    };
    let record = |name, kind: &str, body: Value, route| Write {
        name,
        through: Through::Entity,
        call: entity_create(kind, body),
        route,
        at: "/is_personal",
    };
    vec![
        memory(
            "memory create_event (note)",
            json!({"action": "create_event", "event_type": "note", "title": "Note",
                   "content": "Body"}),
            "POST /api/v1/memory/events ",
        ),
        memory(
            "memory create_event (decision)",
            json!({"action": "create_event", "event_type": "decision", "title": "Decision",
                   "content": "Body"}),
            "POST /api/v1/memory/events ",
        ),
        memory(
            "memory create_decision",
            decision(),
            "POST /api/v1/memory/decisions ",
        ),
        memory(
            "memory create_task",
            json!({"action": "create_task", "title": "Task", "content": "Body"}),
            "POST /api/v1/tasks ",
        ),
        memory(
            "memory create_todo",
            json!({"action": "create_todo", "title": "Todo"}),
            "POST /api/v1/todos ",
        ),
        memory(
            "memory create_diagram",
            json!({"action": "create_diagram", "title": "Diagram", "diagram_type": "flowchart",
                   "content": "flowchart TD; A-->B"}),
            "POST /api/v1/diagrams ",
        ),
        memory(
            "memory create_doc",
            json!({"action": "create_doc", "title": "Doc", "content": "Body"}),
            "POST /api/v1/docs ",
        ),
        memory(
            "memory create_roadmap",
            json!({"action": "create_roadmap", "title": "Roadmap"}),
            "POST /api/v1/docs/roadmap ",
        ),
        Write {
            name: "memory create_node",
            through: Through::Memory,
            call: node(),
            route: "POST /api/v1/memory/nodes ",
            at: "/context/is_personal",
        },
        Write {
            name: "capture_plan",
            through: Through::Plan,
            call: scoped(
                json!({"title": "Move the ledger", "description": "Move the ledger to \
                Postgres in one release, with a rollback path.",
                "steps": [{"id": "plan-step-1", "title": "Write the migration", "order": 1,
                           "description": "Add the ledger tables in a new migration and verify \
                            it applies to an empty database."}],
                "create_tasks": false}),
            ),
            route: "POST /api/v1/plans ",
            at: "/is_personal",
        },
        record(
            "entity create handoff",
            "handoff",
            json!({"title": "Hand over", "summary": "Where it stands", "scope": "ledger",
                   "next_steps": ["Run the migration"]}),
            "POST /api/v1/handoffs ",
        ),
        record(
            "entity create ticket",
            "ticket",
            json!({"title": "Fix the hook", "kind": "bug"}),
            "POST /api/v1/tickets ",
        ),
        record(
            "entity create goal",
            "goal",
            json!({"objective": "Ship the ledger", "period": "2026-Q4"}),
            "POST /api/v1/goals ",
        ),
        record(
            "entity create backlog_view",
            "backlog_view",
            json!({"name": "Now", "bucket": "now"}),
            "POST /api/v1/backlog-views ",
        ),
        record(
            "entity create risk",
            "risk",
            json!({"title": "Vendor lock-in", "likelihood": "possible", "impact": "major"}),
            "POST /api/v1/risks ",
        ),
        Write {
            name: "graph entity_upsert",
            through: Through::Graph,
            call: entity(),
            route: "POST /api/v1/graph/entities ",
            at: "/is_personal",
        },
    ]
}

/// What main (16ac18df) sends for a write that states no visibility, cell by
/// cell: the session mode's default, personal while team context is degraded.
/// `graph(entity_upsert)` alone leaves an unstated team write to the API.
fn main_sends_when_unstated(through: Through, mode: Mode) -> Option<bool> {
    match (through, mode) {
        (_, Mode::Personal | Mode::Degraded) => Some(true),
        (Through::Graph, Mode::Team) => None,
        (_, Mode::Team) => Some(false),
    }
}

async fn session_in(
    mode: Mode,
) -> (
    ContextStreamClient,
    Arc<SessionManager>,
    tokio::net::TcpListener,
) {
    let (client, session, listener) = personal_mode_session().await;
    if mode != Mode::Personal {
        session
            .set_account_execution_state(
                mcp_types::AccountModePreference::Team,
                ExecutionMode::Team,
                None,
                false,
            )
            .await;
    }
    if mode == Mode::Degraded {
        session.degrade_team_context("account mismatch").await;
    }
    (client, session, listener)
}

/// The visibility one write carried, from a session in `mode`.
async fn visibility_sent(
    through: Through,
    call: Value,
    route: &'static str,
    at: &'static str,
    mode: Mode,
) -> Option<Value> {
    let (client, session, listener) = session_in(mode).await;
    let server = serve(listener, Api::default());
    let result = match through {
        Through::Memory => {
            MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                .execute(call.clone())
                .await
        }
        Through::Plan => {
            crate::domains::session::CapturePlanTool::new(client, session)
                .execute(call.clone())
                .await
        }
        Through::Entity => {
            crate::domains::entity::EntityTool::new(client, session)
                .execute(call.clone())
                .await
        }
        Through::Graph => {
            GraphTool::with_session(client, session)
                .execute(call.clone())
                .await
        }
    };
    result.unwrap_or_else(|error| panic!("{call}: {error}"));
    let body = one_write(&server.await.expect("server"), route);
    body.pointer(at).filter(|value| !value.is_null()).cloned()
}

#[tokio::test]
async fn every_write_that_takes_the_mode_default_sends_what_main_sends() {
    let mut cases = Vec::new();
    for write in every_write() {
        for mode in MODES {
            for stated in [None, Some(true), Some(false)] {
                let call = match (write.through, stated) {
                    (Through::Entity, Some(stated)) => {
                        let mut call = write.call.clone();
                        call["body"]["is_personal"] = json!(stated);
                        call
                    }
                    _ => with_is_personal(write.call.clone(), stated),
                };
                let (name, through, route, at) = (write.name, write.through, write.route, write.at);
                cases.push(async move {
                    let sent = visibility_sent(through, call, route, at, mode).await;
                    (name, through, mode, stated, sent)
                });
            }
        }
    }
    let mut changed = Vec::new();
    for (name, through, mode, stated, sent) in futures::future::join_all(cases).await {
        let on_main = stated
            .or(main_sends_when_unstated(through, mode))
            .map(Value::Bool);
        if sent != on_main {
            changed.push(format!(
                "{name}, {mode:?} mode, stated {stated:?}: sent {sent:?}, main sends {on_main:?}"
            ));
        }
    }
    assert!(changed.is_empty(), "\n{}", changed.join("\n"));
}

#[tokio::test]
async fn import_batch_sends_what_main_sends_on_each_event() {
    let batch = |stated: Option<bool>| {
        with_is_personal(
            json!({"action": "import_batch", "workspace_id": WORKSPACE, "project_id": PROJECT,
            "events": [
                {"event_type": "note", "title": "One", "content": "Body"},
                {"event_type": "note", "title": "Two", "content": "Body",
                 "is_personal": false}
            ]}),
            stated,
        )
    };
    for mode in MODES {
        for stated in [None, Some(true), Some(false)] {
            let (client, session, listener) = session_in(mode).await;
            let server = serve(listener, Api::default());
            MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                .execute(batch(stated))
                .await
                .expect("the import succeeds");
            let body = one_write(
                &server.await.expect("server"),
                "/api/v1/memory/events/ingest",
            );
            let on_main = stated.or(main_sends_when_unstated(Through::Memory, mode));
            assert_eq!(
                body["events"][0].get("is_personal").cloned(),
                on_main.map(Value::Bool),
                "{mode:?}, stated {stated:?}: {body}"
            );
            // An event that states its own keeps it.
            assert_eq!(body["events"][1]["is_personal"], json!(false), "{body}");
        }
    }
}

// The captures. They state a visibility only when the caller does, except
// that a session known to be personal keeps an unstated capture personal, as
// the tools above do. Known: the person chose personal mode, or a loaded
// account context says so. A session that is personal only because no account
// context could be loaded still sends nothing, so a failed load cannot hide a
// team's decisions and lessons.

/// The session a capture is made from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CaptureSession {
    /// Personal by the person's choice, kept in the session.
    ChosenPersonal,
    /// Personal by the startup setting; the session resolved nothing yet.
    StartupPersonal,
    /// Personal because the person's selected context is personal, on an
    /// account that has a team.
    ContextPersonal,
    /// An account with no team, nothing chosen: personal, with nobody to
    /// keep anything from.
    SoloAuto,
    /// Team mode asked for on an account with no team membership.
    TeamRequestedNoMembership,
    /// Personal only because no account context was loaded.
    FallbackPersonal,
    Team,
    /// Team context disabled by an account mismatch.
    Degraded,
}

const CAPTURE_SESSIONS: [CaptureSession; 8] = [
    CaptureSession::ChosenPersonal,
    CaptureSession::StartupPersonal,
    CaptureSession::ContextPersonal,
    CaptureSession::SoloAuto,
    CaptureSession::TeamRequestedNoMembership,
    CaptureSession::FallbackPersonal,
    CaptureSession::Team,
    CaptureSession::Degraded,
];

/// What an unstated capture carries.
fn capture_sends_when_unstated(session: CaptureSession) -> Option<bool> {
    match session {
        CaptureSession::ChosenPersonal
        | CaptureSession::StartupPersonal
        | CaptureSession::ContextPersonal
        | CaptureSession::Degraded => Some(true),
        // A solo account's decisions and lessons stay unstated, so the team
        // it later invites can read them.
        CaptureSession::SoloAuto
        | CaptureSession::TeamRequestedNoMembership
        | CaptureSession::FallbackPersonal
        | CaptureSession::Team => None,
    }
}

fn team_context() -> mcp_types::AccountContextSnapshot {
    mcp_types::AccountContextSnapshot {
        account_type: "dual".to_string(),
        has_team_membership: true,
        selected_context: "team".to_string(),
        team_capabilities: vec!["shared_tasks".to_string()],
        ..Default::default()
    }
}

async fn capture_session(
    kind: CaptureSession,
) -> (
    ContextStreamClient,
    Arc<SessionManager>,
    tokio::net::TcpListener,
) {
    use mcp_types::AccountModePreference as Preference;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    config.api_key = Some("test-key".to_string());
    config.default_project_id = None;
    config.account_mode_preference = if kind == CaptureSession::StartupPersonal {
        Preference::Personal
    } else {
        Preference::Auto
    };
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    session
        .initialize(Some(WORKSPACE.parse().unwrap()), None, None, None)
        .await;
    match kind {
        CaptureSession::StartupPersonal | CaptureSession::FallbackPersonal => {}
        CaptureSession::ChosenPersonal => {
            session
                .set_account_execution_state(
                    Preference::Personal,
                    ExecutionMode::Personal,
                    None,
                    false,
                )
                .await;
        }
        CaptureSession::ContextPersonal => {
            let chose_personal = mcp_types::AccountContextSnapshot {
                selected_context: "personal".to_string(),
                ..team_context()
            };
            assert!(chose_personal.team_features_available());
            session
                .set_account_execution_state(
                    Preference::Auto,
                    ExecutionMode::Personal,
                    Some(chose_personal),
                    false,
                )
                .await;
        }
        CaptureSession::SoloAuto | CaptureSession::TeamRequestedNoMembership => {
            let solo = mcp_types::AccountContextSnapshot {
                account_type: "individual".to_string(),
                selected_context: "personal".to_string(),
                ..Default::default()
            };
            assert!(!solo.team_features_available());
            let preference = if kind == CaptureSession::SoloAuto {
                Preference::Auto
            } else {
                Preference::Team
            };
            session
                .set_account_execution_state(preference, ExecutionMode::Personal, Some(solo), false)
                .await;
        }
        CaptureSession::Team | CaptureSession::Degraded => {
            session
                .set_account_execution_state(
                    Preference::Auto,
                    ExecutionMode::Team,
                    Some(team_context()),
                    false,
                )
                .await;
            if kind == CaptureSession::Degraded {
                session.degrade_team_context("account mismatch").await;
            }
        }
    }
    let expected_mode = if kind == CaptureSession::Team {
        ExecutionMode::Team
    } else {
        ExecutionMode::Personal
    };
    assert_eq!(session.active_execution_mode().await, expected_mode);
    (client, session, listener)
}

/// The tool a capture goes through.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Capture {
    /// The `session` tool.
    Session,
    /// The standalone `session_capture` tool.
    NoteTool,
    /// The standalone `session_capture_lesson` tool.
    LessonTool,
}

struct CaptureCase {
    name: &'static str,
    through: Capture,
    call: Value,
    route: &'static str,
    /// A route the API answers 404 on, so the tool takes its other one.
    missing: Option<&'static str>,
    /// Whether an unstated capture takes a known personal session's default.
    takes_the_default: bool,
}

fn lesson(action: Option<&str>) -> Value {
    let mut call = scoped(json!({"title": "Quote paths with spaces",
        "trigger": "A path with a space broke the command",
        "impact": "The build failed", "prevention": "Quote every path"}));
    if let Some(action) = action {
        call["action"] = json!(action);
    }
    call
}

fn every_capture() -> Vec<CaptureCase> {
    let note = json!({"event_type": "note", "title": "Note", "content": "Body"});
    let typed_decision = scoped(json!({"action": "capture", "event_type": "decision",
        "title": "Use Postgres", "content": "Postgres for the store.",
        "rationale": "It is what the team runs."}));
    let mut session_note = scoped(note.clone());
    session_note["action"] = json!("capture");
    let mut retro = scoped(note.clone());
    retro["action"] = json!("retro_capture");
    vec![
        CaptureCase {
            name: "session capture (note)",
            through: Capture::Session,
            call: session_note,
            route: "POST /api/v1/memory/events ",
            missing: None,
            takes_the_default: true,
        },
        CaptureCase {
            name: "session capture (typed decision)",
            through: Capture::Session,
            call: typed_decision.clone(),
            route: "POST /api/v1/memory/decisions ",
            missing: None,
            takes_the_default: true,
        },
        CaptureCase {
            name: "session capture (typed decision, events route)",
            through: Capture::Session,
            call: typed_decision,
            route: "POST /api/v1/memory/events ",
            missing: Some("/memory/decisions"),
            takes_the_default: true,
        },
        CaptureCase {
            name: "session retro_capture",
            through: Capture::Session,
            call: retro,
            route: "POST /api/v1/memory/events ",
            missing: None,
            takes_the_default: true,
        },
        CaptureCase {
            name: "session_capture tool",
            through: Capture::NoteTool,
            call: scoped(note),
            route: "POST /api/v1/memory/events ",
            missing: None,
            takes_the_default: true,
        },
        CaptureCase {
            name: "session capture_lesson",
            through: Capture::Session,
            call: lesson(Some("capture_lesson")),
            route: "POST /api/v1/lessons ",
            missing: None,
            takes_the_default: true,
        },
        CaptureCase {
            name: "session capture_lesson (events route)",
            through: Capture::Session,
            call: lesson(Some("capture_lesson")),
            route: "POST /api/v1/memory/events ",
            missing: Some("/api/v1/lessons"),
            takes_the_default: true,
        },
        // Unchanged: the standalone lesson tool states only what it is given.
        CaptureCase {
            name: "session_capture_lesson tool",
            through: Capture::LessonTool,
            call: lesson(None),
            route: "POST /api/v1/lessons ",
            missing: None,
            takes_the_default: false,
        },
    ]
}

/// The visibility one capture carried.
async fn capture_sent(
    case: &CaptureCase,
    kind: CaptureSession,
    stated: Option<bool>,
) -> Option<Value> {
    let (client, session, listener) = capture_session(kind).await;
    let server = serve(
        listener,
        Api {
            missing: case.missing,
            ..Api::default()
        },
    );
    let mut call = with_is_personal(case.call.clone(), stated);
    // Each lesson is a new one: the tool drops a repeat within two minutes.
    if call.get("trigger").is_some() {
        call["title"] = json!(format!(
            "{} ({}, {kind:?}, {stated:?})",
            "Quote paths", case.name
        ));
    }
    let result = match case.through {
        Capture::Session => {
            crate::domains::session::SessionTool::new(
                client,
                session,
                mcp_types::atlas_layer::noop_layer(),
            )
            .execute(call.clone())
            .await
        }
        Capture::NoteTool => {
            crate::domains::session::SessionCaptureTool::new(client, session)
                .execute(call.clone())
                .await
        }
        Capture::LessonTool => {
            crate::domains::session::SessionCaptureLessonTool::new(client, session)
                .execute(call.clone())
                .await
        }
    };
    result.unwrap_or_else(|error| panic!("{call}: {error}"));
    let body = one_write(&server.await.expect("server"), case.route);
    body.get("is_personal")
        .filter(|value| !value.is_null())
        .cloned()
}

#[tokio::test]
async fn an_unstated_capture_is_personal_only_in_a_session_known_to_be_personal() {
    let captures = every_capture();
    let mut cases = Vec::new();
    for case in &captures {
        for kind in CAPTURE_SESSIONS {
            for stated in [None, Some(true), Some(false)] {
                cases.push(
                    async move { (case, kind, stated, capture_sent(case, kind, stated).await) },
                );
            }
        }
    }
    let mut wrong = Vec::new();
    for (case, kind, stated, sent) in futures::future::join_all(cases).await {
        let default = case
            .takes_the_default
            .then(|| capture_sends_when_unstated(kind))
            .flatten();
        let expected = stated.or(default).map(Value::Bool);
        if sent != expected {
            wrong.push(format!(
                "{}, {kind:?}, stated {stated:?}: sent {sent:?}, expected {expected:?}",
                case.name
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}
