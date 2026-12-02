//! What the tests of excerpts share: API responses in the shapes recorded
//! from the API on 2026-12-02 (every id, name, date and text replaced), a
//! mock API that serves them, and a way to run the call an answer names.

use crate::domains::memory::MemoryTool;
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

/// `GET /memory/events/{id}` of a captured decision.
pub(crate) fn event_detail(content: &str) -> Value {
    json!({"success": true, "data": {
        "id": EVENT, "workspace_id": WORKSPACE, "project_id": PROJECT,
        "event_type": "decision", "source_type": "mcp", "source_id": null,
        "title": TITLE, "content": content, "content_preview": null, "participants": [],
        "occurred_at": "2026-01-01T00:00:00.000000Z",
        "metadata": {"source": "mcp_auto_capture", "importance": "medium",
                     "original_type": "decision", "project_id": PROJECT},
        "tags": [], "agent": null, "mode": null, "status": "indexed",
        "is_personal": false, "indexing_status": "indexed",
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

/// `GET /docs/{id}`.
pub(crate) fn doc_detail(content: &str) -> Value {
    json!({"success": true, "data": doc_row(content), "error": null})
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

/// Runs `call` (as [`named_call`] read it) through the `memory` tool, in a
/// session on WORKSPACE, against an API that answers a `GET` of `route` with
/// `response` and any other request with an empty list. Returns the tool's
/// text.
pub(crate) async fn run_call(call: Value, route: &str, response: Value) -> String {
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
    let route = format!("GET /api/v1{route}");
    let served = route.clone();
    let server = mcp_client::spawn_with_task_context(async move {
        let mut answered = false;
        while let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await
        {
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                let read = socket.read(&mut buffer).await.expect("read request");
                request.extend_from_slice(&buffer[..read]);
                if read == 0 || request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let reply = if line.starts_with(&route) {
                answered = true;
                response.to_string()
            } else {
                json!({"success": true, "data": {"id": WORKSPACE, "name": "workspace",
                                                 "items": [], "total": 0}})
                .to_string()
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
        answered
    });
    let result = MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer())
        .execute(call.clone())
        .await
        .unwrap_or_else(|error| panic!("{call} is a call the tool takes: {error}"));
    assert!(
        server.await.expect("server"),
        "{call} asked the API for {served}"
    );
    match &result.content[0] {
        ContentItem::Text { text } => text.clone(),
        other => panic!("expected text, got {other:?}"),
    }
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
