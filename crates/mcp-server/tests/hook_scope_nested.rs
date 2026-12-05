//! Every hook reads the session's workspace and project as one scope (review S2 and D6 of
//! ticket f2ef22bd): a folder whose own `.contextstream/config.json` names only a workspace,
//! inside a parent bound to a project, has no project for session start and for the prompt hook
//! alike; a folder with no config of its own works in its parent's scope.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "22222222-2222-4222-8222-222222222222";
const HOST_SESSION: &str = "66666666-6666-4666-8666-666666666666";

/// A request the stand-in API received: its method, its path with the query, and its body.
#[derive(Clone, Debug)]
struct Request {
    method: String,
    target: String,
    body: Value,
}

/// A stand-in API that keeps every request and answers 404.
fn api() -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body_start, length) = loop {
                    let read = match stream.read(&mut chunk) {
                        Ok(read) if read > 0 => read,
                        _ => return,
                    };
                    buffer.extend_from_slice(&chunk[..read]);
                    let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                    let length: usize = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse().ok())
                        .unwrap_or(0);
                    if buffer.len() >= end + 4 + length {
                        break (head, end + 4, length);
                    }
                };
                let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
                let request = Request {
                    method: parts.next().unwrap_or_default().to_string(),
                    target: parts.next().unwrap_or_default().to_string(),
                    body: serde_json::from_slice(&buffer[body_start..body_start + length])
                        .unwrap_or(Value::Null),
                };
                record.lock().unwrap().push(request);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            });
        }
    });
    (url, seen)
}

fn write_config(folder: &Path, config: Value) {
    std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
    std::fs::write(
        folder.join(".contextstream").join("config.json"),
        config.to_string(),
    )
    .unwrap();
}

/// Run `contextstream-mcp hook <name>` in `cwd`.
fn hook(home: &Path, cwd: &Path, url: &str, name: &str, event: &str, extra: Value) {
    let mut input = json!({
        "session_id": HOST_SESSION,
        "cwd": cwd,
        "hook_event_name": event,
    });
    if let (Some(input), Some(extra)) = (input.as_object_mut(), extra.as_object()) {
        input.extend(extra.clone());
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["hook", name])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", url)
        .env("CONTEXTSTREAM_API_KEY", "a-made-up-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the hook starts");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("the hook ends");
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Session start, then the first prompt, in `cwd`; what each asked the API for the session's
/// scope: the session-start sections' query, and the prompt hook's ids.
fn scope_asked(home: &Path, cwd: &Path) -> (Vec<String>, Vec<(Value, Value)>) {
    let (url, seen) = api();
    hook(
        home,
        cwd,
        &url,
        "session-start",
        "SessionStart",
        json!({"source": "startup"}),
    );
    hook(
        home,
        cwd,
        &url,
        "user-prompt-submit",
        "UserPromptSubmit",
        json!({"prompt": "Where is the retry policy configured?"}),
    );
    // Session start reads its sections in the background; give it a moment.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let seen = seen.lock().unwrap().clone();
    let sections = seen
        .iter()
        .filter(|request| request.method == "GET" && request.target.starts_with("/api/v1/context?"))
        .map(|request| request.target.clone())
        .collect();
    let prompt = seen
        .iter()
        .filter(|request| request.method == "POST" && request.target == "/api/v1/context/hook")
        .map(|request| {
            (
                request.body["workspace_id"].clone(),
                request.body["project_id"].clone(),
            )
        })
        .collect();
    (sections, prompt)
}

#[test]
fn a_folder_that_names_only_a_workspace_has_no_project_in_any_hook() {
    let home = tempfile::tempdir().expect("a home");
    let parent = home.path().join("monorepo");
    let child = parent.join("tools");
    write_config(
        &parent,
        json!({"workspace_id": WORKSPACE, "project_id": PROJECT}),
    );
    write_config(&child, json!({"workspace_id": WORKSPACE}));

    let (sections, prompt) = scope_asked(home.path(), &child);
    assert!(!sections.is_empty(), "session start asked for no sections");
    for query in &sections {
        assert!(
            query.contains(&format!("workspace_id={WORKSPACE}")),
            "{query}"
        );
        assert!(!query.contains("project_id="), "{query}");
    }
    assert!(!prompt.is_empty(), "the prompt hook asked for no context");
    for (workspace, project) in &prompt {
        assert_eq!(workspace, &json!(WORKSPACE));
        assert_eq!(
            project,
            &Value::Null,
            "the prompt hook carried the parent's project"
        );
    }
}

#[test]
fn a_folder_with_no_config_of_its_own_works_in_its_parents_scope() {
    let home = tempfile::tempdir().expect("a home");
    let parent = home.path().join("monorepo");
    let child = parent.join("tools");
    write_config(
        &parent,
        json!({"workspace_id": WORKSPACE, "project_id": PROJECT}),
    );
    std::fs::create_dir_all(&child).unwrap();

    let (sections, prompt) = scope_asked(home.path(), &child);
    assert!(!sections.is_empty(), "session start asked for no sections");
    for query in &sections {
        assert!(query.contains(&format!("project_id={PROJECT}")), "{query}");
    }
    assert!(!prompt.is_empty(), "the prompt hook asked for no context");
    for (workspace, project) in &prompt {
        assert_eq!(workspace, &json!(WORKSPACE));
        assert_eq!(project, &json!(PROJECT));
    }
}
