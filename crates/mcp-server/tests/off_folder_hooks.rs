//! In a folder where ContextStream is off, every hook answers what it
//! answers with `CONTEXTSTREAM_HOOK_ENABLED=false`: nothing injected, read,
//! captured or sent. The built binary, run as an editor runs it, against a
//! temporary home folder.
#![cfg(unix)]

use mcp_server::hook_handlers::host::{HookHost, HostEvent};
use mcp_server::hook_handlers::{OffAnswer, HOOKS};
use serde_json::{json, Value};
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const FINGERPRINT: &str = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
/// A name no output may carry: the off folders are under it.
const SECRET: &str = "acme-secret-client";

/// What a hook run left behind.
#[derive(Debug, PartialEq, Eq)]
struct Ran {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

/// A machine: a home folder, a linked checkout, a folder this machine's
/// list turns off, and a plain folder.
struct Machine {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(base.join("home/.contextstream")).unwrap();
        let machine = Self { _temp: temp, base };
        std::fs::create_dir_all(machine.plain()).unwrap();
        std::fs::create_dir_all(machine.listed().join(".git")).unwrap();
        let linked = machine.linked();
        std::fs::create_dir_all(linked.join(".git/contextstream")).unwrap();
        std::fs::create_dir_all(linked.join(".contextstream")).unwrap();
        std::fs::write(linked.join(".git/contextstream/repository-id"), FINGERPRINT).unwrap();
        std::fs::write(
            linked.join(".contextstream/config.json"),
            json!({
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "project_name": "app",
                "checkout_root": linked,
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        )
        .unwrap();
        machine
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    /// Linked to a project: on under either setting.
    fn linked(&self) -> PathBuf {
        self.base.join("work/app")
    }

    /// A checkout this machine's list turns off.
    fn listed(&self) -> PathBuf {
        self.base.join(SECRET).join("repo")
    }

    /// Linked to nothing: off under `projects`.
    fn plain(&self) -> PathBuf {
        self.base.join(SECRET).join("scratch")
    }

    fn active_file(&self) -> PathBuf {
        self.home().join(".contextstream/active.json")
    }

    /// The setting `projects`, with the listed checkout off.
    fn projects_only(self) -> Self {
        std::fs::write(
            self.active_file(),
            json!({"version": 1, "active": "projects",
                "folders": [{"path": self.listed(), "state": "off"}]})
            .to_string(),
        )
        .unwrap();
        self
    }

    /// A list that cannot be read.
    fn unreadable_list(self) -> Self {
        std::fs::write(self.active_file(), "{ not json").unwrap();
        self
    }

    fn command(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let home = self.home();
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_WATCH", "0")
            // Nothing listens here: a request that is made fails at once.
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env("NO_COLOR", "1");
        for (name, value) in env {
            command.env(name, value);
        }
        command
    }

    /// Run `hook <name>` in `cwd` with `input` on its standard input.
    fn hook(&self, cwd: &Path, name: &str, input: &str, env: &[(&str, &str)]) -> Ran {
        let mut child = self
            .command(cwd, &["hook", name], env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary starts");
        if let Some(mut stdin) = child.stdin.take() {
            // A hook that answers without reading may be gone already.
            match stdin.write_all(input.as_bytes()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(error) => panic!("write hook stdin: {error}"),
            }
        }
        let output = child.wait_with_output().expect("the hook ends");
        Ran {
            stdout: String::from_utf8(output.stdout).expect("UTF-8"),
            stderr: String::from_utf8(output.stderr).expect("UTF-8"),
            code: output.status.code(),
        }
    }

    /// Every file under the home folder and the off folders, with its size.
    fn files(&self) -> Vec<(PathBuf, u64)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.metadata() {
                    Ok(meta) if meta.is_dir() => walk(&path, out),
                    Ok(meta) => out.push((path, meta.len())),
                    Err(_) => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.home(), &mut out);
        walk(&self.base.join(SECRET), &mut out);
        // A session start in an off folder leaves one small record of the
        // session (`records`), and the connect-time command one answer for
        // the session's process (`answers`); everything else stays as it was.
        let (records, answers) = (self.records_dir(), self.answers_dir());
        out.retain(|(path, _)| !path.starts_with(&records) && !path.starts_with(&answers));
        out.sort();
        out
    }

    fn records_dir(&self) -> PathBuf {
        self.home().join(".contextstream/connected-off")
    }

    fn answers_dir(&self) -> PathBuf {
        self.home().join(".contextstream/connection-answers")
    }

    /// The records of sessions that connected while off: file contents.
    fn records(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.records_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }
}

/// What an editor (or the hook that starts a detached job) sends `name`,
/// for a session in `cwd`.
fn input_for(name: &str, cwd: &Path) -> String {
    let event = match name {
        "session-start" | "session-init" | "agy-session-start" => "SessionStart",
        "user-prompt-submit" | "on-save-intent" => "UserPromptSubmit",
        "pre-tool-use" | "package-bouncer" | "mid-run-notices" => "PreToolUse",
        "post-tool-use" | "post-write" | "git-bash-observed" => "PostToolUse",
        "post-tool-use-failure" => "PostToolUseFailure",
        "stop" => "Stop",
        "stop-failure" => "StopFailure",
        "session-end" => "SessionEnd",
        "subagent-start" => "SubagentStart",
        "subagent-stop" => "SubagentStop",
        "pre-compact" => "PreCompact",
        "post-compact" => "PostCompact",
        "notification" => "Notification",
        "permission-request" => "PermissionRequest",
        "instructions-loaded" => "InstructionsLoaded",
        "task-created" => "TaskCreated",
        "task-completed" => "TaskCompleted",
        "teammate-idle" => "TeammateIdle",
        "cwd-changed" => "CwdChanged",
        _ => "Other",
    };
    json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "transcript_path": cwd.join("transcript.jsonl"),
        "cwd": cwd,
        "hook_event_name": event,
        "source": "startup",
        "prompt": "remember that we deploy on Fridays",
        "tool_name": "Bash",
        "tool_input": {"command": "git status"},
        "tool_response": {"stdout": "", "stderr": "", "exit_code": 0},
        "agent_id": "agent-1",
        "agent_type": "Explore",
        "message": "Claude needs your permission",
        "old_cwd": cwd,
        "new_cwd": cwd,
        // What the detached jobs are given.
        "state": cwd.join("state.json"),
        "state_key": "k",
    })
    .to_string()
}

fn run_everything(machine: &Machine, cwd: &Path, env: &[(&str, &str)]) -> Vec<(String, Ran)> {
    HOOKS
        .iter()
        .map(|(name, _)| {
            (
                name.to_string(),
                machine.hook(cwd, name, &input_for(name, cwd), env),
            )
        })
        .collect()
}

#[test]
fn every_hook_answers_in_an_off_folder_what_it_answers_with_the_hooks_switched_off() {
    // The answers of the machine-wide switch, on a machine where nothing
    // says off.
    let plain_machine = Machine::new();
    let off_machine = Machine::new().projects_only();
    assert!(HOOKS.len() >= 50);

    for folder in [Machine::plain, Machine::listed] {
        let switched_off = run_everything(
            &plain_machine,
            &folder(&plain_machine),
            &[("CONTEXTSTREAM_HOOK_ENABLED", "false")],
        );
        let before = off_machine.files();
        let in_off_folder = run_everything(&off_machine, &folder(&off_machine), &[]);
        for ((name, expected), (_, got)) in switched_off.iter().zip(&in_off_folder) {
            let answer = HOOKS.iter().find(|(hook, _)| hook == name).unwrap().1;
            if answer == OffAnswer::GitHook {
                // The switch does not stop Git's hooks; the off folder does.
                assert_eq!(got.stdout, "", "{name}");
                assert_eq!(got.stderr, "", "{name}");
                assert_eq!(got.code, Some(0), "{name}");
                continue;
            }
            assert_eq!(got, expected, "{name}");
            match answer {
                OffAnswer::EmptyJson => assert_eq!(got.stdout, "{}\n", "{name}"),
                _ => assert_eq!(got.stdout, "", "{name}"),
            }
            assert_eq!(got.stderr, "", "{name}");
            assert_eq!(got.code, Some(0), "{name}");
        }
        // Nothing was written: no state, no capture, no marker.
        assert_eq!(off_machine.files(), before);
    }

    // The same hooks in the linked checkout of the same machine are not
    // switched off: the session start says something.
    let linked = off_machine.linked();
    let started = off_machine.hook(
        &linked,
        "session-start",
        &input_for("session-start", &linked),
        &[],
    );
    assert!(started.stdout.contains("ContextStream"), "{started:?}");
    assert!(
        started.stdout.contains("mcp__contextstream__init("),
        "{started:?}"
    );
}

#[test]
fn the_hooks_named_for_a_client_answer_empty_in_an_off_folder() {
    let plain_machine = Machine::new();
    let off_machine = Machine::new().projects_only();
    for host in HookHost::ALL {
        for event in HostEvent::ALL {
            let name = host.hook_name(event);
            for folder in [Machine::plain, Machine::listed] {
                let cwd = folder(&plain_machine);
                let expected = plain_machine.hook(
                    &cwd,
                    &name,
                    &input_for("session-start", &cwd),
                    &[("CONTEXTSTREAM_HOOK_ENABLED", "false")],
                );
                assert_eq!(expected.stdout, "{}\n", "{name}");
                let cwd = folder(&off_machine);
                let before = off_machine.files();
                let got = off_machine.hook(&cwd, &name, &input_for("session-start", &cwd), &[]);
                assert_eq!(got, expected, "{name}");
                assert_eq!(off_machine.files(), before, "{name}");
            }
        }
    }
}

#[test]
fn the_environment_decides_before_the_files() {
    let machine = Machine::new();
    let cwd = machine.linked();
    // On by its link, off by the session's environment.
    let off = machine.hook(
        &cwd,
        "session-start",
        &input_for("session-start", &cwd),
        &[("CONTEXTSTREAM_ACTIVE", "off")],
    );
    assert_eq!(off.stdout, "{}\n");
    // The folder is the input's `cwd`, not the process's: a hook started in
    // an on folder for a session in an off one is silent, and the reverse
    // is not.
    let machine = Machine::new().projects_only();
    let silent = machine.hook(
        &machine.linked(),
        "session-start",
        &input_for("session-start", &machine.plain()),
        &[],
    );
    assert_eq!(silent.stdout, "{}\n");
    let speaks = machine.hook(
        &machine.plain(),
        "session-start",
        &input_for("session-start", &machine.linked()),
        &[],
    );
    assert!(speaks.stdout.contains("ContextStream"), "{speaks:?}");
    // No input at all: the process's folder decides.
    let no_input = machine.hook(&machine.plain(), "session-start", "", &[]);
    assert_eq!(no_input.stdout, "{}\n");
}

#[test]
fn the_not_linked_warning_is_not_shown_in_an_off_folder() {
    const WARNING: &str = "is not linked to ContextStream on this machine";
    // A checkout that is linked to nothing, with credentials: where
    // ContextStream is on, the session start warns that nothing is uploaded
    // from it.
    let machine = Machine::new();
    let cwd = machine.listed();
    let env = [("CONTEXTSTREAM_API_KEY", "test-key")];
    let on = machine.hook(
        &cwd,
        "session-start",
        &input_for("session-start", &cwd),
        &env,
    );
    assert!(on.stdout.contains(WARNING), "{on:?}");
    // The same checkout once this machine's list turns it off: nothing.
    let machine = Machine::new().projects_only();
    let cwd = machine.listed();
    let off = machine.hook(
        &cwd,
        "session-start",
        &input_for("session-start", &cwd),
        &env,
    );
    assert_eq!(off.stdout, "{}\n");
    assert!(!off.stdout.contains(WARNING));
    assert_eq!(off.stderr, "");
}

fn tool_call(cwd: &Path, tool: &str) -> String {
    json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "cwd": cwd,
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": {"query": "where is the deploy script"},
    })
    .to_string()
}

#[test]
fn a_contextstream_tool_called_from_an_off_folder_is_refused_with_one_line() {
    let machine = Machine::new().projects_only();
    for cwd in [machine.plain(), machine.listed()] {
        let before = machine.files();
        for tool in [
            "mcp__contextstream__search",
            "mcp__contextstream__init",
            "mcp__claude_ai_ContextStream__memory",
            "mcp__plugin_contextstream_contextstream__context",
        ] {
            for hook in ["pre-tool-use", "mid-run-notices"] {
                let ran = machine.hook(&cwd, hook, &tool_call(&cwd, tool), &[]);
                assert_eq!(ran.code, Some(0), "{tool}: {ran:?}");
                let answer: Value = serde_json::from_str(ran.stdout.trim())
                    .unwrap_or_else(|_| panic!("{tool}: {ran:?}"));
                let specific = &answer["hookSpecificOutput"];
                assert_eq!(specific["hookEventName"], "PreToolUse", "{tool}");
                assert_eq!(specific["permissionDecision"], "deny", "{tool}");
                let reason = specific["permissionDecisionReason"].as_str().unwrap();
                assert_eq!(
                    reason,
                    "ContextStream is off in this folder. To turn it on, run `contextstream-mcp on` in this folder, then start a new session."
                );
                assert_eq!(answer.as_object().unwrap().len(), 1, "{answer}");
                assert_eq!(specific.as_object().unwrap().len(), 3, "{answer}");
                assert!(!ran.stdout.contains(SECRET), "{ran:?}");
            }
        }
        // Any other tool, another server's included, is not ContextStream's
        // business in an off folder.
        for tool in ["Bash", "Read", "mcp__github__search_code", "Grep"] {
            let ran = machine.hook(&cwd, "pre-tool-use", &tool_call(&cwd, tool), &[]);
            assert_eq!(ran.stdout, "{}\n", "{tool}");
        }
        // Cursor is refused in its own words.
        let cursor = json!({
            "hook_event_name": "preToolUse",
            "workspace_roots": [cwd],
            "tool_name": "mcp__contextstream__search",
            "tool_input": {},
        })
        .to_string();
        let ran = machine.hook(&cwd, "pre-tool-use", &cursor, &[]);
        let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
        assert_eq!(answer["permission"], "deny", "{ran:?}");
        assert!(answer["agent_message"]
            .as_str()
            .unwrap()
            .contains("contextstream-mcp on"));
        // The machine-wide switch still silences the hook altogether.
        let ran = machine.hook(
            &cwd,
            "pre-tool-use",
            &tool_call(&cwd, "mcp__contextstream__search"),
            &[("CONTEXTSTREAM_HOOK_ENABLED", "false")],
        );
        assert_eq!(ran.stdout, "{}\n");
        assert_eq!(machine.files(), before);
    }
    // In the linked checkout the call is not refused for the folder.
    let cwd = machine.linked();
    let ran = machine.hook(
        &cwd,
        "pre-tool-use",
        &tool_call(&cwd, "mcp__contextstream__init"),
        &[],
    );
    assert!(!ran.stdout.contains("is off in this folder"), "{ran:?}");
}

/// What `agy` gives its `PreToolUse` hook for a call of `server`'s `init`:
/// started in `cwd`, with `workspace` its folders (`cwd` and what
/// `--add-dir` added).
fn agy_tool_call(cwd: &Path, workspace: &[PathBuf], server: &str) -> String {
    json!({
        "hookEventName": "PreToolUse",
        "cwd": cwd,
        "workspacePaths": workspace,
        "stepIdx": 3,
        "toolCall": {
            "name": "call_mcp_tool",
            "args": {"ServerName": server, "ToolName": "init", "Arguments": {}},
        },
    })
    .to_string()
}

/// Antigravity's own `PreToolUse` hook: a ContextStream call from a session
/// in an off folder is denied with the line the servers refuse with, and
/// nothing that could deny is answered elsewhere.
#[test]
fn agy_denies_a_contextstream_call_from_an_off_folder_and_answers_nothing_else() {
    const DENIED: &str = "{\"decision\":\"deny\",\"reason\":\"ContextStream is off in this folder. To turn it on, run `contextstream-mcp on` in this folder, then start a new session.\"}\n";
    let machine = Machine::new().projects_only();
    let (home, linked) = (machine.home(), machine.linked());
    let before = machine.files();
    for cwd in [machine.plain(), machine.listed()] {
        let call = |server: &str| {
            machine.hook(
                &cwd,
                "agy-pre-tool-use",
                &agy_tool_call(&cwd, std::slice::from_ref(&cwd), server),
                &[],
            )
        };
        let ran = call("contextstream");
        assert_eq!(ran.stdout, DENIED, "{ran:?}");
        assert_eq!((ran.stderr.as_str(), ran.code), ("", Some(0)));
        assert!(!ran.stdout.contains(SECRET));
        assert_eq!(call("github").stdout, "{}\n");
    }
    // In the linked checkout nothing could deny.
    let ran = machine.hook(
        &linked,
        "agy-pre-tool-use",
        &agy_tool_call(&linked, std::slice::from_ref(&linked), "contextstream"),
        &[],
    );
    assert_eq!(ran.stdout, "{}\n", "{ran:?}");

    // Started in the home folder (`agy --add-dir`): the one other folder
    // decides, whether the home folder itself is off (`projects`) or on.
    let from_home = |machine: &Machine, folder: PathBuf| {
        let home = machine.home();
        machine
            .hook(
                &home,
                "agy-pre-tool-use",
                &agy_tool_call(&home, &[home.clone(), folder], "contextstream"),
                &[],
            )
            .stdout
    };
    assert_eq!(from_home(&machine, machine.plain()), DENIED);
    assert_eq!(from_home(&machine, linked.clone()), "{}\n");
    let everywhere = Machine::new();
    std::fs::write(
        everywhere.active_file(),
        json!({"version": 1, "folders": [{"path": everywhere.listed(), "state": "off"}]})
            .to_string(),
    )
    .unwrap();
    assert_eq!(from_home(&everywhere, everywhere.listed()), DENIED);
    assert_eq!(from_home(&everywhere, everywhere.plain()), "{}\n");
    // No folder but the home folder: nothing says where the session is.
    let ran = machine.hook(
        &home,
        "agy-pre-tool-use",
        &agy_tool_call(&home, std::slice::from_ref(&home), "contextstream"),
        &[],
    );
    assert_eq!(ran.stdout, "{}\n");
    assert_eq!(machine.files(), before);
}

#[test]
fn an_unreadable_list_is_told_to_the_person_once_at_session_start_and_nothing_else_speaks() {
    let machine = Machine::new().unreadable_list();
    let cwd = machine.linked();
    let before = machine.files();
    let start = |source: &str| {
        let mut input: Value = serde_json::from_str(&input_for("session-start", &cwd)).unwrap();
        input["source"] = json!(source);
        machine.hook(&cwd, "session-start", &input.to_string(), &[])
    };
    for source in ["startup", "resume", "clear"] {
        let ran = start(source);
        assert_eq!(ran.code, Some(0), "{ran:?}");
        assert_eq!(ran.stderr, "");
        let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
        // To the person (`systemMessage`), and nothing for the model.
        assert_eq!(answer.as_object().unwrap().len(), 1, "{answer}");
        let message = answer["systemMessage"].as_str().expect("a message");
        let file = machine.active_file().display().to_string();
        assert!(message.contains(&file), "{message}");
        assert!(message.contains("contextstream-mcp where"), "{message}");
        assert_eq!(message.lines().count(), 1, "{message}");
    }
    // Not again when the same session compacts.
    assert_eq!(start("compact").stdout, "{}\n");
    // Every other hook is as silent as for any other reason.
    for (name, answer) in HOOKS {
        if matches!(*name, "session-start" | "session-init") {
            continue;
        }
        let ran = machine.hook(&cwd, name, &input_for(name, &cwd), &[]);
        let expected = if *answer == OffAnswer::EmptyJson {
            "{}\n"
        } else {
            ""
        };
        assert_eq!(ran.stdout, expected, "{name}");
        assert_eq!(ran.stderr, "", "{name}");
    }
    // Codex takes the same field at its session start.
    let codex = json!({
        "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
        "transcript_path": cwd.join("rollout-2026-12-03T13-16-28-01a23c0c.jsonl"),
        "cwd": cwd,
        "hook_event_name": "SessionStart",
        "model": "gpt-6.1-sol",
        "permission_mode": "default",
        "source": "startup"
    })
    .to_string();
    let ran = machine.hook(&cwd, "session-start", &codex, &[]);
    let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
    assert!(answer["systemMessage"].is_string(), "{ran:?}");
    assert_eq!(answer.as_object().unwrap().len(), 1, "{answer}");
    // Cursor has no place for a message the model does not read.
    let cursor = json!({"hook_event_name": "sessionStart", "workspace_roots": [cwd]}).to_string();
    assert_eq!(
        machine.hook(&cwd, "session-start", &cursor, &[]).stdout,
        "{}\n"
    );
    // Of the clients with hook names of their own, the one that shows a
    // hook's message to the person gets it; the others get `{}`.
    for host in HookHost::ALL {
        let name = host.hook_name(HostEvent::SessionStart);
        let ran = machine.hook(&cwd, &name, &input_for("session-start", &cwd), &[]);
        if host == HookHost::Gemini {
            let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
            assert!(answer["systemMessage"].is_string(), "{name}: {ran:?}");
            assert_eq!(answer.as_object().unwrap().len(), 1, "{answer}");
        } else {
            assert_eq!(ran.stdout, "{}\n", "{name}");
        }
        let prompt = host.hook_name(HostEvent::Prompt);
        let ran = machine.hook(&cwd, &prompt, &input_for("user-prompt-submit", &cwd), &[]);
        assert_eq!(ran.stdout, "{}\n", "{prompt}");
    }
    assert_eq!(machine.files(), before);
}

#[test]
fn a_directory_change_prints_nothing_in_either_direction() {
    // Claude Code delivers nothing a CwdChanged hook prints.
    let machine = Machine::new().projects_only();
    let (on, off) = (machine.linked(), machine.plain());
    let before = machine.files();
    for (old, new) in [
        (&off, &on),
        (&on, &off),
        (&off, &machine.listed()),
        (&on, &on),
    ] {
        let input = json!({
            "session_id": SESSION,
            "cwd": new,
            "hook_event_name": "CwdChanged",
            "old_cwd": old,
            "new_cwd": new,
        })
        .to_string();
        let ran = machine.hook(new, "cwd-changed", &input, &[]);
        assert_eq!(ran.stdout, "{}\n");
        assert_eq!(ran.stderr, "");
        assert_eq!(ran.code, Some(0));
    }
    assert_eq!(machine.files(), before);
    assert!(machine.records().is_empty());
}

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

/// What a session whose connection was made from a folder that is on now is
/// told (`connected_off::RECONNECT`).
const RECONNECT: &str = "ContextStream is on here, but this session connected while it was off, so its ContextStream tools are not loaded. To load them, run `/mcp`, select `contextstream`, and choose Reconnect.";

/// The first line of the start text, the sign the global rules wait for
/// (`session_start::ON_LINE`), and what a session whose tools are back is
/// told with it.
const BACK: &str = "[CONTEXTSTREAM] ContextStream is on in this folder. This session's ContextStream tools are loaded now.";

/// What a session that started in `start`, where ContextStream is still off,
/// is told in `here` (`connected_off::moved_advice`).
fn moved(start: &Path, here: &Path, session: &str) -> String {
    format!(
        "ContextStream is on in this folder, but this session started in {}, where it is off, so it has no ContextStream tools, and reconnecting will not add them. To use them, exit and start Claude Code in {}; `claude --resume {session}` there continues this conversation.",
        start.display(),
        here.display()
    )
}

/// A hook input of the session `session` in `cwd`.
fn input_of(name: &str, cwd: &Path, session: &str, change: Value) -> String {
    let mut input: Value = serde_json::from_str(&input_for(name, cwd)).unwrap();
    input["session_id"] = json!(session);
    for (key, value) in change.as_object().unwrap() {
        input[key] = value.clone();
    }
    input.to_string()
}

/// One Claude Code process, as it names itself to the headers command and to
/// each of its hooks: its messaging socket (a file stands in for it) and its
/// id of the process (`CLAUDE_PID`), which its hooks are given as well.
struct Process {
    socket: String,
    pid: String,
}

impl Process {
    fn new(machine: &Machine, n: u32) -> Self {
        let socket = machine.base.join("sockets").join(format!("{n}.sock"));
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, "").unwrap();
        Self {
            socket: socket.display().to_string(),
            pid: (40_000 + n).to_string(),
        }
    }

    fn env(&self) -> Vec<(&str, &str)> {
        vec![
            ("CLAUDE_CODE_MESSAGING_SOCKET", self.socket.as_str()),
            ("CLAUDE_PID", self.pid.as_str()),
        ]
    }

    /// The last hook of a session: Claude Code 2.1.352 takes the socket away.
    fn last(&self) -> Vec<(&str, &str)> {
        vec![("CLAUDE_PID", self.pid.as_str())]
    }
}

impl Machine {
    /// The list with `folder` turned on as well (`contextstream-mcp on`).
    fn turn_on(&self, folder: &Path) {
        std::fs::write(
            self.active_file(),
            json!({"version": 1, "active": "projects", "folders": [
                {"path": self.listed(), "state": "off"},
                {"path": folder, "state": "on"},
            ]})
            .to_string(),
        )
        .unwrap();
    }

    /// The records of sessions that connected while off, parsed.
    fn record_values(&self) -> Vec<Value> {
        self.records()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect()
    }

    /// The answers the headers command kept for session processes.
    fn answers(&self) -> Vec<Value> {
        let mut out: Vec<Value> = std::fs::read_dir(self.answers_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| {
                        serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap())
                            .unwrap()
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|answer| answer["at"].to_string());
        out
    }

    /// A session of `process` starts in `folder` and connects from there.
    fn start(&self, folder: &Path, session: &str, process: &Process) -> Ran {
        let ran = self.hook(
            folder,
            "session-start",
            &input_of("session-start", folder, session, json!({})),
            &process.env(),
        );
        let (connected, _) = headers(self, folder, &process.env());
        assert_eq!(connected.code, Some(0), "{connected:?}");
        ran
    }

    /// The session `session` of `process` sends a prompt in `folder`.
    fn prompt(&self, folder: &Path, session: &str, process: &Process) -> Ran {
        self.hook(
            folder,
            "user-prompt-submit",
            &input_of("user-prompt-submit", folder, session, json!({})),
            &process.env(),
        )
    }
}

/// The advice a prompt's answer carries, to the person and to the model
/// alike; `None` for an answer that carries nothing.
fn advice_of(ran: &Ran) -> Option<String> {
    assert_eq!(ran.code, Some(0), "{ran:?}");
    assert_eq!(ran.stderr, "", "{ran:?}");
    if ran.stdout == "{}\n" {
        return None;
    }
    let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
    let said = answer["systemMessage"].as_str().expect("for the person");
    assert_eq!(answer["hookSpecificOutput"]["additionalContext"], said);
    assert_eq!(
        answer["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    assert_eq!(answer.as_object().unwrap().len(), 2, "{answer}");
    Some(said.to_string())
}

/// What a prompt's answer gives the model.
fn context_of(ran: &Ran) -> String {
    assert_eq!(ran.code, Some(0), "{ran:?}");
    let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
    answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// What a tool-call hook decided (`deny`, `allow`, ...), or "" for none.
fn decision_of(ran: &Ran) -> String {
    let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap_or_default();
    answer["hookSpecificOutput"]["permissionDecision"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A session that connected while its folder was off has no ContextStream
/// tools for as long as that connection lives. After it moves into a folder
/// where ContextStream is on, no hook denies a call or names a tool it does
/// not have, nothing is sent for it, and its next prompt says once how to
/// get the tools.
#[test]
fn a_session_that_connected_while_off_is_not_steered_to_tools_it_does_not_have() {
    let machine = Machine::new().projects_only();
    let api = Counted::new();
    let url = api.url();
    let process = Process::new(&machine, 1);
    let mut env = vec![
        ("CONTEXTSTREAM_API_URL", url.as_str()),
        ("CONTEXTSTREAM_API_KEY", "test-key"),
        ("CONTEXTSTREAM_RUN_PROGRESS", "on"),
    ];
    env.extend(process.env());
    let (off, on) = (machine.plain(), machine.linked());
    let none = json!({});

    // It starts in the off folder and connects from there: silent, no
    // request, one record of the session and the connection's answer.
    let ran = machine.hook(
        &off,
        "session-start",
        &input_of("session-start", &off, SESSION, none.clone()),
        &env,
    );
    assert_eq!(ran.stdout, "{}\n");
    let (ran, _) = headers(&machine, &off, &env);
    assert_eq!(ran.stdout, "{\"x-contextstream-active\":\"off\"}\n");
    let records = machine.record_values();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["folder"], json!(off));
    assert_eq!(records[0]["pid"], json!(40_001));
    let answers = machine.answers();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["active"], "off");
    assert_eq!(answers[0]["folder"], json!(off));
    // Nothing of the session or of its socket names them.
    for name in std::fs::read_dir(machine.records_dir())
        .unwrap()
        .chain(std::fs::read_dir(machine.answers_dir()).unwrap())
    {
        let name = name.unwrap().file_name().to_string_lossy().into_owned();
        assert_eq!(name.len(), 32, "{name}");
        assert!(!name.contains("1111") && !name.contains("sock"), "{name}");
    }
    // A compaction or a `/clear` there connects nothing, and a resume of
    // the same session in this process changes nothing.
    for source in ["compact", "clear", "resume"] {
        machine.hook(
            &off,
            "session-start",
            &input_of("session-start", &off, SESSION, json!({"source": source})),
            &env,
        );
    }
    assert_eq!(machine.record_values(), records);

    // It moves into the on folder. No tool call is denied or advised.
    for (hook, change) in [
        (
            "pre-tool-use",
            json!({"tool_name": "Glob", "tool_input": {"pattern": "**/*.rs"}}),
        ),
        (
            "pre-tool-use",
            json!({"tool_name": "Grep", "tool_input": {"pattern": "fn main"}}),
        ),
        (
            "pre-tool-use",
            json!({"tool_name": "Bash", "tool_input": {"command": "grep -rn main src"}}),
        ),
        (
            "pre-tool-use",
            json!({"tool_name": "Task", "tool_input": {"subagent_type": "Explore", "prompt": "find it"}}),
        ),
        (
            "pre-tool-use",
            json!({"tool_name": "mcp__github__search_code", "tool_input": {"q": "x"}}),
        ),
        (
            "pre-tool-use",
            json!({"tool_name": "Write", "tool_input": {"file_path": on.join("PLAN.md"), "content": "plan"}}),
        ),
        (
            "post-tool-use",
            json!({"tool_name": "Edit", "tool_input": {"file_path": on.join("a.rs")}}),
        ),
        ("post-tool-use-failure", json!({"tool_name": "Bash"})),
        ("git-bash-observed", json!({})),
        ("subagent-start", json!({})),
        ("subagent-stop", json!({})),
        ("stop", json!({})),
        ("pre-compact", json!({})),
        ("post-compact", json!({})),
        ("notification", json!({})),
        // A compaction, a `/clear` and a `/resume` keep the connection.
        ("session-start", json!({"source": "compact"})),
        ("session-start", json!({"source": "clear"})),
        ("session-start", json!({"source": "resume"})),
        ("cwd-changed", json!({"old_cwd": off, "new_cwd": on})),
    ] {
        let ran = machine.hook(
            &on,
            hook,
            &input_of(hook, &on, SESSION, change.clone()),
            &env,
        );
        assert_eq!(ran.stdout, "{}\n", "{hook} {change}");
        assert_eq!(ran.stderr, "", "{hook}");
        assert_eq!(ran.code, Some(0), "{hook}");
    }

    // Its next prompt says once, to the person and to the model, that a
    // reconnect will not help and what will.
    let prompt = input_of("user-prompt-submit", &on, SESSION, none.clone());
    let ran = machine.hook(&on, "user-prompt-submit", &prompt, &env);
    let advice = advice_of(&ran).expect("told");
    assert_eq!(advice, moved(&off, &on, SESSION));
    assert!(
        !advice.contains("mcp__") && !advice.contains("/mcp"),
        "{advice}"
    );
    assert!(!advice.starts_with("[CONTEXTSTREAM"), "{advice}");
    assert_eq!(machine.record_values()[0]["told"], json!(["moved"]));
    for _ in 0..2 {
        let ran = machine.hook(&on, "user-prompt-submit", &prompt, &env);
        assert_eq!(ran.stdout, "{}\n", "told once");
    }

    // None of it asked the API for anything.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        api.connections(),
        0,
        "a hook of a session without tools connected"
    );

    // A session of another process in the same folder, which connected
    // there, is served as ever.
    let other = "44444444-4444-4444-8444-444444444444";
    let ran = machine.start(&on, other, &Process::new(&machine, 2));
    assert!(ran.stdout.contains("mcp__contextstream__init("), "{ran:?}");
    assert_eq!(machine.answers().len(), 1, "nothing kept for it");

    // Back in the off folder a ContextStream call is still refused (the
    // session lists none, but the refusal costs nothing).
    let ran = machine.hook(
        &off,
        "pre-tool-use",
        &tool_call(&off, "mcp__contextstream__search"),
        &env,
    );
    assert!(
        ran.stdout.contains("\"permissionDecision\":\"deny\""),
        "{ran:?}"
    );
}

/// A reconnect asks for the headers in the folder the session's process
/// started in. While that folder is off, a session that moved out of it is
/// told to start where it is now; once it is on, to reconnect; and once it
/// reconnected, its hooks speak at once, as in any on folder, its next
/// prompt opening with the start text the global rules wait for.
#[test]
fn the_advice_follows_the_folder_the_connection_was_made_from_and_a_reconnect_ends_the_silence() {
    let machine = Machine::new().projects_only();
    let process = Process::new(&machine, 1);
    let (off, on) = (machine.plain(), machine.linked());
    machine.start(&off, SESSION, &process);

    // The start folder is still off: reconnecting would not help.
    let told = advice_of(&machine.prompt(&on, SESSION, &process));
    assert_eq!(told, Some(moved(&off, &on, SESSION)));
    assert_eq!(advice_of(&machine.prompt(&on, SESSION, &process)), None);

    // The start folder is turned on: a reconnect would load them now. Said
    // once, as well.
    machine.turn_on(&off);
    let told = advice_of(&machine.prompt(&on, SESSION, &process));
    assert_eq!(told.as_deref(), Some(RECONNECT));
    assert_eq!(advice_of(&machine.prompt(&on, SESSION, &process)), None);
    assert_eq!(
        machine.record_values()[0]["told"],
        json!(["moved", "reconnect"])
    );

    // The person reconnects: Claude Code asks for the headers again, in the
    // folder the process started in.
    let (ran, _) = headers(&machine, &off, &process.env());
    assert!(
        ran.stdout.contains("\"x-contextstream-active\":\"on\""),
        "{ran:?}"
    );
    assert_eq!(machine.answers()[0]["active"], "on");

    // At once its hooks run as in any on folder: the next prompt opens with
    // the start text, and this folder's init call.
    let context = context_of(&machine.prompt(&on, SESSION, &process));
    assert!(context.starts_with(&format!("{BACK}\n")), "{context}");
    let init = format!(
        "`mcp__contextstream__init(folder_path=\"{}\", workspace_id=\"{WORKSPACE}\", project_id=\"{PROJECT}\"",
        on.display()
    );
    assert!(context.contains(&init), "{context}");
    // Once.
    let ran = machine.prompt(&on, SESSION, &process);
    assert!(!ran.stdout.contains(BACK), "{ran:?}");
    // And the first ContextStream call is init, as after a session start in
    // this folder.
    let search = input_of(
        "pre-tool-use",
        &on,
        SESSION,
        json!({"tool_name": "mcp__contextstream__search", "tool_input": {"query": "x"}}),
    );
    let reconnected = machine.hook(&on, "pre-tool-use", &search, &process.env());
    let fresh = Process::new(&machine, 2);
    let fresh_session = "44444444-4444-4444-8444-444444444444";
    machine.start(&on, fresh_session, &fresh);
    machine.prompt(&on, fresh_session, &fresh);
    let started_here = machine.hook(
        &on,
        "pre-tool-use",
        &input_of(
            "pre-tool-use",
            &on,
            fresh_session,
            json!({"tool_name": "mcp__contextstream__search", "tool_input": {"query": "x"}}),
        ),
        &fresh.env(),
    );
    assert_eq!(decision_of(&reconnected), decision_of(&started_here));
    assert_eq!(decision_of(&reconnected), "deny", "{reconnected:?}");
}

/// Two sessions started in the same off folder, in two processes: each is
/// decided by its own connection.
#[test]
fn two_processes_in_one_folder_are_told_apart() {
    let machine = Machine::new().projects_only();
    let flip = machine.plain();
    let (one, two) = (Process::new(&machine, 1), Process::new(&machine, 2));
    machine.start(&flip, "s-one", &one);
    machine.start(&flip, "s-two", &two);
    assert_eq!(machine.answers().len(), 2);
    machine.turn_on(&flip);
    for (session, process) in [("s-one", &one), ("s-two", &two)] {
        let told = advice_of(&machine.prompt(&flip, session, process));
        assert_eq!(told.as_deref(), Some(RECONNECT), "{session}");
    }
    // One of them reconnects.
    headers(&machine, &flip, &one.env());
    let context = context_of(&machine.prompt(&flip, "s-one", &one));
    assert!(context.starts_with(BACK), "{context}");
    // The other still lacks the tools: nothing is said or denied.
    assert_eq!(machine.prompt(&flip, "s-two", &two).stdout, "{}\n");
    let stop = input_of("stop", &flip, "s-two", json!({}));
    assert_eq!(
        machine.hook(&flip, "stop", &stop, &two.env()).stdout,
        "{}\n"
    );
}

/// Only a new connection makes the record: a startup or a resume. A `/clear`
/// connects nothing, and neither makes nor removes it; the conversation it
/// starts runs in the same process, without tools, and is told so.
#[test]
fn a_clear_neither_makes_nor_removes_the_record_and_a_compaction_makes_none() {
    let machine = Machine::new().projects_only();
    let process = Process::new(&machine, 1);
    let (off, on) = (machine.plain(), machine.linked());
    for source in ["clear", "compact"] {
        let ran = machine.hook(
            &off,
            "session-start",
            &input_of("session-start", &off, SESSION, json!({"source": source})),
            &process.env(),
        );
        assert_eq!(ran.stdout, "{}\n");
        assert!(machine.records().is_empty(), "{source}");
    }

    machine.start(&off, SESSION, &process);
    let (records, answers) = (machine.records(), machine.answers());
    assert_eq!((records.len(), answers.len()), (1, 1));
    // `/clear`: the conversation ends for that reason, a new one starts in
    // the same process, with a new id.
    let cleared = "55555555-5555-4555-8555-555555555555";
    for folder in [&off, &on] {
        let ran = machine.hook(
            folder,
            "session-end",
            &input_of("session-end", folder, SESSION, json!({"reason": "clear"})),
            &process.env(),
        );
        assert_eq!(ran.stdout, "{}\n");
    }
    machine.hook(
        &off,
        "session-start",
        &input_of("session-start", &off, cleared, json!({"source": "clear"})),
        &process.env(),
    );
    assert_eq!(machine.records(), records);
    assert_eq!(machine.answers(), answers);

    // The new conversation has no tools either: told, not steered.
    let told = advice_of(&machine.prompt(&on, cleared, &process));
    assert_eq!(told, Some(moved(&off, &on, cleared)));

    // An in-process `/resume` of another conversation keeps the connection
    // as well.
    machine.hook(
        &on,
        "session-end",
        &input_of("session-end", &on, cleared, json!({"reason": "resume"})),
        &process.env(),
    );
    assert_eq!(machine.answers(), answers);

    // The process ends. Its last hook is given no socket: the record names
    // the process, and its answer and records go.
    let ran = machine.hook(
        &on,
        "session-end",
        &input_of(
            "session-end",
            &on,
            cleared,
            json!({"reason": "prompt_input_exit"}),
        ),
        &process.last(),
    );
    assert_eq!(ran.stdout, "{}\n");
    assert!(machine.records().is_empty(), "{:?}", machine.records());
    assert!(machine.answers().is_empty());
}

/// Where Claude Code names no process (an older Claude Code), the record of
/// the session decides as before: it goes when the session shows it has its
/// tools, or ends.
#[test]
fn without_a_name_for_the_process_the_record_decides_and_goes_when_it_has_them_or_ends() {
    let machine = Machine::new().projects_only();
    let (off, on) = (machine.plain(), machine.linked());
    let start_off = |session: &str| {
        machine.hook(
            &off,
            "session-start",
            &input_of("session-start", &off, session, json!({})),
            &[],
        );
        assert_eq!(machine.records().len(), 1, "{session}");
    };

    // Told by the folder it started in.
    start_off(SESSION);
    let prompt = input_of("user-prompt-submit", &on, SESSION, json!({}));
    let ran = machine.hook(&on, "user-prompt-submit", &prompt, &[]);
    assert_eq!(advice_of(&ran), Some(moved(&off, &on, SESSION)));
    let ran = machine.hook(&on, "user-prompt-submit", &prompt, &[]);
    assert_eq!(ran.stdout, "{}\n");

    // It reconnected (`/mcp`): the model calls a ContextStream tool, which
    // only a session that lists them can. The hook runs as in any on folder
    // from then on.
    let call = input_of(
        "pre-tool-use",
        &on,
        SESSION,
        json!({"tool_name": "mcp__contextstream__init", "tool_input": {"folder_path": on}}),
    );
    let ran = machine.hook(&on, "pre-tool-use", &call, &[]);
    assert_eq!(ran.code, Some(0), "{ran:?}");
    assert!(!ran.stdout.contains("\"deny\""), "{ran:?}");
    assert!(machine.records().is_empty());
    let ran = machine.hook(
        &on,
        "session-start",
        &input_of("session-start", &on, SESSION, json!({"source": "compact"})),
        &[],
    );
    assert!(
        ran.stdout.contains("ContextStream"),
        "the hooks speak again: {ran:?}"
    );

    // It is resumed in the on folder: a new process, which connects there.
    start_off("resumed");
    let ran = machine.hook(
        &on,
        "session-start",
        &input_of("session-start", &on, "resumed", json!({"source": "resume"})),
        &[],
    );
    assert!(ran.stdout.contains("mcp__contextstream__init("), "{ran:?}");
    assert!(machine.records().is_empty());

    // It ends, in an on folder or in an off one.
    for folder in [&on, &off] {
        start_off("ended");
        let ran = machine.hook(
            folder,
            "session-end",
            &input_of("session-end", folder, "ended", json!({})),
            &[],
        );
        assert_eq!(ran.stdout, "{}\n");
        assert!(machine.records().is_empty());
    }

    // Codex and Cursor are not recorded: the header is Claude Code's.
    let codex = json!({
        "session_id": "codex-1", "cwd": off, "hook_event_name": "SessionStart",
        "transcript_path": off.join("rollout-2026-12-03T13-16-28-x.jsonl"),
        "model": "gpt-6.1-sol", "permission_mode": "default", "source": "startup"
    });
    machine.hook(&off, "session-start", &codex.to_string(), &[]);
    let cursor = json!({"hook_event_name": "sessionStart", "session_id": "cursor-1", "workspace_roots": [off]});
    machine.hook(&off, "session-start", &cursor.to_string(), &[]);
    for host in HookHost::ALL {
        let name = host.hook_name(HostEvent::SessionStart);
        machine.hook(
            &off,
            &name,
            &input_of("session-start", &off, "named-1", json!({})),
            &[],
        );
    }
    assert!(machine.records().is_empty());
}

/// A detached job is decided by the folder of the session it works for, not
/// by the folder its process runs in. Two jobs do not carry the folder in
/// their input: the pre-warming worker is given it as its argument, and the
/// sender of compliance events is told it by the hook that starts it.
#[test]
fn a_detached_job_is_decided_by_the_sessions_folder_not_by_where_it_runs() {
    let machine = Machine::new().projects_only();
    let (off, on) = (machine.plain(), machine.linked());
    let api = Counted::new();
    let url = api.url();
    let sends =
        json!([{"api_url": url, "api_key": "test-key", "payload": {"event": "x"}}]).to_string();
    let connects = |made_by: &dyn Fn()| {
        api.connections();
        made_by();
        let waited = Instant::now();
        let mut made = api.connections();
        while made == 0 && waited.elapsed() < Duration::from_millis(1500) {
            std::thread::sleep(Duration::from_millis(50));
            made = api.connections();
        }
        made > 0
    };

    // compliance-send: the starting hook's folder, handed on.
    let send = |cwd: &Path, folder: &Path| {
        let folder = folder.display().to_string();
        machine.hook(
            cwd,
            "compliance-send",
            &sends,
            &[("CONTEXTSTREAM_HOOK_JOB_FOLDER", folder.as_str())],
        );
    };
    assert!(
        connects(&|| send(&off, &on)),
        "for an on folder, run from an off one"
    );
    assert!(
        !connects(&|| send(&on, &off)),
        "for an off folder, run from an on one"
    );

    // hosted-prepare: its argument.
    let env = [
        ("CONTEXTSTREAM_API_URL", url.as_str()),
        ("CONTEXTSTREAM_API_KEY", "test-key"),
    ];
    let prepare = |cwd: &Path, folder: &Path| {
        let folder = folder.display().to_string();
        let output = machine
            .command(cwd, &["hook", "hosted-prepare", folder.as_str()], &env)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success());
    };
    assert!(
        connects(&|| prepare(&off, &on)),
        "for an on folder, run from an off one"
    );
    assert!(
        !connects(&|| prepare(&on, &off)),
        "for an off folder, run from an on one"
    );

    // The jobs whose input names the folder: decided by it, wherever run.
    for (name, job) in [
        (
            "mid-run-poll",
            json!({"cwd": off, "state_key": "k", "editor": "claude", "input": {}}),
        ),
        (
            "live-index-push",
            json!({"cwd": off, "drain": "session-start"}),
        ),
        (
            "hosted-speculative",
            json!({"cwd": off, "edit_ns": 1, "debounce_ms": 0}),
        ),
        (
            "run-progress-beat",
            json!({"cwd": off, "state": on.join("state.json")}),
        ),
        (
            "run-progress",
            json!({"cwd": off, "hook_event_name": "PostToolUse", "turn_id": "t", "model": "m", "tool_name": "Bash"}),
        ),
    ] {
        assert!(
            !connects(&|| {
                machine.hook(&on, name, &job.to_string(), &env);
            }),
            "{name}: for an off folder, run from an on one"
        );
    }
}

#[test]
fn subagent_hooks_follow_the_sessions_folder() {
    let machine = Machine::new().projects_only();
    let before = machine.files();
    // The session is in an off folder; the hook's process is elsewhere.
    for name in ["subagent-start", "subagent-stop"] {
        let ran = machine.hook(
            &machine.linked(),
            name,
            &input_for(name, &machine.plain()),
            &[],
        );
        assert_eq!(ran.stdout, "{}\n", "{name}");
    }
    assert_eq!(machine.files(), before);
    // The session is in an on folder: the subagent gets its context.
    let ran = machine.hook(
        &machine.plain(),
        "subagent-start",
        &input_for("subagent-start", &machine.linked()),
        &[],
    );
    assert!(ran.stdout.contains("additionalContext"), "{ran:?}");
}

/// A client may write the hook's input and leave the stream open. The
/// dispatcher takes the input once it is whole and does not wait for an end
/// that never comes: in an off folder, and for a hook that never read its
/// input before the dispatcher did (a retired no-op in an on folder).
#[test]
fn a_hook_whose_input_is_left_open_still_answers() {
    let machine = Machine::new().projects_only();
    for (cwd, name) in [
        (machine.plain(), "stop"),
        (machine.plain(), "pre-tool-use"),
        (machine.linked(), "config-change"),
    ] {
        let started = Instant::now();
        let mut child = machine
            .command(&cwd, &["hook", name], &[])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary starts");
        let mut held_open = child.stdin.take().expect("its input");
        held_open
            .write_all(input_for(name, &cwd).as_bytes())
            .expect("write the input");
        held_open.flush().unwrap();
        let output = child.wait_with_output().expect("the hook ends");
        drop(held_open);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "{}\n", "{name}");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{name}: {:?}",
            started.elapsed()
        );
    }
}

/// Run `hook mcp-headers` in `cwd`; its input stays open, as a host may
/// leave it.
fn headers(machine: &Machine, cwd: &Path, env: &[(&str, &str)]) -> (Ran, Duration) {
    let started = Instant::now();
    let mut child = machine
        .command(cwd, &["hook", "mcp-headers"], env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    let held_open = child.stdin.take();
    let output = child.wait_with_output().expect("the command ends");
    drop(held_open);
    (
        Ran {
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
            code: output.status.code(),
        },
        started.elapsed(),
    )
}

#[test]
fn the_connect_time_command_says_on_or_off_and_nothing_of_the_folder() {
    const ACTIVE: &str = "x-contextstream-active";
    const SESSION: &str = "X-ContextStream-Client-Session";
    const DEVICE_ID: &str = "X-ContextStream-Device-Id";
    const DEVICE_NAME: &str = "X-ContextStream-Device-Name";
    const DEVICE_OS: &str = "X-ContextStream-Device-Os";
    let machine = Machine::new().projects_only();
    let progress_off = [("CONTEXTSTREAM_RUN_PROGRESS", "off")];
    let no_env: [(&str, &str); 0] = [];

    for (cwd, state) in [
        (machine.linked(), "on"),
        (machine.linked().join(".git"), "on"),
        (machine.plain(), "off"),
        (machine.listed(), "off"),
    ] {
        for (env, progress) in [(&no_env[..], true), (&progress_off[..], false)] {
            let before = machine.files();
            let (ran, _) = headers(&machine, &cwd, env);
            assert_eq!(ran.code, Some(0), "{ran:?}");
            assert_eq!(ran.stderr, "");
            let body: Value = serde_json::from_str(ran.stdout.trim()).unwrap();
            let fields = body.as_object().expect("one JSON object");
            assert_eq!(fields[ACTIVE], state, "{}: {body}", cwd.display());
            if state == "on" && progress {
                assert_eq!(fields.len(), 5, "{body}");
                assert_eq!(fields[SESSION].as_str().unwrap().len(), 32, "{body}");
                // The machine is its random ID, its system, and a neutral
                // name made of the two: not its hostname.
                let device_id = fields[DEVICE_ID].as_str().unwrap();
                assert!(uuid::Uuid::parse_str(device_id).is_ok(), "{body}");
                assert_eq!(fields[DEVICE_OS], std::env::consts::OS, "{body}");
                let device_name = fields[DEVICE_NAME].as_str().unwrap();
                let (system, start) = device_name.rsplit_once(' ').unwrap();
                assert!(["Linux", "Mac", "Windows"].contains(&system), "{body}");
                assert_eq!(start, &device_id[..4], "{body}");
            } else {
                // Off, or live progress turned off: this header alone.
                assert_eq!(
                    ran.stdout,
                    format!("{{\"{ACTIVE}\":\"{state}\"}}\n"),
                    "{}",
                    cwd.display()
                );
                assert_eq!(machine.files(), before, "nothing is kept");
            }
            // Only the word: no path and no folder's name.
            assert!(!ran.stdout.contains(SECRET), "{ran:?}");
            assert!(
                !ran.stdout.contains(&machine.base.display().to_string()),
                "{ran:?}"
            );
            assert!(!ran.stdout.contains('/'), "{ran:?}");
        }
    }

    // A folder named for an agent, with signs of life on: the name is sent
    // where ContextStream is on and never from an off folder.
    let agent = machine.base.join(SECRET).join("agent-quiet");
    std::fs::create_dir_all(&agent).unwrap();
    let signs = [("CONTEXTSTREAM_RUN_PROGRESS_SIGNS", "on")];
    let (ran, _) = headers(&machine, &agent, &signs);
    assert_eq!(ran.stdout, format!("{{\"{ACTIVE}\":\"off\"}}\n"));

    // The session's environment decides first, either way.
    let (ran, _) = headers(
        &machine,
        &machine.plain(),
        &[("CONTEXTSTREAM_ACTIVE", "on")],
    );
    assert!(
        ran.stdout.contains("\"x-contextstream-active\":\"on\""),
        "{ran:?}"
    );
    let (ran, _) = headers(
        &machine,
        &machine.linked(),
        &[("CONTEXTSTREAM_ACTIVE", "off")],
    );
    assert_eq!(ran.stdout, format!("{{\"{ACTIVE}\":\"off\"}}\n"));

    // A machine that never chose: on, with the word that states nothing
    // (`default`), in a linked checkout's neighbour; the linked checkout
    // itself is a decision of this machine (`on`). Once the person sets
    // `everywhere`, every folder says `on`.
    let fresh = Machine::new();
    for env in [&no_env[..], &progress_off[..]] {
        let (ran, _) = headers(&fresh, &fresh.plain(), env);
        assert!(
            ran.stdout
                .contains("\"x-contextstream-active\":\"default\""),
            "{ran:?}"
        );
        assert!(!ran.stdout.contains(SECRET), "{ran:?}");
        let (ran, _) = headers(&fresh, &fresh.linked(), env);
        assert!(
            ran.stdout.contains("\"x-contextstream-active\":\"on\""),
            "{ran:?}"
        );
    }
    let (ran, _) = headers(&fresh, &fresh.plain(), &progress_off);
    assert_eq!(ran.stdout, format!("{{\"{ACTIVE}\":\"default\"}}\n"));
    std::fs::write(
        fresh.active_file(),
        r#"{"version":1,"active":"everywhere"}"#,
    )
    .unwrap();
    let (ran, _) = headers(&fresh, &fresh.plain(), &progress_off);
    assert_eq!(ran.stdout, format!("{{\"{ACTIVE}\":\"on\"}}\n"));

    // A list that cannot be read: off, and nothing about the file.
    let machine = Machine::new().unreadable_list();
    let (ran, _) = headers(&machine, &machine.linked(), &[]);
    assert_eq!(ran.stdout, format!("{{\"{ACTIVE}\":\"off\"}}\n"));
}

#[test]
fn held_back_past_its_deadline_the_connect_time_command_still_says_on_or_off() {
    let machine = Machine::new().projects_only();
    for (cwd, state) in [(machine.linked(), "on"), (machine.plain(), "off")] {
        let (ran, took) = headers(
            &machine,
            &cwd,
            &[("CONTEXTSTREAM_MCP_HEADERS_DELAY_MS", "60000")],
        );
        assert_eq!(ran.code, Some(0));
        assert_eq!(
            ran.stdout,
            format!("{{\"x-contextstream-active\":\"{state}\"}}\n")
        );
        assert_eq!(ran.stderr, "");
        assert!(took >= Duration::from_millis(1900), "{took:?}");
        assert!(took < Duration::from_secs(30), "{took:?}");
    }
}

/// An address that counts the connections made to it.
struct Counted {
    listener: TcpListener,
}

impl Counted {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self { listener }
    }

    fn url(&self) -> String {
        format!("http://{}", self.listener.local_addr().unwrap())
    }

    /// The connections made so far (each is answered by closing it).
    fn connections(&self) -> usize {
        let mut made = 0;
        while let Ok((stream, _)) = self.listener.accept() {
            drop(stream);
            made += 1;
        }
        made
    }
}

#[test]
fn no_hook_opens_a_connection_in_an_off_folder() {
    let machine = Machine::new().projects_only();
    let api = Counted::new();
    let url = api.url();
    // Credentials and every opt-in a hook could send for: only the folder
    // keeps the hooks from the network.
    let env = [
        ("CONTEXTSTREAM_API_URL", url.as_str()),
        ("CONTEXTSTREAM_API_KEY", "test-key"),
        ("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE),
        ("CONTEXTSTREAM_PROJECT_ID", PROJECT),
        ("CONTEXTSTREAM_RUN_PROGRESS", "on"),
        ("CONTEXTSTREAM_RUN_PROGRESS_SIGNS", "on"),
    ];

    // The seam works: the same hook in the linked checkout does connect.
    let linked = machine.linked();
    machine.hook(
        &linked,
        "session-start",
        &input_for("session-start", &linked),
        &env,
    );
    let waited = Instant::now();
    let mut made = api.connections();
    while made == 0 && waited.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
        made = api.connections();
    }
    assert!(made > 0, "a session start in an on folder asks the API");
    // Let what that session start left running finish.
    std::thread::sleep(Duration::from_secs(3));
    api.connections();

    for cwd in [machine.plain(), machine.listed()] {
        for (name, _) in HOOKS {
            machine.hook(&cwd, name, &input_for(name, &cwd), &env);
        }
        for tool in ["mcp__contextstream__search", "Edit"] {
            machine.hook(&cwd, "pre-tool-use", &tool_call(&cwd, tool), &env);
            machine.hook(&cwd, "post-tool-use", &tool_call(&cwd, tool), &env);
        }
        for host in HookHost::ALL {
            for event in HostEvent::ALL {
                let name = host.hook_name(event);
                machine.hook(&cwd, &name, &input_for("session-start", &cwd), &env);
            }
        }
        let change = json!({"cwd": cwd, "old_cwd": linked, "new_cwd": cwd}).to_string();
        machine.hook(&cwd, "cwd-changed", &change, &env);
        headers(&machine, &cwd, &env);
    }
    // A detached process a hook started would connect a moment later.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        api.connections(),
        0,
        "a hook in an off folder opened a connection"
    );
}

/// Hook wall time in an off folder, through the built binary: p50 and p95
/// over the ten hooks an editor runs most. The budget is 30 ms at p95; it
/// is asserted for an optimized binary only (`cargo test --release`), and
/// the numbers are printed either way (`-- --ignored --nocapture`).
#[test]
#[ignore = "a measurement: run with --release -- --ignored --nocapture"]
fn hook_wall_time_in_an_off_folder() {
    const RUNS: usize = 200;
    const HOOKS_MEASURED: [&str; 10] = [
        "pre-tool-use",
        "post-tool-use",
        "git-bash-observed",
        "post-tool-use-failure",
        "user-prompt-submit",
        "stop",
        "notification",
        "permission-request",
        "subagent-start",
        "subagent-stop",
    ];
    let machine = Machine::new().projects_only();
    let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
    let percentile = |sorted: &[Duration], p: f64| {
        sorted[((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1]
    };
    let mut all = Vec::new();
    println!(
        "hook wall time in an off folder, {RUNS} runs each ({} binary)",
        if cfg!(debug_assertions) {
            "unoptimized"
        } else {
            "release"
        }
    );
    for (label, cwd) in [
        ("setting projects, not linked", machine.plain()),
        ("off by this machine's list", machine.listed()),
    ] {
        for name in HOOKS_MEASURED {
            let input = input_for(name, &cwd);
            // Not counted: the first runs page the binary in.
            for _ in 0..5 {
                machine.hook(&cwd, name, &input, &[]);
            }
            let mut times: Vec<Duration> = (0..RUNS)
                .map(|_| {
                    let started = Instant::now();
                    let ran = machine.hook(&cwd, name, &input, &[]);
                    let took = started.elapsed();
                    assert_eq!(ran.stdout, "{}\n", "{name}");
                    took
                })
                .collect();
            times.sort();
            println!(
                "  {label:<30} {name:<22} p50 {:>6.2} ms  p95 {:>6.2} ms  max {:>6.2} ms",
                ms(&percentile(&times, 0.50)),
                ms(&percentile(&times, 0.95)),
                ms(times.last().unwrap()),
            );
            all.extend(times);
        }
    }
    all.sort();
    let (p50, p95) = (percentile(&all, 0.50), percentile(&all, 0.95));
    println!(
        "  all ten hooks, both folders ({} runs): p50 {:.2} ms  p95 {:.2} ms",
        all.len(),
        ms(&p50),
        ms(&p95)
    );
    if !cfg!(debug_assertions) {
        assert!(
            p95 < Duration::from_millis(30),
            "p95 {:.2} ms is over the 30 ms budget",
            ms(&p95)
        );
    }
}
