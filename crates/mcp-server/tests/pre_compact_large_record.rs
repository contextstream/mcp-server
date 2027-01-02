//! The `pre-compact` and `session-end` hooks hold a fixed amount of a session's record, however
//! large it is. They read all of it into memory, so a record of 5 GB took more than 5 GB in each
//! process, and two `pre-compact` hooks could run for one session at the same moment.
#![cfg(unix)]

use axum::{body::Bytes, http::StatusCode, routing::any, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
/// The API answers a longer body with 413.
const API_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// An API that takes everything, once `is_open`.
struct Api {
    url: String,
    bodies: Arc<Mutex<Vec<(String, String)>>>,
    is_open: watch::Sender<bool>,
}

impl Api {
    async fn start(is_open: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let (sender, opened) = watch::channel(is_open);
        let seen = Arc::clone(&bodies);
        let app = Router::new()
            .fallback(any(move |uri: axum::http::Uri, body: Bytes| {
                let (seen, mut opened) = (Arc::clone(&seen), opened.clone());
                async move {
                    let body = String::from_utf8_lossy(&body).to_string();
                    seen.lock().unwrap().push((uri.path().to_string(), body));
                    let _ = opened.wait_for(|is_open| *is_open).await;
                    (StatusCode::OK, axum::Json(json!({"data": {"ok": true}})))
                }
            }))
            .layer(axum::extract::DefaultBodyLimit::disable());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            url,
            bodies,
            is_open: sender,
        }
    }

    /// The bodies sent to `route` since the last look.
    fn take(&self, route: &str) -> Vec<String> {
        let mut bodies = self.bodies.lock().unwrap();
        let (taken, rest) = bodies.drain(..).partition(|(path, _)| path == route);
        *bodies = rest;
        taken.into_iter().map(|(_, body)| body).collect()
    }
}

struct Sandbox {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

struct Ended {
    stdout: String,
    is_success: bool,
    took: Duration,
    /// The most memory the process had at any moment.
    peak_mib: u64,
}

struct Running {
    child: Child,
    started: Instant,
}

impl Running {
    fn end(mut self) -> Ended {
        let mut stdout = String::new();
        let mut pipe = self.child.stdout.take().unwrap();
        pipe.read_to_string(&mut stdout).unwrap();
        let mut status = 0;
        // SAFETY: the child is ours and nothing else waits for it; both places are valid.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            let pid = self.child.id() as libc::pid_t;
            assert_eq!(libc::wait4(pid, &mut status, 0, &mut usage), pid);
            usage
        };
        // macOS counts in bytes, the others in KiB.
        let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
        Ended {
            stdout,
            is_success: libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            took: self.started.elapsed(),
            peak_mib: usage.ru_maxrss as u64 * unit / (1024 * 1024),
        }
    }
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
            json!({"api_key": "cs_mock_key", "api_url": api_url}).to_string(),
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

    fn start(&self, hook: &str, event: &str, record: &Path) -> Running {
        let started = Instant::now();
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", hook])
            .current_dir(&self.repo)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn hook");
        let input = json!({
            "session_id": "made-up-session",
            "hook_event_name": event,
            "transcript_path": record,
            "cwd": self.repo,
            "trigger": "auto",
            "reason": "prompt_input_exit",
        });
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).unwrap();
        Running { child, started }
    }

    fn pre_compact(&self, record: &Path) -> Ended {
        self.start("pre-compact", "PreCompact", record).end()
    }
}

/// `value` with what differs from run to run left out, and each long text as its length and digest.
fn comparable(value: Value) -> Value {
    match value {
        Value::String(text) if text.starts_with('{') => {
            comparable(serde_json::from_str(&text).expect("JSON in a text"))
        }
        Value::String(text) if text.len() > 200 => {
            let digest = hex::encode(Sha256::digest(text.as_bytes()));
            json!(format!("{} bytes, {}", text.len(), &digest[..16]))
        }
        Value::Array(items) => items.into_iter().map(comparable).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| match key.as_str() {
                "captured_at" | "ended_at" => (key, json!("now")),
                _ => (key, comparable(value)),
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other,
    }
}

/// Lines of every kind a hook reads or passes over.
fn small_record(with_account_setup: bool) -> Vec<u8> {
    let at = |second: u32| format!("2026-01-01T00:{:02}:{:02}.000Z", second / 60, second % 60);
    let said = |second: u32, blocks: Value| {
        json!({"type": "assistant", "timestamp": at(second),
            "message": {"role": "assistant", "content": blocks}})
    };
    let asked = |second: u32, content: Value| {
        json!({"type": "user", "timestamp": at(second),
            "message": {"role": "user", "content": content}})
    };
    let key = format!("cbiq_{}", "a1".repeat(20));
    let mut lines = vec![
        json!({"type": "summary", "summary": "Made up", "timestamp": "2020-01-01T00:00:00Z"}),
        asked(
            1,
            json!(format!("Use {key}, or call +1 555 555 0123 with 123456")),
        ),
        said(
            2,
            json!([{"type": "thinking", "thinking": "Hm"}, {"type": "text", "text": " On it. "}]),
        ),
        said(
            3,
            json!([{"type": "tool_use", "name": "Read", "input": {"file_path": "/made/up/a.rs"}}]),
        ),
        asked(
            4,
            json!([{"type": "tool_result", "content": "line\n".repeat(80_000)}]),
        ),
        said(
            5,
            json!([
                {"type": "tool_use", "name": "Edit", "input": {"file_path": "/made/up/a.rs"}},
                {"type": "tool_use", "name": "Write",
                    "input": {"file_path": "/made/up/b.rs", "content": "é\u{1F600}\n".repeat(60_000)}},
                {"type": "text", "text": "Both are changed."}
            ]),
        ),
        json!({"type": "assistant", "isSidechain": true, "message": {"content": "A subagent"}}),
        json!({"type": "user", "isMeta": true, "message": {"content": "A caveat"}}),
        asked(
            6,
            json!([
                {"type": "image", "source": {"type": "base64", "data": "QUFB".repeat(100_000)}},
                {"type": "text", "text": "What is on it?"}, {"type": "text", "text": "And why?"}
            ]),
        ),
        said(
            7,
            json!([{"type": "text", "text": format!("A long answer. {}", "世界 ".repeat(9_000))}]),
        ),
        asked(8, json!("word ".repeat(12_000))),
        json!({"type": "user", "content": "A flat line", "timestamp": "no time"}),
        json!({"type": "tool_use", "name": "NotebookEdit", "input": {"notebook_path": "c.ipynb"}}),
        json!({"role": "user", "content": "No type"}),
    ];
    if with_account_setup {
        lines.push(said(
            9,
            json!([{"type": "tool_use", "name": "mcp__contextstream__account", "input": {}}]),
        ));
    }
    lines.extend((0..12).map(|step| {
        said(
            10 + step,
            json!([{"type": "text", "text": format!("Step {step}, code 654321")}]),
        )
    }));
    let mut record = Vec::new();
    for line in lines {
        record.extend_from_slice(line.to_string().as_bytes());
        record.extend_from_slice(b"\r\n");
    }
    record.extend_from_slice(b"{\"type\":\"user\",\"content\":\"cut of\n\n");
    record.extend_from_slice(b"{\"type\":\"user\",\"content\":\"Not all \xff UTF-8\"}");
    record
}

/// `fixtures/small_record_sent.json` was written by the released hooks, which read the whole file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_sent_of_a_small_record_is_what_was_always_sent() {
    let api = Api::start(true).await;
    let sandbox = Sandbox::new(&api.url);
    let record = sandbox.repo.join("record.jsonl");
    let mut sent = Vec::new();
    for with_account_setup in [false, true] {
        std::fs::write(&record, small_record(with_account_setup)).unwrap();
        for (hook, event) in [("pre-compact", "PreCompact"), ("session-end", "SessionEnd")] {
            assert!(sandbox.start(hook, event, &record).end().is_success);
            for route in ["/api/v1/transcripts", "/api/v1/memory/events"] {
                let bodies = api.take(route);
                assert_eq!(bodies.len(), 1, "{hook} {route}");
                sent.push(comparable(serde_json::from_str(&bodies[0]).unwrap()));
            }
        }
    }
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/small_record_sent.json")).unwrap();
    let sent = Value::from(sent);
    assert!(sent == expected, "sent:\n{sent}\n");
}

/// Write a record of about `mib` MiB, a quarter of it in one line. How many messages it has.
fn write_large_record(path: &Path, mib: usize) -> usize {
    const MIB: usize = 1024 * 1024;
    let mut file = BufWriter::new(std::fs::File::create(path).unwrap());
    let output = "0123456789abcde\\n".repeat(MIB / 17);
    let turns = mib * 3 / 4;
    for turn in 0..turns {
        let asked = json!({"type": "user", "message": {"content": format!("Prompt {turn}")}});
        let said = json!({"type": "assistant", "message": {"content": [
            {"type": "text", "text": format!("Reply {turn} {}", "word ".repeat(4_000))},
            {"type": "tool_use", "name": "Edit", "input": {"file_path": format!("/made/up/{turn}")}}
        ]}});
        writeln!(file, "{asked}\n{said}").unwrap();
        writeln!(
            file,
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","content":"{output}"}}]}}}}"#
        )
        .unwrap();
        if turn == turns / 2 {
            file.write_all(br#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"content":""#).unwrap();
            for _ in 0..mib / 4 {
                file.write_all(output.as_bytes()).unwrap();
            }
            file.write_all(b"\",\"file_path\":\"/made/up/large\"}}]}}\n")
                .unwrap();
        }
    }
    file.flush().unwrap();
    turns * 2
}

async fn hooks_hold_little_of_a_record_of(mib: usize) {
    let api = Api::start(true).await;
    let sandbox = Sandbox::new(&api.url);
    let record = sandbox.repo.join("record.jsonl");
    let messages = write_large_record(&record, mib);

    for (hook, event) in [("pre-compact", "PreCompact"), ("session-end", "SessionEnd")] {
        let ended = sandbox.start(hook, event, &record).end();
        println!(
            "{hook}: {} MiB at most for a record of {mib} MiB, in {:?}",
            ended.peak_mib, ended.took
        );
        assert!(ended.is_success);
        assert!(ended.peak_mib < 150, "{hook}: {} MiB", ended.peak_mib);

        let bodies = api.take("/api/v1/transcripts");
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].len() <= API_BODY_LIMIT, "{}", bodies[0].len());
        let body: Value = serde_json::from_str(&bodies[0]).unwrap();
        let sent = body["messages"].as_array().unwrap();
        let last = sent.last().unwrap()["content"].as_str().unwrap();
        assert!(last.starts_with(&format!("Reply {} ", messages / 2 - 1)));
        // The snapshot and the event at the end say of their counts what the transcript says.
        let events = api.take("/api/v1/memory/events");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].contains("counts_are_partial"),
            body["metadata"]["counts_are_partial"] == true
        );
        // A slow machine may have gone to the end of the file before it had read all of it.
        if body["metadata"]["counts_are_partial"].is_null() {
            let size = bodies[0].len();
            assert!(size > API_BODY_LIMIT * 9 / 10, "{size}");
            let left_out = messages - sent.len();
            assert_eq!(body["metadata"]["older_messages_left_out"], left_out);
            assert_eq!(body["metadata"]["tool_call_count"], messages / 2 + 1);
            assert_eq!(body["metadata"]["files_modified_count"], messages / 2 + 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_record_is_never_held_whole() {
    hooks_hold_little_of_a_record_of(300).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "writes 1 GiB"]
async fn a_record_of_a_gibibyte_takes_no_more_memory() {
    hooks_hold_little_of_a_record_of(1024).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_hook_for_the_session_leaves_while_the_first_one_saves() {
    let api = Api::start(false).await;
    let sandbox = Sandbox::new(&api.url);
    let record = sandbox.repo.join("record.jsonl");
    std::fs::write(&record, small_record(false)).unwrap();

    let mut first = sandbox.start("pre-compact", "PreCompact", &record);
    let since = Instant::now();
    while api.bodies.lock().unwrap().is_empty() {
        assert!(since.elapsed() < Duration::from_secs(20), "nothing sent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    api.bodies.lock().unwrap().clear();

    let second = sandbox.pre_compact(&record);
    assert!(second.is_success);
    assert_eq!(second.stdout, "{}\n");
    assert!(api.bodies.lock().unwrap().is_empty());

    // A process that was killed holds nothing up.
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    api.is_open.send(true).unwrap();
    let third = sandbox.pre_compact(&record);
    assert!(third.is_success);
    assert_eq!(third.stdout, "{}\n");
    assert_eq!(api.take("/api/v1/transcripts").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_api_that_does_not_answer_holds_no_compaction_up_past_the_editors_limit() {
    let api = Api::start(false).await;
    let sandbox = Sandbox::new(&api.url);
    let record = sandbox.repo.join("record.jsonl");
    std::fs::write(&record, small_record(false)).unwrap();
    // Cursor stops this hook at 15 s.
    let ended = sandbox.start("pre-compact", "preCompact", &record).end();
    assert!(ended.is_success);
    assert_eq!(ended.stdout, "{}\n");
    assert!(ended.took < Duration::from_secs(14), "{:?}", ended.took);
}
