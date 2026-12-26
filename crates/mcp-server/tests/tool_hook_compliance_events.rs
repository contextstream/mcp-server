//! The tool hook's compliance events reach the API.
//!
//! `compliance::emit` hands each event's POST to `tokio::spawn` on the hook's
//! current-thread runtime. In 1.0.165 and before, `block_on` returned as soon
//! as the handler's own future was done, without polling what it spawned,
//! and the runtime's shutdown dropped those tasks: an event spawned after the
//! hook's last await (every one of them in practice) was never sent.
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
    recording_api_answering_events_after(Duration::ZERO)
}

/// The same, answering a compliance event only after `delay`.
fn recording_api_answering_events_after(delay: Duration) -> (String, Arc<Mutex<Vec<String>>>) {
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
                let event = first.contains("/compliance/");
                kept.lock().unwrap().push(first);
                if event {
                    std::thread::sleep(delay);
                }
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
    timed_tool_hook(home, cwd, api, input).printed
}

/// What one run of the hook printed, when its answer's line came, and when
/// its process ended (both from its start).
struct Timed {
    printed: String,
    answered: Option<Duration>,
    ended: Duration,
}

/// [`tool_hook`], timed as the editor sees it.
fn timed_tool_hook(home: &Path, cwd: &Path, api: &str, input: &Value) -> Timed {
    timed_tool_hook_with(home, cwd, api, input, &[])
}

/// The same, with `settings` in the hook's environment.
fn timed_tool_hook_with(
    home: &Path,
    cwd: &Path,
    api: &str,
    input: &Value,
    settings: &[(&str, &str)],
) -> Timed {
    let started = Instant::now();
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
        .envs(settings.iter().copied())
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
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut answered = None;
        let mut chunk = [0u8; 4096];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => return (bytes, answered),
                Ok(n) => {
                    bytes.extend_from_slice(&chunk[..n]);
                    if answered.is_none() && bytes.contains(&b'\n') {
                        answered = Some(started.elapsed());
                    }
                }
            }
        }
    });
    let ended = loop {
        if child.try_wait().unwrap().is_some() {
            break started.elapsed();
        }
        if started.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break started.elapsed();
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let (bytes, answered) = reader.join().unwrap();
    Timed {
        printed: String::from_utf8_lossy(&bytes).into_owned(),
        answered,
        ended,
    }
}

/// A session whose init gate is up under `home`: the hook blocks an MCP
/// call before `init`, and reports the rule's failure.
fn init_gate_up(home: &Path) {
    use sha2::Digest;
    let key = hex::encode(sha2::Sha256::digest(b"compliance-session"));
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    std::fs::write(
        home.join(".contextstream/session-init-state.json"),
        json!({ "sessions": { key: {
            "require_init": true,
            "context_tip_shown": false,
            "updated_at": chrono::Utc::now().to_rfc3339(),
        } } })
        .to_string(),
    )
    .unwrap();
}

/// Whether the API saw a compliance event by `within` from now.
fn event_seen(seen: &Arc<Mutex<Vec<String>>>, within: Duration) -> bool {
    let until = Instant::now() + within;
    let reported = || {
        seen.lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("/api/v1/analytics/compliance/events"))
    };
    while !reported() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    reported()
}

/// An editor may wait for the hook's process to end, not only for its
/// answer: Claude Code reads the hook's exit code (2 blocks the call), and
/// Cursor's hook documentation does not say it reads the output before the
/// exit. So the hook's process must not stay to deliver its compliance
/// events. Here the API takes 2 s to answer the event: the process ends at
/// once after its answer (it lived up to 300 ms after it, waiting for the
/// API), and the event still reaches the API, sent by a process of its own.
#[test]
fn the_hooks_process_ends_at_once_after_its_answer_and_its_event_still_reaches_the_api() {
    let mut failures = Vec::new();
    for round in 0..3 {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        init_gate_up(home.path());
        let (api, seen) = recording_api_answering_events_after(Duration::from_secs(2));
        let ran = timed_tool_hook(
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
        assert!(ran.printed.contains("\"deny\""), "{:?}", ran.printed);
        let answered = ran.answered.expect("an answer line");
        if ran.ended > answered + Duration::from_millis(150) {
            failures.push(format!(
                "round {round}: answered at {answered:?}, and the process ended at {:?}",
                ran.ended
            ));
        }
        if !event_seen(&seen, Duration::from_secs(3)) {
            failures.push(format!(
                "round {round}: the event never reached the API; it saw {:?}",
                seen.lock().unwrap()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The init gate blocks an MCP call before the session's `init`: the hook
/// prints the deny and reports the rule's failure. The report reaches the
/// API.
#[test]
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

/// The switch that ends usage metadata ends the hooks' rule reports as well,
/// and the rule still holds. The privacy document names the reports, where
/// they go and the switch.
#[test]
fn the_switch_for_usage_metadata_ends_the_rule_reports_and_the_document_names_them() {
    for (settings, reports) in [
        (&[][..], true),
        (&[("CONTEXTSTREAM_ACTIVATION_EVENTS", "on")][..], true),
        (&[("CONTEXTSTREAM_ACTIVATION_EVENTS", "off")][..], false),
        (
            &[("CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION", "0")][..],
            false,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        init_gate_up(home.path());
        let (api, seen) = recording_api();
        let ran = timed_tool_hook_with(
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
            settings,
        );
        assert!(
            ran.printed.contains("\"deny\""),
            "{settings:?}: {:?}",
            ran.printed
        );
        assert_eq!(
            event_seen(&seen, Duration::from_secs(3)),
            reports,
            "{settings:?}: the API saw {:?}",
            seen.lock().unwrap()
        );
    }
    let document = include_str!("../../../docs/data-handling.md");
    let row = document
        .lines()
        .find(|line| line.starts_with("| Hook rule reports |"))
        .expect("a row for the reports");
    for named in [
        "/api/v1/analytics/compliance/events",
        "CONTEXTSTREAM_ACTIVATION_EVENTS=off",
        "session ID",
        "the tool's name",
        "model",
        "`is_enforceable` (`true`)",
        "`runtime_id` (`contextstream-mcp`)",
        "`evidence_source` (`managed_hook`)",
    ] {
        assert!(row.contains(named), "{named}: {row}");
    }
}
