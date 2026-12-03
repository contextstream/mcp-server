//! Setup and Codex: the hooks that give a Codex session live progress.
//!
//! Codex runs a hook only after a person approved it, so setup writes the
//! two it takes (PostToolUse and Stop, both `hook run-progress`) only for a
//! person who turned live progress from the hooks on, says that they wait
//! for approval, and takes them out again when it is off and on uninstall.
//! A person's own hooks are never touched.

use serde_json::json;

#[path = "support/codex_home.rs"]
mod codex_home;
use codex_home::{approve, commands, managed, the_handler, Home, MARKER};

const EVENTS: [&str; 2] = ["PostToolUse", "Stop"];

const ON: [(&str, &str); 1] = [("CONTEXTSTREAM_RUN_PROGRESS_AUTO", "on")];

#[test]
fn as_shipped_codex_gets_no_live_progress_hooks() {
    let home = Home::new();
    home.update_hooks(&[]);
    let doc = home.hooks();
    assert_eq!(managed(&doc, "PreToolUse").len(), 1);
    for event in EVENTS {
        assert!(doc["hooks"].get(event).is_none(), "{event}: {doc:#}");
    }
}

#[test]
fn live_progress_on_adds_the_two_hooks_and_says_they_wait_for_approval() {
    let home = Home::new();
    let said = home.update_hooks(&ON);
    let doc = home.hooks();

    // The hook Codex always had is as it was.
    let before_tool = managed(&doc, "PreToolUse");
    assert_eq!(before_tool.len(), 1);
    assert!(
        before_tool[0].contains(" hook mid-run-notices "),
        "{before_tool:?}"
    );

    // One handler for each event Codex tells a session's runs by: a tool
    // call's answer, and the turn's end.
    for event in EVENTS {
        let ours = managed(&doc, event);
        assert_eq!(ours.len(), 1, "{event}: {doc:#}");
        assert!(
            ours[0].ends_with(&format!(" hook run-progress {MARKER}")),
            "{event}: {}",
            ours[0]
        );
        let (group, handler) = the_handler(&doc, event);
        // Every tool, no matcher; a command that must answer within seconds.
        assert!(group.get("matcher").is_none(), "{event}: {group:#}");
        assert_eq!(handler["type"], "command");
        assert_eq!(handler["timeout"], 5);
        assert!(handler.get("async").is_none());
        #[cfg(windows)]
        assert!(handler["commandWindows"].is_string());
    }

    // Codex runs a hook only once a person approved it: setup says so.
    assert!(said.contains("/hooks"), "{said}");
    assert!(
        said.contains("PostToolUse") && said.contains("Stop"),
        "{said}"
    );
    assert!(said.to_lowercase().contains("live progress"), "{said}");

    // Again changes nothing: the handlers Codex approved keep their hash.
    let before = std::fs::read(home.hooks_path()).unwrap();
    home.update_hooks(&ON);
    assert_eq!(std::fs::read(home.hooks_path()).unwrap(), before);
}

#[test]
fn signs_of_life_alone_also_need_the_hooks() {
    let home = Home::new();
    home.update_hooks(&[("CONTEXTSTREAM_RUN_PROGRESS_SIGNS", "on")]);
    let doc = home.hooks();
    for event in EVENTS {
        assert_eq!(managed(&doc, event).len(), 1, "{event}: {doc:#}");
    }
    // Live progress off altogether wins over both switches.
    let home = Home::new();
    home.update_hooks(&[
        ("CONTEXTSTREAM_RUN_PROGRESS_AUTO", "on"),
        ("CONTEXTSTREAM_RUN_PROGRESS", "off"),
    ]);
    let doc = home.hooks();
    for event in EVENTS {
        assert!(managed(&doc, event).is_empty(), "{event}: {doc:#}");
    }
}

#[test]
fn a_persons_own_hooks_stay_and_turning_it_off_takes_ours_out() {
    let home = Home::new();
    let own = json!({
        "hooks": {
            "PostToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": "echo audit"}]}
            ],
            "SessionStart": [
                {"hooks": [{"type": "command", "command": "echo hello"}]}
            ]
        }
    });
    std::fs::write(
        home.hooks_path(),
        serde_json::to_string_pretty(&own).unwrap(),
    )
    .unwrap();

    home.update_hooks(&ON);
    let doc = home.hooks();
    // Theirs first and untouched (Codex keys an approval by position), ours
    // after it.
    assert_eq!(
        doc["hooks"]["PostToolUse"][0],
        own["hooks"]["PostToolUse"][0]
    );
    assert_eq!(
        doc["hooks"]["SessionStart"][0],
        own["hooks"]["SessionStart"][0]
    );
    assert_eq!(managed(&doc, "PostToolUse").len(), 1);
    assert_eq!(managed(&doc, "Stop").len(), 1);

    // Live progress is turned off again: the next update takes ours out and
    // leaves no empty event behind.
    home.update_hooks(&[]);
    let doc = home.hooks();
    assert_eq!(doc["hooks"]["PostToolUse"], own["hooks"]["PostToolUse"]);
    assert_eq!(
        doc["hooks"]["SessionStart"][0],
        own["hooks"]["SessionStart"][0]
    );
    assert!(doc["hooks"].get("Stop").is_none(), "{doc:#}");
    assert_eq!(managed(&doc, "PreToolUse").len(), 1);
}

#[test]
fn uninstall_takes_the_live_progress_hooks_out_too() {
    let home = Home::new();
    let own = json!({
        "hooks": {
            "Stop": [{"hooks": [{"type": "command", "command": "echo bye"}]}]
        }
    });
    std::fs::write(
        home.hooks_path(),
        serde_json::to_string_pretty(&own).unwrap(),
    )
    .unwrap();
    home.update_hooks(&ON);
    assert_eq!(managed(&home.hooks(), "PostToolUse").len(), 1);

    let output = home.run(
        &["uninstall", "--scope", "global", "--editors", "codex"],
        &ON,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = home.hooks();
    for event in ["PreToolUse", "PostToolUse", "Stop"] {
        assert!(managed(&doc, event).is_empty(), "{event}: {doc:#}");
    }
    // A hook that points at a binary uninstall may have removed would fail
    // on every tool call; a person's own hook is theirs to keep.
    assert_eq!(commands(&doc, "Stop"), ["echo bye"]);
}

#[test]
fn approval_is_asked_for_until_codex_has_it_and_doctor_says_which_hooks_wait() {
    let home = Home::new();
    home.update_hooks(&ON);

    // The hooks Codex gets as shipped are approved: the two live-progress
    // ones are written and Codex does not run them. Setup and doctor both
    // say so.
    approve(
        &home,
        &[
            ("PreToolUse", "pre_tool_use"),
            ("SessionStart", "session_start"),
            ("UserPromptSubmit", "user_prompt_submit"),
        ],
    );
    let said = home.update_hooks(&ON);
    assert!(said.contains("/hooks"), "{said}");
    assert!(said.contains("PostToolUse and Stop"), "{said}");
    let check = codex_home::doctor_hooks_check(&home, &ON);
    assert_eq!(check["status"], "warn", "{check:#}");
    let detail = check.to_string();
    assert!(detail.contains("PostToolUse and Stop"), "{detail}");
    assert!(detail.contains("/hooks"), "{detail}");

    // One of the two is approved: the other is named alone.
    approve(
        &home,
        &[
            ("PreToolUse", "pre_tool_use"),
            ("SessionStart", "session_start"),
            ("UserPromptSubmit", "user_prompt_submit"),
            ("PostToolUse", "post_tool_use"),
        ],
    );
    let said = home.update_hooks(&ON);
    assert!(said.contains("under Stop"), "{said}");
    assert!(!said.contains("PostToolUse"), "{said}");

    // All of them approved: nothing more is asked, and doctor passes.
    approve(
        &home,
        &[
            ("PreToolUse", "pre_tool_use"),
            ("SessionStart", "session_start"),
            ("UserPromptSubmit", "user_prompt_submit"),
            ("PostToolUse", "post_tool_use"),
            ("Stop", "stop"),
        ],
    );
    let said = home.update_hooks(&ON);
    assert!(!said.contains("/hooks"), "{said}");
    let check = codex_home::doctor_hooks_check(&home, &ON);
    assert_eq!(check["status"], "pass", "{check:#}");
}
