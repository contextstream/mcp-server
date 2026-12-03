//! What the tests of the clients with context hooks share: running setup
//! for one client in a made-up home, reading doctor's verdict on its hooks,
//! and running a hook the way the client does.
#![allow(dead_code)]

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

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
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("hook output");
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
