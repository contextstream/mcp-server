//! What the tests of the clients with context hooks share: running setup
//! for one client in a made-up home, reading doctor's verdict on its hooks,
//! and running a hook the way the client does.
#![allow(dead_code)]

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::test_home::{Home, MARKER};

pub fn read_json(path: PathBuf) -> Value {
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("{}: {error}", path.display());
    }))
    .expect("JSON")
}

pub fn write_json(path: PathBuf, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

pub fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// `contextstream-mcp <command> --scope global --editors <editor>`, which
/// has to succeed. Returns what it printed.
pub fn setup(home: &Home, command: &str, editor: &str) -> String {
    let output = home.run(&[command, "--scope", "global", "--editors", editor], &[]);
    assert!(
        output.status.success(),
        "{command} failed:\n{}",
        said(&output)
    );
    said(&output)
}

/// Doctor's check of `editor`'s hooks.
pub fn doctor_hooks(home: &Home, editor: &str) -> Value {
    let output = home.run(
        &["doctor", "--json", "--scope", "global", "--editors", editor],
        &[],
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("doctor JSON");
    report["editors"][0]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["surface"] == "hooks")
        .expect("hooks check")
        .clone()
}

/// Run `contextstream-mcp hook <name>` in `home` with `input` on stdin, as a
/// client would, and return what it printed. The hook has to exit with 0:
/// with any other code these clients drop its text, and with 2 they refuse
/// the person's message.
pub fn run_hook(home: &Home, name: &str, input: &Value, env: &[(&str, &str)]) -> Value {
    let mut child = spawn_hook(home, name, env);
    write_input(&mut child, input);
    let output = child.wait_with_output().expect("hook output");
    answer_of(name, &output)
}

/// [`run_hook`] for a client that has gone before the hook answers: the
/// hook's output is closed before its input is written, so its answer is
/// never printed. How the hook ended.
pub fn run_hook_without_output(
    home: &Home,
    name: &str,
    input: &Value,
    env: &[(&str, &str)],
) -> Output {
    let mut child = spawn_hook(home, name, env);
    drop(child.stdout.take());
    write_input(&mut child, input);
    child.wait_with_output().expect("hook output")
}

/// [`run_hook`] with an input that never ends: `input` is written and the
/// hook's standard input stays open, as a client may leave it, so a hook
/// that waits for the rest of its input waits for ever. Fails when the hook
/// still runs `limit` after it started.
pub fn run_hook_with_open_input(
    home: &Home,
    name: &str,
    input: &Value,
    env: &[(&str, &str)],
    limit: Duration,
) -> Value {
    let started = Instant::now();
    let mut child = spawn_hook(home, name, env);
    let mut held_open = child.stdin.take().expect("the hook's input");
    // A hook that is done before it reads closes the pipe first (see
    // `write_input`).
    match held_open.write_all(input.to_string().as_bytes()) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        written => written.expect("write the hook's input"),
    }
    while child.try_wait().expect("hook status").is_none() {
        if started.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("hook {name} still ran {limit:?} after it started");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().expect("hook output");
    drop(held_open);
    answer_of(name, &output)
}

/// `contextstream-mcp hook <name>` started in `home` as a client starts it,
/// its input not written yet.
fn spawn_hook(home: &Home, name: &str, env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy().to_string();
        if key.starts_with("CONTEXTSTREAM_") || key == "CODEX_HOME" || key == "CLAUDE_CONFIG_DIR" {
            cmd.env_remove(key);
        }
    }
    cmd.args(["hook", name, MARKER])
        .current_dir(&home.project)
        .env("HOME", &home.home)
        .env("USERPROFILE", &home.home)
        .env("XDG_CONFIG_HOME", home.home.join(".config"))
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .env("CONTEXTSTREAM_API_KEY", "a-made-up-key")
        .env("CONTEXTSTREAM_WATCH", "0");
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook")
}

/// Write `input` to the hook and close its input.
fn write_input(child: &mut Child, input: &Value) {
    // A hook that has nothing to do (switched off, or past its deadline) can
    // exit before it reads its input; a busy host may start this write only
    // after that, and it then finds the pipe closed. That is no failure: the
    // hook must still exit 0 and print what each test expects.
    match child
        .stdin
        .take()
        .expect("the hook's input")
        .write_all(input.to_string().as_bytes())
    {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        written => written.expect("write the hook's input"),
    }
}

/// What the hook printed, which has to be JSON, after it exited with 0.
fn answer_of(name: &str, output: &Output) -> Value {
    assert!(
        output.status.success(),
        "hook {name} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "hook {name} printed no JSON ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// Nothing in an answer may refuse the person's message or stop the session,
/// in any client's spelling of it.
pub fn assert_refuses_nothing(answer: &Value) {
    for key in [
        "decision",
        "continue",
        "stopReason",
        "permissionDecision",
        "modifiedPrompt",
    ] {
        assert!(answer.get(key).is_none(), "{key} in {answer:#}");
        assert!(
            answer["hookSpecificOutput"].get(key).is_none(),
            "{key} in {answer:#}"
        );
    }
}
