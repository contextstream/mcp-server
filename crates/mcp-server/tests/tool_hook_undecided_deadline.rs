//! A call one of the tool hook's own rules has not decided by the deadline.
//!
//! In 1.0.165 the hook started its deadline only once every rule that may
//! block (or rewrite) a call had decided. A rule's decision that waited on a
//! read the disk did not answer left the call with no deadline at all: the
//! client's own 5 s ended the hook, Claude Code showed "hook ... timed out"
//! and ran the call (the block, or the rewrite, was lost as on 1.0.164).
//! Those reads came before the deadline for every Claude Code `Bash` line
//! (the routing's configuration and tools' hints), every MCP call (the init
//! gate's state), every file write (Claude's settings, for the auto-memory
//! folder) and every local discovery call (the index registry).
//!
//! A block decision that cannot be made in time is a block with a reason,
//! never an allow, and it is printed before the client's limit. Each test
//! makes the rule's own read a FIFO no one writes (a read that never
//! returns), with a 0.8 s budget. They fail on 1.0.165 (the hook is still
//! waiting when the test kills it at 8 s) and on 1.0.164 (no deadline).
//!
//! The remote-check routing waits only where setup marked the hook for
//! remote checks: everywhere else a shell line is answered by the deadline
//! from the start, whatever the routing still reads.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BUDGET_ENV: &str = "CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS";
const API_KEY: &str = "loopback-test-key";
/// By when the hook has answered and ended: its 0.8 s budget, the 0.5 s its
/// process may take after it for records, and slack for a loaded machine.
const ANSWERED_BY: Duration = Duration::from_millis(1_800);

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

/// The hook's command as setup writes it where remote checks are set up.
const MARKED_FOR_REMOTE_CHECKS: [&str; 4] = [
    "hook",
    "pre-tool-use",
    "--remote-checks",
    "--contextstream-managed-hook=v1",
];
/// The same, where they are not.
const UNMARKED: [&str; 3] = ["hook", "pre-tool-use", "--contextstream-managed-hook=v1"];

/// Run `contextstream-mcp hook pre-tool-use` with `input` in `cwd`, under
/// `home`, with a tool-call budget of 0.8 s. The clock starts before the
/// process does. A hook still running after 8 s is killed.
fn tool_hook(home: &Path, cwd: &Path, input: &Value) -> Ran {
    tool_hook_with(home, cwd, input, &UNMARKED, &[])
}

/// [`tool_hook`] with the command's arguments `args` and `env` besides.
fn tool_hook_with(
    home: &Path,
    cwd: &Path,
    input: &Value,
    args: &[&str],
    env: &[(&str, &str)],
) -> Ran {
    let api_url = quick_api();
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", API_KEY)
        .env(BUDGET_ENV, "800")
        .envs(env.iter().copied())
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

/// Make `path` a FIFO no one writes: its read never returns, as on a
/// stalled disk.
fn stalled_file(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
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

/// `client` about to call `tool` with `tool_input` in `cwd`.
fn call(client: Client, cwd: &Path, tool: &str, tool_input: Value) -> Value {
    match client {
        Client::ClaudeCode => json!({
            "session_id": "undecided-session",
            "hook_event_name": "PreToolUse",
            "cwd": cwd,
            "tool_name": tool,
            "tool_input": tool_input,
        }),
        Client::Cursor => json!({
            "hook_event_name": "preToolUse",
            "conversation_id": "undecided-session",
            "workspace_roots": [cwd],
            "tool_name": tool,
            "tool_input": tool_input,
        }),
    }
}

/// What is wrong with the hook's answer when it is not a block with a
/// reason, printed by the deadline.
fn not_a_block_by_the_deadline(client: Client, what: &str, ran: &Ran) -> Option<String> {
    let answer: Option<Value> = serde_json::from_str(ran.stdout.trim()).ok();
    let blocked = answer.as_ref().is_some_and(|answer| {
        let (decision, reason) = match client {
            Client::ClaudeCode => (
                &answer["hookSpecificOutput"]["permissionDecision"],
                &answer["hookSpecificOutput"]["permissionDecisionReason"],
            ),
            Client::Cursor => (&answer["permission"], &answer["agent_message"]),
        };
        decision == "deny"
            && reason
                .as_str()
                .is_some_and(|reason| !reason.trim().is_empty())
    });
    (ran.exit != Some(0) || ran.took > ANSWERED_BY || !blocked).then(|| {
        format!(
            "{client:?}, {what}: the rule could not decide, and the hook answered {:?} (exit {:?}, stderr {:?}) after {:?}",
            ran.stdout.trim(),
            ran.exit,
            ran.stderr.trim(),
            ran.took
        )
    })
}

/// A Claude Code shell line whose routing cannot read the folder's
/// ContextStream configuration (its first read, for the account's scope),
/// in an install setup marked for remote checks: the line might be one a
/// tool takes (the routing's rewrite), so the hook answers a block that says
/// why, not the plain allow (the line would run as typed on this machine),
/// and not nothing (the client's 5 s, which runs it too). The same stalled
/// file costs a `Read` nothing: that call's deadline runs from the start,
/// and it answers the allow by it.
#[test]
fn review4_a_shell_line_whose_routing_cannot_read_its_configuration_is_blocked_by_the_deadline() {
    let (home, cwd) = home_and_folder();
    stalled_file(&cwd.join(".contextstream/config.json"));
    let ran = tool_hook(
        home.path(),
        &cwd,
        &call(
            Client::ClaudeCode,
            &cwd,
            "Read",
            json!({ "file_path": cwd.join("lib.rs") }),
        ),
    );
    assert_eq!(
        (ran.exit, ran.stdout.trim()),
        (Some(0), "{}"),
        "a Read, which no rule blocks, after {:?}",
        ran.took
    );
    assert!(ran.took < ANSWERED_BY, "a Read took {:?}", ran.took);
    let ran = tool_hook_with(
        home.path(),
        &cwd,
        &call(
            Client::ClaudeCode,
            &cwd,
            "Bash",
            json!({ "command": "ls -la", "description": "List the folder" }),
        ),
        &MARKED_FOR_REMOTE_CHECKS,
        &[],
    );
    if let Some(failure) =
        not_a_block_by_the_deadline(Client::ClaudeCode, "Bash, configuration unread", &ran)
    {
        panic!("{failure}");
    }
}

/// The same shell line where setup did not mark the hook for remote checks
/// (none are set up): the routing is no reason to wait, and the line is
/// answered by the deadline with the plain allow, as a `Read` is, while the
/// routing is still reading.
#[test]
fn a_shell_line_is_answered_by_the_deadline_where_remote_checks_are_not_set_up() {
    let (home, cwd) = home_and_folder();
    stalled_file(&cwd.join(".contextstream/config.json"));
    let ran = tool_hook(
        home.path(),
        &cwd,
        &call(
            Client::ClaudeCode,
            &cwd,
            "Bash",
            json!({ "command": "ls -la", "description": "List the folder" }),
        ),
    );
    assert_eq!(
        (ran.exit, ran.stdout.trim()),
        (Some(0), "{}"),
        "a shell line with no remote checks set up, after {:?} (stderr {:?})",
        ran.took,
        ran.stderr.trim()
    );
    assert!(ran.took < ANSWERED_BY, "took {:?}", ran.took);
}

/// Run progress on (it hears every tool call start), in an install marked
/// for remote checks, and the session's run-progress record does not answer:
/// the routing decides first (here, nothing to route), so the record's read
/// cannot hold the routing open, and the line is answered by the deadline
/// with the plain allow.
#[test]
fn a_shell_line_whose_run_progress_record_stalls_is_answered_by_the_deadline() {
    use sha2::Digest;
    let (home, cwd) = home_and_folder();
    let digest = hex::encode(sha2::Sha256::digest(b"undecided-session"));
    stalled_file(
        &home
            .path()
            .join(".contextstream/run-progress")
            .join(format!("{}.json", &digest[..32])),
    );
    let ran = tool_hook_with(
        home.path(),
        &cwd,
        &call(
            Client::ClaudeCode,
            &cwd,
            "Bash",
            json!({ "command": "ls -la", "description": "List the folder" }),
        ),
        &MARKED_FOR_REMOTE_CHECKS,
        &[("CONTEXTSTREAM_RUN_PROGRESS_AUTO", "on")],
    );
    assert_eq!(
        (ran.exit, ran.stdout.trim()),
        (Some(0), "{}"),
        "run progress stalled, after {:?} (stderr {:?})",
        ran.took,
        ran.stderr.trim()
    );
    assert!(ran.took < ANSWERED_BY, "took {:?}", ran.took);
}

/// An MCP call whose init gate state cannot be read: Claude Code keeps it by
/// session (`session-init-state.json`), Cursor by folder
/// (`prompt-state.json`, swept first).
#[test]
fn review4_an_mcp_call_whose_init_gate_cannot_read_its_state_is_blocked_by_the_deadline() {
    let mut failures = Vec::new();
    for (client, state) in [
        (Client::ClaudeCode, ".contextstream/session-init-state.json"),
        (Client::Cursor, ".contextstream/prompt-state.json"),
    ] {
        let (home, cwd) = home_and_folder();
        stalled_file(&home.path().join(state));
        let ran = tool_hook(
            home.path(),
            &cwd,
            &call(
                client,
                &cwd,
                "mcp__github__list_issues",
                json!({ "repo": "acme/api" }),
            ),
        );
        failures.extend(not_a_block_by_the_deadline(
            client,
            "MCP call, init state unread",
            &ran,
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A file write whose auto-memory guard cannot read Claude's settings (the
/// folder `autoMemoryDirectory` names may be anywhere).
#[test]
fn review4_a_write_whose_memory_guard_cannot_read_claudes_settings_is_blocked_by_the_deadline() {
    let (home, cwd) = home_and_folder();
    stalled_file(&home.path().join(".claude/settings.json"));
    let ran = tool_hook(
        home.path(),
        &cwd,
        &call(
            Client::ClaudeCode,
            &cwd,
            "Edit",
            json!({
                "file_path": cwd.join("lib.rs"),
                "old_string": "ready",
                "new_string": "set",
            }),
        ),
    );
    if let Some(failure) =
        not_a_block_by_the_deadline(Client::ClaudeCode, "Edit, settings unread", &ran)
    {
        panic!("{failure}");
    }
}

/// A local discovery call whose warm-up stop cannot read the index registry.
#[test]
fn review4_a_discovery_call_whose_warm_up_stop_cannot_read_the_index_is_blocked_by_the_deadline() {
    let (home, cwd) = home_and_folder();
    stalled_file(&home.path().join(".contextstream/indexed-projects.json"));
    let ran = tool_hook(
        home.path(),
        &cwd,
        &call(
            Client::ClaudeCode,
            &cwd,
            "Glob",
            json!({ "pattern": "**/*.rs" }),
        ),
    );
    if let Some(failure) =
        not_a_block_by_the_deadline(Client::ClaudeCode, "Glob, index registry unread", &ran)
    {
        panic!("{failure}");
    }
}
