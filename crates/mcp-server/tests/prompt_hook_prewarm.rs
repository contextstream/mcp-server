//! The prompt hook wakes the checkout's MachineStream machine in the
//! background, and what it prints is the same byte for byte whether it does
//! or not.
//!
//! A person back at an open session after a break: the machine paused after
//! 15 minutes without a call, and the agent's first remote command waited
//! 4.5 s for it to resume. The prompt hook starts the detached
//! `hook hosted-prepare` worker (a free `:prepare`) for a person's message,
//! in a checkout the hosted runner ran a command for this week, at most once
//! per hosted run, under the session-start trigger's switches.
//!
//! The wake never makes the answer later: its local reads start with the
//! hook's context request and can run past it, and the hook answers when
//! its context is ready, whether they have finished or not.
#![cfg(unix)]

use axum::{
    extract::OriginalUri,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use mcp_client::check_routing;
use mcp_client::frames::{encode_frame, FrameBuffer};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "loopback-test-key";
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const CATALOG: &str = "/api/v1/mcp/hosted-tools";
const CALL: &str = "/api/v1/mcp/hosted-tools/check/call";
const CALL_ID: &str = "33333333-3333-4333-8333-333333333333";
const NOTIFICATION: &str = "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Background command \"tests\" completed (exit code 0)</summary>\n</task-notification>";

/// How long the stub API takes to answer the prompt hook's context request:
/// the upper end of what the hosted API takes (20 to 50 ms). The wake's
/// local reads start with it.
const CONTEXT_TAKES: Duration = Duration::from_millis(50);

/// The API: the prompt hook's context (answered after [`CONTEXT_TAKES`]), a
/// catalog with `check`, and a `check` call that streams to `worker`. Every
/// request's path is kept.
async fn api(worker: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (hook, catalog, call, other) = (seen.clone(), seen.clone(), seen.clone(), seen.clone());
    let router = Router::new()
        .route(
            "/api/v1/context/hook",
            post(move || async move {
                hook.lock().unwrap().push("/api/v1/context/hook".into());
                tokio::time::sleep(CONTEXT_TAKES).await;
                Json(json!({ "data": { "context": "[PREWARM_PROBE] context from the API" } }))
            }),
        )
        .route(
            CATALOG,
            get(move || async move {
                catalog.lock().unwrap().push(CATALOG.into());
                Json(json!({"success": true, "data": {"tools": [{
                    "name": "check", "description": "Remote checks",
                    "input_schema": {"type": "object"},
                    "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
                    "command_hints": {"argument": "command", "patterns": ["^cargo check$"]}
                }]}}))
            }),
        )
        .route(
            CALL,
            post(move |Json(body): Json<Value>| async move {
                call.lock().unwrap().push(CALL.into());
                assert_eq!(body["arguments"]["command"], ":prepare");
                Json(json!({
                    "call": {"id": CALL_ID},
                    "stream": {
                        "url": worker, "token": "one-call", "protocol": "frames/1",
                        "request": {"id": CALL_ID, "repo_key": "test-repo",
                            "command": ":prepare", "prepare": true,
                            "timeout_s": 10, "wait_s": 5}
                    }
                }))
            }),
        )
        .fallback(move |OriginalUri(uri): OriginalUri| async move {
            other.lock().unwrap().push(uri.path().to_string());
            (StatusCode::NOT_FOUND, "{}")
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, seen)
}

/// A worker that takes each `:prepare` stream's checkout and answers that
/// it ran and succeeded.
async fn worker() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut buffer = FrameBuffer::default();
                let mut data = false;
                while !data {
                    let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
                        return;
                    };
                    buffer.push(&bytes);
                    while let Some((kind, _)) = buffer.next_frame().unwrap() {
                        data |= kind == b'D';
                    }
                }
                let result = json!({"type": "result", "ran": true, "prepared": true, "exit": 0});
                let _ = socket
                    .send(Message::binary(encode_frame(
                        b'J',
                        result.to_string().as_bytes(),
                    )))
                    .await;
                let _ = socket.next().await;
            });
        }
    });
    url
}

/// A Git checkout with one commit.
fn checkout(root: &Path) -> PathBuf {
    let repo = root.join("checkout");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            "initial",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("HOME", root)
            .status()
            .unwrap()
            .success());
    }
    repo
}

/// A HOME in which the hosted runner ran a check of `repo` an hour ago.
fn home(root: &Path, name: &str, repo: &Path) -> PathBuf {
    let home = root.join(name);
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    check_routing::remember_at(
        &home.join(".contextstream/check-times.json"),
        repo,
        "cargo test",
        check_routing::Outcome::RanHosted(Duration::from_secs(40)),
        SystemTime::now() - Duration::from_secs(3600),
    );
    home
}

/// One prompt the way Claude Code sends it, from `cwd`, in `home`: its
/// output, after checking it exited 0 with nothing on stderr.
async fn prompt(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    session: &str,
    words: &str,
    env: &[(&str, &str)],
) -> Output {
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
        .env("CONTEXTSTREAM_API_KEY", KEY)
        .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let input = json!({
        "session_id": session,
        "transcript_path": home.join("transcript.jsonl"),
        "cwd": cwd,
        "hook_event_name": "UserPromptSubmit",
        "permission_mode": "default",
        "prompt": words,
        // The stub keeps no transcript; its 404 would be said on stderr.
        "transcripts_enabled": false,
    });
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).await.unwrap();
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "exit {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// The trigger's per-checkout stamps under `home` (not `:prepare`'s own
/// dedup stamps).
fn stamps(home: &Path) -> Vec<PathBuf> {
    let mut stamps: Vec<PathBuf> = std::fs::read_dir(home.join(".contextstream/prewarm"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("checkout-"))
                })
                .collect()
        })
        .unwrap_or_default();
    stamps.sort();
    stamps
}

fn stamp_ending(home: &Path, suffix: &str) -> Option<PathBuf> {
    stamps(home)
        .into_iter()
        .find(|path| path.to_string_lossy().ends_with(suffix))
}

async fn until(what: &str, wait: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + wait;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_from_a_persons_message_leaves_every_answer_byte_identical() {
    let temp = tempfile::tempdir().unwrap();
    let repo = checkout(temp.path());
    let gated = home(temp.path(), "gated", &repo);
    let woken = home(temp.path(), "woken", &repo);
    let (gated_api, gated_seen) = api(worker().await).await;
    let (woken_api, woken_seen) = api(worker().await).await;
    let off = [("CONTEXTSTREAM_SESSION_INIT_ENABLED", "false")];

    // The same four turns in both homes: the switched-off one runs the
    // prompt hook as it was before it had a trigger. Every answer must be
    // the same bytes, whichever way the trigger went.
    let turns = [
        ("session-1", NOTIFICATION),
        ("session-1", "Run the tests again."),
        ("session-2", "And the linter."),
        ("session-3", "Then the docs."),
    ];
    for (turn, (session, words)) in turns.iter().enumerate() {
        if turn == 3 {
            // The worker's `:prepare` an hour ago: the machine has paused
            // since, but no hosted run came after the wake, so this message
            // wakes nothing either.
            let used = stamp_ending(&woken, ".used").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&used)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(3600))
                .unwrap();
        }
        let without = prompt(&gated, &repo, &gated_api, session, words, &off).await;
        let with = prompt(&woken, &repo, &woken_api, session, words, &[]).await;
        // A real answer: a session's first turn carries the API's context;
        // the next one in a session says the standing text still applies.
        assert!(
            text(&with).contains("additionalContext"),
            "turn {turn}: {}",
            text(&with)
        );
        if turn != 1 {
            assert!(text(&with).contains("[PREWARM_PROBE]"), "{}", text(&with));
        }
        assert_eq!(
            with.stdout,
            without.stdout,
            "turn {turn}: the prompt hook's answer changed:\nwith:    {}\nwithout: {}",
            text(&with),
            text(&without)
        );
        match turn {
            // A harness notification is no person's message: no wake.
            0 => assert!(stamps(&woken).is_empty(), "{:?}", stamps(&woken)),
            // The person's message wakes the machine: the prompt's stamp,
            // then the worker's `:prepare`, which ran and marked the
            // checkout used.
            1 => {
                assert!(
                    stamp_ending(&woken, ".woke").is_some(),
                    "{:?}",
                    stamps(&woken)
                );
                until("the worker's mark", Duration::from_secs(30), || {
                    stamp_ending(&woken, ".used").is_some()
                })
                .await;
                assert_eq!(
                    woken_seen
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|path| *path == CALL)
                        .count(),
                    1
                );
            }
            _ => {}
        }
    }

    // The messages after the wake started no other worker: one `:prepare`,
    // and the prompt's stamp as the wake left it.
    let woke = stamp_ending(&woken, ".woke").unwrap();
    let marked = std::fs::metadata(&woke).unwrap().modified().unwrap();
    let again = prompt(&woken, &repo, &woken_api, "session-4", "One more.", &[]).await;
    assert!(text(&again).contains("[PREWARM_PROBE]"));
    assert_eq!(
        std::fs::metadata(&woke).unwrap().modified().unwrap(),
        marked
    );
    assert_eq!(
        woken_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|path| *path == CALL)
            .count(),
        1
    );

    // Switched off, it started nothing and wrote nothing (the woken home's
    // worker has had as long to show up).
    assert!(stamps(&gated).is_empty(), "{:?}", stamps(&gated));
    assert!(
        !gated_seen
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.starts_with(CATALOG)),
        "{:?}",
        gated_seen.lock().unwrap()
    );
}

/// A time out of range in check-times.json is read without a panic on the
/// trigger's thread (a release build aborts on a panic, which would end the
/// prompt hook with no answer): the hook answers as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_reads_a_damaged_check_times_store_and_the_hook_still_answers() {
    let temp = tempfile::tempdir().unwrap();
    let repo = checkout(temp.path());
    let home = temp.path().join("home");
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    let store = json!({
        "version": 1,
        "checkouts": { check_routing::checkout_key(&repo): {
            "cargo test": { "there_ms": 1000, "there_at": u64::MAX }
        } }
    });
    std::fs::write(
        home.join(".contextstream/check-times.json"),
        store.to_string(),
    )
    .unwrap();
    let (api_url, _) = api(worker().await).await;
    let output = prompt(&home, &repo, &api_url, "damaged", "Run the tests.", &[]).await;
    assert!(
        text(&output).contains("[PREWARM_PROBE]"),
        "{}",
        text(&output)
    );
}

fn calls(seen: &Arc<Mutex<Vec<String>>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|path| *path == CALL)
        .count()
}

/// The answer is never later for the wake. Here the wake's local reads
/// stall for as long as the hook lives (the check timings are a pipe nobody
/// writes to, as a disk that does not answer would be), while the context
/// request takes 50 ms. The same hook with the wake switched off, in the
/// same home and against the same API, is the yardstick: the median of
/// three answers with the wake is within 150 ms of the median of three
/// without it (a hook that waited for the stalled reads would never
/// answer), each carries its context, and that message's wake is skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_whose_local_reads_stall_does_not_delay_the_answer() {
    let temp = tempfile::tempdir().unwrap();
    let repo = checkout(temp.path());
    let home = temp.path().join("home");
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    let timings = home.join(".contextstream/check-times.json");
    let fifo = std::ffi::CString::new(timings.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let (api_url, seen) = api(worker().await).await;
    let off = [("CONTEXTSTREAM_SESSION_INIT_ENABLED", "false")];

    // Taken in turns, in either order, so that a host busy for a while
    // slows both alike.
    let (mut with, mut without) = (Vec::new(), Vec::new());
    for turn in 0..3 {
        for wake in if turn % 2 == 0 {
            [true, false]
        } else {
            [false, true]
        } {
            let session = format!("stalled-{turn}-{wake}");
            let env: &[(&str, &str)] = if wake { &[] } else { &off };
            let started = Instant::now();
            let output = prompt(&home, &repo, &api_url, &session, "Run the tests.", env).await;
            let took = started.elapsed();
            assert!(
                text(&output).contains("[PREWARM_PROBE]"),
                "turn {turn}, wake {wake}: {}",
                text(&output)
            );
            if wake { &mut with } else { &mut without }.push(took);
        }
    }
    let median = |times: &mut Vec<Duration>| {
        times.sort();
        times[times.len() / 2]
    };
    let (with, without) = (median(&mut with), median(&mut without));
    assert!(
        with <= without + Duration::from_millis(150),
        "the answer waited for the wake: {with:?} with it against {without:?} without, \
         with a context request of {CONTEXT_TAKES:?}"
    );
    // The reads never finished: nothing was stamped and no worker started.
    assert!(stamps(&home).is_empty(), "{:?}", stamps(&home));
    assert_eq!(calls(&seen), 0);
}

/// The wake's local reads start with the context request. With reads that
/// are not stalled and a context request of 50 ms, that is time enough: by
/// the time the hook has answered, the wake is stamped and its worker
/// started, and the worker's `:prepare` follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_starts_its_worker_while_the_context_request_is_in_flight() {
    let temp = tempfile::tempdir().unwrap();
    let repo = checkout(temp.path());
    let home = home(temp.path(), "home", &repo);
    let (api_url, seen) = api(worker().await).await;

    let output = prompt(&home, &repo, &api_url, "back", "Run the tests.", &[]).await;
    assert!(
        text(&output).contains("[PREWARM_PROBE]"),
        "{}",
        text(&output)
    );
    assert!(
        stamp_ending(&home, ".woke").is_some(),
        "the hook answered before the wake was stamped: {:?}",
        stamps(&home)
    );
    until("the worker's `:prepare`", Duration::from_secs(30), || {
        calls(&seen) == 1
    })
    .await;
    until("the worker's mark", Duration::from_secs(30), || {
        stamp_ending(&home, ".used").is_some()
    })
    .await;
    assert_eq!(calls(&seen), 1);
}

/// The `hook hosted-prepare` worker, run from `cwd` in `home` with `args`
/// and nothing on stdin, to its end.
async fn run_worker(home: &Path, cwd: &Path, api_url: &str, args: &[&Path]) {
    let status = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["hook", "hosted-prepare"])
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", KEY)
        .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "worker exit {status:?}");
}

/// A worker prepares the folder it was started for, and only that one.
/// Started with no folder (a worker whose job never came, as when the hook
/// that started it ended first), it sends nothing, not even from inside a
/// checkout; started for a checkout from a folder that is none, it
/// prepares that checkout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_prepares_only_the_folder_it_was_started_for() {
    let temp = tempfile::tempdir().unwrap();
    let repo = checkout(temp.path());
    let home = home(temp.path(), "home", &repo);
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let (api_url, seen) = api(worker().await).await;

    run_worker(&home, &repo, &api_url, &[]).await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "a worker with no folder prepared the one it ran in: {:?}",
        seen.lock().unwrap()
    );

    run_worker(&home, &elsewhere, &api_url, &[&repo]).await;
    assert_eq!(calls(&seen), 1, "{:?}", seen.lock().unwrap());
    assert!(
        stamp_ending(&home, ".used").is_some(),
        "{:?}",
        stamps(&home)
    );
}
