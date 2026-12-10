//! Review 4, hunt 4: the tool hook's compliance events never reach the API.
//!
//! `compliance::emit` hands each event's POST to `tokio::spawn` on the hook's
//! current-thread runtime. `block_on` returns as soon as the handler's own
//! future is done, without polling what it spawned, and the runtime's
//! shutdown drops those tasks: an event spawned after the hook's last await
//! (every one of them in practice) is never sent. Measured with a loopback
//! API: no `/api/v1/analytics/compliance/events` request from the reviewed
//! head or from 1.0.164; with the runtime driven 500 ms longer after the
//! handler (a probe, not a fix), every event arrives.
//!
//! Ignored: the loss predates this branch, and its fix (a bounded wait for
//! the sends once the answer is printed, inside the process's end) is for an
//! author to make.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An API that answers every request at once with an empty success, and
/// keeps each request's first line.
fn recording_api() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let kept = kept.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let first = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                kept.lock().unwrap().push(first);
                let body = json!({ "data": {} }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (url, seen)
}

/// Run `contextstream-mcp hook pre-tool-use` for Claude Code with `input`,
/// under `home`, against `api`, in a workspace: what it printed.
fn tool_hook(home: &Path, cwd: &Path, api: &str, input: &Value) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["hook", "pre-tool-use"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .env(
            "CONTEXTSTREAM_WORKSPACE_ID",
            "11111111-1111-4111-8111-111111111111",
        )
        .env("CONTEXTSTREAM_CLIENT", "claude")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The init gate blocks an MCP call before the session's `init`: the hook
/// prints the deny and reports the rule's failure. The report reaches the
/// API.
#[test]
#[ignore = "review 4, hunt 4: compliance events are lost on 1.0.164 too; for an author"]
fn review4_the_init_gates_compliance_event_reaches_the_api() {
    use sha2::Digest;
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let key = hex::encode(sha2::Sha256::digest(b"compliance-session"));
    std::fs::create_dir_all(home.path().join(".contextstream")).unwrap();
    std::fs::write(
        home.path().join(".contextstream/session-init-state.json"),
        json!({ "sessions": { key: {
            "require_init": true,
            "context_tip_shown": false,
            "updated_at": chrono::Utc::now().to_rfc3339(),
        } } })
        .to_string(),
    )
    .unwrap();
    let (api, seen) = recording_api();
    let printed = tool_hook(
        home.path(),
        &cwd,
        &api,
        &json!({
            "session_id": "compliance-session",
            "hook_event_name": "PreToolUse",
            "cwd": cwd,
            "tool_name": "mcp__github__list_issues",
            "tool_input": { "repo": "acme/api" },
        }),
    );
    assert!(printed.contains("\"deny\""), "{printed:?}");
    let until = Instant::now() + Duration::from_secs(2);
    let reported = || {
        seen.lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("/api/v1/analytics/compliance/events"))
    };
    while !reported() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        reported(),
        "the init gate's block was never reported; the API saw {:?}",
        seen.lock().unwrap()
    );
}
