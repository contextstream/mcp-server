//! The session journal, with the hooks run as an editor runs them: the built
//! binary, a temporary home folder, and an API on this machine that answers
//! every request at once.
//!
//! With `CONTEXTSTREAM_SESSION_JOURNAL` unset the hooks keep no journal and
//! answer as they did before it. Set to `on`, each hook that sees a file
//! read, an edit, a shell command, a compaction or a turn's end adds one line
//! to the session's `entries.jsonl`, and answers the same.
//!
//! Once nothing was written to a session's folder for 7 days, all it holds is
//! removed but the session's numbers. At most once a day the hook of a session
//! start or a prompt starts the process that does it. Most tests of that start
//! the process themselves, as the hook does, and so know when it has ended.
#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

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

/// The name of a session's folder: the SHA-256 of `session:` and the client's
/// session id.
fn folder_name(session: &str) -> String {
    sha256_hex(format!("session:{session}").as_bytes())
}

/// A variable of a hook's environment, and its value.
type Setting<'a> = (&'a str, &'a str);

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

    /// The folder of the session the client calls `session`.
    fn folder(&self, session: &str) -> PathBuf {
        self.journal().join(folder_name(session))
    }

    fn session_journal(&self) -> PathBuf {
        self.folder(SESSION)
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
        let switch = journal.map(|value| ("CONTEXTSTREAM_SESSION_JOURNAL", value));
        self.hook_with(api_url, switch, name, input)
    }

    /// [`Self::hook`] with this setting in its environment.
    fn hook_with(
        &self,
        api_url: &str,
        setting: Option<Setting>,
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
            .env("CONTEXTSTREAM_ACTIVE_ACCOUNT_REFRESH", "off")
            .env("CONTEXTSTREAM_API_URL", api_url)
            .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
            .current_dir(&self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some((variable, value)) = setting {
            command.env(variable, value);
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
        // A background call that could not start.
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
    for (entry, command) in entries[1..].iter().zip([
        "cargo test",
        "cargo test",
        "cargo test",
        "cargo test > t.log 2>&1 &",
        "cargo test",
    ]) {
        assert_eq!(entry["kind"], "shell");
        assert_eq!(entry["command"], command);
        assert_eq!(entry["command_sha256"], sha256_hex(command.as_bytes()));
        assert_eq!(entry["class"], "shell");
        for unknown in ["ok", "exit_code", "duration_ms"] {
            assert!(entry.get(unknown).is_none(), "{unknown}: {entry}");
        }
    }
    // No success of a command that has not ended, and the failure before it
    // still counts.
    let state = machine.state();
    assert_eq!(state["last_ok"], json!({}));
    assert_eq!(state["failures"], json!({ sha256_hex(b"cargo test"): 1 }));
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

const NO_JOURNAL: &str = "No session journal found. The hooks keep one while \
     CONTEXTSTREAM_SESSION_JOURNAL=on, and a session's journal is removed after 7 days without a write.\n";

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

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// What a session's folder can hold, with what a write that was cut short
/// leaves there, in the order it is removed: each group before the next. Of a
/// session that counted anything the state, with its numbers alone, and the
/// locks stay.
const REMOVED_IN_ORDER: [&[&str]; 6] = [
    &["rules.json"],
    &["entries.1.jsonl", "entries.jsonl"],
    &["stop-results.1.jsonl", "stop-results.jsonl"],
    &["state.json"],
    &[
        "state.json.11111111-1111-4111-8111-111111111111.tmp",
        ".tmpAb12Cd",
    ],
    &["send.lock", "state.lock"],
];
const STAYS: [&str; 3] = ["send.lock", "state.json", "state.lock"];

/// A session's state with all it can say, and what stays of it.
fn state_and_numbers() -> (Value, Value) {
    (
        json!({
            "version": 1, "seq": 40, "turn": 6, "epoch": 2, "write_seq": 9, "sent_seq": 31,
            "files": {"/work/app/src/lib.rs":
                {"sha256": "aa11", "read_seq": 3, "read_epoch": 1, "write_seq": 9}},
            "last_ok": {"shell": {"seq": 39, "write_seq": 9}},
            "failures": {"bb22": 3},
            "stop_blocks": 1, "stop_pending": true, "stop_tree_timed_out": true,
            "runs": ["11111111-1111-4111-8111-111111111111"], "runs_account": "cc33",
        }),
        json!({"version": 1, "seq": 40, "turn": 7, "epoch": 2, "write_seq": 9, "sent_seq": 40}),
    )
}

/// Give a file or a folder the time `at`.
fn set_time(path: &Path, at: SystemTime) {
    std::fs::File::open(path).unwrap().set_modified(at).unwrap();
}

/// Have `dir` and all it holds last written `days` days ago.
fn last_written(dir: &Path, days: u32) {
    let at = SystemTime::now() - DAY * days;
    for entry in std::fs::read_dir(dir).unwrap() {
        set_time(&entry.unwrap().path(), at);
    }
    set_time(dir, at);
}

/// The names in `dir`, each with what it holds when it is a file.
fn contents(dir: &Path) -> BTreeMap<String, Option<String>> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::read_to_string(entry.path()).ok())
        })
        .collect()
}

/// The state in `dir`.
fn state_in(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap()
}

fn now_secs() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap().as_secs()
}

/// Wait until `done`, which a process a hook left behind does.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let asked = Instant::now();
    while !done() {
        assert!(asked.elapsed() < GIVE_UP, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Machine {
    /// The folder of `session` with every file it can hold, last written
    /// `days` days ago. Its state is none that can be read.
    fn written(&self, session: &str, days: u32) -> PathBuf {
        let dir = self.folder(session);
        std::fs::create_dir_all(&dir).unwrap();
        for name in REMOVED_IN_ORDER.concat() {
            std::fs::write(dir.join(name), format!("{name} of {session}")).unwrap();
        }
        last_written(&dir, days);
        dir
    }

    /// The same, with a state that says how far the session has counted.
    fn counted(&self, session: &str, days: u32) -> PathBuf {
        let dir = self.written(session, days);
        let (state, _) = state_and_numbers();
        std::fs::write(dir.join("state.json"), state.to_string()).unwrap();
        last_written(&dir, days);
        dir
    }

    /// Run the process that looks at the folders to its end, as the hook of
    /// `session` starts it. The journal is switched off.
    fn look_from(&self, session: &str, api_url: &str) {
        let job = json!({"cwd": self.project, "own_journal": folder_name(session)});
        let (printed, success) = self.hook(api_url, None, "journal-sweep", &job);
        assert!(success, "{printed:?}");
    }

    fn swept(&self) -> PathBuf {
        self.journal().join("swept")
    }

    /// Have the last look begun `hours` hours ago.
    fn last_look(&self, hours: u64) -> String {
        let at = (now_secs() - hours * 60 * 60).to_string();
        std::fs::write(self.swept(), &at).unwrap();
        at
    }

    /// What Claude Code sends when the person writes a message in `session`.
    fn prompt(&self, session: &str) -> Value {
        json!({"session_id": session, "cwd": self.project,
            "hook_event_name": "UserPromptSubmit", "prompt": "go on"})
    }
}

#[test]
fn only_the_numbers_of_a_session_stay_after_a_week_also_with_the_journal_off() {
    let machine = Machine::new();
    let api_url = quick_api();
    // One as the hooks leave it, and one with every file and all a state says.
    for (name, input) in machine.session_calls() {
        machine.hook(&api_url, Some("on"), name, &input);
    }
    let (as_left, full) = (machine.session_journal(), machine.counted("full", 8));
    let before = contents(&as_left);
    assert_eq!(machine.entries().len(), 6);
    last_written(&as_left, 8);

    machine.look_from("new", &api_url);
    // Six numbers and nothing else: no path, no command, no digest, no run.
    assert_eq!(state_in(&full), state_and_numbers().1);
    assert_eq!(
        state_in(&as_left),
        json!({"version": 1, "seq": 6, "turn": 2, "epoch": 1, "write_seq": 1, "sent_seq": 6})
    );
    let mut left = contents(&full);
    assert!(left.keys().eq(STAYS), "{left:?}");
    for lock in ["send.lock", "state.lock"] {
        assert_eq!(left.remove(lock).unwrap(), Some(format!("{lock} of full")));
    }
    // The locks are the ones that were there: none is made.
    let left = contents(&as_left);
    assert!(left.keys().eq(["state.json", "state.lock"]), "{left:?}");
    assert_eq!(left["state.lock"], before["state.lock"]);
    assert_eq!(left["state.lock"].as_deref(), Some(""));
    assert_eq!(show(&machine, &[]), NO_JOURNAL);
    assert_eq!(show(&machine, &["--session", SESSION]), NO_JOURNAL);
}

#[test]
fn the_next_looks_leave_the_numbers_alone_until_they_are_180_days_old() {
    let machine = Machine::new();
    let api_url = quick_api();
    let dir = machine.counted("ended", 8);
    machine.look_from("new", &api_url);
    let (left, numbers) = (contents(&dir), dir.join("state.json"));
    assert_eq!(state_in(&dir), state_and_numbers().1);
    let time = || std::fs::metadata(&numbers).unwrap().modified().unwrap();

    for days in [8, 179] {
        last_written(&dir, days);
        let written = time();
        machine.look_from("new", &api_url);
        assert_eq!(contents(&dir), left, "{days} days");
        assert_eq!(time(), written, "{days} days");
    }
    // Rules that were fetched since go, and the numbers have their own time.
    last_written(&dir, 181);
    let written = SystemTime::now() - DAY * 179;
    set_time(&numbers, written);
    std::fs::write(dir.join("rules.json"), "{}").unwrap();
    set_time(&dir.join("rules.json"), SystemTime::now() - DAY * 8);
    set_time(&dir, SystemTime::now() - DAY * 8);
    machine.look_from("new", &api_url);
    assert_eq!(contents(&dir), left);
    assert_eq!(time(), written);

    last_written(&dir, 181);
    machine.look_from("new", &api_url);
    assert!(!dir.exists());
}

#[test]
fn a_folder_of_a_session_that_counted_nothing_is_removed_whole() {
    let machine = Machine::new();
    let api_url = quick_api();
    // With a state that cannot be read, with none, without an entry, empty.
    let unread = machine.written("unread", 8);
    let (rules_only, no_entry) = (
        machine.written("rules only", 8),
        machine.counted("no entry", 8),
    );
    std::fs::remove_file(rules_only.join("state.json")).unwrap();
    let mut state = state_and_numbers().0;
    state["seq"] = json!(0);
    std::fs::write(no_entry.join("state.json"), state.to_string()).unwrap();
    let empty = machine.folder("empty");
    std::fs::create_dir(&empty).unwrap();
    for dir in [&unread, &rules_only, &no_entry, &empty] {
        last_written(dir, 8);
    }

    machine.look_from("new", &api_url);
    for dir in [unread, rules_only, no_entry, empty] {
        assert!(!dir.exists(), "{:?}", contents(&dir));
    }
}

#[test]
fn a_folder_written_to_within_the_week_stays_whole_and_so_does_the_hooks_own() {
    let machine = Machine::new();
    let api_url = quick_api();
    let now = SystemTime::now();
    let mut kept = vec!["resumed after a month".to_string()];
    machine.written(&kept[0], 30);
    kept.push("six days".to_string());
    machine.counted("six days", 6);
    // A line added to a file moves the time of that file alone.
    for name in REMOVED_IN_ORDER.concat() {
        let session = format!("a new {name}");
        let dir = machine.counted(&session, 8);
        set_time(&dir.join(name), now - DAY);
        kept.push(session);
    }
    // A file that is replaced moves the folder's. A clock that ran ahead and
    // was set back leaves times that are still to come.
    for (session, at) in [("replaced", now - DAY), ("ahead", now + DAY * 30)] {
        let dir = machine.counted(session, 8);
        set_time(&dir, at);
        kept.push(session.to_string());
    }
    // A lock has the time it was made at, however long the session is at work.
    let dir = machine.counted("at work", 0);
    for lock in ["send.lock", "state.lock"] {
        set_time(&dir.join(lock), now - DAY * 30);
    }
    kept.push("at work".to_string());
    let ended = machine.written("ended", 8);
    let before: Vec<_> = kept
        .iter()
        .map(|it| contents(&machine.folder(it)))
        .collect();

    machine.look_from("resumed after a month", &api_url);
    assert!(!ended.exists(), "no folder was looked at");
    for (session, before) in kept.iter().zip(before) {
        assert_eq!(contents(&machine.folder(session)), before, "{session}");
    }
}

#[test]
fn only_a_folder_named_like_a_sessions_is_removed() {
    let machine = Machine::new();
    let api_url = quick_api();
    let ended = machine.written("ended", 8);
    let name = folder_name("another");
    let others = [
        "notes".to_string(),
        name[1..].to_string(),
        format!("{name}0"),
        format!("g{}", &name[1..]),
    ];
    for other in &others {
        let dir = machine.journal().join(other);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("state.json"), other).unwrap();
        last_written(&dir, 8);
    }
    // A file of that name is no folder.
    let file = machine.journal().join(&name);
    std::fs::write(&file, "a file").unwrap();
    set_time(&file, SystemTime::now() - DAY * 8);

    machine.look_from("new", &api_url);
    assert!(!ended.exists(), "no folder was looked at");
    for other in &others {
        let kept = contents(&machine.journal().join(other));
        assert_eq!(kept["state.json"].as_ref(), Some(other));
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a file");
}

#[test]
fn a_folder_another_process_holds_a_lock_of_stays_whole() {
    let machine = Machine::new();
    let api_url = quick_api();
    let held = ["state.lock", "send.lock"].map(|lock| {
        let dir = machine.counted(lock, 8);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join(lock))
            .unwrap();
        fs2::FileExt::lock_exclusive(&file).unwrap();
        let before = contents(&dir);
        (dir, file, before)
    });
    let ended = machine.written("ended", 8);

    machine.look_from("new", &api_url);
    assert!(!ended.exists(), "no folder was looked at");
    for (dir, _held, before) in held {
        assert_eq!(contents(&dir), before);
    }
}

/// A folder in the file's place is not removed as the file is: the removal
/// ends there, as one that is cut short does.
fn stuck_at(dir: &Path, name: &str) {
    std::fs::remove_file(dir.join(name)).unwrap();
    std::fs::create_dir(dir.join(name)).unwrap();
    last_written(dir, 8);
}

/// Where a file cannot be removed, the removal of its folder ends, and no
/// other's. What is left then is what a session can go on from: its numbers,
/// or neither the rules nor the entries without the state they were counted
/// by, and nothing without its locks. A removal that is cut short leaves the
/// same.
#[test]
fn a_folder_that_cannot_be_removed_keeps_what_was_to_follow_and_stops_no_other() {
    use std::os::unix::fs::PermissionsExt;
    let machine = Machine::new();
    let api_url = quick_api();
    let names = REMOVED_IN_ORDER.concat();
    let numbered: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| !STAYS.contains(name))
        .collect();
    for stuck in &names {
        stuck_at(&machine.written(stuck, 8), stuck);
    }
    for stuck in &numbered {
        stuck_at(&machine.counted(&format!("numbered {stuck}"), 8), stuck);
    }
    // One in which nobody but root may write or remove a file.
    let closed = machine.counted("closed", 8);
    let whole = contents(&closed);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o555)).unwrap();
    // One without locks: none is made.
    let bare = machine.folder("bare");
    std::fs::create_dir_all(bare.join("rules.json")).unwrap();
    last_written(&bare, 8);
    let ended: Vec<PathBuf> = (0..names.len())
        .map(|n| machine.written(&format!("ended {n}"), 8))
        .collect();

    machine.look_from("new", &api_url);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    if state_in(&closed) != state_and_numbers().1 {
        assert_eq!(contents(&closed), whole);
    }
    assert_eq!(contents(&bare).len(), 1, "{:?}", contents(&bare));
    for dir in &ended {
        assert!(!dir.exists(), "{} stays", dir.display());
    }
    let group_of = |name: &str| {
        let mut groups = REMOVED_IN_ORDER.iter();
        groups.position(|group| group.contains(&name)).unwrap()
    };
    for stuck in &names {
        let left = contents(&machine.folder(stuck));
        assert!(left.contains_key(*stuck), "{stuck}: {left:?}");
        for name in names
            .iter()
            .filter(|name| group_of(name) != group_of(stuck))
        {
            assert_eq!(
                left.contains_key(*name),
                group_of(name) > group_of(stuck),
                "{name} beside {stuck}"
            );
        }
    }
    // The numbers are there before the first file goes, and once: the next
    // look goes on with the rest.
    for stuck in &numbered {
        let dir = machine.folder(&format!("numbered {stuck}"));
        for stays in [true, false] {
            assert_eq!(state_in(&dir), state_and_numbers().1, "{stuck}");
            let left = contents(&dir);
            for name in &names {
                let there = STAYS.contains(name)
                    || (stays && (name == stuck || group_of(name) > group_of(stuck)));
                if name == stuck || group_of(name) != group_of(stuck) {
                    assert_eq!(left.contains_key(*name), there, "{name} beside {stuck}");
                }
            }
            if stays {
                std::fs::remove_dir(dir.join(stuck)).unwrap();
                last_written(&dir, 8);
                machine.look_from("new", &api_url);
            }
        }
    }
}

#[test]
fn a_removal_follows_no_link() {
    use std::os::unix::fs::symlink;
    // A link has a time of its own.
    let old_link = |target: &Path, link: &Path| {
        symlink(target, link).unwrap();
        let mut touch = Command::new("touch");
        touch.args(["-h", "-t", "202001010000"]).arg(link);
        assert!(touch.status().unwrap().success());
    };
    let api_url = quick_api();

    // In the place of a session's folder, and in one.
    let machine = Machine::new();
    let outside = machine.counted("moved elsewhere", 8);
    let elsewhere = machine.project.join("elsewhere");
    std::fs::rename(&outside, &elsewhere).unwrap();
    last_written(&elsewhere, 8);
    let whole = contents(&elsewhere);
    let link = machine.folder("a link");
    old_link(&elsewhere, &link);
    let ended = machine.written("ended", 8);
    for name in ["entries.jsonl", "state.json", "state.lock"] {
        std::fs::remove_file(ended.join(name)).unwrap();
        old_link(&elsewhere.join(name), &ended.join(name));
    }
    old_link(&elsewhere, &ended.join("a folder"));
    set_time(&ended, SystemTime::now() - DAY * 8);
    machine.look_from("new", &api_url);
    assert!(!ended.exists(), "no folder was looked at");
    assert!(link.is_symlink());
    assert_eq!(contents(&elsewhere), whole);

    // In the place of the journal's folder, and of the one above it.
    for above in [false, true] {
        let machine = Machine::new();
        let ended = machine.written("ended", 8);
        let whole = contents(&ended);
        let linked = if above {
            machine.home.join(".contextstream")
        } else {
            machine.journal()
        };
        let elsewhere = machine.project.join("elsewhere");
        std::fs::rename(&linked, &elsewhere).unwrap();
        old_link(&elsewhere, &linked);
        let prompt = machine.prompt("new");
        machine.hook(&api_url, None, "user-prompt-submit", &prompt);
        machine.look_from("new", &api_url);
        assert_eq!(contents(&ended), whole);
        assert_eq!(contents(&machine.journal()).len(), 1, "something was made");
    }
}

/// The hooks that have the folders looked at, each with a setting and what the
/// client sends it. Every client's session start and prompt do, also where the
/// person switched the start text off.
fn hooks_that_start_a_look(
    machine: &Machine,
) -> [(&'static str, Option<Setting<'static>>, Value); 7] {
    let cwd = &machine.project;
    let start = json!({"session_id": SESSION, "cwd": cwd,
        "hook_event_name": "SessionStart", "source": "resume"});
    [
        ("session-start", None, start.clone()),
        (
            "session-start",
            Some(("CONTEXTSTREAM_SESSION_INIT_ENABLED", "false")),
            start,
        ),
        (
            "session-start",
            None,
            json!({"conversation_id": SESSION, "workspace_roots": [cwd],
                "hook_event_name": "sessionStart"}),
        ),
        ("user-prompt-submit", None, machine.prompt(SESSION)),
        (
            "copilot-session-start",
            None,
            json!({"sessionId": SESSION, "cwd": cwd, "source": "resume"}),
        ),
        ("droid-user-prompt-submit", None, machine.prompt(SESSION)),
        (
            "agy-session-start",
            None,
            json!({"conversationId": SESSION, "workspacePaths": [cwd]}),
        ),
    ]
}

/// The hooks themselves. The process they leave behind is told whose hook
/// started it, by each name a client gives its session.
#[test]
fn a_session_start_and_a_prompt_have_the_folders_looked_at_but_their_own() {
    let api_url = quick_api();
    let machine = Machine::new();
    let own = machine.counted(SESSION, 8);
    let whole = contents(&own);
    for (name, setting, input) in hooks_that_start_a_look(&machine) {
        let ended = machine.written("ended", 8);
        // A day after the last look, or the first one ever.
        if machine.swept().exists() {
            machine.last_look(24);
        }
        let began = now_secs();
        let (printed, success) = machine.hook_with(&api_url, setting, name, &input);
        assert!(success, "{name}: {printed:?}");
        wait_until(&format!("{name}: the old folder stays"), || !ended.exists());
        let looked: u64 = std::fs::read_to_string(machine.swept())
            .unwrap()
            .parse()
            .unwrap();
        assert!((began..=now_secs()).contains(&looked), "{name}");
        // It may be the last one looked at.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(contents(&own), whole, "{name}: {input}");
    }
}

/// Within a day of the last look they start nothing: neither the time of the
/// look, which is written before the process starts, nor a folder changes.
#[test]
fn a_prompt_or_a_session_start_with_a_fresh_stamp_starts_nothing() {
    let api_url = quick_api();
    let machine = Machine::new();
    let folders = [machine.counted("ended", 8), machine.written("unread", 8)];
    let whole = folders.each_ref().map(|dir| contents(dir));
    let looked = machine.last_look(23);
    for (name, setting, input) in hooks_that_start_a_look(&machine) {
        let (printed, success) = machine.hook_with(&api_url, setting, name, &input);
        assert!(success, "{name}: {printed:?}");
        assert_eq!(
            std::fs::read_to_string(machine.swept()).unwrap(),
            looked,
            "{name}"
        );
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(folders.each_ref().map(|dir| contents(dir)), whole);
}

/// The hook reads the time of the last look from a plain file alone: it waits
/// on no pipe, and what a link points to is not asked.
#[test]
fn a_link_or_a_pipe_in_the_place_of_the_stamp_is_replaced() {
    let api_url = quick_api();
    for pipe in [false, true] {
        let machine = Machine::new();
        let ended = machine.written("ended", 8);
        let elsewhere = machine.project.join("time");
        let just_now = now_secs().to_string();
        std::fs::write(&elsewhere, &just_now).unwrap();
        if pipe {
            let mut mkfifo = Command::new("mkfifo");
            assert!(mkfifo.arg(machine.swept()).status().unwrap().success());
        } else {
            std::os::unix::fs::symlink(&elsewhere, machine.swept()).unwrap();
        }
        let prompt = machine.prompt("new");
        let (_, success) = machine.hook(&api_url, None, "user-prompt-submit", &prompt);
        assert!(success);
        wait_until("the old folder stays", || !ended.exists());
        assert!(machine.swept().symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), just_now);
    }
}

#[test]
fn a_home_without_a_journal_is_given_none() {
    let machine = Machine::new();
    let api_url = quick_api();
    for (name, setting, input) in hooks_that_start_a_look(&machine) {
        machine.hook_with(&api_url, setting, name, &input);
    }
    machine.look_from("new", &api_url);
    assert!(!machine.journal().exists());
}

#[test]
fn nothing_is_removed_from_a_folder_where_contextstream_is_off() {
    let machine = Machine::new();
    let api_url = quick_api();
    let ended = machine.written("ended", 8);
    let whole = contents(&ended);
    let setting = machine.home.join(".contextstream").join("active.json");
    std::fs::write(&setting, r#"{"version":1,"active":"projects"}"#).unwrap();
    let prompt = machine.prompt("new");
    machine.hook(&api_url, None, "user-prompt-submit", &prompt);
    machine.look_from("new", &api_url);
    assert_eq!(contents(&ended), whole);
    assert!(!machine.swept().exists(), "the day's look was taken");

    // On again, the next prompt has it done.
    std::fs::remove_file(&setting).unwrap();
    machine.hook(&api_url, None, "user-prompt-submit", &prompt);
    wait_until("the old folder stays", || !ended.exists());
}

/// A process whose job did not reach it does not know whose folder stays.
#[test]
fn a_look_without_its_job_removes_nothing() {
    let machine = Machine::new();
    let ended = machine.written("ended", 8);
    let whole = contents(&ended);
    machine.hook(&quick_api(), None, "journal-sweep", &json!({}));
    assert_eq!(contents(&ended), whole);
}
