//! `session_capture` and `session(action="capture")` take a decision's reason
//! (`rationale`, `alternatives`) and send it with the event, under
//! `metadata.decision`, where the API reads a decision's rationale from.
//!
//! Nothing else about a capture changes. The requests named `RECORDED_*` are
//! the bytes these tools sent before they took the two fields; a capture
//! without the fields must still send exactly those bytes.

use crate::domains::session::{SessionCaptureTool, SessionTool};
use crate::registry::ToolHandler;
use crate::testing::{MockConnections, ServedRequests, TestFixtures};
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

/// A decision captured with no optional field, as sent before this change.
const RECORDED_PLAIN_DECISION: &str = r#"{"content":"One store for the ledger.","event_type":"decision","metadata":{"importance":"medium","original_type":"decision","source":"mcp_auto_capture"},"project_id":"44444444-4444-4444-8444-444444444444","title":"Keep the ledger in Postgres","workspace_id":"22222222-2222-4222-8222-222222222222"}"#;

/// A decision captured with every optional field the tool had.
const RECORDED_FULL_DECISION: &str = r#"{"code_refs":[{"file_path":"src/ledger.rs"}],"content":"One store for the ledger.","event_type":"decision","is_personal":false,"metadata":{"importance":"high","original_type":"decision","source":"mcp_auto_capture"},"project_id":"44444444-4444-4444-8444-444444444444","provenance":{"repo":"example/ledger"},"session_id":"session-1","tags":["storage"],"title":"Keep the ledger in Postgres","workspace_id":"22222222-2222-4222-8222-222222222222"}"#;

/// A note with blank content.
const RECORDED_BLANK_NOTE: &str = r#"{"content":"   ","event_type":"uncategorized","metadata":{"importance":"medium","original_type":"uncategorized","source":"mcp_auto_capture"},"project_id":"44444444-4444-4444-8444-444444444444","title":"Ledger note","workspace_id":"22222222-2222-4222-8222-222222222222"}"#;

/// `session(action="capture")` of a decision with a rationale: the typed
/// decision create, as before.
const RECORDED_TYPED_DECISION: &str = r#"{"alternatives":[{"option":"MySQL"}],"content":"One store for the ledger.","project_id":"44444444-4444-4444-8444-444444444444","rationale":"The team already runs it.","title":"Keep the ledger in Postgres","workspace_id":"22222222-2222-4222-8222-222222222222"}"#;

const EVENTS: &str = "POST /api/v1/memory/events ";
const DECISIONS: &str = "POST /api/v1/memory/decisions ";

/// One request the mock API received: its request line and its body, byte
/// for byte.
type Request = (String, String);

/// How the mock API answers.
#[derive(Clone, Copy, Default)]
struct Api {
    /// A route answered with 404, as an older API without it would.
    missing: Option<&'static str>,
    /// Return the request's `metadata` in the created event, as an API that
    /// echoes what it stored does.
    echoes_metadata: bool,
    /// Refuse every write with 422 and an error message that repeats the
    /// request's body, as an API's validation message can.
    refuses_repeating_body: bool,
    /// Refuse a request whose line holds this text with 400 and
    /// [`READ_REASON`], as an API refuses a read or a delete.
    refuses: Option<&'static str>,
}

/// The reason an API gives for refusing a read or a delete: no captured
/// text is in it, and an operator needs it in the log.
const READ_REASON: &str = "statement timeout 5e1f";

/// Answers every request with a created item until the test is done and the
/// client goes quiet ([`MockConnections`]).
fn serve(listener: tokio::net::TcpListener) -> ServedRequests<Vec<Request>> {
    serve_as(listener, Api::default())
}

fn serve_as(listener: tokio::net::TcpListener, api: Api) -> ServedRequests<Vec<Request>> {
    let (mut connections, done) = MockConnections::new(listener);
    let task = mcp_client::spawn_with_task_context(async move {
        let mut requests = Vec::new();
        while let Some(mut socket) = connections.accept().await {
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
            let line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let body_start = (head_end + 4).min(request.len());
            let body_end = (body_start + length).min(request.len());
            let body = String::from_utf8_lossy(&request[body_start..body_end]).to_string();
            let not_found = api.missing.is_some_and(|route| line.contains(route));
            let stored_metadata = serde_json::from_str::<Value>(&body)
                .ok()
                .filter(|_| api.echoes_metadata)
                .map(|body| body["metadata"].clone())
                .unwrap_or_else(|| json!({}));
            let refused = api.refuses_repeating_body && !line.starts_with("GET ");
            let refused_plainly = api.refuses.is_some_and(|route| line.contains(route));
            let refusal = json!({"error": {"message": format!("cannot store {body}")}});
            requests.push((line, body));
            // One answer serves every request: the fields the API returns
            // for a created event, and those a scope lookup reads (values
            // are placeholders).
            let reply = json!({"success": true, "data": {
                "id": CREATED, "workspace_id": WORKSPACE, "project_id": PROJECT,
                "name": "created", "items": [],
                "event_type": "decision", "source_type": "mcp",
                "title": "Keep the ledger in Postgres", "summary": "Keep the ledger in Postgres",
                "content": "One store for the ledger.", "content_preview": null,
                "occurred_at": "2026-01-01T00:00:00Z", "metadata": stored_metadata, "tags": [],
                "status": "pending", "is_personal": true,
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
            }})
            .to_string();
            let (status, reply) = if refused_plainly {
                (
                    "400 Bad Request",
                    json!({"error": {"message": READ_REASON}}).to_string(),
                )
            } else if not_found {
                ("404 Not Found", json!({"error": "not found"}).to_string())
            } else if refused {
                ("422 Unprocessable Entity", refusal.to_string())
            } else {
                ("200 OK", reply)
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
    });
    ServedRequests::new(task, done)
}

/// A client and a session on WORKSPACE against a mock API, in personal mode
/// (the default for an individual account).
async fn session() -> (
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

/// Which tool a capture goes through.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Through {
    /// The standalone `session_capture` tool.
    CaptureTool,
    /// `session(action="capture")`.
    SessionAction,
}

/// The tool's whole answer and every write it sent.
struct Captured {
    result: ToolResult,
    writes: Vec<Request>,
}

impl Captured {
    fn text(&self) -> String {
        match &self.result.content[0] {
            ContentItem::Text { text } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    /// The body of the one write this capture sent, which went to `route`.
    fn body(&self, route: &str) -> &str {
        assert_eq!(self.writes.len(), 1, "one write: {:?}", self.writes);
        assert!(self.writes[0].0.starts_with(route), "{:?}", self.writes);
        &self.writes[0].1
    }
}

async fn capture(through: Through, call: Value) -> Captured {
    capture_from(through, call, Api::default()).await
}

async fn capture_from(through: Through, mut call: Value, api: Api) -> Captured {
    let (client, session, listener) = session().await;
    let server = serve_as(listener, api);
    call["workspace_id"] = json!(WORKSPACE);
    call["project_id"] = json!(PROJECT);
    let result = match through {
        Through::CaptureTool => SessionCaptureTool::new(client, session).execute(call).await,
        Through::SessionAction => {
            call["action"] = json!("capture");
            SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                .execute(call)
                .await
        }
    }
    .expect("the capture succeeds");
    let requests = server.await.expect("server");
    Captured {
        result,
        writes: requests
            .into_iter()
            .filter(|(line, _)| !line.starts_with("GET "))
            .collect(),
    }
}

fn plain_decision() -> Value {
    json!({"event_type": "decision", "title": "Keep the ledger in Postgres",
           "content": "One store for the ledger."})
}

fn full_decision() -> Value {
    json!({"event_type": "decision", "title": "Keep the ledger in Postgres",
           "content": "One store for the ledger.", "importance": "high",
           "tags": ["storage"], "session_id": "session-1",
           "provenance": {"repo": "example/ledger"},
           "code_refs": [{"file_path": "src/ledger.rs"}], "is_personal": false})
}

fn with(mut call: Value, fields: Value) -> Value {
    for (key, value) in fields.as_object().expect("fields") {
        call[key] = value.clone();
    }
    call
}

/// `body` as JSON, without the decision block of its metadata.
fn without_decision_block(body: &str) -> (Value, Value) {
    let mut body: Value = serde_json::from_str(body).expect("a JSON body");
    let block = body["metadata"]
        .as_object_mut()
        .expect("metadata")
        .remove("decision")
        .unwrap_or(Value::Null);
    (body, block)
}

#[tokio::test]
async fn a_capture_without_the_new_fields_sends_the_bytes_it_sent_before() {
    for through in [Through::CaptureTool, Through::SessionAction] {
        for (call, recorded) in [
            (plain_decision(), RECORDED_PLAIN_DECISION),
            (full_decision(), RECORDED_FULL_DECISION),
            (
                json!({"event_type": "note", "title": "Ledger note", "content": "   "}),
                RECORDED_BLANK_NOTE,
            ),
        ] {
            let captured = capture(through, call).await;
            assert_eq!(captured.body(EVENTS), recorded, "{through:?}");
        }
    }
}

#[tokio::test]
async fn a_blank_rationale_and_an_empty_list_are_not_fields() {
    // Neither is a reason: the request is the one sent with no field at all.
    for through in [Through::CaptureTool, Through::SessionAction] {
        for fields in [
            json!({"rationale": "   "}),
            json!({"rationale": ""}),
            json!({"alternatives": []}),
            json!({"rationale": null, "alternatives": null}),
            json!({"rationale": " \n", "alternatives": []}),
        ] {
            let captured = capture(through, with(plain_decision(), fields.clone())).await;
            assert_eq!(
                captured.body(EVENTS),
                RECORDED_PLAIN_DECISION,
                "{through:?} {fields}"
            );
        }
    }
}

#[tokio::test]
async fn session_capture_sends_the_rationale_and_alternatives_with_the_event() {
    let fields = json!({"rationale": "The team already runs it.",
                        "alternatives": ["MySQL", "SQLite"]});
    for (call, recorded) in [
        (plain_decision(), RECORDED_PLAIN_DECISION),
        (full_decision(), RECORDED_FULL_DECISION),
    ] {
        let captured = capture(Through::CaptureTool, with(call, fields.clone())).await;
        let (rest, block) = without_decision_block(captured.body(EVENTS));
        assert_eq!(block, fields, "stored under metadata.decision");
        // Every other field of the request is the one sent without them.
        assert_eq!(
            rest,
            serde_json::from_str::<Value>(recorded).expect("recorded")
        );
        assert_eq!(serde_json::to_string(&rest).expect("json"), recorded);
    }
}

#[tokio::test]
async fn either_field_is_sent_alone() {
    let captured = capture(
        Through::CaptureTool,
        with(
            plain_decision(),
            json!({"rationale": "The team already runs it."}),
        ),
    )
    .await;
    let (_, block) = without_decision_block(captured.body(EVENTS));
    assert_eq!(block, json!({"rationale": "The team already runs it."}));

    let captured = capture(
        Through::CaptureTool,
        with(plain_decision(), json!({"alternatives": ["MySQL"]})),
    )
    .await;
    let (_, block) = without_decision_block(captured.body(EVENTS));
    assert_eq!(block, json!({"alternatives": ["MySQL"]}));
}

#[tokio::test]
async fn a_rationale_is_sent_as_it_was_given() {
    // Not trimmed, not shortened, not rewritten: an indented block stays one.
    let rationale = "    let ledger = postgres();\n\nBecause the team already runs it.  ";
    let captured = capture(
        Through::CaptureTool,
        with(plain_decision(), json!({"rationale": rationale})),
    )
    .await;
    let (_, block) = without_decision_block(captured.body(EVENTS));
    assert_eq!(block["rationale"], json!(rationale));
}

#[tokio::test]
async fn alternatives_are_taken_as_a_stringified_array() {
    // As `tags` and the other capture tools take a list an agent stringified.
    let captured = capture(
        Through::CaptureTool,
        with(
            plain_decision(),
            json!({"alternatives": "[\"MySQL\", \"SQLite\"]"}),
        ),
    )
    .await;
    let (rest, block) = without_decision_block(captured.body(EVENTS));
    assert_eq!(block, json!({"alternatives": ["MySQL", "SQLite"]}));
    assert_eq!(
        serde_json::to_string(&rest).expect("json"),
        RECORDED_PLAIN_DECISION
    );
}

#[tokio::test]
async fn the_text_of_a_capture_is_never_read_for_a_reason() {
    // "because", "Why:" and "Alternatives:" in the title or the content are
    // text. The request is the one a capture of that text sent before.
    let call = json!({"event_type": "decision",
        "title": "Keep the ledger in Postgres because the team runs it",
        "content": "Why: one engine.\nAlternatives: MySQL; SQLite.\nRejected Mongo because of joins."});
    for through in [Through::CaptureTool, Through::SessionAction] {
        let captured = capture(through, call.clone()).await;
        let body: Value = serde_json::from_str(captured.body(EVENTS)).expect("json");
        assert_eq!(
            body["metadata"],
            json!({"importance": "medium", "original_type": "decision",
                   "source": "mcp_auto_capture"}),
            "{through:?}"
        );
        assert_eq!(body["content"], call["content"], "{through:?}");
        assert_eq!(body["title"], call["title"], "{through:?}");
    }
}

#[tokio::test]
async fn an_argument_the_tool_does_not_take_changes_nothing() {
    // `scope` and `confidence` are not arguments of session_capture. As
    // before, they are not read and not sent, whatever their type.
    for fields in [
        json!({"scope": "repository", "confidence": 0.5}),
        json!({"scope": "repository", "confidence": "0.5"}),
        json!({"category": "storage", "supersedes": CREATED}),
    ] {
        let captured = capture(Through::CaptureTool, with(plain_decision(), fields.clone())).await;
        assert_eq!(captured.body(EVENTS), RECORDED_PLAIN_DECISION, "{fields}");
        // With a rationale beside them, only the rationale is added.
        let captured = capture(
            Through::CaptureTool,
            with(
                with(plain_decision(), fields.clone()),
                json!({"rationale": "The team already runs it."}),
            ),
        )
        .await;
        let (rest, block) = without_decision_block(captured.body(EVENTS));
        assert_eq!(block, json!({"rationale": "The team already runs it."}));
        assert_eq!(
            serde_json::to_string(&rest).expect("json"),
            RECORDED_PLAIN_DECISION,
            "{fields}"
        );
    }
}

#[test]
fn the_schema_declares_the_two_fields_and_nothing_else_new() {
    let client = ContextStreamClient::new(mcp_types::Config::default());
    let session = Arc::new(SessionManager::new(
        client.clone(),
        mcp_types::Config::default(),
    ));
    let schema = SessionCaptureTool::new(client, session).input_schema();
    assert_eq!(schema["properties"]["rationale"]["type"], "string");
    assert_eq!(schema["properties"]["alternatives"]["type"], "array");
    assert_eq!(
        schema["properties"]["alternatives"]["items"],
        json!({"type": "string"})
    );
    assert_eq!(schema["required"], json!(["title", "content"]));
    let mut names: Vec<&str> = schema["properties"]
        .as_object()
        .expect("properties")
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "alternatives",
            "code_refs",
            "content",
            "event_type",
            "importance",
            "is_personal",
            "project_id",
            "provenance",
            "rationale",
            "session_id",
            "tags",
            "title",
            "workspace_id"
        ]
    );

    // So a call that gives them is no longer told they were not read, and a
    // call that gives `scope` or `confidence` still is.
    let call = with(
        plain_decision(),
        json!({"rationale": "The team already runs it.", "alternatives": ["MySQL"],
               "scope": "repository", "confidence": 0.5}),
    );
    assert_eq!(
        crate::input_shape::undeclared_arguments(&schema, &call),
        ["confidence", "scope"]
    );
    // And the server's own argument shaping reads a stringified list.
    let mut call = with(plain_decision(), json!({"alternatives": "[\"MySQL\"]"}));
    crate::input_shape::normalize_arguments(&schema, &mut call);
    assert_eq!(call["alternatives"], json!(["MySQL"]));
}

#[tokio::test]
async fn the_answer_of_a_capture_is_the_one_it_gave_before() {
    // No new line, receipt, tag or structured field: a capture with a
    // rationale answers exactly as the same capture without one.
    let plain = capture(Through::CaptureTool, plain_decision()).await;
    assert_eq!(
        plain.text(),
        format!("Captured: Keep the ledger in Postgres (ID: {CREATED}).\nProgress: completed.")
    );
    let with_reason = capture(
        Through::CaptureTool,
        with(
            plain_decision(),
            json!({"rationale": "The team already runs it.", "alternatives": ["MySQL"]}),
        ),
    )
    .await;
    assert_eq!(with_reason.text(), plain.text());
    assert_eq!(
        with_reason.result.structured_content,
        plain.result.structured_content
    );
}

#[tokio::test]
async fn the_session_action_keeps_its_typed_route_for_a_decision_with_a_reason() {
    // `session(action="capture")` already sent a decision that has a
    // rationale to the typed decision create. That route and its request
    // are unchanged.
    let captured = capture(
        Through::SessionAction,
        with(
            plain_decision(),
            json!({"rationale": "The team already runs it.", "alternatives": ["MySQL"]}),
        ),
    )
    .await;
    assert_eq!(captured.body(DECISIONS), RECORDED_TYPED_DECISION);
}

#[tokio::test]
async fn the_session_action_sends_the_fields_with_any_capture_it_stores_as_an_event() {
    // A capture that is not a decision goes to the events route, as before.
    // It used to lose the two fields there.
    let fields = json!({"rationale": "Asked for in review.", "alternatives": ["Leave it"]});
    let call = json!({"event_type": "note", "title": "Ledger note", "content": "   "});
    for through in [Through::SessionAction, Through::CaptureTool] {
        let captured = capture(through, with(call.clone(), fields.clone())).await;
        let (rest, block) = without_decision_block(captured.body(EVENTS));
        assert_eq!(block, fields, "{through:?}");
        assert_eq!(
            serde_json::to_string(&rest).expect("json"),
            RECORDED_BLANK_NOTE,
            "{through:?}"
        );
    }
}

#[tokio::test]
async fn validation_is_what_it_was() {
    // A rationale does not stand in for a title or for content, and does not
    // make an unknown event type or a plan acceptable.
    for (call, expected) in [
        (
            json!({"event_type": "decision", "title": "  ", "content": "Body",
                   "rationale": "Reason"}),
            "title is required",
        ),
        (
            json!({"event_type": "plan", "title": "Plan", "content": "Body",
                   "rationale": "Reason"}),
            "reserved for the plan API",
        ),
        (
            json!({"event_type": "verdict", "title": "T", "content": "Body",
                   "rationale": "Reason"}),
            "event_type",
        ),
    ] {
        let (client, session, listener) = session().await;
        let server = serve(listener);
        let error = SessionCaptureTool::new(client, session)
            .execute(with(
                call.clone(),
                json!({"workspace_id": WORKSPACE, "project_id": PROJECT}),
            ))
            .await
            .expect_err("refused");
        assert!(error.to_string().contains(expected), "{error}");
        let writes: Vec<Request> = server
            .await
            .expect("server")
            .into_iter()
            .filter(|(line, _)| !line.starts_with("GET "))
            .collect();
        assert!(writes.is_empty(), "nothing is written: {writes:?}");
    }
    // Content is still required by the standalone tool's input.
    let (client, session, _listener) = session().await;
    let error = SessionCaptureTool::new(client, session)
        .execute(json!({"event_type": "decision", "title": "T", "rationale": "Reason"}))
        .await
        .expect_err("refused");
    assert!(error.to_string().contains("content"), "{error}");
}

// ---------------------------------------------------------------------------
// Second review of this change
// ---------------------------------------------------------------------------

/// Text that must never leave the request it was sent in.
const SECRET_RATIONALE: &str = "sentinel-rationale-7f3a";
const SECRET_ALTERNATIVE: &str = "sentinel-alternative-9c1e";
const SECRET_CONTENT: &str = "sentinel-content-2b8d";

/// Everything logged on this thread while it lives, at every level.
#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("logs").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// The logs, and the guard that keeps capturing them until it is dropped.
    fn capture() -> (Self, (tracing::subscriber::DefaultGuard, tracing::Dispatch)) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        // tracing remembers, per log site, whether any subscriber wants its
        // lines. While only one dispatcher is registered it asks the thread
        // that first reaches the site, so another test reaching a site first,
        // on a thread with no subscriber, has it remembered as wanted by none
        // and this thread's lines are dropped. Asking every site again once
        // this subscriber is set still missed a site first reached after
        // that. With a second dispatcher registered, tracing asks every
        // registered one, whichever thread reaches the site; it lives as long
        // as the guard.
        let second_dispatcher =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let guard = tracing::subscriber::set_default(subscriber);
        (logs, (guard, second_dispatcher))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("logs")).to_string()
    }
}

fn secret_decision() -> Value {
    json!({"event_type": "decision", "title": "Keep the ledger in Postgres",
           "content": SECRET_CONTENT, "is_personal": true,
           "rationale": SECRET_RATIONALE, "alternatives": [SECRET_ALTERNATIVE]})
}

/// Runs the test `test` (of this module) again in a child process of its
/// own, and checks that it passed: for a test that reads what is logged.
/// Whether a log site is on is decided for the whole process, so a test
/// running beside it in the same process can switch off the lines it
/// captures. True in the child, which runs the test's body.
fn in_a_process_of_its_own(test: &str) -> bool {
    const CHILD: &str = "CONTEXTSTREAM_CAPTURE_LOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            &format!("domains::capture_reason_tests::{test}"),
            "--test-threads",
            "1",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .expect("the child process runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test}:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[tokio::test]
async fn a_capture_is_logged_by_its_route_and_size_never_by_its_text() {
    // With debug logging on, the whole request body was logged: a personal
    // decision's rationale and alternatives went to stderr.
    // What is logged is read in a process where no other test runs.
    if !in_a_process_of_its_own("a_capture_is_logged_by_its_route_and_size_never_by_its_text") {
        return;
    }
    for (through, route, api) in [
        (
            Through::CaptureTool,
            "/api/v1/memory/events",
            Api::default(),
        ),
        (
            Through::SessionAction,
            "/api/v1/memory/decisions",
            Api::default(),
        ),
        // The typed route's fallback writes an event too.
        (
            Through::SessionAction,
            "/api/v1/memory/events",
            Api {
                missing: Some("/memory/decisions"),
                ..Api::default()
            },
        ),
    ] {
        let (logs, guard) = Logs::capture();
        let captured = capture_from(through, secret_decision(), api).await;
        drop(guard);
        // The text was sent.
        assert!(
            captured
                .writes
                .iter()
                .any(|(_, body)| body.contains(SECRET_RATIONALE)),
            "{through:?}"
        );
        let logged = logs.text();
        // The request is still logged, by where it went and how large it was.
        let line = logged
            .lines()
            .find(|line| line.contains(&format!("{route} body: ")))
            .unwrap_or_else(|| panic!("{through:?}: the request is logged: {logged}"));
        assert!(line.contains(" bytes"), "{line}");
        for secret in [SECRET_RATIONALE, SECRET_ALTERNATIVE, SECRET_CONTENT] {
            assert!(!logged.contains(secret), "{through:?}: {secret} was logged");
        }
    }
}

#[tokio::test]
async fn a_refused_alternatives_value_is_named_by_its_type_and_not_repeated() {
    // An object, or a JSON string that is not a list, was repeated whole in
    // the refusal.
    for alternatives in [
        json!({"option": "MySQL", "rejected_reason": SECRET_ALTERNATIVE}),
        json!(format!("\"{SECRET_ALTERNATIVE}\"")),
        json!(format!("{{\"option\": \"{SECRET_ALTERNATIVE}\"}}")),
    ] {
        for through in [Through::CaptureTool, Through::SessionAction] {
            let (client, session, listener) = session().await;
            let server = serve(listener);
            let mut call = with(plain_decision(), json!({"alternatives": alternatives}));
            call["workspace_id"] = json!(WORKSPACE);
            call["project_id"] = json!(PROJECT);
            let error = match through {
                Through::CaptureTool => {
                    SessionCaptureTool::new(client, session).execute(call).await
                }
                Through::SessionAction => {
                    call["action"] = json!("capture");
                    SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                        .execute(call)
                        .await
                }
            }
            .expect_err("refused")
            .to_string();
            assert!(!error.contains(SECRET_ALTERNATIVE), "{through:?}: {error}");
            assert!(error.contains("`alternatives`"), "{through:?}: {error}");
            let writes: Vec<Request> = server
                .await
                .expect("server")
                .into_iter()
                .filter(|(line, _)| !line.starts_with("GET "))
                .collect();
            assert!(writes.is_empty(), "nothing is written: {writes:?}");
        }
    }
}

#[tokio::test]
async fn the_typed_routes_fallback_also_stores_the_reason_under_metadata_decision() {
    // An API without the typed decision route: the decision is stored as an
    // event. The typed request goes first, as before, and the event keeps
    // the structured fields in its provenance, as before; it now carries the
    // reason under metadata.decision too, where every other event has it.
    let captured = capture_from(
        Through::SessionAction,
        with(
            plain_decision(),
            json!({"rationale": "The team already runs it.", "alternatives": ["MySQL"]}),
        ),
        Api {
            missing: Some("/memory/decisions"),
            ..Api::default()
        },
    )
    .await;
    assert_eq!(captured.writes.len(), 2, "{:?}", captured.writes);
    assert!(captured.writes[0].0.starts_with(DECISIONS));
    assert_eq!(captured.writes[0].1, RECORDED_TYPED_DECISION);
    assert!(captured.writes[1].0.starts_with(EVENTS));
    let (rest, block) = without_decision_block(&captured.writes[1].1);
    assert_eq!(
        block,
        json!({"rationale": "The team already runs it.",
               "alternatives": [{"option": "MySQL"}]})
    );
    assert_eq!(
        rest["metadata"],
        json!({"importance": "medium", "original_type": "decision",
               "source": "mcp_auto_capture"})
    );
    assert_eq!(
        rest["provenance"]["structured"]["rationale"],
        "The team already runs it."
    );
    assert_eq!(rest["provenance"]["source"], "create_decision_fallback");
    assert!(captured.text().contains("[PARTIAL]"), "{}", captured.text());
}

#[tokio::test]
async fn an_alternative_that_is_not_text_is_refused_before_anything_is_written() {
    // 7, null and a nested list were stored as alternatives.
    for (alternatives, named) in [
        (json!([7, null, ["X"]]), "alternatives[0]"),
        (json!(["MySQL", null]), "alternatives[1]"),
        (
            json!(["MySQL", {"rejected_reason": SECRET_ALTERNATIVE}]),
            "alternatives[1]",
        ),
        (
            json!([{"option": 7, "rejected_reason": SECRET_ALTERNATIVE}]),
            "alternatives[0]",
        ),
    ] {
        for (through, call) in [
            (Through::CaptureTool, plain_decision()),
            (
                Through::SessionAction,
                json!({"event_type": "note", "title": "Ledger note", "content": "Body"}),
            ),
        ] {
            let (client, session, listener) = session().await;
            let server = serve(listener);
            let mut call = with(call, json!({"alternatives": alternatives}));
            call["workspace_id"] = json!(WORKSPACE);
            call["project_id"] = json!(PROJECT);
            let error = match through {
                Through::CaptureTool => {
                    SessionCaptureTool::new(client, session).execute(call).await
                }
                Through::SessionAction => {
                    call["action"] = json!("capture");
                    SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                        .execute(call)
                        .await
                }
            }
            .expect_err("refused")
            .to_string();
            assert!(error.contains(named), "{through:?}: {error}");
            assert!(!error.contains(SECRET_ALTERNATIVE), "{through:?}: {error}");
            let writes: Vec<Request> = server
                .await
                .expect("server")
                .into_iter()
                .filter(|(line, _)| !line.starts_with("GET "))
                .collect();
            assert!(writes.is_empty(), "nothing is written: {writes:?}");
        }
    }
    // A string, and an object that names its option as the API reads it,
    // are sent as given.
    let given = json!(["MySQL", {"option": "SQLite", "rejected_reason": "One writer."}]);
    let captured = capture(
        Through::CaptureTool,
        with(plain_decision(), json!({"alternatives": given})),
    )
    .await;
    let (_, block) = without_decision_block(captured.body(EVENTS));
    assert_eq!(block, json!({"alternatives": given}));
}

#[tokio::test]
async fn the_answers_text_is_unchanged_and_its_structured_content_is_the_apis_event() {
    // The answer's text says nothing about a reason. Its structured content
    // is the event as the API returned it, as it always was: an API that
    // returns the event's metadata returns the reason in it.
    let api = Api {
        echoes_metadata: true,
        ..Api::default()
    };
    let plain = capture_from(Through::CaptureTool, plain_decision(), api).await;
    let with_reason = capture_from(
        Through::CaptureTool,
        with(
            plain_decision(),
            json!({"rationale": "The team already runs it."}),
        ),
        api,
    )
    .await;
    assert_eq!(with_reason.text(), plain.text());
    let structured = |captured: &Captured| {
        captured
            .result
            .structured_content
            .clone()
            .expect("structured")
    };
    assert_eq!(
        structured(&with_reason)["metadata"]["decision"],
        json!({"rationale": "The team already runs it."})
    );
    let mut same = structured(&with_reason);
    same["metadata"]
        .as_object_mut()
        .expect("metadata")
        .remove("decision");
    assert_eq!(same, structured(&plain));
}

#[test]
fn argument_shaping_treats_the_new_arguments_as_it_treats_the_others() {
    // What the server does to every declared argument before a tool reads
    // it, shown on an old argument beside a new one.
    let client = ContextStreamClient::new(mcp_types::Config::default());
    let session = Arc::new(SessionManager::new(
        client.clone(),
        mcp_types::Config::default(),
    ));
    let schema = SessionCaptureTool::new(client, session).input_schema();
    // An object given for a text argument is read for its id.
    let mut call = json!({"title": {"id": "A", "why": "B"}, "content": "Body",
                          "rationale": {"id": "A", "why": "B"}});
    crate::input_shape::normalize_arguments(&schema, &mut call);
    assert_eq!(call["title"], call["rationale"]);
    // A string that is not a list is one item, for tags and alternatives.
    let mut call = json!({"title": "T", "content": "Body", "tags": "[bad]",
                          "alternatives": "[bad]"});
    crate::input_shape::normalize_arguments(&schema, &mut call);
    assert_eq!(call["tags"], json!(["[bad]"]));
    assert_eq!(call["alternatives"], json!(["[bad]"]));
    // A misspelling of a new name is refused with the name meant, as a
    // misspelling of an old name is.
    let near = crate::input_shape::mistyped_arguments(
        &schema,
        &json!({"title": "T", "content": "Body", "rationle": "R", "titel": "T"}),
    );
    assert_eq!(near.len(), 2, "{near:?}");
}

// ---------------------------------------------------------------------------
// Third review of this change
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_api_refusal_that_repeats_the_capture_is_not_logged() {
    // An API's refusal can repeat what was sent. With debug logging on, the
    // whole error was logged, so a personal decision's rationale reached
    // stderr by that way too. The caller still gets the API's message: it
    // is the caller's own text.
    for through in [Through::CaptureTool, Through::SessionAction] {
        let (client, session, listener) = session().await;
        let server = serve_as(
            listener,
            Api {
                refuses_repeating_body: true,
                ..Api::default()
            },
        );
        let mut call = secret_decision();
        call["workspace_id"] = json!(WORKSPACE);
        call["project_id"] = json!(PROJECT);
        let (logs, guard) = Logs::capture();
        let outcome = match through {
            Through::CaptureTool => SessionCaptureTool::new(client, session).execute(call).await,
            Through::SessionAction => {
                call["action"] = json!("capture");
                SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                    .execute(call)
                    .await
            }
        };
        drop(guard);
        server.await.expect("server");
        let error = outcome.expect_err("refused by the API").to_string();
        assert!(error.contains("422"), "{through:?}: {error}");
        let logged = logs.text();
        assert!(
            logged.contains("422"),
            "{through:?}: the status is logged: {logged}"
        );
        for secret in [SECRET_RATIONALE, SECRET_ALTERNATIVE, SECRET_CONTENT] {
            assert!(
                !logged.contains(secret),
                "{through:?}: {secret} was logged: {logged}"
            );
        }
    }
}

/// A registry that serves the two capture tools as the server does, on a
/// session on WORKSPACE against a mock API.
async fn registry(api: Api) -> (crate::registry::ToolRegistry, ServedRequests<Vec<Request>>) {
    let (client, session, listener) = session().await;
    let server = serve_as(listener, api);
    let mut registry = crate::registry::ToolRegistry::new(&TestFixtures::test_config());
    registry.register(
        "session_capture",
        Arc::new(SessionCaptureTool::new(client.clone(), session.clone())),
    );
    registry.register(
        "session",
        Arc::new(SessionTool::new(
            client,
            session,
            mcp_types::atlas_layer::noop_layer(),
        )),
    );
    (registry, server)
}

fn registry_call(tool: &str, fields: Value) -> Value {
    let mut call = with(secret_decision(), fields);
    call["workspace_id"] = json!(WORKSPACE);
    call["project_id"] = json!(PROJECT);
    if tool == "session" {
        call["action"] = json!("capture");
    }
    call
}

fn writes_of(requests: Vec<Request>) -> Vec<Request> {
    requests
        .into_iter()
        .filter(|(line, _)| !line.starts_with("GET "))
        .collect()
}

#[tokio::test]
async fn through_the_registry_a_refusal_names_the_field_and_kind_and_nothing_is_written() {
    // As a client calls the tools: argument shaping, then the tool. An
    // object for `alternatives` was repeated whole in the refusal, and an
    // alternative that is a number or null was stored. (A decision with a
    // reason through `session` goes to the typed create, which keeps its
    // own handling of list items: it drops what is not text, as before.)
    let object = json!({"option": "MySQL", "rejected_reason": SECRET_ALTERNATIVE});
    for (tool, alternatives, named) in [
        ("session_capture", object.clone(), "`alternatives`"),
        ("session", object, "`alternatives`"),
        (
            "session_capture",
            json!([SECRET_ALTERNATIVE, 7]),
            "alternatives[1]",
        ),
        (
            "session_capture",
            json!([null, SECRET_ALTERNATIVE]),
            "alternatives[0]",
        ),
    ] {
        let (registry, server) = registry(Api::default()).await;
        let (logs, guard) = Logs::capture();
        let outcome = registry
            .execute(
                tool,
                registry_call(tool, json!({"alternatives": alternatives})),
            )
            .await;
        drop(guard);
        let writes = writes_of(server.await.expect("server"));
        let error = outcome.expect_err("refused").to_string();
        assert!(error.contains(named), "{tool}: {error}");
        for secret in [SECRET_RATIONALE, SECRET_ALTERNATIVE, SECRET_CONTENT] {
            assert!(!error.contains(secret), "{tool}: {secret} in {error}");
            assert!(!logs.text().contains(secret), "{tool}: {secret} was logged");
        }
        assert!(writes.is_empty(), "{tool}: nothing is written: {writes:?}");
    }
}

#[tokio::test]
async fn through_the_registry_a_capture_is_stored_and_its_text_is_not_logged() {
    // With debug logging, through argument shaping and the tool: the reason
    // is stored, the answer names no argument as not read (a rationale of
    // null included), and no text of the capture is logged.
    for tool in ["session_capture", "session"] {
        for rationale in [json!(SECRET_RATIONALE), Value::Null] {
            let (registry, server) = registry(Api::default()).await;
            let (logs, guard) = Logs::capture();
            let result = registry
                .execute(tool, registry_call(tool, json!({"rationale": rationale})))
                .await
                .expect("captured");
            drop(guard);
            let writes = writes_of(server.await.expect("server"));
            let text = match &result.content[0] {
                ContentItem::Text { text } => text.clone(),
                other => panic!("expected text, got {other:?}"),
            };
            assert!(
                text.starts_with("Captured") || text.starts_with("Decision recorded"),
                "{tool}: {text}"
            );
            assert!(!text.contains("Not read"), "{tool}: {text}");
            assert_eq!(writes.len(), 1, "{tool}: {writes:?}");
            assert_eq!(
                writes[0].1.contains(SECRET_RATIONALE),
                !rationale.is_null(),
                "{tool}: {writes:?}"
            );
            assert!(
                writes[0].1.contains(SECRET_ALTERNATIVE),
                "{tool}: {writes:?}"
            );
            let logged = logs.text();
            for secret in [SECRET_RATIONALE, SECRET_ALTERNATIVE, SECRET_CONTENT] {
                assert!(!logged.contains(secret), "{tool}: {secret} was logged");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Second review of the third round
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_parser_error_refusal_of_a_capture_is_not_logged_at_warn() {
    // An API message that names a non-blocking ParserError is logged at
    // WARN, the default level. A capture whose text holds those words,
    // refused by an API that repeats the request, put its content and
    // rationale on stderr that way.
    for through in [Through::CaptureTool, Through::SessionAction] {
        let (client, session, listener) = session().await;
        let server = serve_as(
            listener,
            Api {
                refuses_repeating_body: true,
                ..Api::default()
            },
        );
        let mut call = with(
            secret_decision(),
            json!({"content": format!("Treat a ParserError as non-blocking: {SECRET_CONTENT}")}),
        );
        call["workspace_id"] = json!(WORKSPACE);
        call["project_id"] = json!(PROJECT);
        let (logs, guard) = Logs::capture();
        let outcome = match through {
            Through::CaptureTool => SessionCaptureTool::new(client, session).execute(call).await,
            Through::SessionAction => {
                call["action"] = json!("capture");
                SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                    .execute(call)
                    .await
            }
        };
        drop(guard);
        server.await.expect("server");
        outcome.expect_err("refused by the API");
        let logged = logs.text();
        assert!(
            logged.contains("ParserError for a capture"),
            "{through:?}: the refusal is logged: {logged}"
        );
        for secret in [SECRET_RATIONALE, SECRET_ALTERNATIVE, SECRET_CONTENT] {
            assert!(
                !logged.contains(secret),
                "{through:?}: {secret} was logged: {logged}"
            );
        }
    }
}

#[tokio::test]
async fn the_api_s_reason_is_logged_only_for_a_request_that_carried_nothing() {
    // The API's error can repeat what a request carried (captured text, a
    // search's pattern: "Invalid pattern query: '<query>'"), so the log keeps
    // its message only for a request with no body and no query string. A read
    // with a query string logs the status and code; the caller still gets the
    // reason. A delete that carries nothing logs the reason.
    let (client, reader_session, listener) = session().await;
    let server = serve_as(
        listener,
        Api {
            refuses: Some("GET /api/v1/memory/decisions"),
            ..Api::default()
        },
    );
    let (logs, guard) = Logs::capture();
    let outcome = crate::domains::memory::MemoryTool::new(
        client,
        reader_session,
        mcp_types::atlas_layer::noop_layer(),
    )
    .execute(json!({"action": "decisions", "workspace_id": WORKSPACE, "project_id": PROJECT}))
    .await;
    drop(guard);
    server.await.expect("server");
    let error = outcome.expect_err("refused").to_string();
    assert!(error.contains(READ_REASON), "{error}");
    let text = logs.text();
    assert!(!text.contains(READ_REASON), "{text}");
    assert!(text.contains("400 Bad Request"), "{text}");

    let (client, _session, listener) = session().await;
    let server = serve_as(
        listener,
        Api {
            refuses: Some("DELETE /api/v1/memory/events"),
            ..Api::default()
        },
    );
    let (logs, guard) = Logs::capture();
    let outcome = client
        .delete_memory_event(CREATED.parse().expect("uuid"))
        .await;
    drop(guard);
    server.await.expect("server");
    assert!(outcome.is_err());
    assert!(logs.text().contains(READ_REASON), "{}", logs.text());
}
