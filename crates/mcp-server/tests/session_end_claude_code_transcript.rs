//! The session-end hook reads text, thinking, tool calls and tool results
//! from nested `message.content` blocks in a Claude Code transcript.
//! Reading only top-level content would silently discard the conversation.
//! The fixture covers a turn that reads and edits a file.
#![cfg(unix)]

use axum::{body::Bytes, http::StatusCode, routing::any, Router};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";

type Captured = Arc<Mutex<Vec<(String, String)>>>;

async fn spawn_capture_server() -> (String, Captured, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let cap_route = Arc::clone(&captured);
    let app = Router::new().fallback(any(
        move |method: axum::http::Method, uri: axum::http::Uri, body: Bytes| {
            let cap = Arc::clone(&cap_route);
            async move {
                cap.lock().unwrap().push((
                    format!("{} {}", method, uri.path()),
                    String::from_utf8_lossy(&body).to_string(),
                ));
                (StatusCode::OK, axum::Json(json!({"data": {"ok": true}})))
            }
        },
    ));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (api_url, captured, handle)
}

struct Sandbox {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Sandbox {
    fn new(api_url: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(home.join(".contextstream")).unwrap();
        std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
        std::fs::write(
            home.join(".contextstream").join("credentials.json"),
            json!({"api_key": "cs_mock_session_end_key", "api_url": api_url}).to_string(),
        )
        .unwrap();
        std::fs::write(
            repo.join(".contextstream").join("config.json"),
            json!({"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}).to_string(),
        )
        .unwrap();
        Self {
            _temp: temp,
            home,
            repo,
        }
    }

    fn run_session_end(&self, transcript: &Path) -> Output {
        self.run_with_input(json!({ "transcript_path": transcript }))
    }

    fn run_with_input(&self, mut payload: Value) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", "session-end"])
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env_remove("CONTEXTSTREAM_API_KEY")
            .env_remove("CONTEXTSTREAM_API_URL")
            .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
            .env_remove("CONTEXTSTREAM_PROJECT_ID")
            .env_remove("CONTEXTSTREAM_SESSION_END_ENABLED")
            .env_remove("CONTEXTSTREAM_SESSION_END_SAVE_TRANSCRIPT")
            .env_remove("CONTEXTSTREAM_TRANSCRIPTS_ENABLED")
            .env_remove("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hook");
        payload["session_id"] = json!("sess-claude-code-1");
        payload["hook_event_name"] = json!("SessionEnd");
        payload["cwd"] = json!(self.repo);
        payload["reason"] = json!("prompt_input_exit");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().expect("wait hook")
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude_code_edit_session.jsonl")
}

fn posted(captured: &Captured, route: &str) -> Vec<Value> {
    captured
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path == route)
        .map(|(_, body)| serde_json::from_str(body).expect("JSON body"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_end_without_a_readable_file_has_no_start_time() {
    let (api_url, captured, server) = spawn_capture_server().await;
    let sandbox = Sandbox::new(&api_url);
    for mut input in [json!({}), json!({"transcript_path": sandbox.repo})] {
        input["last_assistant_message"] = json!("  Tests passed.  ");
        input["transcripts_enabled"] = json!(true);
        assert!(sandbox.run_with_input(input).status.success());
    }
    let posts = posted(&captured, "POST /api/v1/transcripts");
    assert_eq!(posts.len(), 2);
    for body in posts {
        assert!(body["started_at"].is_null());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Tests passed.");
        chrono::DateTime::parse_from_rfc3339(messages[0]["timestamp"].as_str().unwrap()).unwrap();
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_end_bounds_the_fallback_and_respects_the_file_and_save_policy() {
    let (api_url, captured, server) = spawn_capture_server().await;
    let sandbox = Sandbox::new(&api_url);
    for input in [
        json!({"transcripts_enabled": false, "last_assistant_message": "disabled"}),
        json!({"transcripts_enabled": true, "last_assistant_message": "   "}),
        json!({"transcripts_enabled": true, "last_assistant_message": "<task-notification>output"}),
        json!({"transcripts_enabled": true, "last_assistant_message":
            format!("Test cbiq_example 123456 {}", "界".repeat(6000))}),
        json!({"transcripts_enabled": true, "last_assistant_message": "extra reply", "transcript_path": fixture()}),
    ] {
        assert!(sandbox.run_with_input(input).status.success());
    }
    let posts = posted(&captured, "POST /api/v1/transcripts");
    assert_eq!(posts.len(), 2);
    let fallback = posts[0]["messages"][0]["content"].as_str().unwrap();
    assert!(fallback.starts_with("Test [redacted-credential] [code] "));
    assert!(fallback.len() <= 16 * 1024 && fallback.ends_with("..."));
    assert_eq!(posts[1]["messages"].as_array().unwrap().len(), 2);
    assert!(!posts[1].to_string().contains("extra reply"));
    chrono::DateTime::parse_from_rfc3339(posts[1]["started_at"].as_str().unwrap()).unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_end_stores_a_claude_code_session_with_tool_names_and_counts_only() {
    let (api_url, captured, server) = spawn_capture_server().await;
    let sandbox = Sandbox::new(&api_url);

    let out = sandbox.run_session_end(&fixture());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let transcripts = posted(&captured, "POST /api/v1/transcripts");
    assert_eq!(
        transcripts.len(),
        1,
        "the session-end row is stored: {:?}",
        *captured.lock().unwrap()
    );
    let transcript = &transcripts[0];
    assert_eq!(transcript["session_id"], "sess-claude-code-1");
    assert_eq!(transcript["source_type"], "session_end");

    // One turn: the typed prompt, then everything the agent wrote in reply as one message, which
    // names the turn's file edits, as the live capture stores a turn.
    let messages = transcript["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "{transcript}");
    assert_eq!(messages[0]["role"], "user");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("Placeholder prompt"),
        "{}",
        messages[0]
    );
    assert!(messages[0].get("tool_calls").is_none(), "{}", messages[0]);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"],
        "Placeholder text 41\n\nPlaceholder text 53"
    );
    assert_eq!(
        messages[1]["tool_calls"],
        json!([{"name": "Edit"}, {"name": "Edit"}])
    );

    // Names and counts only: no tool input, result, path or thinking leaves the machine.
    assert_eq!(transcript["metadata"]["tool_call_count"], 9);
    assert_eq!(
        transcript["metadata"]["tool_counts"],
        json!({
            "Bash": 1, "Edit": 2, "Read": 2, "ToolSearch": 1,
            "mcp__contextstream__context": 1, "mcp__contextstream__init": 1,
            "mcp__contextstream__search": 1,
        })
    );
    assert_eq!(transcript["metadata"]["files_modified_count"], 1);
    let events = posted(&captured, "POST /api/v1/memory/events");
    for body in transcripts.iter().chain(events.iter()) {
        let text = body.to_string();
        for private in [
            "Placeholder input",
            "Placeholder result",
            "Placeholder thinking",
            "Placeholder tool use result",
            "placeholder/file",
        ] {
            assert!(!text.contains(private), "{private} was sent: {text}");
        }
    }

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_end_keeps_each_turn_and_leaves_out_meta_and_subagent_lines() {
    let (api_url, captured, server) = spawn_capture_server().await;
    let sandbox = Sandbox::new(&api_url);
    let line = |value: Value| value.to_string();
    let lines = [
        line(json!({"type": "user", "message": {"role": "user", "content": "First question"}})),
        line(
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "name": "Read", "input": {"file_path": "secret/a.rs"}}]}}),
        ),
        line(
            json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "content": "SECRET RESULT"}]}}),
        ),
        line(
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "First answer"}]}}),
        ),
        line(
            json!({"type": "user", "isMeta": true, "message": {"role": "user",
            "content": "META CAVEAT"}}),
        ),
        line(
            json!({"type": "user", "isSidechain": true, "message": {"role": "user",
            "content": "SUBAGENT PROMPT"}}),
        ),
        line(
            json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "text", "text": "Second request"}]}}),
        ),
        line(
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "name": "Write", "input": {"file_path": "secret/b.rs"}},
            {"type": "text", "text": "Wrote it"}]}}),
        ),
        "not json".to_string(),
        // Lines Claude Code writes on the person's side that the person did not type.
        line(
            json!({"type": "user", "isCompactSummary": true, "isVisibleInTranscriptOnly": true,
            "message": {"role": "user", "content": "Placeholder compact summary of placeholder/c.rs"}}),
        ),
        line(
            json!({"type": "user", "message": {"role": "user", "content":
            "<task-notification><result>Placeholder subagent result</result>\
             <output-file>placeholder/out.txt</output-file></task-notification>"}}),
        ),
        line(
            json!({"type": "user", "message": {"role": "user", "content":
            "<command-name>/placeholder-command</command-name>"}}),
        ),
        line(
            json!({"type": "user", "message": {"role": "user", "content":
            "<local-command-stdout>Placeholder command output</local-command-stdout>"}}),
        ),
        line(
            json!({"type": "user", "message": {"role": "user", "content":
            "<bash-input>placeholder</bash-input><bash-stdout>Placeholder shell output</bash-stdout>"}}),
        ),
        // A turn that edits a file and writes no text.
        line(json!({"type": "user", "message": {"role": "user", "content": "Third request"}})),
        line(
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "name": "Edit", "input": {"file_path": "secret/c.rs"}}]}}),
        ),
        // A prompt past the live capture's 16 KiB cap.
        line(json!({"type": "user", "message": {"role": "user", "content": "x".repeat(20_000)}})),
    ];
    let path = sandbox.repo.join("turns.jsonl");
    std::fs::write(&path, lines.join("\n")).unwrap();

    let out = sandbox.run_session_end(&path);
    assert!(out.status.success());
    let transcripts = posted(&captured, "POST /api/v1/transcripts");
    assert_eq!(transcripts.len(), 1, "{:?}", *captured.lock().unwrap());
    let messages = transcripts[0]["messages"].as_array().unwrap();
    let shape: Vec<(String, String, Value)> = messages
        .iter()
        .map(|m| {
            (
                m["role"].as_str().unwrap().to_string(),
                m["content"].as_str().unwrap().to_string(),
                m.get("tool_calls").cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            ("user".into(), "First question".into(), Value::Null),
            ("assistant".into(), "First answer".into(), Value::Null),
            ("user".into(), "Second request".into(), Value::Null),
            (
                "assistant".into(),
                "Wrote it".into(),
                json!([{"name": "Write"}])
            ),
            ("user".into(), "Third request".into(), Value::Null),
            (
                "assistant".into(),
                "(edited files)".into(),
                json!([{"name": "Edit"}])
            ),
            (
                "user".into(),
                format!("{}...", "x".repeat(16 * 1024 - 3)),
                Value::Null
            ),
        ]
    );
    let events = posted(&captured, "POST /api/v1/memory/events");
    assert_eq!(events.len(), 1, "{:?}", *captured.lock().unwrap());
    let summary: Value = serde_json::from_str(events[0]["content"].as_str().unwrap()).unwrap();
    assert!(
        summary.get("files_modified").is_none() && summary["stats"]["files_modified"] == 2,
        "a count, never paths: {summary}"
    );
    for body in transcripts.iter().chain(events.iter()) {
        let text = body.to_string();
        for private in [
            "secret/",
            "SECRET RESULT",
            "META CAVEAT",
            "SUBAGENT PROMPT",
            "Placeholder compact summary",
            "Placeholder subagent result",
            "placeholder/",
            "Placeholder command output",
            "Placeholder shell output",
            "<command-name>",
            "<bash-input>",
        ] {
            assert!(!text.contains(private), "{private} was sent: {text}");
        }
    }

    server.abort();
}
