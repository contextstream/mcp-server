//! Setup and Codex: the hooks that give a Codex session its ContextStream
//! context at its start and with each message.
//!
//! Measured with Codex 0.173.0 and a local stand-in for the model
//! (2026-12-03): a `SessionStart` or `UserPromptSubmit` hook's
//! `additionalContext` reaches the model as a developer message; Codex passes
//! 10,000 bytes of it whole and cuts the middle out of more (the handler's
//! `additionalContextLimit`, in tokens of four bytes, moves that); a hook
//! Codex has no approval for is skipped without a word; and the inputs Codex
//! sends are the ones the tests below feed the hooks.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

#[path = "support/codex_home.rs"]
mod codex_home;
use codex_home::{approve, commands, doctor_hooks_check, managed, the_handler, Home, MARKER};

/// `(event, the hook it runs, its timeout in seconds)`.
const HOOKS: [(&str, &str, u64); 2] = [
    ("SessionStart", "session-start", 15),
    ("UserPromptSubmit", "user-prompt-submit", 10),
];

/// The text Codex passes whole from these two hooks, as setup installs them:
/// 6,000 tokens of four bytes.
const INSTALLED_LIMIT_BYTES: usize = 24_000;

#[test]
fn setup_writes_the_session_start_and_prompt_hooks() {
    let home = Home::new();
    let said = home.update_hooks(&[]);
    let doc = home.hooks();

    // The hook Codex always had is as it was.
    assert_eq!(managed(&doc, "PreToolUse").len(), 1);

    for (event, hook, timeout) in HOOKS {
        let ours = managed(&doc, event);
        assert_eq!(ours.len(), 1, "{event}: {doc:#}");
        assert!(
            ours[0].ends_with(&format!(" hook {hook} {MARKER}")),
            "{event}: {}",
            ours[0]
        );
        let (group, handler) = the_handler(&doc, event);
        // Every start (startup, resume, clear, compact) and every prompt.
        assert!(group.get("matcher").is_none(), "{event}: {group:#}");
        assert_eq!(handler["type"], "command");
        assert_eq!(handler["timeout"], timeout, "{event}");
        // More than Codex's 2,500-token default: one account's lessons and
        // corrections alone came to 9 KB.
        assert_eq!(handler["additionalContextLimit"], 6000, "{event}");
        assert!(handler.get("async").is_none());
        #[cfg(windows)]
        assert!(handler["commandWindows"].is_string());
    }

    // Codex runs a hook only once a person approved it: setup says so, and
    // names the two.
    assert!(said.contains("/hooks"), "{said}");
    assert!(said.contains("SessionStart and UserPromptSubmit"), "{said}");

    // Again changes nothing: a handler Codex approved keeps its place and
    // its fingerprint.
    let before = std::fs::read(home.hooks_path()).unwrap();
    home.update_hooks(&[]);
    assert_eq!(std::fs::read(home.hooks_path()).unwrap(), before);
}

#[test]
fn a_persons_own_hooks_stay_first_and_uninstall_takes_only_ours_out() {
    let home = Home::new();
    let own = json!({
        "hooks": {
            "SessionStart": [
                {"matcher": "startup", "hooks": [{"type": "command", "command": "echo hello"}]}
            ],
            "UserPromptSubmit": [
                {"hooks": [{"type": "command", "command": "echo prompt"}]}
            ]
        }
    });
    std::fs::write(
        home.hooks_path(),
        serde_json::to_string_pretty(&own).unwrap(),
    )
    .unwrap();

    home.update_hooks(&[]);
    let doc = home.hooks();
    for (event, _, _) in HOOKS {
        // Theirs first and untouched (Codex keys an approval by a handler's
        // place in its event), ours after it.
        assert_eq!(doc["hooks"][event][0], own["hooks"][event][0], "{event}");
        assert_eq!(managed(&doc, event).len(), 1, "{event}: {doc:#}");
    }

    let output = home.run(
        &["uninstall", "--scope", "global", "--editors", "codex"],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = home.hooks();
    for event in ["PreToolUse", "SessionStart", "UserPromptSubmit"] {
        assert!(managed(&doc, event).is_empty(), "{event}: {doc:#}");
    }
    assert_eq!(commands(&doc, "SessionStart"), ["echo hello"]);
    assert_eq!(commands(&doc, "UserPromptSubmit"), ["echo prompt"]);
}

#[test]
fn approval_is_asked_for_until_codex_has_it_and_doctor_says_which_hooks_wait() {
    let home = Home::new();
    home.update_hooks(&[]);

    // Only the hook Codex always had is approved: Codex does not run the two
    // new ones, and says nothing about it. Setup and doctor do.
    approve(&home, &[("PreToolUse", "pre_tool_use")]);
    let said = home.update_hooks(&[]);
    assert!(said.contains("/hooks"), "{said}");
    assert!(said.contains("SessionStart and UserPromptSubmit"), "{said}");
    let check = doctor_hooks_check(&home, &[]);
    assert_eq!(check["status"], "warn", "{check:#}");
    let detail = check.to_string();
    assert!(
        detail.contains("SessionStart and UserPromptSubmit"),
        "{detail}"
    );
    assert!(detail.contains("/hooks"), "{detail}");

    // One of the two is approved: the other is named alone.
    approve(
        &home,
        &[
            ("PreToolUse", "pre_tool_use"),
            ("SessionStart", "session_start"),
        ],
    );
    let said = home.update_hooks(&[]);
    assert!(said.contains("under UserPromptSubmit"), "{said}");
    assert!(!said.contains("SessionStart"), "{said}");

    // All three approved: nothing more is asked, and doctor passes.
    approve(
        &home,
        &[
            ("PreToolUse", "pre_tool_use"),
            ("SessionStart", "session_start"),
            ("UserPromptSubmit", "user_prompt_submit"),
        ],
    );
    let said = home.update_hooks(&[]);
    assert!(!said.contains("/hooks"), "{said}");
    let check = doctor_hooks_check(&home, &[]);
    assert_eq!(check["status"], "pass", "{check:#}");
    assert!(check.to_string().contains("3 current"), "{check:#}");
}

#[test]
fn a_hooks_file_from_before_gets_the_two_hooks_on_the_next_update() {
    let home = Home::new();
    home.update_hooks(&[]);
    // As an earlier version left it: the mid-run notices hook alone.
    let mut doc = home.hooks();
    let hooks = doc["hooks"].as_object_mut().unwrap();
    hooks.remove("SessionStart");
    hooks.remove("UserPromptSubmit");
    std::fs::write(
        home.hooks_path(),
        serde_json::to_string_pretty(&doc).unwrap(),
    )
    .unwrap();
    let notices_before = home.hooks()["hooks"]["PreToolUse"].clone();

    let check = doctor_hooks_check(&home, &[]);
    assert_eq!(check["status"], "fail", "{check:#}");
    assert!(check.to_string().contains("SessionStart"), "{check:#}");

    home.update_hooks(&[]);
    let doc = home.hooks();
    for (event, _, _) in HOOKS {
        assert_eq!(managed(&doc, event).len(), 1, "{event}: {doc:#}");
    }
    // The approved notices hook did not move.
    assert_eq!(doc["hooks"]["PreToolUse"], notices_before);
}

/// Run `contextstream-mcp hook <name>` in `home` with `input` on stdin, as a
/// client would, and return what it printed.
fn run_hook(home: &Home, name: &str, input: &Value) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy().to_string();
        if key.starts_with("CONTEXTSTREAM_") || key == "CODEX_HOME" || key == "CLAUDE_CONFIG_DIR" {
            cmd.env_remove(key);
        }
    }
    let mut child = cmd
        .args(["hook", name, MARKER])
        .current_dir(&home.project)
        .env("HOME", &home.home)
        .env("USERPROFILE", &home.home)
        .env("XDG_CONFIG_HOME", home.home.join(".config"))
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .env("CONTEXTSTREAM_API_KEY", "a-made-up-key")
        .env("CONTEXTSTREAM_WATCH", "0")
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

/// What Codex 0.173.0 sends a `SessionStart` hook (recorded; ids changed).
fn codex_session_start(home: &Home) -> Value {
    json!({
        "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
        "transcript_path": home.home.join(".codex/sessions/2026/12/03/rollout-2026-12-03T13-16-28-01a23c0c-9b85-7f90-9634-7c3625339183.jsonl"),
        "cwd": home.project,
        "hook_event_name": "SessionStart",
        "model": "gpt-6.1-sol",
        "permission_mode": "default",
        "source": "startup"
    })
}

/// What Codex 0.173.0 sends a `UserPromptSubmit` hook (recorded; ids changed).
fn codex_prompt(home: &Home, prompt: &str) -> Value {
    json!({
        "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
        "turn_id": "01a23c0c-9bb2-7eb2-8f60-9c80aad2fb90",
        "transcript_path": home.home.join(".codex/sessions/2026/12/03/rollout-2026-12-03T13-16-28-01a23c0c-9b85-7f90-9634-7c3625339183.jsonl"),
        "cwd": home.project,
        "hook_event_name": "UserPromptSubmit",
        "model": "gpt-6.1-sol",
        "permission_mode": "default",
        "prompt": prompt
    })
}

/// The one place Codex takes a hook's text for the model from, and nothing
/// in the answer Codex's type for `event` refuses.
fn codex_context<'a>(answer: &'a Value, event: &str) -> &'a str {
    let object = answer.as_object().expect("an object");
    for key in object.keys() {
        assert!(
            matches!(
                key.as_str(),
                "hookSpecificOutput"
                    | "continue"
                    | "stopReason"
                    | "systemMessage"
                    | "suppressOutput"
            ),
            "Codex refuses `{key}` from a {event} hook: {answer:#}"
        );
    }
    let specific = answer["hookSpecificOutput"]
        .as_object()
        .expect("hookSpecificOutput");
    assert_eq!(specific["hookEventName"], event, "{answer:#}");
    for key in specific.keys() {
        assert!(
            matches!(key.as_str(), "hookEventName" | "additionalContext"),
            "Codex refuses `hookSpecificOutput.{key}` from a {event} hook"
        );
    }
    specific["additionalContext"]
        .as_str()
        .expect("additionalContext")
}

#[test]
fn the_session_start_hook_answers_codex_with_calls_codex_can_make() {
    let home = Home::new();
    let answer = run_hook(&home, "session-start", &codex_session_start(&home));
    let text = codex_context(&answer, "SessionStart");

    assert!(text.contains("ContextStream"), "{text}");
    // Codex lists ContextStream's tools as `init`, `context`, ... in one
    // namespace; the `mcp__contextstream__` names are Claude Code's.
    assert!(!text.contains("mcp__contextstream__"), "{text}");
    assert!(text.contains("init("), "{text}");
    assert!(text.len() <= INSTALLED_LIMIT_BYTES, "{} bytes", text.len());
    // The global rules file does not hold the block here, so the workflow is
    // in the hook's text.
    assert!(text.contains("CONTEXTSTREAM WORKFLOW"), "{text}");
}

#[test]
fn the_session_start_hook_leaves_out_what_codexs_rules_file_already_says() {
    let home = Home::new();
    let output = home.run(
        &[
            "update-rules",
            "--scope=global",
            "--editors=codex",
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
    assert!(home.home.join(".codex/AGENTS.md").exists());

    let answer = run_hook(&home, "session-start", &codex_session_start(&home));
    let text = codex_context(&answer, "SessionStart");
    assert!(!text.contains("CONTEXTSTREAM WORKFLOW"), "{text}");
    assert!(!text.contains("mcp__contextstream__"), "{text}");
}

#[test]
fn the_prompt_hook_answers_codex_within_the_installed_limit() {
    let home = Home::new();
    // The API cannot be reached here, so the hook falls back to its longest
    // text: the whole reminder.
    let answer = run_hook(
        &home,
        "user-prompt-submit",
        &codex_prompt(&home, "which constant holds the header name"),
    );
    let text = codex_context(&answer, "UserPromptSubmit");
    assert!(text.contains("context("), "{text}");
    assert!(!text.contains("mcp__contextstream__"), "{text}");
    assert!(text.len() <= INSTALLED_LIMIT_BYTES, "{} bytes", text.len());
}

/// Whether Claude Code's gate is set in `home`: its PreToolUse hook refuses
/// tools in a folder until `context` was called there.
fn context_gate_is_set(home: &Home) -> bool {
    let state = home.home.join(".contextstream").join("prompt-state.json");
    std::fs::read_to_string(state)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|state| state["workspaces"].as_object().cloned())
        .is_some_and(|workspaces| {
            workspaces
                .values()
                .any(|entry| entry["require_context"] == true)
        })
}

#[test]
fn the_prompt_hook_leaves_claude_codes_gate_alone_for_a_codex_prompt() {
    // A Claude Code prompt sets the gate (what Claude Code 2.1.335 sends).
    let home = Home::new();
    run_hook(
        &home,
        "user-prompt-submit",
        &json!({
            "session_id": "11111111-2222-4333-8444-555555555555",
            "transcript_path": home.home.join(".claude/projects/-work/11111111-2222-4333-8444-555555555555.jsonl"),
            "cwd": home.project,
            "prompt_id": "22222222-2222-4222-8222-222222222222",
            "permission_mode": "default",
            "hook_event_name": "UserPromptSubmit",
            "prompt": "rename the helper"
        }),
    );
    assert!(context_gate_is_set(&home));

    // Codex has no hook that enforces the gate, and a Codex prompt must not
    // set it for a Claude Code session in the same folder.
    let home = Home::new();
    run_hook(
        &home,
        "user-prompt-submit",
        &codex_prompt(&home, "rename the helper"),
    );
    assert!(!context_gate_is_set(&home));
}

#[test]
fn claude_code_still_gets_its_own_tool_names() {
    let home = Home::new();
    // What Claude Code 2.1.335 sends a SessionStart hook (recorded).
    let input = json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "transcript_path": home.home.join(".claude/projects/-work/11111111-2222-4333-8444-555555555555.jsonl"),
        "cwd": home.project,
        "hook_event_name": "SessionStart",
        "source": "startup"
    });
    let answer = run_hook(&home, "session-start", &input);
    let text = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext");
    assert!(text.contains("mcp__contextstream__"), "{text}");
}
