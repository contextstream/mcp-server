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
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    let input = json!({
        "session_id": "deadline-session",
        "transcript_path": home.join("transcript.jsonl"),
        "cwd": cwd,
        "hook_event_name": "UserPromptSubmit",
        "permission_mode": "default",
        "prompt": "Explain this module.",
    });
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

/// Round two: the transcript's own waits must not cost the prompt its
/// context either. Another hook of this session (a Stop hook sending the
/// last reply to a slow transcript endpoint) holds the session's drain lock.
/// The prompt's transcript waits for that lock until shortly before the
/// deadline; the API answers the context at once, and the prompt must get
/// it. A wait that holds the hook's one runtime thread keeps the context's
/// request from being made until the time for it has run out.
#[test]
fn a_transcript_drain_another_hook_holds_does_not_cost_the_prompt_its_context() {
    use sha2::{Digest, Sha256};
    let home = tempfile::tempdir().unwrap();
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let state = home.path().join(".contextstream/transcript-hook-state");
    std::fs::create_dir_all(&state).unwrap();
    let key = hex::encode(Sha256::digest(b"deadline-session"));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(format!("{key}.drain.lock")))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    // Held while the hook runs: its deadline ends it whatever it waits for.
    let (output, took) = prompt(home.path(), &api_url, &[]);
    drop(lock);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer = printed(&output);
    let context = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no context after {took:?}: {answer}"));
    assert!(
        context.contains("[DEADLINE_PROBE]"),
        "the API answered at once, and the prompt got the fallback after {took:?} while the transcript waited for its lock:\n{context}"
    );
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

/// The hook's own thread does not get to its requests before the deadline
/// (here it is stuck on the disk, as above; on a slow machine, the run's
/// lock, the folder's scope and the config can take that long). The prompt
/// must be in the session's transcript queue once the process has ended all
/// the same: the capture began only when the hook's thread got to its
/// requests, and the deadline ended the process before then, every time.
#[test]
fn a_prompt_hook_stuck_before_its_requests_still_queues_the_prompt() {
    use sha2::{Digest, Sha256};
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
    let api_url = silent_api();
    let (output, took) = prompt(
        home.path(),
        &api_url,
        &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "500")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The deadline answered: the hook's own thread never got to the context.
    assert_eq!(printed(&output), json!({}));
    let queue = state.join("transcript-hook-state").join(format!(
        "{}.json",
        hex::encode(Sha256::digest(b"deadline-session"))
    ));
    let queued = std::fs::read_to_string(&queue).unwrap_or_default();
    assert!(
        queued.contains("Explain this module."),
        "the hook ended after {took:?} and its prompt is not in the transcript queue: {queued:?}"
    );
}

// ----------------------------------------------------------------------------
// Second round (2026-12-10): what the deadline prints is what the hook had,
// and nothing it did not print counts as shown.
// ----------------------------------------------------------------------------

/// A coordination notice as the API writes it into the hook's context.
const NOTICE_ID: &str = "66666666-6666-4666-8666-666666666666";
const CONTEXT_WITH_NOTICE: &str = "[DEADLINE_PROBE] context from the API\n[COORDINATION] (high) from cc-qa: item=77777777-7777-4777-8777-777777777777 notice_id=\"66666666-6666-4666-8666-666666666666\" Rebase onto main before you push.";

/// An API that answers every request with `context` after `delay`.
fn delayed_api(context: &'static str, delay: Duration) -> String {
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
                std::thread::sleep(delay);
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

/// Run `contextstream-mcp hook <name>` with `input` in the folder `cwd`, as
/// [`prompt_in`] does: what it printed and how long its process ran.
fn hook_in(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    name: &str,
    input: &Value,
) -> (Output, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", name, "--contextstream-managed-hook=v1"])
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
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (output, started.elapsed())
}

/// The prompt Claude Code sends from `cwd` in the session `session`.
fn claude_prompt(cwd: &Path, session: &str) -> Value {
    json!({
        "session_id": session,
        "cwd": cwd,
        "hook_event_name": "UserPromptSubmit",
        "permission_mode": "default",
        "prompt": "Explain this module.",
    })
}

/// The session state file the mid-run notices keep for the host session
/// `session` under `home`.
fn mid_run_state(home: &Path, session: &str) -> std::path::PathBuf {
    use sha2::Digest;
    let key = hex::encode(sha2::Sha256::digest(
        format!("session:{session}").as_bytes(),
    ));
    home.join(".contextstream")
        .join("mid-run-notices")
        .join(format!("{key}.json"))
}

/// The disk stops answering after the hook has its context (here the
/// credit holds file is a FIFO no one writes, so the read of it blocks in a
/// call no timeout can cut). The deadline must print the context the hook
/// had, not `{}`, and a notice counts as delivered (so the mid-run poll does
/// not show it) only if the person was shown it.
#[test]
fn what_the_hook_had_when_the_disk_stalled_is_printed_and_only_that_counts_as_delivered() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let fifo = std::ffi::CString::new(
        state
            .join("ingest-credit-holds.json")
            .to_string_lossy()
            .into_owned(),
    )
    .unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let api_url = quick_api(CONTEXT_WITH_NOTICE);
    let (first, took) = prompt_in(
        home.path(),
        &root,
        &api_url,
        &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "1500")],
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        took >= Duration::from_millis(1_400),
        "the hook did not stall on the credit holds file ({took:?}): the setup no longer reaches it"
    );
    assert!(took < Duration::from_millis(2_500), "took {took:?}");
    let shown = context_of(&first).unwrap_or_default();
    let state_file = mid_run_state(home.path(), "deadline-session");
    let recorded = std::fs::read_to_string(&state_file).unwrap_or_default();
    assert!(
        shown.contains(NOTICE_ID) || !recorded.contains(NOTICE_ID),
        "the notice counts as delivered but the hook printed {}",
        printed(&first)
    );
    assert!(
        shown.contains("[DEADLINE_PROBE]"),
        "the hook had its context when the disk stalled and the deadline printed {}",
        printed(&first)
    );
}

/// The opt-in hook init (`CONTEXTSTREAM_HOOK_INIT=on`) asks the session's
/// server, which takes the request and never answers. Its own wait (2.5 s)
/// is longer than the deadline: it must end before the answer is due, or
/// the deadline prints `{}` for a hook that had its context.
#[test]
fn a_hook_init_that_does_not_answer_does_not_cost_the_prompt_its_context() {
    use sha2::Digest;
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let on = [
        ("CONTEXTSTREAM_HOOK_INIT", "on"),
        ("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "1500"),
    ];
    let start = json!({
        "session_id": "deadline-session",
        "cwd": root,
        "hook_event_name": "SessionStart",
        "source": "startup",
    });
    let (started, _) = hook_in(home.path(), &root, &api_url, &on, "session-start", &start);
    assert!(started.status.success());
    let digest = hex::encode(sha2::Sha256::digest(b"deadline-session"));
    let socket = home
        .path()
        .join(".contextstream")
        .join("run")
        .join(format!("hook-init-{}.sock", &digest[..16]));
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    // Listens, so a connection is taken, and never reads or answers.
    let _server = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    let input = claude_prompt(&root, "deadline-session");
    let (output, took) = hook_in(
        home.path(),
        &root,
        &api_url,
        &on,
        "user-prompt-submit",
        &input,
    );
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
}

/// Setup writes Cline, Roo and Kilo no time limit for the prompt hook, and
/// Windsurf none: a deadline there only costs a slow prompt its context.
/// Claude Code and Cursor stop the hook at 5 s, and keep the deadline.
#[test]
fn only_the_clients_that_stop_the_hook_get_its_deadline() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let api_url = delayed_api(
        "[DEADLINE_PROBE] context from the API",
        Duration::from_millis(1_000),
    );
    let budget = [("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "600")];

    let cline = json!({
        "hookName": "UserPromptSubmit",
        "workspaceRoots": [cwd],
        "sessionId": "cline-session",
        "prompt": "Explain this module.",
    });
    let (output, took) = hook_in(
        home.path(),
        &cwd,
        &api_url,
        &budget,
        "user-prompt-submit",
        &cline,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer = printed(&output);
    assert!(
        answer["contextModification"]
            .as_str()
            .is_some_and(|text| text.contains("[DEADLINE_PROBE]")),
        "Cline lost its context to a deadline it has no use for ({took:?}): {answer}"
    );

    let cursor = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": "cursor-session",
        "workspace_roots": [cwd],
        "prompt": "Explain this module.",
    });
    let (output, took) = hook_in(
        home.path(),
        &cwd,
        &api_url,
        &budget,
        "user-prompt-submit",
        &cursor,
    );
    assert!(output.status.success());
    assert_eq!(printed(&output), json!({ "continue": true }));
    assert!(
        took < Duration::from_millis(1_000),
        "Cursor's prompt hook ran past its deadline: {took:?}"
    );
}

/// Opt-in coaching (`CONTEXTSTREAM_COACHING_TURNS=1`): the reply the Stop
/// hook kept is sent with the next prompt. When that send is cut (the API
/// does not answer before the deadline), the reply must stay for the next
/// prompt, not be taken and lost.
#[test]
fn a_coaching_reply_whose_send_was_cut_is_kept() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let kept = state.join("coaching-turns.json");
    std::fs::write(
        &kept,
        serde_json::to_vec(&json!({
            "sessions": {
                "deadline-session": {
                    "pending_reply": "I moved the retry policy to config/retry.toml.",
                    "turns": 3,
                    "updated_at": chrono::Utc::now().to_rfc3339(),
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let api_url = api_silent_on("[DEADLINE_PROBE] context from the API", |path| {
        path.starts_with("/api/v1/context/coaching")
    });
    let (output, _) = prompt(
        home.path(),
        &api_url,
        &[
            ("CONTEXTSTREAM_COACHING_TURNS", "1"),
            ("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "1500"),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = std::fs::read_to_string(&kept).unwrap_or_default();
    assert!(
        after.contains("config/retry.toml"),
        "the reply was taken and its send never finished: {after}"
    );
}

/// Codex has no deadline. The credit notice's lock, held by another
/// process, must not hold its prompt hook for as long as that process
/// likes (here 8 s): the wait has a limit of its own.
#[test]
fn a_held_credit_notice_lock_does_not_hold_a_prompt_without_a_deadline() {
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
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".ingest-credit-holds.json.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(8));
        drop(lock);
    });
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let codex = json!({
        "session_id": "codex-session",
        "turn_id": "codex-turn-1",
        "model": "gpt-6.1-sol",
        "cwd": root,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Explain this module.",
    });
    let (output, took) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &codex,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("[DEADLINE_PROBE]"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        took < Duration::from_secs(4),
        "the prompt hook waited {took:?} for the credit notice's lock"
    );
    release.join().unwrap();
}

/// A hook that ends between writing a state file's temporary copy and
/// renaming it (the deadline's exit, a client's kill) leaves
/// `<state>.<uuid>.tmp` behind for good. The session's own leftovers older
/// than an hour go when the session next writes its state under its lock;
/// a leftover a day old is no live writer's and goes too. A fresh one, or
/// another session's from the last day, stays: its writer may be at work.
#[test]
fn a_sessions_own_old_leftovers_are_removed_and_no_one_elses() {
    let home = tempfile::tempdir().unwrap();
    let state = mid_run_state(home.path(), "deadline-session");
    let other = mid_run_state(home.path(), "another-session");
    let dir = state.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let leftover = |state: &Path, age: Duration| {
        let name = format!(
            "{}.{}.tmp",
            state.file_name().unwrap().to_string_lossy(),
            uuid::Uuid::new_v4()
        );
        let path = dir.join(name);
        std::fs::write(&path, b"{\"standing_window_st").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        path
    };
    let own_old = leftover(&state, Duration::from_secs(2 * 60 * 60));
    let own_fresh = leftover(&state, Duration::ZERO);
    let others_recent = leftover(&other, Duration::from_secs(2 * 60 * 60));
    let others_ancient = leftover(&other, Duration::from_secs(2 * 24 * 60 * 60));

    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let (output, _) = prompt(home.path(), &api_url, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(state.exists(), "the prompt wrote no session state");
    assert!(!own_old.exists(), "the session's own old leftover stayed");
    assert!(own_fresh.exists(), "a fresh leftover was removed");
    assert!(
        others_recent.exists(),
        "another session's recent leftover was removed"
    );
    assert!(
        !others_ancient.exists(),
        "a leftover no writer has touched for two days stayed"
    );
}

/// The session start tells the out-of-credits notice too, once: it marked
/// the notice told before it printed its text. A text that is never printed
/// (the editor has gone and the write fails; a kill or crash between the
/// two) left the notice told and nobody told. It is marked told only once
/// the text that carries it is out, so the next session start tells it.
#[test]
fn a_session_start_that_could_not_print_the_credit_notice_leaves_it_untold() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let holds = state.join("ingest-credit-holds.json");
    let now = chrono::Utc::now();
    std::fs::write(
        &holds,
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
    let told = || {
        let file: Value = serde_json::from_slice(&std::fs::read(&holds).unwrap()).unwrap();
        !file["holds"][0]["notified_at"].is_null()
    };
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let input = json!({
        "session_id": "credit-session",
        "cwd": root,
        "hook_event_name": "SessionStart",
        "source": "startup",
    });

    // The editor has gone: nobody reads the hook's output.
    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["hook", "session-start", "--contextstream-managed-hook=v1"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", home.path().join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let _ = child.wait().unwrap();
    assert!(
        !told(),
        "a session start that printed nothing marked the credit notice told: {}",
        std::fs::read_to_string(&holds).unwrap()
    );

    let (second, _) = hook_in(home.path(), &root, &api_url, &[], "session-start", &input);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let text = String::from_utf8_lossy(&second.stdout);
    assert!(
        text.contains("is paused because your account is out of credits"),
        "the next session start did not tell the notice: {text}"
    );
    assert!(told(), "{}", std::fs::read_to_string(&holds).unwrap());
}

// ----------------------------------------------------------------------------
// Second look (2026-12-10): what each client's answer carries, and what the
// least budget leaves the hook.
// ----------------------------------------------------------------------------

/// A credit hold nobody was told about yet, for the project `bound_checkout`
/// binds, in the holds file under `state`.
fn untold_credit_hold(state: &Path) -> std::path::PathBuf {
    std::fs::create_dir_all(state).unwrap();
    let holds = state.join("ingest-credit-holds.json");
    let now = chrono::Utc::now();
    std::fs::write(
        &holds,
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
    holds
}

/// Whether the hold in `holds` is marked told.
fn credit_told(holds: &Path) -> bool {
    let file: Value = serde_json::from_slice(&std::fs::read(holds).unwrap()).unwrap();
    !file["holds"][0]["notified_at"].is_null()
}

/// Cursor's prompt hook answers `{"continue": true}` and Windsurf's answers
/// nothing at all: neither can carry text to the agent or the person
/// (`editor_line`). The out-of-credits notice is told once and then never
/// again, so a prompt there must not mark it told: it waits for an answer
/// that carries it (Cursor's session start, or a Claude Code prompt in the
/// same project), which then tells it.
#[test]
fn review2_a_prompt_answer_that_carries_no_text_does_not_tell_the_credit_notice() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let holds = untold_credit_hold(&home.path().join(".contextstream"));
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");

    let cursor = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": "cursor-session",
        "workspace_roots": [root],
        "prompt": "Explain this module.",
    });
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &cursor,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(printed(&output), json!({ "continue": true }));
    assert!(
        !credit_told(&holds),
        "Cursor's prompt answered {} and the credit notice is marked told",
        printed(&output)
    );

    let windsurf = json!({
        "hook_event_name": "pre_user_prompt",
        "trajectory_id": "windsurf-session",
        "cwd": root,
        "prompt": "Explain this module.",
    });
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &windsurf,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !credit_told(&holds),
        "Windsurf's prompt printed nothing and the credit notice is marked told"
    );

    // An answer that carries it tells it, once.
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &claude_prompt(&root, "claude-session"),
    );
    let context = context_of(&output).unwrap_or_default();
    assert!(
        context.contains("out of credits"),
        "the Claude Code prompt did not tell the notice: {}",
        printed(&output)
    );
    assert!(credit_told(&holds));
}

/// `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` takes 500 to 4500, and the hook
/// stops every wait 500 ms (`ANSWER_MARGIN`) before its deadline. At the
/// least budget it takes, every wait ends before it begins: an API that
/// answers at once is never asked, and every prompt gets the empty answer.
/// A budget the variable takes must leave the hook time to fetch a quick
/// answer.
#[test]
fn review2_the_least_budget_the_hook_takes_still_fetches_a_quick_context() {
    // The deadline starts at process creation. Under contention even a
    // loopback server can lose most of the budget before it is scheduled.
    // Give only a slow, empty answer another fresh process. A fast empty
    // answer (the regression), wrong context or process error fails at once.
    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let budget = Duration::from_millis(500);
    let budget_ms = budget.as_millis().to_string();
    let mut empty = Vec::new();
    for _ in 0..3 {
        if !empty.is_empty() {
            // Back off with jitter between processes so parallel probes do
            // not all compete again. Each hook still has its original budget.
            let window = budget.as_millis() << empty.len();
            let delay = uuid::Uuid::new_v4().as_u128() % window;
            std::thread::sleep(Duration::from_millis(delay as u64));
        }
        let home = tempfile::tempdir().unwrap();
        let (output, took) = prompt(
            home.path(),
            &api_url,
            &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", &budget_ms)],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if context_of(&output).is_some_and(|context| context.contains("[DEADLINE_PROBE]")) {
            return;
        }
        let answer = printed(&output);
        assert!(
            answer == json!({}) && output.stderr.is_empty() && took >= budget / 2,
            "the prompt printed {answer} after {took:?} with the least budget"
        );
        empty.push(took);
    }
    panic!("no quick context at the least budget, empty answers after {empty:?}");
}

/// The prompt reaches the session's transcript queue whatever the hook's
/// deadline leaves for sending it: the capture runs on a thread of its own,
/// and the process ends once the hook has answered. At the least budget the
/// hook answers at once, and the thread that queues the prompt must not be
/// cut before it has queued it.
#[test]
fn review2_a_prompt_answered_at_once_still_reaches_the_transcript_queue() {
    use sha2::{Digest, Sha256};
    let api_url = silent_api();
    let mut missed = Vec::new();
    for attempt in 0..5 {
        let home = tempfile::tempdir().unwrap();
        let (output, took) = prompt(
            home.path(),
            &api_url,
            &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "500")],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let queue = home
            .path()
            .join(".contextstream/transcript-hook-state")
            .join(format!(
                "{}.json",
                hex::encode(Sha256::digest(b"deadline-session"))
            ));
        let queued = std::fs::read_to_string(&queue).unwrap_or_default();
        if !queued.contains("Explain this module.") {
            missed.push(format!("attempt {attempt}: answered after {took:?}"));
        }
    }
    assert!(
        missed.is_empty(),
        "the prompt never reached the transcript queue: {missed:?}"
    );
}

// ----------------------------------------------------------------------------
// Third round (2026-12-10): the second review's should-fixes.
// ----------------------------------------------------------------------------

/// An API that answers `/tasks/agents/auto` with automatic runs on and the
/// Dependency Upgrader granted, and every other request at once with
/// `context`.
fn api_with_agents(context: &'static str) -> String {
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
                let text = String::from_utf8_lossy(&head).to_string();
                let length = text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                let _ = stream.read_exact(&mut body);
                let path = text.split_whitespace().nth(1).unwrap_or_default();
                let body = if path.contains("/tasks/agents/auto") {
                    json!({"success": true, "data": {
                        "auto_run": {"mcp": true, "contextcode": "off", "per_run_credit_limit": 2500},
                        "blocked": null,
                        "agents": [{
                            "id": "dependency-upgrader",
                            "name": "Dependency Upgrader",
                            "job": "Upgrades a public GitHub repo within its semver ranges and runs its tests; when the upgrade breaks them, fixes the project's code.",
                            "enabled": true,
                            "scopes_ok": true,
                            "inputs_required": ["repo_url"],
                        }],
                    }})
                    .to_string()
                } else {
                    json!({ "data": { "context": context } }).to_string()
                };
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

/// The agents the shared ledger (`~/.contextstream/agents-auto/ledger.json`,
/// one per person and machine) holds as suggested.
fn agents_suggested(home: &Path) -> Vec<String> {
    let ledger = home.join(".contextstream/agents-auto/ledger.json");
    std::fs::read(&ledger)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|ledger| ledger.get("suggested").and_then(Value::as_object).cloned())
        .map(|suggested| suggested.keys().cloned().collect())
        .unwrap_or_default()
}

/// Review 2's should-fix S2: a ContextAgents suggestion is recorded in a
/// ledger shared per person and workspace on the machine, and a recorded
/// one is not suggested again for 30 minutes, in any client. Cursor's
/// prompt answer only lets the prompt go on and Windsurf's is its exit code:
/// a suggestion their prompt fits is never shown there, and must not be
/// recorded, or that person's Claude Code sessions do not get it either.
#[test]
fn a_prompt_answer_that_carries_no_text_does_not_use_up_a_contextagents_suggestion() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    git(
        &root,
        &["remote", "add", "origin", "https://github.com/acme/api.git"],
    );
    let api_url = api_with_agents("[DEADLINE_PROBE] context from the API");
    let words = "upgrade the deps and make tests pass";

    let windsurf = json!({
        "hook_event_name": "pre_user_prompt",
        "trajectory_id": "windsurf-session",
        "cwd": root,
        "prompt": words,
    });
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &windsurf,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        agents_suggested(home.path()).is_empty(),
        "Windsurf's prompt printed nothing and the ledger holds {:?} as suggested",
        agents_suggested(home.path())
    );

    let cursor = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": "cursor-session",
        "workspace_roots": [root],
        "prompt": words,
    });
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &cursor,
    );
    assert_eq!(printed(&output), json!({ "continue": true }));
    assert!(
        agents_suggested(home.path()).is_empty(),
        "Cursor's prompt answered {} and the ledger holds {:?} as suggested",
        printed(&output),
        agents_suggested(home.path())
    );

    // The same request in Claude Code shows the suggestion, and records it.
    let mut claude = claude_prompt(&root, "claude-session");
    claude["prompt"] = words.into();
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &claude,
    );
    let context = context_of(&output).unwrap_or_default();
    assert!(
        context.contains("agent=\"dependency-upgrader\""),
        "the Claude Code prompt was not given the suggestion: {}",
        printed(&output)
    );
    assert_eq!(agents_suggested(home.path()).len(), 1);
}

/// Review 2's should-fix S3: a hook that answers by itself may still have
/// work after its answer (records waiting for another hook's lock, a helper
/// thread inside a disk wait). The client waits for the hook's output to
/// close, so the hook must let go of it as soon as its answer is printed,
/// as the deadline already did. Here another hook holds the session's
/// state, so the answer's records wait for it after the print: the pipes
/// must close well before the process ends.
#[test]
fn a_hook_that_answers_by_itself_lets_go_of_its_output_before_it_ends() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let api_url = quick_api(CONTEXT_WITH_NOTICE);
    let state = mid_run_state(home.path(), "pipes-session");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.with_extension("lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();

    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args([
            "hook",
            "user-prompt-submit",
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", home.path().join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(claude_prompt(&root, "pipes-session").to_string().as_bytes())
        .unwrap();
    let until_closed = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            (bytes, started.elapsed())
        })
    };
    let stdout = until_closed(Box::new(child.stdout.take().unwrap()));
    let stderr = until_closed(Box::new(child.stderr.take().unwrap()));
    let status = child.wait().unwrap();
    let ended = started.elapsed();
    let (printed_bytes, stdout_closed) = stdout.join().unwrap();
    let (_, stderr_closed) = stderr.join().unwrap();
    drop(lock);

    assert!(status.success());
    let answer: Value = serde_json::from_slice(&printed_bytes).unwrap();
    assert!(
        answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .is_some_and(|context| context.contains("[DEADLINE_PROBE]")),
        "{answer}"
    );
    for (pipe, closed) in [("stdout", stdout_closed), ("stderr", stderr_closed)] {
        assert!(
            closed + Duration::from_millis(300) <= ended,
            "{pipe} closed after {closed:?}, the process ended after {ended:?}: \
             the client waited for the records the hook made after its answer"
        );
    }
}

/// The transcript's send is cut by the prompt hook's own deadline (here an
/// API that takes the request and never answers, and a budget of 1 s that
/// leaves the send most of it). That is no failure of the API: the prompt
/// waits in the queue for the next hook with no try counted against it (a
/// message is dropped after 12), and nothing is written to stderr, where
/// the client reads that something went wrong. (The request's own timeout
/// ends with the hook's time: which of the two is seen first is a race, so
/// the prompt is sent sixteen times: on MachineStream one in about sixteen
/// counted the try.)
#[test]
fn a_transcript_send_the_deadline_cuts_is_not_counted_as_a_failure() {
    use sha2::{Digest, Sha256};
    let api_url = silent_api();
    let mut counted = Vec::new();
    for attempt in 0..16 {
        let home = tempfile::tempdir().unwrap();
        let (output, took) = prompt(
            home.path(),
            &api_url,
            &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "1000")],
        );
        assert!(output.status.success());
        assert_eq!(printed(&output), json!({}));
        let queue = home
            .path()
            .join(".contextstream/transcript-hook-state")
            .join(format!(
                "{}.json",
                hex::encode(Sha256::digest(b"deadline-session"))
            ));
        let queued: Value =
            serde_json::from_slice(&std::fs::read(&queue).unwrap_or_default()).unwrap_or_default();
        let pending = &queued["pending"][0];
        assert_eq!(
            pending["content"], "Explain this module.",
            "the prompt is not queued: {queued}"
        );
        let tries = pending["attempts"].as_u64().unwrap_or(0);
        if tries != 0 || !output.stderr.is_empty() {
            counted.push(format!(
                "attempt {attempt} after {took:?}: {tries} tries, stderr {:?}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    assert!(
        counted.is_empty(),
        "a send the deadline cut counted as a failure: {counted:#?}"
    );
}

/// The session states the mid-run notices keep under `home` that name the
/// notice `id` as delivered.
fn notice_delivered_in(home: &Path, id: &str) -> Vec<String> {
    let folder = home.join(".contextstream").join("mid-run-notices");
    let Ok(entries) = std::fs::read_dir(&folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let state: Value = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            let delivered = state["delivered_notice_ids"].as_array()?;
            delivered
                .iter()
                .any(|delivered| delivered == id)
                .then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect()
}

/// Review 2's nit: Cursor's prompt answer only lets the prompt go on and
/// Windsurf's is its exit code, so a coordination notice in the API's
/// context is never shown there. It must not count as delivered, or a
/// mid-run poll for that session would never show it.
#[test]
fn a_notice_in_a_prompt_answer_that_carries_no_text_is_not_counted_as_delivered() {
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let api_url = quick_api(CONTEXT_WITH_NOTICE);

    let windsurf = json!({
        "hook_event_name": "pre_user_prompt",
        "trajectory_id": "windsurf-session",
        "cwd": root,
        "prompt": "Explain this module.",
    });
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &windsurf,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        notice_delivered_in(home.path(), NOTICE_ID),
        Vec::<String>::new(),
        "Windsurf's prompt printed nothing and the notice counts as delivered"
    );

    let cursor = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": "cursor-session",
        "workspace_roots": [root],
        "prompt": "Explain this module.",
    });
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &cursor,
    );
    assert_eq!(printed(&output), json!({ "continue": true }));
    assert_eq!(
        notice_delivered_in(home.path(), NOTICE_ID),
        Vec::<String>::new(),
        "Cursor's prompt answered {} and the notice counts as delivered",
        printed(&output)
    );

    // The same context in Claude Code is shown, and counts as delivered.
    let (output, _) = hook_in(
        home.path(),
        &root,
        &api_url,
        &[],
        "user-prompt-submit",
        &claude_prompt(&root, "claude-session"),
    );
    let context = context_of(&output).unwrap_or_default();
    assert!(
        context.contains(NOTICE_ID),
        "the Claude Code prompt was not shown the notice: {}",
        printed(&output)
    );
    assert_eq!(notice_delivered_in(home.path(), NOTICE_ID).len(), 1);
}

/// Review 2's nit: the prompt hook's records run in order after its print,
/// and the credit notice's record holds the holds file's lock from the read
/// to its mark. The sync bridge waits for that lock with no limit, and for
/// Codex the records before it wait for the session's state with no limit
/// too. Here another hook holds the session's state: the notice must be
/// marked told, and the holds file let go, while the hook still waits for it.
#[test]
fn the_credit_notice_is_marked_before_the_records_that_wait_for_other_hooks() {
    use std::io::BufRead;
    // A scratch folder (under /tmp): Codex's hook does not note the
    // session's checkout in its state before the answer, so the held state
    // stops only the records after the print.
    let home = tempfile::Builder::new()
        .prefix("credit-order")
        .tempdir_in("/tmp")
        .unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let state = home.path().join(".contextstream");
    let holds = untold_credit_hold(&state);
    let session_lock = mid_run_state(home.path(), "codex-session").with_extension("lock");
    std::fs::create_dir_all(session_lock.parent().unwrap()).unwrap();
    let session_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(session_lock)
        .unwrap();
    fs2::FileExt::lock_exclusive(&session_lock).unwrap();

    let api_url = quick_api(CONTEXT_WITH_NOTICE);
    let codex = json!({
        "session_id": "codex-session",
        "turn_id": "codex-turn-1",
        "model": "gpt-6.1-sol",
        "cwd": root,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Explain this module.",
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args([
            "hook",
            "user-prompt-submit",
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", home.path().join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(codex.to_string().as_bytes())
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(stdout).read_line(&mut line);
        let _ = line_tx.send(line);
    });
    let answer = line_rx.recv_timeout(Duration::from_secs(10));
    let answer = match answer {
        Ok(answer) => answer,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the prompt hook printed nothing in 10 s");
        }
    };
    assert!(
        answer.contains("[CONTEXTSTREAM_NOTICE]") && answer.contains(NOTICE_ID),
        "the prompt hook did not print the credit notice and the API's notice: {answer}"
    );

    // The hook printed; now its records run, and the session's state is
    // held. The holds file must be let go meanwhile, with the notice told.
    let holds_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".ingest-credit-holds.json.lock"))
        .unwrap();
    let asked = Instant::now();
    let mut free = false;
    while asked.elapsed() < Duration::from_secs(2) {
        if fs2::FileExt::try_lock_exclusive(&holds_lock).is_ok() {
            free = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let still_waiting = child.try_wait().unwrap().is_none();
    let told = credit_told(&holds);
    drop(holds_lock);
    drop(session_lock);
    let ended = child.wait().unwrap();
    assert!(
        still_waiting,
        "the hook did not wait for the session's state: the setup no longer reaches its records"
    );
    assert!(
        free,
        "the hook kept the credit holds file's lock while it waited for another hook"
    );
    assert!(told, "the printed credit notice was not marked told first");
    assert!(ended.success());
    assert!(credit_told(&holds));
}

/// How the API answers one coaching send.
#[derive(Clone, Copy, Debug)]
enum CoachingAnswer {
    /// Taken, never answered.
    Never,
    /// A proxy's error page: 502, HTML.
    BadGateway,
    /// The server has the turn.
    Taken,
}

/// An API that answers every request at once with `context`, and the
/// coaching sends in turn as `answers` says (the last answer for the rest).
/// Also gives the coaching sends' bodies, in the order they came.
fn coaching_api(
    context: &'static str,
    answers: &'static [CoachingAnswer],
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let sends: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = sends.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut buffer = [0u8; 8192];
                let (end, length) = loop {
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
                            break (end, length);
                        }
                    }
                };
                let text = String::from_utf8_lossy(&request[..end]).to_string();
                let path = text.split_whitespace().nth(1).unwrap_or_default();
                let (status, kind, body) = if path.starts_with("/api/v1/context/coaching") {
                    let sent: Value = serde_json::from_slice(&request[end + 4..end + 4 + length])
                        .unwrap_or_default();
                    let answer = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(sent);
                        answers[(seen.len() - 1).min(answers.len() - 1)]
                    };
                    match answer {
                        CoachingAnswer::Never => {
                            std::thread::sleep(Duration::from_secs(120));
                            return;
                        }
                        CoachingAnswer::BadGateway => (
                            "502 Bad Gateway",
                            "text/html",
                            "<html><body><h1>502 Bad Gateway</h1></body></html>".to_string(),
                        ),
                        CoachingAnswer::Taken => (
                            "200 OK",
                            "application/json",
                            json!({ "data": { "accepted": true } }).to_string(),
                        ),
                    }
                } else {
                    (
                        "200 OK",
                        "application/json",
                        json!({ "data": { "context": context } }).to_string(),
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (url, sends)
}

/// A coaching state under `home` holding `reply` for the session
/// `deadline-session`, as its third turn.
fn kept_coaching_reply(home: &Path, reply: &str) -> std::path::PathBuf {
    let state = home.join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let kept = state.join("coaching-turns.json");
    std::fs::write(
        &kept,
        serde_json::to_vec(&json!({
            "sessions": {
                "deadline-session": {
                    "pending_reply": reply,
                    "turns": 3,
                    "updated_at": chrono::Utc::now().to_rfc3339(),
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    kept
}

/// Review 2's nit: a coaching send the API answered with an error page (a
/// proxy's 502, not JSON) counted as "the server has it", and the reply
/// was cleared. The server never had it: the reply must stay for the next
/// prompt.
#[test]
fn a_coaching_send_answered_with_an_error_page_is_kept() {
    let home = tempfile::tempdir().unwrap();
    let reply = "I moved the retry policy to config/retry.toml.";
    let kept = kept_coaching_reply(home.path(), reply);
    let (api_url, sends) = coaching_api(
        "[DEADLINE_PROBE] context from the API",
        &[CoachingAnswer::BadGateway, CoachingAnswer::Taken],
    );
    let (output, _) = prompt(
        home.path(),
        &api_url,
        &[("CONTEXTSTREAM_COACHING_TURNS", "1")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        sends.lock().unwrap().len(),
        1,
        "the prompt hook did not send the kept reply"
    );
    let after = std::fs::read_to_string(&kept).unwrap_or_default();
    assert!(
        after.contains("config/retry.toml"),
        "the API answered 502 and the reply was cleared: {after}"
    );

    // The next prompt sends it again; the server has it, and it is cleared.
    let (output, _) = prompt(
        home.path(),
        &api_url,
        &[("CONTEXTSTREAM_COACHING_TURNS", "1")],
    );
    assert!(output.status.success());
    assert_eq!(sends.lock().unwrap().len(), 2);
    let after = std::fs::read_to_string(&kept).unwrap_or_default();
    assert!(
        !after.contains("config/retry.toml"),
        "the server has the reply and it is still kept: {after}"
    );
}

/// Review 2's nit: a coaching send the API took but answered only after
/// the deadline left the reply kept, and the next prompt sent it again
/// under the same turn number with its own message: one turn, two
/// different pairs. A send that did not settle goes again as it was first
/// sent, with the message it was paired with.
#[test]
fn a_coaching_send_the_deadline_cut_goes_again_as_it_was_first_sent() {
    let home = tempfile::tempdir().unwrap();
    let reply = "I moved the retry policy to config/retry.toml.";
    let kept = kept_coaching_reply(home.path(), reply);
    let (api_url, sends) = coaching_api(
        "[DEADLINE_PROBE] context from the API",
        &[CoachingAnswer::Never, CoachingAnswer::Taken],
    );
    let env = [
        ("CONTEXTSTREAM_COACHING_TURNS", "1"),
        ("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "1500"),
    ];
    let mut first = claude_prompt(home.path(), "deadline-session");
    first["prompt"] = "Why is the retry policy in the code?".into();
    let (output, _) = hook_in(
        home.path(),
        home.path(),
        &api_url,
        &env,
        "user-prompt-submit",
        &first,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(sends.lock().unwrap().len(), 1, "the reply was not sent");
    assert!(std::fs::read_to_string(&kept)
        .unwrap_or_default()
        .contains("config/retry.toml"));

    // No Stop came between: the next prompt sends the same turn again.
    let mut second = claude_prompt(home.path(), "deadline-session");
    second["prompt"] = "Now add a test for it.".into();
    let (output, _) = hook_in(
        home.path(),
        home.path(),
        &api_url,
        &env,
        "user-prompt-submit",
        &second,
    );
    assert!(output.status.success());
    let sends = sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 2, "the kept reply was not sent again");
    assert_eq!(
        sends[1], sends[0],
        "the turn went again paired with another message"
    );
    assert_eq!(
        sends[0]["user_message"],
        "Why is the retry policy in the code?"
    );
    assert_eq!(sends[0]["turn_number"], 3);
    assert!(
        !std::fs::read_to_string(&kept)
            .unwrap_or_default()
            .contains("config/retry.toml"),
        "the server has the reply and it is still kept"
    );
}

/// Review 2's nit: `prompt-state.json` (the context gate's state, every
/// session's in one file) was written in place, so a hook that ended
/// mid-write left it empty or cut, and every session's gate fell open.
/// Here the hook may not write a file past 8 KiB (`RLIMIT_FSIZE`; a full
/// disk or a kill cuts a write the same way): its rewrite of a larger state
/// ends it, and the state the other sessions read must still be whole.
#[test]
fn a_hook_ended_while_writing_the_context_gates_state_leaves_it_whole() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let workspaces: serde_json::Map<String, Value> = (0..200)
        .map(|index| {
            (
                format!("/work/other-{index:03}"),
                json!({ "require_context": true, "require_init": false, "updated_at": now }),
            )
        })
        .collect();
    let gate = state.join("prompt-state.json");
    std::fs::write(
        &gate,
        serde_json::to_vec_pretty(&json!({ "workspaces": workspaces })).unwrap(),
    )
    .unwrap();
    assert!(std::fs::metadata(&gate).unwrap().len() > 16 * 1024);

    let api_url = quick_api("[DEADLINE_PROBE] context from the API");
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args([
            "hook",
            "user-prompt-submit",
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", home.path().join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only signal and setrlimit, async-signal-safe, between fork
    // and exec. A write past the limit ends the process (the default for
    // SIGXFSZ, which the runner may have set to be ignored).
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            let limit = libc::rlimit {
                rlim_cur: 8 * 1024,
                rlim_max: 8 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            claude_prompt(home.path(), "gate-session")
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGXFSZ),
        "the hook did not end on a write past the limit (the setup no longer reaches it): {:?} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let after = std::fs::read(&gate).unwrap();
    let after: Value = serde_json::from_slice(&after).unwrap_or_else(|error| {
        panic!(
            "the context gate's state is cut ({error}), {} bytes left",
            after.len()
        )
    });
    let kept = after["workspaces"].as_object().cloned().unwrap_or_default();
    for index in 0..200 {
        let other = format!("/work/other-{index:03}");
        assert_eq!(
            kept.get(&other)
                .map(|entry| entry["require_context"].clone()),
            Some(json!(true)),
            "the gate of {other} fell open"
        );
    }
}

/// Review 2's nit: only the mid-run notices' state swept the copies a hook
/// ended between the write and the rename leaves (`<state>.<uuid>.tmp`).
/// The others a prompt writes kept theirs for good: the credit holds
/// (`.ingest-credit-holds.json.<pid>.<uuid>.tmp`), coaching's state, the
/// transcript queue, and now the context gate's state. Each file's own
/// copies older than an hour go when it is next written; a fresh one stays,
/// its writer may be at work.
#[test]
fn the_prompts_state_files_sweep_their_own_old_leftover_copies() {
    use sha2::{Digest, Sha256};
    let home = tempfile::tempdir().unwrap();
    let root = bound_checkout(&home.path().join("repo"));
    let state = home.path().join(".contextstream");
    let holds = untold_credit_hold(&state);
    let coaching = kept_coaching_reply(
        home.path(),
        "I moved the retry policy to config/retry.toml.",
    );
    let queue_dir = state.join("transcript-hook-state");
    std::fs::create_dir_all(&queue_dir).unwrap();
    let queue = queue_dir.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(b"deadline-session"))
    ));
    let gate = state.join("prompt-state.json");
    let copy = |path: String, age: Duration| {
        std::fs::write(&path, b"{\"cut").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        std::path::PathBuf::from(path)
    };
    let hour_and_more = Duration::from_secs(2 * 60 * 60);
    let mut old = Vec::new();
    let mut fresh = Vec::new();
    for age in [hour_and_more, Duration::ZERO] {
        let copies = [
            copy(
                format!(
                    "{}/.ingest-credit-holds.json.{}.{}.tmp",
                    state.display(),
                    std::process::id(),
                    uuid::Uuid::new_v4()
                ),
                age,
            ),
            copy(
                format!("{}.{}.tmp", coaching.display(), uuid::Uuid::new_v4()),
                age,
            ),
            copy(
                format!("{}.{}.tmp", queue.display(), uuid::Uuid::new_v4()),
                age,
            ),
            copy(
                format!("{}.{}.tmp", gate.display(), uuid::Uuid::new_v4()),
                age,
            ),
        ];
        if age.is_zero() {
            fresh.extend(copies);
        } else {
            old.extend(copies);
        }
    }

    let (api_url, sends) = coaching_api(
        "[DEADLINE_PROBE] context from the API",
        &[CoachingAnswer::Taken],
    );
    let (output, _) = prompt_in(
        home.path(),
        &root,
        &api_url,
        &[("CONTEXTSTREAM_COACHING_TURNS", "1")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Each state was written.
    assert!(credit_told(&holds), "the credit notice was not marked told");
    assert_eq!(sends.lock().unwrap().len(), 1, "the reply was not sent");
    assert!(
        !std::fs::read_to_string(&coaching)
            .unwrap_or_default()
            .contains("config/retry.toml"),
        "the coaching reply was not settled"
    );
    // (The API took the prompt at once, so the queue is written and empty.)
    assert!(queue.exists(), "the transcript queue was not written");
    assert!(gate.exists(), "the context gate's state was not written");

    let stayed: Vec<_> = old.iter().filter(|copy| copy.exists()).collect();
    assert!(stayed.is_empty(), "old leftover copies stayed: {stayed:#?}");
    let removed: Vec<_> = fresh.iter().filter(|copy| !copy.exists()).collect();
    assert!(
        removed.is_empty(),
        "fresh copies were removed: {removed:#?}"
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
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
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

/// Review 2's nit: the deadline counted from `handle()`, after exec, the
/// binary's page-in, the command line and the runtime. On a stalled disk
/// those take seconds, and none of it was counted: the answer came that
/// much past the deadline, and the client's 5 s. The deadline counts from
/// the process's start.
#[cfg(target_os = "linux")]
#[test]
fn the_prompt_hooks_deadline_counts_from_its_process_start() {
    let home = tempfile::tempdir().unwrap();
    let api_url = silent_api();
    let (printed, took) = late_hook(
        home.path(),
        home.path(),
        &api_url,
        &[("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "2000")],
        "user-prompt-submit",
        &claude_prompt(home.path(), "late-session"),
    );
    assert_eq!(printed.trim(), "{}", "the hook printed {printed:?}");
    assert!(
        took < Duration::from_millis(2_500),
        "the answer came {took:?} after the process began, past its 2 s deadline"
    );
}
