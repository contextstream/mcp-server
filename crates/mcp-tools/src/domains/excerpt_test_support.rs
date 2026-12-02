//! What the tests of excerpts share: API responses in the shapes recorded
//! from the API on 2026-12-02 (every id, name, date and text replaced), a
//! mock API that serves them, and a way to run the call an answer names.

use crate::domains::memory::MemoryTool;
use crate::domains::session::SessionTool;
use crate::registry::ToolHandler;
use crate::testing::TestFixtures;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::tool::ContentItem;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) const WORKSPACE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
pub(crate) const PROJECT: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
pub(crate) const NODE: &str = "11111111-1111-4111-8111-111111111111";
pub(crate) const EVENT: &str = "22222222-2222-4222-8222-222222222222";
pub(crate) const DOC: &str = "33333333-3333-4333-8333-333333333333";

/// 91 characters, as the recorded decision's title was.
pub(crate) const TITLE: &str =
    "Linear history is required for every pull request merge into a protected branch of the repo";

/// `count` sentences of 40 characters each, with `between` between them.
pub(crate) fn sentences_with(count: usize, between: &str) -> String {
    (0..count)
        .map(|n| format!("Sentence number {n:05} has forty letters."))
        .collect::<Vec<_>>()
        .join(between)
}

/// `count` sentences of 40 characters each, a space between them.
pub(crate) fn sentences(count: usize) -> String {
    sentences_with(count, " ")
}

/// A text of 400 characters, as the recorded decision's was.
pub(crate) fn recorded_length_text() -> String {
    format!("{} This one ends the short record.", sentences(9))
}

/// One row of `GET /memory/decisions` (the `decisions.v1` envelope's items,
/// and the rows a recall lists under its decisions).
pub(crate) fn decision_row(details: &str) -> Value {
    json!({
        "id": NODE, "summary": TITLE, "details": details, "category": null,
        "project_id": PROJECT, "valid_from": "2026-01-01T00:00:00.000000Z",
        "valid_until": null, "evidence_count": 1, "confidence": 0.8,
        "created_at": "2026-01-01T00:00:00.000000Z",
        "updated_at": "2026-01-01T00:00:01.000000Z",
        "status": "active", "freshness": "fresh", "source": "node",
        "source_event_ids": [EVENT], "structured": {"scope": "project"},
        "rank_score": 0.05555555555555555
    })
}

/// The `decisions.v1` envelope of `GET /memory/decisions?format=envelope`.
pub(crate) fn decisions_envelope(items: Vec<Value>) -> Value {
    json!({
        "items": items, "total": items.len(), "sort": "relevance",
        "scope": {"workspace_id": WORKSPACE, "project_id": PROJECT, "status": "active",
                  "source": "all", "since": null, "from": null, "to": null},
        "degraded": [], "schema_version": "decisions.v1"
    })
}

/// `GET /memory/nodes/{id}` of a decision node.
pub(crate) fn node_detail(details: &str) -> Value {
    json!({"success": true, "data": {
        "id": NODE, "workspace_id": WORKSPACE, "project_id": PROJECT,
        "node_type": "decision", "category": null, "summary": TITLE, "details": details,
        "confidence": 0.8, "valid_from": "2026-01-01T00:00:00.000000Z", "valid_until": null,
        "superseded_by": null, "source_event_ids": [EVENT], "source_content_ids": [],
        "context": {"scope": "project", "decision": {"scope": "project"},
                    "promoted_at": "2026-01-01T00:00:01.000000+00:00",
                    "promotion_source": "sync", "promoted_from_event": EVENT},
        "tags": [], "verified_by": [], "indexing_status": "indexed",
        "created_at": "2026-01-01T00:00:00.000000Z",
        "updated_at": "2026-01-01T00:00:01.000000Z", "deleted_at": null
    }, "error": null})
}

/// An event row of a recall's `results`.
pub(crate) fn recall_event_row(preview: &str) -> Value {
    json!({
        "content_preview": preview, "event_id": EVENT, "event_type": "decision",
        "highlights": [], "id": EVENT, "kind": "event",
        "metadata": {"content_preview": preview, "distillation_score": 0.75,
                     "event_id": EVENT, "event_type": "decision",
                     "occurred_at": "2026-01-01T00:00:00.000000+00:00",
                     "participants": [], "source_type": "mcp", "status": "indexed",
                     "tags": [], "title": TITLE},
        "result_type": "Event", "score": 0.92, "title": TITLE
    })
}

/// A knowledge node row of a recall's `results`.
pub(crate) fn recall_node_row(details: &str) -> Value {
    json!({
        "highlights": [], "id": NODE, "kind": "knowledgenode",
        "metadata": {"confidence": 0.8, "details": details, "node_id": NODE,
                     "node_type": "decision", "summary": TITLE, "tags": []},
        "node_id": NODE, "node_type": "decision", "result_type": "KnowledgeNode",
        "score": 0.89, "title": TITLE
    })
}

/// A row of a recall's decisions.
pub(crate) fn recall_decision_row(details: &str) -> Value {
    json!({
        "confidence": 0.8, "details": details, "id": NODE, "node_id": NODE,
        "node_type": "decision", "project_id": PROJECT, "source": "node",
        "source_entity_id": NODE, "source_kind": "node", "summary": TITLE, "tags": []
    })
}

/// A row of `GET /docs`.
pub(crate) fn doc_row(content: &str) -> Value {
    json!({
        "id": DOC, "workspace_id": WORKSPACE, "project_id": PROJECT,
        "title": "Release runbook", "doc_type": "runbook", "content": content,
        "metadata": {}, "created_at": "2026-01-01T00:00:00.000000Z",
        "updated_at": "2026-01-01T00:00:01.000000Z", "is_personal": false, "scope": "project"
    })
}

/// The one `memory(...)` call `text` names, as the arguments it shows:
/// nothing is added to them.
pub(crate) fn named_call(text: &str) -> Value {
    let calls: Vec<&str> = text
        .match_indices("memory(")
        .map(|(at, _)| &text[at..])
        .collect();
    assert_eq!(calls.len(), 1, "one call is named in: {text}");
    let inner = calls[0]
        .strip_prefix("memory(")
        .and_then(|rest| rest.split_once(')'))
        .map(|(inner, _)| inner)
        .expect("a closed call");
    let mut arguments = serde_json::Map::new();
    for part in inner.split(", ") {
        let (key, value) = part.split_once('=').expect("key=value");
        let value = match value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        {
            Some(text) => json!(text),
            None => json!(value.parse::<i64>().expect("a number")),
        };
        arguments.insert(key.to_string(), value);
    }
    Value::Object(arguments)
}

/// Who calls the tool.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Caller {
    /// A session initialized on WORKSPACE.
    InSession,
    /// An API key and nothing else: no session, no folder mapping, no
    /// default workspace or project.
    Bare,
}

/// What a client receives of `text`: the server removes control characters
/// from every answer before it is sent.
pub(crate) fn received(text: String) -> String {
    let result = crate::registry::drop_control_characters(mcp_types::tool::ToolResult::text(text));
    match &result.content[0] {
        ContentItem::Text { text } => text.clone(),
        other => panic!("expected text, got {other:?}"),
    }
}

/// A client and a session for `caller`, against the API at `api_url`.
async fn client_for(caller: Caller, api_url: String) -> (ContextStreamClient, Arc<SessionManager>) {
    let mut config = TestFixtures::test_config();
    config.api_url = api_url;
    config.api_key = Some("test-key".to_string());
    config.default_project_id = None;
    if caller == Caller::Bare {
        config.default_workspace_id = None;
    }
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    match caller {
        Caller::InSession => {
            session
                .initialize(Some(WORKSPACE.parse().unwrap()), None, None, None)
                .await;
        }
        Caller::Bare => {
            let state = session.state().await;
            assert!(
                state.workspace_id.is_none()
                    && state.project_id.is_none()
                    && state.folder_path.is_none(),
                "a bare caller has no session scope and no folder"
            );
        }
    }
    (client, session)
}

/// Serves `routes` on `listener` until no request comes for two seconds. A
/// route is `"/path"` (a `GET`) or `"METHOD /path"`: a request whose line
/// starts with that method and `/api/v1` and the path gets the route's
/// response, any other an empty list. Returns whether every route was asked
/// for.
fn serve(
    listener: tokio::net::TcpListener,
    routes: Vec<(String, Value)>,
) -> tokio::task::JoinHandle<bool> {
    let wanted = routes.len();
    mcp_client::spawn_with_task_context(async move {
        let mut asked = std::collections::HashSet::new();
        while let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await
        {
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
            // The head, then as much body as it announces.
            let head_end = loop {
                let read = socket.read(&mut buffer).await.expect("read request");
                request.extend_from_slice(&buffer[..read]);
                if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break at + 4;
                }
                if read == 0 {
                    break request.len();
                }
            };
            let head = String::from_utf8_lossy(&request[..head_end]).to_string();
            let body_len = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < head_end + body_len {
                let read = socket.read(&mut buffer).await.expect("read body");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let line = head.lines().next().unwrap_or_default().to_string();
            let route = routes.iter().position(|(route, _)| {
                let (method, path) = route.split_once(' ').unwrap_or(("GET", route));
                line.starts_with(&format!("{method} /api/v1{path}"))
            });
            let reply = match route {
                Some(at) => {
                    asked.insert(at);
                    routes[at].1.to_string()
                }
                None => json!({"success": true, "data": {"id": WORKSPACE, "name": "workspace",
                                                        "items": [], "total": 0}})
                .to_string(),
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        }
        asked.len() == wanted
    })
}

/// The text a client receives of a tool's result, or the tool's error.
fn received_result(
    result: mcp_types::Result<mcp_types::tool::ToolResult>,
) -> Result<String, String> {
    match result {
        Ok(result) => match &crate::registry::drop_control_characters(result).content[0] {
            ContentItem::Text { text } => Ok(text.clone()),
            other => panic!("expected text, got {other:?}"),
        },
        Err(error) => Err(error.to_string()),
    }
}

/// Runs `call` through the `memory` tool against an API that answers the
/// requests `routes` name (see [`serve`]) and any other with an empty list.
/// Returns the text the client receives, or the tool's error, and whether
/// every route was asked for.
pub(crate) async fn run_memory(
    caller: Caller,
    call: Value,
    routes: Vec<(String, Value)>,
) -> (Result<String, String>, bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let api_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let (client, session) = client_for(caller, api_url).await;
    let server = serve(listener, routes);
    let result = MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer())
        .execute(call)
        .await;
    let asked_all = server.await.expect("server");
    (received_result(result), asked_all)
}

/// As [`run_memory`], through the `session` tool.
pub(crate) async fn run_session(
    caller: Caller,
    call: Value,
    routes: Vec<(String, Value)>,
) -> (Result<String, String>, bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let api_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let (client, session) = client_for(caller, api_url).await;
    let server = serve(listener, routes);
    let result = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
        .execute(call)
        .await;
    let asked_all = server.await.expect("server");
    (received_result(result), asked_all)
}

/// `memory(action="decisions", workspace_id=WORKSPACE)` as `caller`, against
/// an API whose list holds `items`: the text the client receives.
pub(crate) async fn decisions_answer(caller: Caller, items: Vec<Value>) -> String {
    let (text, asked) = run_memory(
        caller,
        json!({"action": "decisions", "workspace_id": WORKSPACE}),
        vec![(
            "/memory/decisions".to_string(),
            json!({"success": true, "data": decisions_envelope(items), "error": null}),
        )],
    )
    .await;
    assert!(asked, "the list was asked for");
    text.expect("the list is answered")
}

/// The characters of the lines of `text` that hold row text: the lines
/// indented by three spaces that are not a `[...]` line, a `When:`, a
/// `Created:` or a `source=` line.
pub(crate) fn row_text_chars(text: &str) -> usize {
    text.lines()
        .filter_map(|line| line.strip_prefix("   "))
        .filter(|line| {
            !(line.starts_with('[')
                || line.starts_with("rationale: [")
                || line.starts_with("When: ")
                || line.starts_with("Created: ")
                || line.starts_with("source="))
        })
        .map(|line| {
            line.strip_prefix("rationale: ")
                .unwrap_or(line)
                .chars()
                .count()
        })
        .sum()
}
