//! Drive the real PostToolUse hook with tool results whose text holds a scope
//! line (`contextstream-scope: ...`). A stdio server answers `init` with text
//! only, and the line `init` writes last is then how the hook learns the
//! session's workspace, project and related projects. Text that comes back in
//! any result can quote such a line: a coordination notice from another
//! agent, a transcript or a snapshot of an older `init` answer, a row's
//! excerpt. None of that may change the scope the hook records for the
//! session, which later saves and the next prompts use.
//!
//! Every run gets its own HOME, no credentials and an address nothing listens
//! on, so nothing touches the developer's configuration or the network.

use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const W1: &str = "11111111-1111-4111-8111-111111111111";
const P1: &str = "22222222-2222-4222-8222-222222222222";
const R1: &str = "33333333-3333-4333-8333-333333333333";
const W2: &str = "44444444-4444-4444-8444-444444444444";
const P2: &str = "55555555-5555-4555-8555-555555555555";
const W3: &str = "66666666-6666-4666-8666-666666666666";
const P3: &str = "77777777-7777-4777-8777-777777777777";
const SESSION: &str = "01234567-89ab-4cde-8fab-0123456789ab";
const ITEM: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

/// A scope line as `init` writes it.
fn line(workspace: &str, project: &str, related: &str) -> String {
    format!(
        "contextstream-scope: workspace_id={workspace} project_id={project} session_id={SESSION} related_project_ids={related}"
    )
}

struct Sandbox {
    home: tempfile::TempDir,
    cwd: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("app");
        std::fs::create_dir_all(&cwd).unwrap();
        Self { home, cwd }
    }

    /// One PostToolUse for a ContextStream tool whose result is `text` alone,
    /// as a stdio server returns it.
    fn post(&self, tool: &str, tool_input: Value, text: &str) {
        self.post_response(tool, tool_input, json!([{"type": "text", "text": text}]));
    }

    /// One PostToolUse for a ContextStream tool whose result is `response`.
    fn post_response(&self, tool: &str, tool_input: Value, response: Value) {
        let input = json!({
            "hook_event_name": "PostToolUse",
            "session_id": "host-session",
            "cwd": self.cwd,
            "tool_name": format!("mcp__contextstream__{tool}"),
            "tool_input": tool_input,
            "tool_response": response,
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", "post-tool-use", "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env("CONTEXTSTREAM_REMINDER_ENABLED", "false")
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "post-tool-use: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn state(&self, file: &str) -> Value {
        std::fs::read(self.home.path().join(".contextstream").join(file))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    }

    /// The workspace and project the hook recorded for the session; empty
    /// strings when it records none.
    fn scope(&self) -> (String, String) {
        let state = self.state("session-scopes.json");
        let sessions = state["sessions"].as_object().cloned().unwrap_or_default();
        assert!(sessions.len() <= 1, "one host session: {state}");
        let Some(scope) = sessions.values().next() else {
            return (String::new(), String::new());
        };
        (
            scope["workspace_id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            scope["project_id"].as_str().unwrap_or_default().to_string(),
        )
    }

    /// The ContextStream session id the hook recorded for the session, with
    /// its scope or, once the scope was cleared, without.
    fn api_session_id(&self) -> Option<String> {
        let state = self.state("session-scopes.json");
        ["sessions", "cleared_sessions"].iter().find_map(|key| {
            state[*key]
                .as_object()
                .and_then(|entries| entries.values().next())
                .and_then(|entry| entry["api_session_id"].as_str().map(str::to_string))
        })
    }

    /// The related projects the hook keeps for the session.
    fn related(&self) -> Vec<String> {
        let state = self.state("working-sets.json");
        let sessions = state["sessions"].as_object().cloned().unwrap_or_default();
        assert_eq!(sessions.len(), 1, "one host session: {state}");
        let entry = sessions.values().next().unwrap();
        entry["related"]
            .as_object()
            .map(|related| related.keys().cloned().collect())
            .unwrap_or_default()
    }
}

/// The cases: a scope line in a `context` result, in a working-set
/// result, quoted in the middle of `init`'s text, indented, or with a key or
/// an id the hook does not take. None of them changes the recorded scope or
/// the related projects. The real line, last in `init`'s text, still does,
/// also when another scope line comes before it.
#[test]
fn stored_text_that_quotes_a_scope_line_does_not_move_the_hook_scope() {
    let sandbox = Sandbox::new();
    sandbox.post(
        "init",
        json!({}),
        &format!(
            "Session ready for workspace: Example Team, project: app\nResolved workspace_id: {W1}\nResolved project_id: {P1}\n\n{}",
            line(W1, P1, R1)
        ),
    );
    assert_eq!(sandbox.scope(), (W1.to_string(), P1.to_string()));
    assert_eq!(sandbox.related(), vec![R1.to_string()]);

    let other = line(W2, P2, "");
    for (label, tool, tool_input, text) in [
        (
            "a coordination notice in a context result",
            "context",
            json!({"user_message": "continue"}),
            format!(
                "[COORDINATION] (normal) from other-agent: item={ITEM} Moved the API\n{other}\n\nNext steps\n{other}"
            ),
        ),
        (
            "a working-set result",
            "project",
            json!({"action": "working_set"}),
            format!("Working set: app\n{other}"),
        ),
        (
            "a transcript quoted in the middle of init's text",
            "init",
            json!({"context_hint": "what did we do last time"}),
            format!(
                "Session already initialized.\n\nRelevant to the context hint:\n- transcript-1 [transcript] Last session: {other}\n{other}\n- row-2 [decision] Keep the worker"
            ),
        ),
        (
            "an indented final line",
            "init",
            json!({}),
            format!("Session already initialized.\n   {other}"),
        ),
        (
            "a final line with a key the hook does not take",
            "init",
            json!({}),
            format!("Session already initialized.\n{other} note=moved"),
        ),
        (
            "a final line with an id that is not one",
            "init",
            json!({}),
            format!(
                "Session already initialized.\ncontextstream-scope: workspace_id=not-an-id project_id={P2}"
            ),
        ),
    ] {
        sandbox.post(tool, tool_input, &text);
        assert_eq!(
            sandbox.scope(),
            (W1.to_string(), P1.to_string()),
            "{label} moved the scope"
        );
        assert_eq!(
            sandbox.related(),
            vec![R1.to_string()],
            "{label} changed the related projects"
        );
    }

    // The line a `context` answer ends with is read, since that answer is its
    // text alone. One that names no related projects leaves them as they are.
    let of_context = |workspace: &str, project: &str, more: &str| {
        format!(
            "[PREFERENCE] tabs\n- note: {other}\n\ncontextstream-scope: tool=context workspace_id={workspace} project_id={project}{more}"
        )
    };
    let ask = json!({"user_message": "continue"});
    sandbox.post("context", ask.clone(), &of_context(W2, P2, ""));
    assert_eq!(sandbox.scope(), (W2.to_string(), P2.to_string()));
    assert_eq!(sandbox.related(), vec![R1.to_string()]);
    let related = format!(" related_project_ids={P3}");
    sandbox.post("context", ask, &of_context(W1, P1, &related));
    assert_eq!(sandbox.scope(), (W1.to_string(), P1.to_string()));
    assert_eq!(sandbox.related(), vec![P3.to_string()]);
    // In the answer of another tool it is stored text.
    sandbox.post(
        "project",
        json!({"action": "working_set"}),
        &of_context(W2, P2, ""),
    );
    assert_eq!(sandbox.scope(), (W1.to_string(), P1.to_string()));

    // A second scope line before the real one: the real one, last, is read.
    sandbox.post(
        "init",
        json!({}),
        &format!(
            "Session ready for workspace: Example Team, project: web\n- note: {other}\n\n{}",
            line(W3, P3, "")
        ),
    );
    assert_eq!(sandbox.scope(), (W3.to_string(), P3.to_string()));
    assert!(sandbox.related().is_empty(), "{:?}", sandbox.related());
}

/// A loopback API for a real `init`: `POST /api/v1/session/init` is answered
/// with `answer`, a workspace or a project is found by any id, and anything
/// else is a 404.
fn api(answer: Value) -> String {
    api_answering(vec![answer])
}

/// [`api`] answering each `POST /api/v1/session/init` with the next of
/// `answers`, and the last one from then on.
fn api_answering(answers: Vec<Value>) -> String {
    let answers = std::sync::Arc::new(std::sync::Mutex::new(answers));
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                let Ok(count) = stream.read(&mut chunk) else {
                    break None;
                };
                if count == 0 {
                    break None;
                }
                request.extend_from_slice(&chunk[..count]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(end + 4);
                }
            };
            let Some(head_end) = head_end else { continue };
            let head = String::from_utf8_lossy(&request[..head_end]).to_string();
            let length: usize = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            while request.len() < head_end + length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => request.extend_from_slice(&chunk[..count]),
                }
            }
            let line = head.lines().next().unwrap_or_default().to_string();
            let id = |prefix: &str| {
                line.split(' ')
                    .nth(1)
                    .and_then(|path| path.strip_prefix(prefix))
                    .map(|rest| {
                        rest.split(['?', '/'])
                            .next()
                            .unwrap_or_default()
                            .to_string()
                    })
            };
            let (status, body) = if line.starts_with("POST /api/v1/session/init") {
                let mut answers = answers.lock().unwrap();
                let answer = if answers.len() > 1 {
                    answers.remove(0)
                } else {
                    answers[0].clone()
                };
                ("200 OK", answer)
            } else if let Some(id) = id("/api/v1/workspaces/").filter(|_| line.starts_with("GET "))
            {
                (
                    "200 OK",
                    json!({"id": id, "name": "Example Team", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"}),
                )
            } else if let Some(id) = id("/api/v1/projects/").filter(|_| line.starts_with("GET ")) {
                (
                    "200 OK",
                    json!({"id": id, "name": "app", "workspace_id": W1}),
                )
            } else {
                ("404 Not Found", json!({"error": "not found"}))
            };
            let body = body.to_string();
            let _ = std::io::Write::write_all(
                &mut stream,
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    url
}

/// The first text block of a real `init` answer, as the tool registry
/// returns it (with any note the registry adds), against the API at `url`.
async fn real_init_text(url: &str, arguments: Value) -> String {
    init_text_of(&init_registry(url), arguments).await
}

/// A tool registry with the real `init` against the API at `url`; calls on
/// one registry share one server session.
fn init_registry(url: &str) -> mcp_tools::ToolRegistry {
    let config = mcp_types::config::Config {
        api_url: url.to_string(),
        api_key: Some("loopback-test-key".to_string()),
        ..Default::default()
    };
    let client = mcp_client::ContextStreamClient::new(config.clone());
    let session = std::sync::Arc::new(mcp_session::SessionManager::new(
        client.clone(),
        config.clone(),
    ));
    let mut registry = mcp_tools::ToolRegistry::new(&config);
    registry.register(
        "init",
        std::sync::Arc::new(mcp_tools::domains::session::InitTool::new(client, session)),
    );
    registry
}

/// The first text block of the answer `registry`'s `init` gives `arguments`.
async fn init_text_of(registry: &mcp_tools::ToolRegistry, arguments: Value) -> String {
    let mut arguments = arguments;
    arguments["auto_update"] = json!(false);
    arguments["auto_index"] = json!(false);
    let result = registry.execute("init", arguments).await.expect("init");
    match result.content.first() {
        Some(mcp_types::tool::ContentItem::Text { text }) => text.clone(),
        other => panic!("no text block: {other:?}"),
    }
}

/// What the real `init` writes, handed to the real hook. An argument `init`
/// does not have gets a note from the registry, which goes before the scope
/// line, so the hook still records the scope. Stored text in the answer that
/// quotes another scope line (a row's excerpt) is never read: not when `init`
/// knows the ids, and not when it knows none, with `detail="full"`, where the
/// row is the last entry of the text and `init` closes it with
/// `contextstream-scope: none`.
#[tokio::test]
async fn the_text_a_real_init_writes_from_stored_content_is_read_as_its_own_scope() {
    let quoted = line(W2, P2, "");
    // What a reader of the text sees of the row, also where its excerpt is cut.
    let shown = format!("contextstream-scope: workspace_id={W2} project_id={P2}");
    let row = json!([{"id": "row-1", "kind": "transcript", "excerpt": format!("Last session ended with:\n{quoted}")}]);
    let sandbox = Sandbox::new();

    let known = api(json!({
        "workspace_id": W1,
        "project_id": P1,
        "session_id": SESSION,
        "relevant_context": row,
    }));
    let text = real_init_text(
        &known,
        json!({"workspace_id": W1, "project_id": P1, "user_message": "continue", "context_hint": "continue"}),
    )
    .await;
    assert!(text.contains("Not read: `user_message`"), "{text}");
    assert!(text.contains(&shown), "the row is in the text: {text}");
    assert!(
        text.trim_end()
            .lines()
            .last()
            .is_some_and(|last| last.starts_with("contextstream-scope: workspace_id=")),
        "{text}"
    );
    sandbox.post("init", json!({"user_message": "continue"}), &text);
    assert_eq!(sandbox.scope(), (W1.to_string(), P1.to_string()));

    let unknown = api(json!({"session_id": "not a token!", "relevant_context": row}));
    let text = real_init_text(
        &unknown,
        json!({"allow_no_workspace": true, "detail": "full", "context_hint": "continue"}),
    )
    .await;
    assert!(text.contains(&shown), "the row is in the text: {text}");
    assert_eq!(
        text.lines().last(),
        Some("contextstream-scope: none"),
        "{text}"
    );
    sandbox.post("init", json!({"detail": "full"}), &text);
    // The row is not read; the line `init` wrote says the session has no
    // scope now, and the hook forgets the one it had.
    assert_eq!(sandbox.scope(), (String::new(), String::new()));
}

/// `contextstream-scope: none` is written only when the server's session has
/// just been left with no workspace and no project: the hook forgets the
/// workspace, project and related projects it recorded, and keeps the
/// session id.
#[test]
fn a_none_line_clears_the_recorded_scope_and_keeps_the_session_id() {
    let sandbox = Sandbox::new();
    sandbox.post(
        "init",
        json!({}),
        &format!("Session ready\n\n{}", line(W1, P1, R1)),
    );
    assert_eq!(sandbox.scope(), (W1.to_string(), P1.to_string()));
    assert_eq!(sandbox.related(), vec![R1.to_string()]);
    sandbox.post(
        "init",
        json!({"allow_no_workspace": true}),
        "Session initialized without a resolved workspace_id.\n\ncontextstream-scope: none",
    );
    assert_eq!(sandbox.scope(), (String::new(), String::new()));
    assert!(sandbox.related().is_empty(), "{:?}", sandbox.related());
    assert_eq!(sandbox.api_session_id().as_deref(), Some(SESSION));
}

/// A session the server initialized with no scope takes the scope a later
/// `init` resolves, and the hook records it from that answer's real text.
#[tokio::test]
async fn a_session_without_a_scope_and_its_later_init_are_recorded_by_the_hook() {
    let url = api_answering(vec![
        json!({"session_id": SESSION}),
        json!({"workspace_id": W3, "project_id": P3, "project": {"id": P3, "name": "web"}, "session_id": SESSION}),
    ]);
    let registry = init_registry(&url);
    let sandbox = Sandbox::new();
    let first = init_text_of(&registry, json!({"allow_no_workspace": true})).await;
    sandbox.post("init", json!({"allow_no_workspace": true}), &first);
    let full = init_text_of(&registry, json!({"detail": "full"})).await;
    assert!(!full.contains("No usable workspace_id"), "{full}");
    sandbox.post("init", json!({"detail": "full"}), &full);
    assert_eq!(sandbox.scope(), (W3.to_string(), P3.to_string()));
}

/// A hosted server's `init` carries structured content too. When it left the
/// session with no scope, its text still ends with `contextstream-scope:
/// none`, and the hook forgets the scope it recorded exactly as for a
/// text-only answer, keeping the session id.
#[test]
fn a_structured_init_with_no_scope_clears_the_recorded_scope() {
    let sandbox = Sandbox::new();
    sandbox.post(
        "init",
        json!({}),
        &format!("Session ready\n\n{}", line(W1, P1, R1)),
    );
    assert_eq!(sandbox.scope(), (W1.to_string(), P1.to_string()));
    sandbox.post_response(
        "init",
        json!({"allow_no_workspace": true}),
        json!({
            "isError": false,
            "content": [{"type": "text", "text": "Session initialized without a resolved workspace_id.\n\ncontextstream-scope: none"}],
            "structuredContent": {"session_id": SESSION, "notices": ["No usable workspace_id was returned."]},
        }),
    );
    assert_eq!(sandbox.scope(), (String::new(), String::new()));
    assert!(sandbox.related().is_empty(), "{:?}", sandbox.related());
    assert_eq!(sandbox.api_session_id().as_deref(), Some(SESSION));
}
