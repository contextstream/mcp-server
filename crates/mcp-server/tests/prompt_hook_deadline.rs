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
    api_silent_on(context, |_| false)
}

/// An API that answers every request at once with `context`, except the
/// requests whose path `silent` picks: those it takes and never answers.
fn api_silent_on(context: &'static str, silent: fn(&str) -> bool) -> String {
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
                let text = String::from_utf8_lossy(&request).to_string();
                let path = text.split_whitespace().nth(1).unwrap_or_default();
                if silent(path) {
                    // Taken, never answered: the connection stays open.
                    std::thread::sleep(Duration::from_secs(120));
                    return;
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
    prompt_in(home, home, api_url, env)
}

/// [`prompt`] in the folder `cwd`.
fn prompt_in(home: &Path, cwd: &Path, api_url: &str, env: &[(&str, &str)]) -> (Output, Duration) {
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
        .current_dir(cwd)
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
        "cwd": cwd,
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

// ----------------------------------------------------------------------------
// Review (2026-12-10): what the deadline cuts, and what it leaves behind.
// ----------------------------------------------------------------------------

const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// A committed checkout bound to the project, as `connect` leaves one. Its
/// canonical root.
fn bound_checkout(repo: &Path) -> std::path::PathBuf {
    std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
    git(repo, &["init", "-q"]);
    std::fs::write(repo.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    git(repo, &["add", "lib.rs"]);
    git(repo, &["commit", "-qm", "init"]);
    let marker = repo.join(".git").join("contextstream");
    std::fs::create_dir_all(&marker).unwrap();
    let fingerprint = "git-common-dir-v1:55555555-5555-4555-8555-555555555555";
    std::fs::write(marker.join("repository-id"), fingerprint).unwrap();
    let root = std::fs::canonicalize(repo).unwrap();
    std::fs::write(
        repo.join(".contextstream").join("config.json"),
        serde_json::to_vec(&json!({
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "checkout_root": root,
            "repository_fingerprint": fingerprint,
        }))
        .unwrap(),
    )
    .unwrap();
    root
}

/// The context of a Claude Code answer, or `None` for the empty answer.
fn context_of(output: &Output) -> Option<String> {
    printed(output)["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .map(str::to_string)
}

/// The context comes back at once; the transcript's request is taken and
/// never answered (an API slow on one path). Before the deadline the hook
/// printed the context once the transcript's own 3.8 s ran out, inside
/// Claude Code's 5 s. The deadline must not turn that into an empty answer:
/// a wait the answer does not need ends before the answer is due. (The
/// prompt waits in the transcript's queue for the next hook, as it did when
/// its 3.8 s ran out.)
#[test]
fn a_slow_transcript_does_not_cost_the_prompt_the_context_it_fetched() {
    let home = tempfile::tempdir().unwrap();
    let api_url = api_silent_on("[DEADLINE_PROBE] context from the API", |path| {
        path.starts_with("/api/v1/transcripts")
    });
    let (output, took) = prompt(home.path(), &api_url, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let context = context_of(&output).unwrap_or_else(|| {
        panic!(
            "the hook had its context and answered empty after {took:?}: {}",
            printed(&output)
        )
    });
    assert!(context.contains("[DEADLINE_PROBE]"), "{context}");
    assert!(took < Duration::from_millis(3_500), "took {took:?}");
}

/// The hook records what it shows before it prints it: the standing lines
/// (shown once per window), the notices a mid-run poll must not repeat, the
/// credit notice ("told once"). Here the record of the standing lines is
/// made, and the hook then waits for the credit notice's lock, which another
/// process holds (the notice's writer fsyncs under it), until the deadline
/// prints the empty answer. The person must still be given those lines: by
/// that prompt or by the next one.
#[test]
fn what_the_deadline_answered_empty_is_not_counted_as_shown() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let now = chrono::Utc::now();
    std::fs::write(
        state.join("ingest-credit-holds.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "holds": [{
                "project_id": PROJECT_ID,
                "workspace_id": WORKSPACE_ID,
                "since": now.to_rfc3339(),
                "last_refused_at": now.to_rfc3339(),
                "retry_after": (now + chrono::Duration::minutes(5)).to_rfc3339(),
                "streak": 1,
            }],
        }))
        .unwrap(),
    )
    .unwrap();
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let budget = [("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "1500")];

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".ingest-credit-holds.json.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    // Let go in any case, so a hook that waits for the lock past its
    // deadline fails this test rather than hanging it.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(8));
        drop(lock);
    });
    let (first, took) = prompt_in(home.path(), &root, &api_url, &budget);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        took >= Duration::from_millis(1_400),
        "the hook did not wait for the credit notice's lock ({took:?}): the setup no longer reaches it"
    );
    assert!(took < Duration::from_millis(2_500), "took {took:?}");
    release.join().unwrap();

    let (second, _) = prompt_in(home.path(), &root, &api_url, &budget);
    let shown = [&first, &second]
        .iter()
        .filter_map(|output| context_of(output))
        .collect::<Vec<_>>();
    assert!(
        shown.iter().any(|text| text.contains("[DEADLINE_PROBE]")),
        "the first prompt answered {} and the second left out what the first never showed: {shown:?}",
        printed(&first)
    );
}

/// The disk does not answer: the hook's own thread is inside a call no
/// timeout of its runtime can cut (here the open of a state file that is a
/// FIFO no one writes; on a busy disk, the journal). The deadline still
/// answers, and the process ends and lets go of its output: the test's
/// `wait_with_output` returns only once both pipes are closed and the
/// process has exited.
#[test]
fn a_prompt_hook_stuck_on_the_disk_still_answers_and_ends() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let fifo = std::ffi::CString::new(
        state
            .join("prompt-state.json")
            .to_string_lossy()
            .into_owned(),
    )
    .unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    for _ in 0..3 {
        let (output, took) = prompt(
            home.path(),
            &api_url,
            &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "800")],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(printed(&output), json!({}));
        assert!(took < Duration::from_millis(1_800), "took {took:?}");
    }
}
