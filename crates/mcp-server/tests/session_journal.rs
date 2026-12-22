//! The session journal, with the hooks run as an editor runs them: the built
//! binary, a temporary home folder, and an API on this machine that answers
//! every request at once.
//!
//! With `CONTEXTSTREAM_SESSION_JOURNAL` unset the hooks keep no journal and
//! answer as they did before it. Set to `on`, each hook that sees a file
//! read, an edit, a shell command, a compaction or a turn's end adds one line
//! to the session's `entries.jsonl`, and answers the same.
#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SESSION: &str = "journal-test-session";
const SOURCE: &str = "pub fn answer() -> u32 {\n    42\n}\n";
/// A hook still running after this is killed, and the test fails.
const GIVE_UP: Duration = Duration::from_secs(30);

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

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A home folder, and a project folder with one source file.
struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let home = base.join("home");
        let project = base.join("work").join("app");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src").join("lib.rs"), SOURCE).unwrap();
        Self {
            _temp: temp,
            home,
            project,
        }
    }

    fn source(&self) -> PathBuf {
        self.project.join("src").join("lib.rs")
    }

    fn journal(&self) -> PathBuf {
        self.home.join(".contextstream").join("journal")
    }

    /// The session's folder: named by the SHA-256 of `session:` and the
    /// client's session id.
    fn session_journal(&self) -> PathBuf {
        self.journal()
            .join(sha256_hex(format!("session:{SESSION}").as_bytes()))
    }

    fn entries(&self) -> Vec<Value> {
        std::fs::read_to_string(self.session_journal().join("entries.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("an entry a line"))
            .collect()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(self.session_journal().join("state.json")).expect("state.json"),
        )
        .expect("the state")
    }

    /// Run the hook `name` with `input` as Claude Code runs it, in the
    /// project folder, with `CONTEXTSTREAM_SESSION_JOURNAL` set to `journal`
    /// (unset for `None`): what it printed, and whether it ended with
    /// success.
    fn hook(
        &self,
        api_url: &str,
        journal: Option<&str>,
        name: &str,
        input: &Value,
    ) -> (String, bool) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("CLAUDE_CONFIG_DIR", self.home.join(".claude"))
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", api_url)
            .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
            .current_dir(&self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(value) = journal {
            command.env("CONTEXTSTREAM_SESSION_JOURNAL", value);
        }
        let started = Instant::now();
        let mut child = command.spawn().unwrap();
        // A hook that answers without reading its input may close the pipe first.
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes());
        let mut stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            text
        });
        let success = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.success();
            }
            if started.elapsed() > GIVE_UP {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the {name} hook had not ended after {GIVE_UP:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        (reader.join().unwrap(), success)
    }

    /// What Claude Code sends after an edit of the source file.
    fn edit_call(&self) -> Value {
        json!({
            "session_id": SESSION,
            "cwd": self.project,
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": {"file_path": self.source(), "old_string": "41", "new_string": "42"},
            "tool_response": {"filePath": self.source(), "oldString": "41", "newString": "42"},
            "tool_use_id": "toolu_edit",
            "duration_ms": 12,
        })
    }

    /// One call of each kind the journal keeps, in a session's order, each
    /// with the hook Claude Code runs for it: a read, an edit, a shell
    /// command that succeeds and one that fails, a compaction, and the
    /// turn's end.
    fn session_calls(&self) -> Vec<(&'static str, Value)> {
        let cwd = &self.project;
        vec![
            (
                "pre-tool-use",
                json!({
                    "session_id": SESSION,
                    "cwd": cwd,
                    "hook_event_name": "PreToolUse",
                    "tool_name": "Read",
                    "tool_input": {"file_path": self.source()},
                    "tool_use_id": "toolu_read",
                }),
            ),
            ("post-tool-use", self.edit_call()),
            (
                "git-bash-observed",
                json!({
                    "session_id": SESSION,
                    "cwd": cwd,
                    "hook_event_name": "PostToolUse",
                    "tool_name": "Bash",
                    "tool_input": {"command": "echo hi"},
                    "tool_response": {"stdout": "hi\n", "stderr": "", "interrupted": false},
                    "tool_use_id": "toolu_echo",
                    "duration_ms": 5,
                }),
            ),
            (
                "post-tool-use-failure",
                json!({
                    "session_id": SESSION,
                    "cwd": cwd,
                    "hook_event_name": "PostToolUseFailure",
                    "tool_name": "Bash",
                    "tool_input": {"command": "false"},
                    "error": "Exit code 1",
                    "is_interrupt": false,
                    "tool_use_id": "toolu_false",
                    "duration_ms": 3,
                }),
            ),
            (
                "pre-compact",
                json!({
                    "session_id": SESSION,
                    "cwd": cwd,
                    "hook_event_name": "PreCompact",
                    "trigger": "manual",
                    "custom_instructions": "",
                }),
            ),
            (
                "stop",
                json!({
                    "session_id": SESSION,
                    "cwd": cwd,
                    "hook_event_name": "Stop",
                    "stop_hook_active": false,
                    "last_assistant_message": "The answer is 42 now.",
                }),
            ),
        ]
    }
}

#[test]
fn an_edit_leaves_one_line_in_the_journal_when_it_is_on() {
    let machine = Machine::new();
    let api_url = quick_api();
    let (printed, success) =
        machine.hook(&api_url, Some("on"), "post-tool-use", &machine.edit_call());
    assert!(success, "the hook failed: {printed:?}");
    assert_eq!(printed.trim(), "{}");

    let entries = machine.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert_eq!(entry["seq"], 1);
    assert_eq!(entry["kind"], "edit");
    assert_eq!(entry["tool"], "Edit");
    assert_eq!(entry["path"], json!(machine.source()));
    assert_eq!(entry["sha256"], sha256_hex(SOURCE.as_bytes()));
    assert_eq!(entry["write_seq"], 1);
    assert_eq!(machine.state()["write_seq"], 1);
}

#[test]
fn with_the_switch_unset_the_hooks_keep_no_journal_and_answer_as_before() {
    let machine = Machine::new();
    let api_url = quick_api();
    for (name, input) in machine.session_calls() {
        let (printed, success) = machine.hook(&api_url, None, name, &input);
        assert!(success, "the {name} hook failed: {printed:?}");
        assert_eq!(printed.trim(), "{}", "the {name} hook answered {printed:?}");
    }
    assert!(
        !machine.journal().exists(),
        "a journal was kept: {}",
        machine.journal().display()
    );
}

#[test]
fn with_the_switch_on_each_hook_adds_its_line_and_answers_the_same() {
    let machine = Machine::new();
    let api_url = quick_api();
    for (name, input) in machine.session_calls() {
        let (printed, success) = machine.hook(&api_url, Some("on"), name, &input);
        assert!(success, "the {name} hook failed: {printed:?}");
        assert_eq!(printed.trim(), "{}", "the {name} hook answered {printed:?}");
    }

    let entries = machine.entries();
    let lines: Vec<(u64, &str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry["seq"].as_u64().unwrap_or_default(),
                entry["kind"].as_str().unwrap_or_default(),
                entry["tool"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            (1, "read", "Read"),
            (2, "edit", "Edit"),
            (3, "shell", "Bash"),
            (4, "shell", "Bash"),
            (5, "other", "compacted"),
            (6, "other", "turn_ended"),
        ],
        "{entries:?}"
    );
    let source = json!(machine.source());
    assert_eq!(entries[0]["path"], source);
    assert_eq!(entries[1]["path"], source);
    assert_eq!(entries[1]["sha256"], sha256_hex(SOURCE.as_bytes()));
    for (entry, command, ok, exit_code, duration_ms) in [
        (&entries[2], "echo hi", true, 0, 5),
        (&entries[3], "false", false, 1, 3),
    ] {
        assert_eq!(entry["command"], command);
        assert_eq!(entry["command_sha256"], sha256_hex(command.as_bytes()));
        assert_eq!(entry["class"], "shell");
        assert_eq!(entry["ok"], ok);
        assert_eq!(entry["exit_code"], exit_code);
        assert_eq!(entry["duration_ms"], duration_ms);
    }
    assert_eq!(
        (&entries[4]["turn"], &entries[4]["epoch"]),
        (&json!(0), &json!(1))
    );
    assert_eq!(
        (&entries[5]["turn"], &entries[5]["epoch"]),
        (&json!(1), &json!(1))
    );

    let state = machine.state();
    assert_eq!(state["seq"], 6);
    assert_eq!(state["turn"], 1);
    assert_eq!(state["epoch"], 1);
    assert_eq!(state["write_seq"], 1);
    let source_key = machine.source().to_string_lossy().into_owned();
    let file = &state["files"][source_key.as_str()];
    assert_eq!(file["sha256"], sha256_hex(SOURCE.as_bytes()));
    assert_eq!(
        (&file["read_seq"], &file["read_epoch"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(file["write_seq"], 1);
    assert_eq!(state["last_ok"]["shell"], json!({"seq": 3, "write_seq": 1}));
    assert_eq!(state["failures"], json!({ sha256_hex(b"false"): 1 }));
}

/// A command that still runs when its call returns has no result yet: that it
/// ran is recorded, and neither a success, an exit status nor a duration. The
/// answers are the ones Claude Code gives: for a command the agent sent to the
/// background, for one it moved there because it ran past its time limit
/// (whose call names no background, and whose output so far comes with it),
/// and for one that ends in `&`, which it does not tell from any other.
#[test]
fn a_command_that_still_runs_is_recorded_without_a_result() {
    let machine = Machine::new();
    let api_url = quick_api();
    let bash = |command: &str, input: Value, response: Value| {
        let mut call = json!({
            "session_id": SESSION,
            "cwd": machine.project,
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": command, "description": "Run the tests"},
            "tool_response": {"stdout": "", "stderr": "", "interrupted": false,
                "isImage": false, "noOutputExpected": false},
            "tool_use_id": "toolu_check",
            "duration_ms": 41,
        });
        for (part, fields) in [("tool_input", input), ("tool_response", response)] {
            for (name, value) in fields.as_object().unwrap() {
                call[part][name] = value.clone();
            }
        }
        call
    };
    let task = json!({"backgroundTaskId": "b0a1c2d3e", "backgroundOutputPath": "/work/tasks/b0a1c2d3e.output"});
    let mut timed_out = task.clone();
    timed_out["stdout"] = json!("running 3 tests\n");
    timed_out["timedOutAfterMs"] = json!(120_000);
    for call in [
        // It failed once, in the foreground.
        bash("cargo test", json!({}), json!({"exit_code": 101})),
        bash("cargo test", json!({"run_in_background": true}), task),
        bash("cargo test", json!({}), timed_out),
        // Asked for the background, and the answer names no task.
        bash("cargo test", json!({"run_in_background": true}), json!({})),
        // The shell itself put it there: the answer is that of a command that
        // succeeded, and came at once.
        bash("cargo test > t.log 2>&1 &", json!({}), json!({})),
        // A background call that could not start has failed, and is no success.
        bash(
            "cargo test",
            json!({"run_in_background": true}),
            json!({"interrupted": true}),
        ),
    ] {
        let (printed, success) = machine.hook(&api_url, Some("on"), "git-bash-observed", &call);
        assert!(success, "the hook failed: {printed:?}");
        assert_eq!(printed.trim(), "{}");
    }

    let entries = machine.entries();
    assert_eq!(entries.len(), 6, "{entries:?}");
    for (entry, command) in entries[1..5].iter().zip([
        "cargo test",
        "cargo test",
        "cargo test",
        "cargo test > t.log 2>&1 &",
    ]) {
        assert_eq!(entry["kind"], "shell");
        assert_eq!(entry["command"], command);
        assert_eq!(entry["command_sha256"], sha256_hex(command.as_bytes()));
        assert_eq!(entry["class"], "shell");
        for unknown in ["ok", "exit_code", "duration_ms"] {
            assert!(entry.get(unknown).is_none(), "{unknown}: {entry}");
        }
    }
    assert_eq!(entries[5]["ok"], false);
    // No success of a command that has not ended, and the failure before it
    // still counts.
    let state = machine.state();
    assert_eq!(state["last_ok"], json!({}));
    assert_eq!(state["failures"], json!({ sha256_hex(b"cargo test"): 2 }));
    let shown = show(&machine, &["--session", SESSION]);
    assert!(
        shown
            .lines()
            .nth(1)
            .unwrap()
            .ends_with("shell cargo test no result yet"),
        "{shown}"
    );
}

fn show(machine: &Machine, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["journal", "show"])
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &machine.home)
        .current_dir(&machine.project)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    String::from_utf8(output.stdout).unwrap()
}

const NO_JOURNAL: &str =
    "No session journal found. Set CONTEXTSTREAM_SESSION_JOURNAL=on to keep one.\n";

#[test]
fn show_in_an_empty_home_writes_nothing() {
    let machine = Machine::new();
    assert_eq!(show(&machine, &[]), NO_JOURNAL);
    assert_eq!(
        show(&machine, &["--session", "missing", "--json"]),
        NO_JOURNAL
    );
    assert_eq!(std::fs::read_dir(&machine.home).unwrap().count(), 0);
}

#[test]
fn show_reads_the_last_entries_across_rotation_and_preserves_their_json() {
    let machine = Machine::new();
    let dir = machine.session_journal();
    std::fs::create_dir_all(&dir).unwrap();
    let old = r#"{"seq":1,"kind":"read","path":"src/first"}"#;
    let edit = r#"{"seq":2,"kind":"edit","path":"src/lib.rs","extra":1}"#;
    let shell = r#"{"seq":3,"at_ms":1000,"turn":2,"kind":"shell","command":"test\nproject","ok":false,"exit_code":7}"#;
    std::fs::write(dir.join("entries.1.jsonl"), format!("{old}\n{edit}\n")).unwrap();
    let active = dir.join("entries.jsonl");
    std::fs::write(&active, format!("{shell}\n{{\"seq\":")).unwrap();
    let before = std::fs::read(&active).unwrap();
    assert_eq!(
        show(&machine, &["--session", SESSION, "--json", "--last", "2"]),
        format!("{edit}\n{shell}\n")
    );
    let rendered = show(&machine, &["--last", "1"]);
    assert_eq!(rendered.lines().count(), 1);
    assert!(rendered.contains("00:00:01"));
    assert!(rendered.contains("turn 2"));
    assert!(rendered.contains("test project"));
    assert!(rendered.contains("exit 7"));
    assert_eq!(show(&machine, &["--last", "0"]), "");
    assert_eq!(show(&machine, &["--session", "other"]), NO_JOURNAL);
    assert_eq!(std::fs::read(&active).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
}

#[test]
fn show_selects_the_most_recent_entry_file_and_ignores_other_folders() {
    use std::time::{Duration, SystemTime};
    let machine = Machine::new();
    for (name, path, seconds) in [
        (machine.session_journal(), "older.rs", 120),
        (
            machine.journal().join(sha256_hex(b"session:b")),
            "newer.rs",
            60,
        ),
        (machine.journal().join("unrelated"), "ignored.rs", 0),
    ] {
        std::fs::create_dir_all(&name).unwrap();
        let mut file = std::fs::File::create(name.join("entries.jsonl")).unwrap();
        writeln!(file, "{}", json!({"kind":"edit","path":path})).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }
    assert!(show(&machine, &[]).contains("newer.rs"));
    assert!(show(&machine, &["--session", SESSION]).contains("older.rs"));
}

#[test]
fn show_does_not_follow_links_to_files_or_folders() {
    use std::os::unix::fs::symlink;
    let machine = Machine::new();
    let outside = machine.project.join("entries.jsonl");
    std::fs::write(&outside, "{\"kind\":\"edit\",\"path\":\"outside.rs\"}\n").unwrap();
    std::fs::create_dir_all(machine.journal()).unwrap();
    let dir = machine.session_journal();
    symlink(&machine.project, &dir).unwrap();
    assert_eq!(show(&machine, &[]), NO_JOURNAL);
    assert_eq!(show(&machine, &["--session", SESSION]), NO_JOURNAL);
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    symlink(&outside, dir.join("entries.jsonl")).unwrap();
    symlink(&outside, dir.join("entries.1.jsonl")).unwrap();
    assert_eq!(show(&machine, &[]), NO_JOURNAL);
    assert_eq!(
        show(&machine, &["--session", SESSION, "--json"]),
        NO_JOURNAL
    );
}

#[test]
fn show_rejects_links_above_the_session_directory() {
    use std::os::unix::fs::symlink;
    let machine = Machine::new();
    let root = machine.home.join(".contextstream");
    let dir = machine
        .project
        .join("journal")
        .join(sha256_hex(format!("session:{SESSION}").as_bytes()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("entries.jsonl"),
        "{\"kind\":\"read\",\"path\":\"outside.rs\"}\n",
    )
    .unwrap();
    symlink(&machine.project, &root).unwrap();
    assert_eq!(show(&machine, &[]), NO_JOURNAL);
    assert_eq!(show(&machine, &["--session", SESSION]), NO_JOURNAL);
    std::fs::remove_file(&root).unwrap();
    std::fs::create_dir(&root).unwrap();
    symlink(machine.project.join("journal"), machine.journal()).unwrap();
    assert_eq!(show(&machine, &[]), NO_JOURNAL);
    assert_eq!(show(&machine, &["--session", SESSION]), NO_JOURNAL);
}
