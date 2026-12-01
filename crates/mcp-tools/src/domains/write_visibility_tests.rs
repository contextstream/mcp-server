//! Every write action that takes `is_personal` must put the caller's value in
//! the request it sends. A dropped value leaves the API to its own rule for an
//! item whose visibility nobody stated, so an item meant to stay personal could
//! be saved for the whole team.

use crate::domains::graph::GraphTool;
use crate::domains::memory::{CreateMemoryNodeTool, MemoryTool};
use crate::domains::session::{SessionCaptureTool, SessionTool};
use crate::registry::ToolHandler;
use crate::testing::TestFixtures;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::tool::{ContentItem, ToolResult};
use mcp_types::ExecutionMode;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "44444444-4444-4444-8444-444444444444";
const CREATED: &str = "33333333-3333-4333-8333-333333333333";

/// What the mock API answers a write with, beside the created item's id.
#[derive(Clone, Default)]
struct Api {
    /// Fields added to the created item, as the API would return them.
    stored: Value,
    /// A route answered with 404, as an older API without it would.
    missing: Option<&'static str>,
}

/// Answers every request with a created item until the client goes quiet;
/// returns each request's line and JSON body.
fn serve(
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
async fn personal_mode_session() -> (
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

fn text_of(result: &ToolResult) -> String {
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

fn one_write(requests: &[(String, Value)], route: &str) -> Value {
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

fn capture() -> Value {
    json!({"action": "capture", "event_type": "note", "title": "Note", "content": "Body",
           "workspace_id": WORKSPACE, "project_id": PROJECT})
}

/// A capture with the structured fields that route it to the typed decision
/// create.
fn captured_decision() -> Value {
    json!({"action": "capture", "event_type": "decision",
           "title": "Keep the ledger in Postgres", "content": "One store for the ledger.",
           "rationale": "Transactions", "workspace_id": WORKSPACE, "project_id": PROJECT})
}

/// Runs one session call against the mock API in a personal-mode session;
/// returns the body of the one write whose request line contains `route`.
async fn session_write(call: Value, route: &str) -> Value {
    let (client, session, listener) = personal_mode_session().await;
    let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let server = serve(listener, Api::default());
    tool.execute(call).await.expect("the call succeeds");
    one_write(&server.await.expect("server"), route)
}

#[tokio::test]
async fn session_capture_sends_the_callers_is_personal() {
    for (call, route) in [
        (capture(), "/api/v1/memory/events"),
        (captured_decision(), "/api/v1/memory/decisions"),
    ] {
        for is_personal in [true, false] {
            let body =
                session_write(with_is_personal(call.clone(), Some(is_personal)), route).await;
            assert_eq!(body["is_personal"], json!(is_personal), "{route}: {body}");
        }
    }
}

#[tokio::test]
async fn session_capture_in_personal_mode_is_personal_when_the_caller_says_nothing() {
    // The same event through memory(action="create_event") is personal: the
    // two tools must store it with one visibility.
    let mut event = capture();
    event["action"] = json!("create_event");
    let (_, from_memory) = memory_write(event, "/api/v1/memory/events", Api::default()).await;
    assert_eq!(from_memory["is_personal"], json!(true), "{from_memory}");

    for (call, route) in [
        (capture(), "/api/v1/memory/events"),
        (captured_decision(), "/api/v1/memory/decisions"),
    ] {
        let body = session_write(call, route).await;
        assert_eq!(body["is_personal"], json!(true), "{route}: {body}");
    }
}

fn lesson(run: &str) -> Value {
    // Each call is a new lesson: the tool drops a repeat within two minutes.
    json!({"action": "capture_lesson",
           "title": format!("Quote paths with spaces (visibility {run})"),
           "trigger": "A path with a space broke the command", "impact": "The build failed",
           "prevention": "Quote every path", "workspace_id": WORKSPACE, "project_id": PROJECT})
}

fn retro_capture() -> Value {
    json!({"action": "retro_capture", "event_type": "note", "title": "Ledger note",
           "content": "The ledger moved to Postgres.", "workspace_id": WORKSPACE,
           "project_id": PROJECT})
}

fn standalone_capture() -> Value {
    json!({"event_type": "note", "title": "Note", "content": "Body",
           "workspace_id": WORKSPACE, "project_id": PROJECT})
}

/// Runs one session call against a mock API that answers as `api` says.
async fn session_write_with(call: Value, route: &str, api: Api) -> Value {
    let (client, session, listener) = personal_mode_session().await;
    let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let server = serve(listener, api);
    tool.execute(call).await.expect("the call succeeds");
    one_write(&server.await.expect("server"), route)
}

/// Runs one call of the session_capture tool against the mock API in a
/// personal-mode session; returns the body of the one write to `route`.
async fn standalone_write(call: Value, route: &str) -> Value {
    let (client, session, listener) = personal_mode_session().await;
    let tool = SessionCaptureTool::new(client, session);
    let server = serve(listener, Api::default());
    tool.execute(call).await.expect("the call succeeds");
    one_write(&server.await.expect("server"), route)
}

#[tokio::test]
async fn capture_lesson_in_personal_mode_is_personal_unless_the_caller_says_otherwise() {
    let body = session_write(lesson("typed default"), "/api/v1/lessons").await;
    assert_eq!(body["is_personal"], json!(true), "{body}");
    for is_personal in [true, false] {
        let call = with_is_personal(lesson(&format!("typed {is_personal}")), Some(is_personal));
        let body = session_write(call, "/api/v1/lessons").await;
        assert_eq!(body["is_personal"], json!(is_personal), "{body}");
    }
    // An API without /lessons stores the lesson as an event: the same
    // visibility goes there.
    let missing = Api {
        missing: Some("/api/v1/lessons"),
        ..Api::default()
    };
    let body = session_write_with(lesson("event default"), "/api/v1/memory/events", missing).await;
    assert_eq!(body["is_personal"], json!(true), "{body}");
}

#[tokio::test]
async fn retro_capture_in_personal_mode_is_personal_unless_the_caller_says_otherwise() {
    let body = session_write(retro_capture(), "/api/v1/memory/events").await;
    assert_eq!(body["is_personal"], json!(true), "{body}");
    for is_personal in [true, false] {
        let call = with_is_personal(retro_capture(), Some(is_personal));
        let body = session_write(call, "/api/v1/memory/events").await;
        assert_eq!(body["is_personal"], json!(is_personal), "{body}");
    }
}

#[tokio::test]
async fn session_capture_tool_in_personal_mode_is_personal_unless_the_caller_says_otherwise() {
    let route = "/api/v1/memory/events";
    let body = standalone_write(standalone_capture(), route).await;
    assert_eq!(body["is_personal"], json!(true), "{body}");
    for is_personal in [true, false] {
        let call = with_is_personal(standalone_capture(), Some(is_personal));
        let body = standalone_write(call, route).await;
        assert_eq!(body["is_personal"], json!(is_personal), "{body}");
    }
}
