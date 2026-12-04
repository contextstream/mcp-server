//! Setup and Factory Droid: the hooks that give a Droid session its
//! ContextStream context at its start and with each message.
//!
//! Measured with Droid 1.26.0 (`droid exec`) and a local stand-in for the
//! model (2026-12-03): the hooks live under `hooks` in
//! `~/.factory/settings.json` in Claude Code's layout, with `timeout` in
//! seconds and `type: "command"` required; an event that `~/.factory/hooks.json`
//! defines replaces the same event in `settings.json`; a hook's
//! `hookSpecificOutput.additionalContext` reaches the model as a user-role
//! message of its own with nothing around it, before the person's message;
//! 100,000 bytes pass whole; ContextStream's tools are named
//! `contextstream___init` to the model; exit code 2 from the prompt hook
//! refuses the person's message; and the inputs Droid sends are the ones the
//! tests below feed the hooks.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

#[path = "support/codex_home.rs"]
mod test_home;
use test_home::{commands, managed, the_handler, Home, MARKER};

/// `(event, the hook it runs, its timeout in seconds)`.
const HOOKS: [(&str, &str, u64); 2] = [
    ("SessionStart", "droid-session-start", 15),
    ("UserPromptSubmit", "droid-user-prompt-submit", 10),
];

fn factory(home: &Home) -> PathBuf {
    home.home.join(".factory")
}

fn read(path: PathBuf) -> Value {
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("{}: {error}", path.display());
    }))
    .expect("JSON")
}

fn write(path: PathBuf, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

/// `~/.factory/settings.json`, whose hooks sit under its `hooks` key.
fn settings(home: &Home) -> Value {
    read(factory(home).join("settings.json"))
}

/// `~/.factory/hooks.json`, which is the hooks object itself: seen through
/// the same `hooks` key as the settings file.
fn hooks_file(home: &Home) -> Value {
    json!({ "hooks": read(factory(home).join("hooks.json")) })
}

fn droid(home: &Home, command: &str) -> String {
    let output = home.run(&[command, "--scope", "global", "--editors", "droid"], &[]);
    assert!(
        output.status.success(),
        "{command} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn doctor_hooks_check(home: &Home) -> Value {
    let output = home.run(
        &[
            "doctor",
            "--json",
            "--scope",
            "global",
            "--editors",
            "droid",
        ],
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

#[test]
fn setup_writes_the_session_start_and_prompt_hooks_into_droids_settings() {
    let home = Home::new();
    // What a person's settings hold besides: their own model, and Droid's
    // switch for showing hook output, which lives beside the events.
    let own = json!({
        "customModels": [{"model": "local", "baseUrl": "http://127.0.0.1:1/v1"}],
        "hooks": {"showHookOutput": false}
    });
    write(factory(&home).join("settings.json"), &own);

    droid(&home, "update-hooks");
    let doc = settings(&home);
    assert_eq!(doc["customModels"], own["customModels"]);
    assert_eq!(doc["hooks"]["showHookOutput"], false);

    for (event, hook, timeout) in HOOKS {
        let ours = managed(&doc, event);
        assert_eq!(ours.len(), 1, "{event}: {doc:#}");
        assert!(
            ours[0].contains(&format!(" hook {hook} {MARKER}")),
            "{event}: {}",
            ours[0]
        );
        let (group, handler) = the_handler(&doc, event);
        // Every start (startup, resume, clear, compact) and every message.
        assert!(group.get("matcher").is_none(), "{event}: {group:#}");
        // Droid runs no entry without `type: "command"`, and refuses `args`
        // outside plugins.
        assert_eq!(handler["type"], "command");
        assert!(handler.get("args").is_none(), "{handler:#}");
        assert_eq!(handler["timeout"], timeout, "{event}");
    }
    // Droid's own switch is no event: nothing else was added beside it.
    assert_eq!(doc["hooks"].as_object().unwrap().len(), 3, "{doc:#}");

    // Again changes nothing.
    let before = std::fs::read(factory(&home).join("settings.json")).unwrap();
    droid(&home, "update-hooks");
    assert_eq!(
        std::fs::read(factory(&home).join("settings.json")).unwrap(),
        before
    );
    assert!(!factory(&home).join("hooks.json").exists());
}

#[test]
fn an_event_droids_hooks_json_defines_gets_its_hook_there() {
    // Droid's own `/hooks` editor saves to `hooks.json`, and an event defined
    // there replaces the same event in `settings.json`: a hook written to
    // the settings file would never run.
    let home = Home::new();
    let own = json!({
        "SessionStart": [
            {"matcher": "startup", "hooks": [{"type": "command", "command": "echo hello"}]}
        ]
    });
    write(factory(&home).join("hooks.json"), &own);

    droid(&home, "update-hooks");
    let in_file = hooks_file(&home);
    assert_eq!(in_file["hooks"]["SessionStart"][0], own["SessionStart"][0]);
    assert_eq!(managed(&in_file, "SessionStart").len(), 1, "{in_file:#}");
    // The other event is not in `hooks.json`: defining it there would turn
    // off whatever the person has for it in their settings.
    assert!(in_file["hooks"].get("UserPromptSubmit").is_none());
    let doc = settings(&home);
    assert!(managed(&doc, "SessionStart").is_empty(), "{doc:#}");
    assert_eq!(managed(&doc, "UserPromptSubmit").len(), 1, "{doc:#}");

    let check = doctor_hooks_check(&home);
    assert_eq!(check["status"], "pass", "{check:#}");

    // The person takes their hook out of `hooks.json` with Droid's editor,
    // which leaves ours there alone: a refresh keeps one hook per event.
    droid(&home, "update-hooks");
    let in_file = hooks_file(&home);
    assert_eq!(managed(&in_file, "SessionStart").len(), 1, "{in_file:#}");
    assert!(managed(&settings(&home), "SessionStart").is_empty());
}

#[test]
fn the_older_hooks_file_counts_while_there_is_no_hooks_json() {
    let home = Home::new();
    let own = json!({
        "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "echo prompt"}]}]
    });
    write(factory(&home).join("hooks").join("hooks.json"), &own);

    droid(&home, "update-hooks");
    let legacy = json!({ "hooks": read(factory(&home).join("hooks").join("hooks.json")) });
    assert_eq!(commands(&legacy, "UserPromptSubmit")[0], "echo prompt");
    assert_eq!(managed(&legacy, "UserPromptSubmit").len(), 1, "{legacy:#}");
    assert_eq!(managed(&settings(&home), "SessionStart").len(), 1);
    assert!(!factory(&home).join("hooks.json").exists());
}

#[test]
fn doctor_says_when_a_hook_is_missing_or_cannot_run() {
    let home = Home::new();
    // Nothing installed yet.
    let check = doctor_hooks_check(&home);
    assert_eq!(check["status"], "fail", "{check:#}");

    droid(&home, "update-hooks");
    let check = doctor_hooks_check(&home);
    assert_eq!(check["status"], "pass", "{check:#}");
    assert!(check.to_string().contains("2 current"), "{check:#}");

    // One of the two is gone.
    let mut doc = settings(&home);
    doc["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("UserPromptSubmit");
    write(factory(&home).join("settings.json"), &doc);
    let check = doctor_hooks_check(&home);
    assert_eq!(check["status"], "fail", "{check:#}");
    assert!(check.to_string().contains("UserPromptSubmit"), "{check:#}");
    droid(&home, "update-hooks");
    assert_eq!(doctor_hooks_check(&home)["status"], "pass");

    // The person then defines the event in `hooks.json`: Droid stops running
    // the one in the settings file, and doctor says so.
    write(
        factory(&home).join("hooks.json"),
        &json!({"SessionStart": [{"hooks": [{"type": "command", "command": "echo hello"}]}]}),
    );
    let check = doctor_hooks_check(&home);
    assert_eq!(check["status"], "fail", "{check:#}");
    let detail = check.to_string();
    assert!(detail.contains("SessionStart"), "{detail}");
    assert!(detail.contains("hooks.json"), "{detail}");
    // The fix it names moves the hook to where Droid runs it.
    droid(&home, "update-hooks");
    assert_eq!(doctor_hooks_check(&home)["status"], "pass");
    assert_eq!(managed(&hooks_file(&home), "SessionStart").len(), 1);
    assert!(managed(&settings(&home), "SessionStart").is_empty());

    // Droid's own switch for all hooks. Setup leaves it as the person set
    // it, so the fix is theirs to make: a command that changes nothing is
    // no fix.
    let mut doc = settings(&home);
    doc["hooks"]["hooksDisabled"] = json!(true);
    write(factory(&home).join("settings.json"), &doc);
    let check = doctor_hooks_check(&home);
    assert_eq!(check["status"], "fail", "{check:#}");
    let fix = check["fix"].as_str().expect("fix");
    assert!(fix.contains("hooksDisabled"), "{fix}");
    assert!(!fix.contains("update-hooks"), "{fix}");
}

#[test]
fn a_persons_own_hooks_stay_and_uninstall_takes_only_ours_out() {
    let home = Home::new();
    let own_settings = json!({
        "hooks": {
            "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "echo prompt"}]}],
            "PreToolUse": [
                {"matcher": "Execute", "hooks": [{"type": "command", "command": "echo tool"}]}
            ]
        }
    });
    write(factory(&home).join("settings.json"), &own_settings);
    let own_file = json!({
        "SessionStart": [{"hooks": [{"type": "command", "command": "echo hello"}]}]
    });
    write(factory(&home).join("hooks.json"), &own_file);

    droid(&home, "update-hooks");
    let doc = settings(&home);
    assert_eq!(
        doc["hooks"]["UserPromptSubmit"][0],
        own_settings["hooks"]["UserPromptSubmit"][0]
    );
    assert_eq!(
        doc["hooks"]["PreToolUse"],
        own_settings["hooks"]["PreToolUse"]
    );
    assert_eq!(managed(&doc, "UserPromptSubmit").len(), 1);
    assert_eq!(managed(&hooks_file(&home), "SessionStart").len(), 1);

    droid(&home, "uninstall");
    assert_eq!(settings(&home), own_settings);
    assert_eq!(read(factory(&home).join("hooks.json")), own_file);
}

#[test]
fn uninstall_puts_a_persons_hooks_json_back_byte_for_byte() {
    // As Droid's own `/hooks` editor wrote it: one line, its own key order.
    const OWN: &str = r#"{"SessionStart":[{"hooks":[{"type":"command","command":"echo hello"}]}]}"#;
    let home = Home::new();
    let path = factory(&home).join("hooks.json");
    std::fs::create_dir_all(factory(&home)).unwrap();
    std::fs::write(&path, OWN).unwrap();

    droid(&home, "update-hooks");
    assert_eq!(managed(&hooks_file(&home), "SessionStart").len(), 1);
    droid(&home, "uninstall");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), OWN);
    for name in [
        "hooks.json.contextstream.bak",
        "settings.json.contextstream.bak",
    ] {
        assert!(!factory(&home).join(name).exists(), "{name} is left");
    }
}

#[test]
fn uninstall_leaves_no_file_setup_made() {
    let home = Home::new();
    droid(&home, "update-hooks");
    assert!(factory(&home).join("settings.json").exists());
    droid(&home, "uninstall");
    let left = std::fs::read_to_string(factory(&home).join("settings.json")).unwrap_or_default();
    assert!(!left.contains(MARKER), "{left}");
    assert!(!left.contains("SessionStart"), "{left}");
}

/// Run `contextstream-mcp hook <name>` in `home` with `input` on stdin, as
/// Droid would, and return what it printed.
fn run_hook(home: &Home, name: &str, input: &Value, env: &[(&str, &str)]) -> Value {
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
    // A hook that has nothing to do (switched off) can exit before it reads
    // its input; the write then finds the pipe closed. That is no failure:
    // the hook must still exit 0 and print what each test expects.
    match child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
    {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        written => written.expect("write the hook's input"),
    }
    let output = child.wait_with_output().expect("hook output");
    // Exit code 2 from the prompt hook would refuse the person's message.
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

/// What Droid 1.26.0 sends a `SessionStart` hook (recorded; ids changed).
fn droid_session_start(home: &Home, source: &str) -> Value {
    json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "transcript_path": home.home.join(".factory/sessions/-work-project/11111111-2222-4333-8444-555555555555.jsonl"),
        "cwd": home.project,
        "permission_mode": "auto-low",
        "hook_event_name": "SessionStart",
        "source": source,
        "CLAUDE_ENV_FILE": home.home.join(".factory/temp/session-env-stage-member/22222222-2222-4222-8222-222222222222/0000-a52a87bbe0654999.sh")
    })
}

/// What Droid 1.26.0 sends a `UserPromptSubmit` hook (recorded; ids changed).
fn droid_prompt(home: &Home, prompt: &str) -> Value {
    json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "transcript_path": home.home.join(".factory/sessions/-work-project/11111111-2222-4333-8444-555555555555.jsonl"),
        "cwd": home.project,
        "permission_mode": "auto-low",
        "hook_event_name": "UserPromptSubmit",
        "message_id": "22222222-2222-4222-8222-222222222222",
        "prompt": prompt,
        "has_images": false
    })
}

/// The text Droid hands the model from this answer. Droid drops the text of
/// an answer whose `hookEventName` names another event, and refuses the
/// person's message for `decision: "block"` or `continue: false`.
fn droid_context<'a>(answer: &'a Value, event: &str) -> &'a str {
    assert!(answer.get("decision").is_none(), "{answer:#}");
    assert!(answer.get("continue").is_none(), "{answer:#}");
    let specific = answer["hookSpecificOutput"]
        .as_object()
        .expect("hookSpecificOutput");
    assert_eq!(specific["hookEventName"], event, "{answer:#}");
    specific["additionalContext"]
        .as_str()
        .expect("additionalContext")
}

#[test]
fn the_session_start_hook_answers_droid_with_calls_droid_can_make() {
    let home = Home::new();
    let answer = run_hook(
        &home,
        "droid-session-start",
        &droid_session_start(&home, "startup"),
        &[],
    );
    let text = droid_context(&answer, "SessionStart");

    assert!(text.contains("ContextStream"), "{text}");
    // Droid names an MCP tool `<server>___<tool>` to the model.
    assert!(!text.contains("mcp__contextstream__"), "{text}");
    assert!(text.contains("contextstream___init("), "{text}");
    // Droid puts a hook's text into the conversation as a message of the
    // person's, with nothing around it: the text says itself what it is.
    assert!(text.starts_with("<system-reminder>\n"), "{text}");
    assert!(text.trim_end().ends_with("</system-reminder>"), "{text}");
    // Droid's global rules file does not hold the block here, so the
    // workflow is in the hook's text.
    assert!(text.contains("CONTEXTSTREAM WORKFLOW"), "{text}");
}

#[test]
fn the_session_start_hook_leaves_out_what_droids_rules_file_already_says() {
    let home = Home::new();
    let output = home.run(
        &[
            "update-rules",
            "--scope=global",
            "--editors=droid",
            "--workspace-id=550e8400-e29b-41d4-a716-446655440000",
            "--workspace-name=Example Team",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(factory(&home).join("AGENTS.md").exists());

    let answer = run_hook(
        &home,
        "droid-session-start",
        &droid_session_start(&home, "resume"),
        &[],
    );
    let text = droid_context(&answer, "SessionStart");
    assert!(!text.contains("CONTEXTSTREAM WORKFLOW"), "{text}");
    assert!(!text.contains("mcp__contextstream__"), "{text}");
}

#[test]
fn the_prompt_hook_answers_droid_with_calls_droid_can_make() {
    let home = Home::new();
    let answer = run_hook(
        &home,
        "droid-user-prompt-submit",
        &droid_prompt(&home, "which constant holds the header name"),
        &[],
    );
    let text = droid_context(&answer, "UserPromptSubmit");
    assert!(text.contains("contextstream___context("), "{text}");
    assert!(!text.contains("mcp__contextstream__"), "{text}");
    assert!(text.starts_with("<system-reminder>\n"), "{text}");
}

#[test]
fn the_prompt_hook_leaves_claude_codes_gate_alone_for_a_droid_prompt() {
    // Droid has no hook of ours that enforces the gate, and a Droid prompt
    // must not set it for a Claude Code session in the same folder.
    let home = Home::new();
    run_hook(
        &home,
        "droid-user-prompt-submit",
        &droid_prompt(&home, "rename the helper"),
        &[],
    );
    let state = home.home.join(".contextstream").join("prompt-state.json");
    let gate_set = std::fs::read_to_string(state)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|state| state["workspaces"].as_object().cloned())
        .is_some_and(|workspaces| {
            workspaces
                .values()
                .any(|entry| entry["require_context"] == true)
        });
    assert!(!gate_set);
}

#[test]
fn a_resumed_droid_session_is_not_handed_the_whole_prompt_text_again() {
    // Droid replays a resumed session with the hooks' earlier texts in it
    // (seen with Droid 1.26.0), so the whole text a second time is only
    // weight.
    let home = Home::new();
    let prompt = |text: &str| {
        let answer = run_hook(
            &home,
            "droid-user-prompt-submit",
            &droid_prompt(&home, text),
            &[],
        );
        droid_context(&answer, "UserPromptSubmit").to_string()
    };
    let start = |source: &str| {
        run_hook(
            &home,
            "droid-session-start",
            &droid_session_start(&home, source),
            &[],
        );
    };
    start("startup");
    let first = prompt("say hi");
    assert!(first.contains("EXTENDED GUIDANCE"), "{first}");

    start("resume");
    let resumed = prompt("say hi again");
    assert!(resumed.contains("still applies"), "{resumed}");
    assert!(!resumed.contains("EXTENDED GUIDANCE"), "{resumed}");

    // A compaction takes the earlier text out of the model's view.
    start("compact");
    let compacted = prompt("and once more");
    assert!(compacted.contains("EXTENDED GUIDANCE"), "{compacted}");
}

#[test]
fn the_hooks_say_nothing_when_they_are_switched_off() {
    let home = Home::new();
    for (name, input) in [
        ("droid-session-start", droid_session_start(&home, "startup")),
        ("droid-user-prompt-submit", droid_prompt(&home, "hello")),
    ] {
        let answer = run_hook(
            &home,
            name,
            &input,
            &[("CONTEXTSTREAM_HOOK_ENABLED", "false")],
        );
        assert_eq!(answer, json!({}), "{name}");
    }
}
