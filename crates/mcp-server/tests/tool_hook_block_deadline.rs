//! The tool-call hook's deadline never turns one of the hook's own blocks
//! into an allow.
//!
//! The released hook (1.0.164) had no deadline of its own: a block it
//! decided between 3 s and the client's 5 s was the answer, and the call did
//! not run. The hook now answers by its deadline (3 s unless set), so a call
//! one of its rules can still block waits for that rule before its deadline
//! starts: the init gate, the two plan checks, the handoff-file and
//! auto-memory guards, and the index warm-up stop. The deadline covers only
//! what cannot turn the allow into a block.
//!
//! Each test makes the step before the rule's decision slow, once (a FIFO
//! that answers at 1.5 s; every later read finds a plain file), with a 0.8 s
//! budget, in Claude Code and in Cursor. The rule's block must be the
//! printed answer. Self-contained, so that it runs on the released code too,
//! where it passes.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BUDGET_ENV: &str = "CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS";
/// When the slow step answers: past the 0.8 s budget, well before 5 s.
const LATE: Duration = Duration::from_millis(1_500);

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

struct Ran {
    stdout: String,
    stderr: String,
    exit: Option<i32>,
    took: Duration,
}

impl Ran {
    fn answer(&self) -> Value {
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|error| panic!("not one JSON answer ({error}): {:?}", self.stdout))
    }
}

/// Run `contextstream-mcp hook pre-tool-use` with `input` in `cwd`, under
/// `home`, with a tool-call budget of 0.8 s. The clock starts before the
/// process does, as the hook's own does. A hook still running after 8 s is
/// killed.
fn tool_hook(home: &Path, cwd: &Path, input: &Value) -> Ran {
    let api_url = quick_api();
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", "pre-tool-use"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .env(BUDGET_ENV, "800")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let exit = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if started.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ran {
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
        exit,
        took: started.elapsed(),
    }
}

fn make_fifo(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
}

/// Make `path` a file on a disk that is slow once: its first read waits
/// until `answers_after` has passed and then reads `content`; every read
/// after it finds `content` at once. (A FIFO, with a plain file put in its
/// place just before the first read is answered.)
fn slow_once(path: &Path, answers_after: Duration, content: Vec<u8>) {
    use std::os::unix::fs::OpenOptionsExt;
    make_fifo(path);
    let plain = path.with_file_name(format!(
        "{}.slow-once",
        path.file_name().unwrap().to_string_lossy()
    ));
    std::fs::write(&plain, &content).unwrap();
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        std::thread::sleep(answers_after);
        // Answer once a reader waits on it; give up once no hook will.
        let until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < until {
            if let Ok(mut writer) = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
            {
                let _ = std::fs::rename(&plain, &path);
                let _ = writer.write_all(&content);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

/// A home with a folder to work in, holding one source file.
fn home_and_folder() -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    (home, cwd)
}

#[derive(Clone, Copy, Debug)]
enum Client {
    ClaudeCode,
    Cursor,
}

const CLIENTS: [Client; 2] = [Client::ClaudeCode, Client::Cursor];

/// `client` about to call `tool` with `tool_input` in `cwd`, in the session
/// `session`.
fn call(client: Client, cwd: &Path, session: &str, tool: &str, tool_input: Value) -> Value {
    match client {
        Client::ClaudeCode => json!({
            "session_id": session,
            "hook_event_name": "PreToolUse",
            "cwd": cwd,
            "tool_name": tool,
            "tool_input": tool_input,
        }),
        Client::Cursor => json!({
            "hook_event_name": "preToolUse",
            "conversation_id": session,
            "workspace_roots": [cwd],
            "tool_name": tool,
            "tool_input": tool_input,
        }),
    }
}

/// Whether the hook's answer denies the call with a reason that says `why`.
fn denied(client: Client, ran: &Ran, why: &str) -> bool {
    let answer = ran.answer();
    let (decision, reason) = match client {
        Client::ClaudeCode => (
            &answer["hookSpecificOutput"]["permissionDecision"],
            &answer["hookSpecificOutput"]["permissionDecisionReason"],
        ),
        Client::Cursor => (&answer["permission"], &answer["agent_message"]),
    };
    decision == "deny" && reason.as_str().is_some_and(|reason| reason.contains(why))
}

/// Run the hook: what is wrong with its answer when it is not the block
/// that says `why`.
fn not_blocked(
    client: Client,
    home: &Path,
    cwd: &Path,
    input: &Value,
    kind: &str,
    why: &str,
) -> Option<String> {
    let ran = tool_hook(home, cwd, input);
    (ran.exit != Some(0) || !denied(client, &ran, why)).then(|| {
        format!(
            "{client:?}: the {kind} decided its block past the deadline, and the hook answered {:?} (exit {:?}, stderr {:?}) after {:?}",
            ran.stdout.trim(),
            ran.exit,
            ran.stderr.trim(),
            ran.took
        )
    })
}

/// Every client's failure, together.
fn assert_none(failures: Vec<String>) {
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `~/.contextstream/prompt-state.json`, slow once, with no folder's entry
/// or with `entry` for the folder `cwd`.
fn slow_prompt_state(home: &Path, cwd: &Path, entry: Option<Value>) {
    let workspaces = match entry {
        Some(mut entry) => {
            entry["updated_at"] = json!(chrono::Utc::now().to_rfc3339());
            json!({ cwd.to_str().unwrap(): entry })
        }
        None => json!({}),
    };
    slow_once(
        &home.join(".contextstream/prompt-state.json"),
        LATE,
        json!({ "workspaces": workspaces }).to_string().into_bytes(),
    );
}

/// The init gate: the session started and has not called `init`, so the
/// hook denies another MCP tool. Its state answers from a slow disk past
/// the deadline. Claude Code keeps the gate by session
/// (`session-init-state.json`), Cursor by folder (`prompt-state.json`).
#[test]
fn an_init_gate_block_decided_past_the_deadline_is_the_answer() {
    use sha2::Digest;
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        match client {
            Client::ClaudeCode => {
                let key = hex::encode(sha2::Sha256::digest(b"init-session"));
                let state = json!({ "sessions": { key: {
                    "require_init": true,
                    "context_tip_shown": false,
                    "updated_at": chrono::Utc::now().to_rfc3339(),
                } } });
                slow_once(
                    &home.path().join(".contextstream/session-init-state.json"),
                    LATE,
                    state.to_string().into_bytes(),
                );
            }
            Client::Cursor => slow_prompt_state(
                home.path(),
                &cwd,
                Some(json!({ "require_init": true, "require_context": false })),
            ),
        }
        let input = call(
            client,
            &cwd,
            "init-session",
            "mcp__github__list_issues",
            json!({ "repo": "acme/api" }),
        );
        failures.extend(not_blocked(
            client,
            home.path(),
            &cwd,
            &input,
            "init gate",
            "First call required for this session",
        ));
    }
    assert_none(failures);
}

/// A plan saved as a generic event is denied, with the call that saves a
/// real plan. The prompt state (whether `context(...)` is still owed, which
/// would let the call through with a tip first) answers past the deadline.
#[test]
fn a_plan_saved_as_an_event_block_decided_past_the_deadline_is_the_answer() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        slow_prompt_state(home.path(), &cwd, None);
        let input = call(
            client,
            &cwd,
            "plan-event-session",
            "mcp__contextstream__session",
            json!({
                "action": "capture",
                "event_type": "plan",
                "title": "Release plan",
                "content": "1. Tag. 2. Publish.",
            }),
        );
        failures.extend(not_blocked(
            client,
            home.path(),
            &cwd,
            &input,
            "plan event check",
            "Do not save plans as generic events",
        ));
    }
    assert_none(failures);
}

/// A plan captured without structured steps is denied. The prompt state
/// answers past the deadline.
#[test]
fn a_thin_plan_block_decided_past_the_deadline_is_the_answer() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        slow_prompt_state(home.path(), &cwd, None);
        let input = call(
            client,
            &cwd,
            "thin-plan-session",
            "mcp__contextstream__session",
            json!({ "action": "capture_plan", "title": "Release plan" }),
        );
        failures.extend(not_blocked(
            client,
            home.path(),
            &cwd,
            &input,
            "plan quality check",
            "capture_plan requires structured steps",
        ));
    }
    assert_none(failures);
}

/// The person asked for a handoff to the next agent, and the agent writes
/// `HANDOFF.md` instead of the ContextStream handoff: denied. The prompt
/// state, read on the way to the write guard, answers past the deadline.
#[test]
fn a_handoff_file_block_decided_past_the_deadline_is_the_answer() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        let transcript = home.path().join("transcript.jsonl");
        let record = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "Please prepare a handoff for the next agent." }],
            },
        });
        std::fs::write(&transcript, format!("{record}\n")).unwrap();
        slow_prompt_state(home.path(), &cwd, None);
        let mut input = call(
            client,
            &cwd,
            "handoff-session",
            "Write",
            json!({
                "file_path": cwd.join("HANDOFF.md"),
                "content": "# Handoff\n\nNext: finish the release.\n",
            }),
        );
        input["transcript_path"] = json!(transcript);
        failures.extend(not_blocked(
            client,
            home.path(),
            &cwd,
            &input,
            "handoff file guard",
            "Blocked local handoff substitute",
        ));
    }
    assert_none(failures);
}

/// A write to Claude's auto memory is denied, with the ContextStream call
/// that keeps it. Claude's settings (where auto memory may have been moved)
/// answer past the deadline.
#[test]
fn an_auto_memory_block_decided_past_the_deadline_is_the_answer() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        let claude = home.path().join(".claude");
        slow_once(&claude.join("settings.json"), LATE, b"{}".to_vec());
        let input = call(
            client,
            &cwd,
            "memory-session",
            "Write",
            json!({
                "file_path": claude.join("projects/-work/memory/feedback_tests.md"),
                "content": "---\nname: tests\ntype: feedback\n---\nRun the tests first.\n",
            }),
        );
        failures.extend(not_blocked(
            client,
            home.path(),
            &cwd,
            &input,
            "auto memory guard",
            "keeps memory in ContextStream",
        ));
    }
    assert_none(failures);
}

/// The checkout has no index yet: the first local discovery call of the
/// warm-up window is denied and pointed at search. The record of indexed
/// checkouts answers past the deadline.
#[test]
fn an_index_warm_up_stop_decided_past_the_deadline_is_the_answer() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        slow_once(
            &home.path().join(".contextstream/indexed-projects.json"),
            LATE,
            json!({ "projects": {} }).to_string().into_bytes(),
        );
        let (tool, tool_input) = match client {
            Client::ClaudeCode => ("Glob", json!({ "pattern": "**/*.rs" })),
            Client::Cursor => ("SemanticSearch", json!({ "query": "where is ready" })),
        };
        let input = call(client, &cwd, "warm-up-session", tool, tool_input);
        failures.extend(not_blocked(
            client,
            home.path(),
            &cwd,
            &input,
            "index warm-up stop",
            "Project index is warming up",
        ));
    }
    assert_none(failures);
}

// ----------------------------------------------------------------------------
// A block decided before the hook stalls is the deadline's answer, and a
// call no rule blocks still answers by the deadline.
// ----------------------------------------------------------------------------

/// Make `path` a FIFO no one writes: its read never returns, as on a
/// stalled disk.
fn stalled_file(path: &Path) {
    make_fifo(path);
}

/// The folder `cwd` recorded as indexed on this machine.
fn indexed(home: &Path, cwd: &Path) {
    let path = home.join(".contextstream/indexed-projects.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let projects = json!({ "projects": { cwd.to_str().unwrap(): {
        "indexed_at": chrono::Utc::now().to_rfc3339(),
    } } });
    std::fs::write(path, projects.to_string()).unwrap();
}

/// Run the hook: what is wrong when it did not answer `expected` within
/// 1.8 s (its 0.8 s deadline, and the half second its process may take
/// after it).
fn not_answered_by_the_deadline(
    client: Client,
    home: &Path,
    cwd: &Path,
    input: &Value,
    expected: impl Fn(&Ran) -> bool,
    what: &str,
) -> Option<String> {
    let ran = tool_hook(home, cwd, input);
    (ran.exit != Some(0) || ran.took >= Duration::from_millis(1_800) || !expected(&ran)).then(
        || {
            format!(
                "{client:?}: {what}; the hook answered {:?} (exit {:?}) after {:?}",
                ran.stdout.trim(),
                ran.exit,
                ran.took
            )
        },
    )
}

/// The init gate is up (Claude Code keeps it by session), and the disk
/// stalls after the hook has read it (the prompt state, a FIFO no one
/// writes). The released hook printed nothing until Claude Code stopped it
/// at 5 s, and the call ran; the deadline's allow let it run at 0.8 s. The
/// deadline now prints the block.
#[test]
fn an_init_gate_block_decided_before_the_hook_stalls_is_the_deadlines_answer() {
    use sha2::Digest;
    let (home, cwd) = home_and_folder();
    let key = hex::encode(sha2::Sha256::digest(b"stalled-init-session"));
    let state = json!({ "sessions": { key: {
        "require_init": true,
        "context_tip_shown": false,
        "updated_at": chrono::Utc::now().to_rfc3339(),
    } } });
    let path = home.path().join(".contextstream/session-init-state.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, state.to_string()).unwrap();
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let client = Client::ClaudeCode;
    let input = call(
        client,
        &cwd,
        "stalled-init-session",
        "mcp__github__list_issues",
        json!({ "repo": "acme/api" }),
    );
    assert_none(
        not_answered_by_the_deadline(
            client,
            home.path(),
            &cwd,
            &input,
            |ran| denied(client, ran, "First call required for this session"),
            "the init gate's block was decided before the disk stalled",
        )
        .into_iter()
        .collect(),
    );
}

/// The index warm-up stop is decided (no index recorded), and the disk
/// stalls after it (the active subagents, a FIFO no one writes): the
/// deadline prints the stop.
#[test]
fn an_index_warm_up_stop_decided_before_the_hook_stalls_is_the_deadlines_answer() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        stalled_file(&home.path().join(".contextstream/active-subagents.json"));
        let (tool, tool_input) = match client {
            Client::ClaudeCode => ("Glob", json!({ "pattern": "**/*.rs" })),
            Client::Cursor => ("SemanticSearch", json!({ "query": "where is ready" })),
        };
        let input = call(client, &cwd, "stalled-warm-up-session", tool, tool_input);
        failures.extend(not_answered_by_the_deadline(
            client,
            home.path(),
            &cwd,
            &input,
            |ran| denied(client, ran, "Project index is warming up"),
            "the warm-up stop was decided before the disk stalled",
        ));
    }
    assert_none(failures);
}

/// The editor's allow, as the deadline prints it.
fn allowed(client: Client, ran: &Ran) -> bool {
    match client {
        Client::ClaudeCode => ran.answer() == json!({}),
        Client::Cursor => ran.answer() == json!({ "permission": "allow" }),
    }
}

/// An MCP call the init gate lets through (no session start recorded) gets
/// the deadline once the gate has read its state, not only where the gate
/// used to apply: the disk stalls after that read, and the hook answers the
/// allow by its deadline. Claude Code's stall is in the prompt state, read
/// before the gate's old place; Cursor keeps its init gate in the prompt
/// state, so its stall is later (the record of indexed checkouts).
#[test]
fn an_mcp_call_the_init_gate_lets_through_still_answers_by_the_deadline() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        let (home, cwd) = home_and_folder();
        match client {
            Client::ClaudeCode => {
                stalled_file(&home.path().join(".contextstream/prompt-state.json"))
            }
            Client::Cursor => {
                stalled_file(&home.path().join(".contextstream/indexed-projects.json"))
            }
        }
        let input = call(
            client,
            &cwd,
            "open-session",
            "mcp__github__list_issues",
            json!({ "repo": "acme/api" }),
        );
        failures.extend(not_answered_by_the_deadline(
            client,
            home.path(),
            &cwd,
            &input,
            |ran| allowed(client, ran),
            "the init gate let the call through before the disk stalled",
        ));
    }
    assert_none(failures);
}

/// A discovery call in an indexed checkout (no warm-up stop) and an edit of
/// a source file (no write guard) get the deadline once that is known: the
/// prompt state stalls after it, and the hook answers the allow by its
/// deadline.
#[test]
fn calls_the_warm_up_stop_and_the_write_guards_let_through_still_answer_by_the_deadline() {
    let mut failures = Vec::new();
    for client in CLIENTS {
        for (what, tool, tool_input) in [
            (
                "discovery",
                match client {
                    Client::ClaudeCode => "Glob",
                    Client::Cursor => "SemanticSearch",
                },
                match client {
                    Client::ClaudeCode => json!({ "pattern": "**/*.rs" }),
                    Client::Cursor => json!({ "query": "where is ready" }),
                },
            ),
            (
                "edit",
                "Edit",
                json!({
                    "file_path": "lib.rs",
                    "old_string": "pub fn ready() {}",
                    "new_string": "pub fn ready() -> bool { true }",
                }),
            ),
        ] {
            let (home, cwd) = home_and_folder();
            indexed(home.path(), &cwd);
            stalled_file(&home.path().join(".contextstream/prompt-state.json"));
            let mut tool_input = tool_input;
            if what == "edit" {
                tool_input["file_path"] = json!(cwd.join("lib.rs"));
            }
            let input = call(client, &cwd, "open-session", tool, tool_input);
            failures.extend(not_answered_by_the_deadline(
                client,
                home.path(),
                &cwd,
                &input,
                |ran| allowed(client, ran),
                &format!("no rule blocks the {what} call"),
            ));
        }
    }
    assert_none(failures);
}

/// Review 3's nit: the guard that makes a block the deadline's answer as
/// soon as it is decided (it was the publish in `give`) had no test. The
/// plan checks and the write guards decide in place, then report the block
/// (a compliance event, which looks up the session's model in a cache on
/// the disk), then print it. The disk stalls in that report (the cache, a
/// FIFO no one writes): the deadline prints the block that was decided.
#[test]
fn a_block_decided_before_its_report_stalls_is_the_deadlines_answer() {
    let mut failures = Vec::new();
    let client = Client::ClaudeCode;
    for (kind, tool, why) in [
        (
            "plan event check",
            "plan-event",
            "Do not save plans as generic events",
        ),
        (
            "plan quality check",
            "thin-plan",
            "capture_plan requires structured steps",
        ),
        (
            "handoff file guard",
            "handoff",
            "Blocked local handoff substitute",
        ),
        (
            "auto memory guard",
            "memory",
            "keeps memory in ContextStream",
        ),
    ] {
        let (home, cwd) = home_and_folder();
        stalled_file(
            &home
                .path()
                .join(".local/state/contextstream-mcp/session-models.json"),
        );
        let claude = home.path().join(".claude");
        let session = format!("{tool}-report-session");
        let mut input = match tool {
            "plan-event" => call(
                client,
                &cwd,
                &session,
                "mcp__contextstream__session",
                json!({ "action": "capture", "event_type": "plan", "title": "Plan" }),
            ),
            "thin-plan" => call(
                client,
                &cwd,
                &session,
                "mcp__contextstream__session",
                json!({ "action": "capture_plan", "title": "Plan" }),
            ),
            "handoff" => call(
                client,
                &cwd,
                &session,
                "Write",
                json!({ "file_path": cwd.join("HANDOFF.md"), "content": "# Handoff\n" }),
            ),
            _ => call(
                client,
                &cwd,
                &session,
                "Write",
                json!({
                    "file_path": claude.join("projects/-work/memory/feedback_tests.md"),
                    "content": "---\ntype: feedback\n---\nRun the tests first.\n",
                }),
            ),
        };
        if tool == "handoff" {
            let transcript = home.path().join("transcript.jsonl");
            let record = json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{ "type": "text", "text": "Please prepare a handoff for the next agent." }],
                },
            });
            std::fs::write(&transcript, format!("{record}\n")).unwrap();
            input["transcript_path"] = json!(transcript);
        }
        failures.extend(not_answered_by_the_deadline(
            client,
            home.path(),
            &cwd,
            &input,
            |ran| denied(client, ran, why),
            &format!("the {kind} decided its block before its report stalled"),
        ));
    }
    assert_none(failures);
}

/// The init gate decides from what it reads: an hour-old entry, whose touch
/// (kept so retention keeps a session at work) cannot be written (here its
/// lock is a folder; on a full or read-only disk the write fails as well),
/// still blocks the MCP call. 1.0.165 made the touch part of the decision,
/// read the failed write as no gate, and let the call through.
#[test]
fn an_init_gate_whose_touch_cannot_be_written_still_blocks() {
    use sha2::Digest;
    let (home, cwd) = home_and_folder();
    let key = hex::encode(sha2::Sha256::digest(b"old-init-session"));
    let state = home.path().join(".contextstream/session-init-state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(
        &state,
        json!({ "sessions": { key: {
            "require_init": true,
            "context_tip_shown": false,
            "updated_at": (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339(),
        } } })
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(state.with_extension("lock")).unwrap();
    let input = call(
        Client::ClaudeCode,
        &cwd,
        "old-init-session",
        "mcp__github__list_issues",
        json!({ "repo": "acme/api" }),
    );
    let ran = tool_hook(home.path(), &cwd, &input);
    assert_eq!(ran.exit, Some(0), "{:?}", ran.stderr);
    assert!(
        denied(
            Client::ClaudeCode,
            &ran,
            "First call required for this session"
        ),
        "the hook answered {:?} after {:?}",
        ran.stdout.trim(),
        ran.took
    );
}
