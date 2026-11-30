//! The `pre-compact` hook reads a Claude Code session file as it is written and keeps only tool
//! names and counts (mcp-server ticket 53a789bf, the follow-up of 69d6f22d).
//!
//! It had its own copy of the session-end parser: it read a top-level `content` and top-level
//! `tool_use` lines, so it found nothing in a Claude Code session file (`message.content` blocks),
//! and for the flat lines it could read it uploaded every tool call's input and 2 KB of every tool
//! result, and the paths of the files the agent touched.
//!
//! `fixtures/claude_code_edit_session.jsonl` keeps the shape of a real one-prompt session that read
//! and edited a file, with all of its text, inputs, results and paths replaced by placeholders.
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

    fn run_pre_compact(&self, transcript: &Path) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", "pre-compact"])
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env_remove("CONTEXTSTREAM_API_KEY")
            .env_remove("CONTEXTSTREAM_API_URL")
            .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
            .env_remove("CONTEXTSTREAM_PROJECT_ID")
            .env_remove("CONTEXTSTREAM_PRECOMPACT_ENABLED")
            .env_remove("CONTEXTSTREAM_PRECOMPACT_AUTO_SAVE")
            .env_remove("CONTEXTSTREAM_TRANSCRIPTS_ENABLED")
            .env_remove("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hook");
        let payload = json!({
            "session_id": "sess-claude-code-1",
            "hook_event_name": "PreCompact",
            "transcript_path": transcript,
            "cwd": self.repo,
            "trigger": "auto",
        });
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

const PRIVATE: [&str; 6] = [
    "Placeholder input",
    "Placeholder result",
    "Placeholder thinking",
    "Placeholder tool use result",
    "placeholder/file",
    "api-request",
];

fn snapshot(captured: &Captured) -> Value {
    let events = posted(captured, "POST /api/v1/memory/events");
    assert_eq!(
        events.len(),
        1,
        "one snapshot: {:?}",
        *captured.lock().unwrap()
    );
    assert_eq!(events[0]["event_type"], "session_snapshot");
    serde_json::from_str(events[0]["content"].as_str().expect("content")).expect("JSON content")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_compact_reads_a_claude_code_session_with_tool_names_and_counts_only() {
    let (api_url, captured, server) = spawn_capture_server().await;
    let sandbox = Sandbox::new(&api_url);

    let out = sandbox.run_pre_compact(&fixture());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let transcripts = posted(&captured, "POST /api/v1/transcripts");
    assert_eq!(transcripts.len(), 1, "{:?}", *captured.lock().unwrap());
    let transcript = &transcripts[0];
    assert_eq!(transcript["source_type"], "pre_compact");
    let messages = transcript["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "{transcript}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[1]["content"],
        "Placeholder text 41\n\nPlaceholder text 53"
    );
    assert_eq!(
        messages[1]["tool_calls"],
        json!([{"name": "Edit"}, {"name": "Edit"}])
    );
    assert_eq!(transcript["metadata"]["tool_call_count"], 9);
    assert_eq!(transcript["metadata"]["files_modified_count"], 1);

    let snapshot = snapshot(&captured);
    assert_eq!(snapshot["tool_call_count"], 9, "{snapshot}");
    assert_eq!(snapshot["message_count"], 2, "{snapshot}");
    assert!(
        snapshot["recent_user_requests"][0]
            .as_str()
            .unwrap_or_default()
            .starts_with("Placeholder prompt"),
        "{snapshot}"
    );
    assert_eq!(
        snapshot["last_assistant_summary"],
        "Placeholder text 41\n\nPlaceholder text 53"
    );
    assert_eq!(
        snapshot["last_tools"].as_array().map(Vec::len),
        Some(9),
        "{snapshot}"
    );

    for (route, body) in captured.lock().unwrap().iter() {
        for private in PRIVATE {
            assert!(
                !body.contains(private),
                "{private} was sent to {route}: {body}"
            );
        }
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_compact_never_sends_tool_inputs_results_or_paths_from_flat_lines() {
    let (api_url, captured, server) = spawn_capture_server().await;
    let sandbox = Sandbox::new(&api_url);
    let lines = [
        json!({"type": "user", "content": "Fix the parser", "timestamp": "2026-01-01T00:00:00Z"}),
        json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/secret/path/a.rs"}}),
        json!({"type": "tool_result", "name": "Read", "content": "SECRET FILE BODY"}),
        json!({"type": "tool_use", "name": "Glob", "input": {"pattern": "secret-glob/**"}}),
        json!({"type": "tool_use", "name": "Edit", "input": {"file_path": "/secret/path/b.rs",
            "old_string": "SECRET OLD", "new_string": "SECRET NEW"}}),
        json!({"type": "assistant", "content": "Fixed the parser", "timestamp": "2026-01-01T00:00:04Z"}),
        json!({"type": "user", "isCompactSummary": true, "isVisibleInTranscriptOnly": true,
            "message": {"role": "user", "content": "SECRET compaction summary"}}),
        json!({"type": "user", "content":
            "<task-notification><result>SECRET subagent result</result></task-notification>"}),
        json!({"type": "user", "content":
            "<local-command-stdout>SECRET command output</local-command-stdout>"}),
        json!({"role": "user", "content": "And the tests?"}),
        // A bare-role line whose text sits in a `message` object (a shape other hosts may
        // write, with attached code and paths) is not read: only flat bare-role lines are.
        json!({"role": "user", "message": {"content": [
            {"type": "text", "text": "SECRET nested role"}]}}),
    ];
    let path = sandbox.repo.join("flat.jsonl");
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    std::fs::write(&path, text.join("\n")).unwrap();

    let out = sandbox.run_pre_compact(&path);
    assert!(out.status.success());
    let transcripts = posted(&captured, "POST /api/v1/transcripts");
    assert_eq!(transcripts.len(), 1, "{:?}", *captured.lock().unwrap());
    let messages = transcripts[0]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{}", transcripts[0]);
    assert_eq!(messages[1]["tool_calls"], json!([{"name": "Edit"}]));
    assert_eq!(messages[2]["content"], "And the tests?");
    let snapshot = snapshot(&captured);
    assert_eq!(
        snapshot["last_tools"],
        json!(["Read", "Glob", "Edit"]),
        "{snapshot}"
    );
    for (route, body) in captured.lock().unwrap().iter() {
        for private in ["/secret/path", "secret-glob", "SECRET"] {
            assert!(
                !body.contains(private),
                "{private} was sent to {route}: {body}"
            );
        }
    }
    server.abort();
}
