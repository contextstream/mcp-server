//! The prompt hook answers within its own deadline, whatever it is waiting
//! for, and says nothing went wrong.
//!
//! Claude Code stops a `UserPromptSubmit` hook at 5 s and shows the person
//! "UserPromptSubmit hook ... timed out after 5s" with every prompt that
//! takes longer. The hook waits for the API, for other hooks' locks and for
//! the disk; on a busy machine those waits added up past the 5 s
//! (2026-12-10: 5.8 and 7.7 s prompt hooks, nearly all of it in the disk's
//! journal). Past its deadline (`CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS`,
//! 3 s unless set) the hook prints the editor's empty answer, exits 0, and
//! leaves what it was still doing for the next hook.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// An API that takes every connection and never answers.
fn silent_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    url
}

/// An API that answers every request at once with `context`.
fn quick_api(context: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut buffer = [0u8; 8192];
                // Headers, then the body its length names.
                loop {
                    let Ok(read) = stream.read(&mut buffer) else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let body = json!({ "data": { "context": context } }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// One prompt the way Claude Code sends it, in a home of its own: what the
/// hook printed and how long its process ran.
fn prompt(home: &Path, api_url: &str, env: &[(&str, &str)]) -> (Output, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args([
            "hook",
            "user-prompt-submit",
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let input = json!({
        "session_id": "deadline-session",
        "transcript_path": home.join("transcript.jsonl"),
        "cwd": home,
        "hook_event_name": "UserPromptSubmit",
        "permission_mode": "default",
        "prompt": "Explain this module.",
    });
    let started = Instant::now();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (output, started.elapsed())
}

/// What the hook printed, as the one JSON value Claude Code reads.
fn printed(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("not one JSON answer ({error}): {text:?}"))
}

/// With an API that never answers, the hook used to wait out its slowest
/// request (2 s for the context, longer for the transcript). With a deadline
/// of 0.6 s it answers by then: exit 0, the empty answer, nothing on stderr.
#[test]
fn a_prompt_hook_that_cannot_finish_answers_empty_by_its_deadline() {
    let home = tempfile::tempdir().unwrap();
    let api_url = silent_api();
    let (output, took) = prompt(
        home.path(),
        &api_url,
        &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "600")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        took < Duration::from_millis(1_600),
        "the prompt hook took {took:?} with a deadline of 0.6 s"
    );
    assert_eq!(printed(&output), json!({}));
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A hook that finishes in time prints what it fetched, once: the deadline
/// adds nothing to its answer.
#[test]
fn a_prompt_hook_in_time_prints_its_context_once() {
    let home = tempfile::tempdir().unwrap();
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let (output, took) = prompt(home.path(), &api_url, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer = printed(&output);
    let context = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no context in {answer}"));
    assert!(context.contains("[DEADLINE_PROBE]"), "{context}");
    assert!(took < Duration::from_secs(3), "took {took:?}");
}
