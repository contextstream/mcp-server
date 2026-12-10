//! The Stop hook answers within its own deadline, whatever it is waiting
//! for.
//!
//! Claude Code stops a Stop hook at 15 s and Cursor at 10 s (the limits
//! setup writes). The Stop hook prints nothing for the person (`{}`), but its
//! waits were bounded one by one and not in sum, and a call on the disk is
//! bounded by nothing: past the client's limit the person is shown an error.
//! Its deadline (12 s for Claude Code, 7 s for Cursor;
//! `CONTEXTSTREAM_STOP_HOOK_BUDGET_MS` sets it) ends it in time.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// An API that answers every request at once with an empty success.
fn quick_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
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
    url
}

/// Run the Stop hook with `input` under `home`; what it printed, whether it
/// exited with success, and how long it ran. A hook still running after
/// `give_up` is killed (and reported as not ended).
fn stop(
    home: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    input: &Value,
    give_up: Duration,
) -> (String, Option<bool>, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", "stop", "--contextstream-managed-hook=v1"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status.success());
        }
        if started.elapsed() > give_up {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let took = started.elapsed();
    (reader.join().unwrap(), status, took)
}

/// What Claude Code sends when the agent finishes its reply.
fn claude_stop(cwd: &Path) -> Value {
    json!({
        "session_id": "stop-session",
        "cwd": cwd,
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "last_assistant_message": "I moved the retry policy to config/retry.toml.",
    })
}

/// Opt-in coaching keeps the reply in `coaching-turns.json`; here that file
/// is a FIFO no one writes, so the read of it blocks in a call no timeout
/// cuts (on a busy machine, the disk). The hook must still answer and end by
/// its deadline.
#[test]
fn a_stop_hook_stuck_on_the_disk_answers_and_ends_by_its_deadline() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let fifo = std::ffi::CString::new(
        state
            .join("coaching-turns.json")
            .to_string_lossy()
            .into_owned(),
    )
    .unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let api_url = quick_api();
    let (printed, status, took) = stop(
        home.path(),
        &api_url,
        &[
            ("CONTEXTSTREAM_COACHING_TURNS", "1"),
            ("CONTEXTSTREAM_STOP_HOOK_BUDGET_MS", "1500"),
        ],
        &claude_stop(home.path()),
        Duration::from_secs(10),
    );
    assert_eq!(
        status,
        Some(true),
        "the Stop hook had not ended after {took:?}"
    );
    assert!(took < Duration::from_millis(3_000), "took {took:?}");
    let answer: Value = serde_json::from_str(printed.trim())
        .unwrap_or_else(|error| panic!("not one JSON answer ({error}): {printed:?}"));
    assert_eq!(answer, json!({}));
}

/// A Stop hook with nothing slow ends at once and answers `{}` once.
#[test]
fn a_stop_hook_in_time_answers_once() {
    let home = tempfile::tempdir().unwrap();
    let api_url = quick_api();
    let (printed, status, took) = stop(
        home.path(),
        &api_url,
        &[("CONTEXTSTREAM_COACHING_TURNS", "1")],
        &claude_stop(home.path()),
        Duration::from_secs(20),
    );
    assert_eq!(status, Some(true), "took {took:?}");
    assert_eq!(printed.trim(), "{}");
    assert!(
        std::fs::read_to_string(home.path().join(".contextstream/coaching-turns.json"))
            .unwrap_or_default()
            .contains("config/retry.toml"),
        "the reply was not kept for the next prompt"
    );
}

/// Run the hook `name` the way a client whose machine was slow to start it
/// does: the process begins, and only 1.5 s later is the hook's program
/// running (here a shell that sleeps, then becomes the hook; on a busy
/// machine, exec and the binary's page-in). The time until stdout closes
/// (the answer is out), and what was printed.
#[cfg(target_os = "linux")]
fn late_hook(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    name: &str,
    input: &Value,
) -> (String, Duration) {
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "sleep 1.5; exec \"$0\" \"$@\"",
            env!("CARGO_BIN_EXE_contextstream-mcp"),
            "hook",
            name,
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let mut text = String::new();
    let _ = child.stdout.take().unwrap().read_to_string(&mut text);
    let took = started.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    (text, took)
}

/// Review 2's nit, for the Stop hook: its deadline counts from the
/// process's start, not from `handle()` (after exec, the binary's page-in,
/// the command line and the runtime, seconds on a stalled disk). Here the
/// disk does not answer either (coaching's state is a FIFO no one writes).
#[cfg(target_os = "linux")]
#[test]
fn the_stop_hooks_deadline_counts_from_its_process_start() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let fifo = std::ffi::CString::new(
        state
            .join("coaching-turns.json")
            .to_string_lossy()
            .into_owned(),
    )
    .unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let api_url = quick_api();
    let (printed, took) = late_hook(
        home.path(),
        home.path(),
        &api_url,
        &[
            ("CONTEXTSTREAM_COACHING_TURNS", "1"),
            ("CONTEXTSTREAM_STOP_HOOK_BUDGET_MS", "2000"),
        ],
        "stop",
        &claude_stop(home.path()),
    );
    assert_eq!(printed.trim(), "{}", "the hook printed {printed:?}");
    assert!(
        took < Duration::from_millis(2_500),
        "the answer came {took:?} after the process began, past its 2 s deadline"
    );
}
