//! Setup marks Claude Code's tool-call hook for remote checks where they are
//! set up, so the hook knows without reading the disk whether a shell line
//! may wait for the routing.
//!
//! The mark is an argument of the hook's command (`--remote-checks`, before
//! the ownership marker): the hook reads its own command line, and every
//! platform's form of the entry (a shell command, or the exec form Windows
//! gets) carries it. Remote checks are set up where the account's tools left
//! their hints on this machine. A refresh (`update-hooks`, which `update`
//! runs) adds the mark when they are set up and takes it away when they no
//! longer are; doctor counts either form as current.

use std::path::Path;

use serde_json::{json, Value};

#[path = "support/codex_home.rs"]
mod test_home;
use test_home::{Home, MARKER};

const MARK: &str = "--remote-checks";

/// The hints a tool of the account leaves under `home` for the key in the
/// test home's credentials: `tools` of them.
fn hints(home: &Path, tools: usize) {
    use mcp_client::command_hints::{local_identity, write_to, Cache, CachedTool, Hints};
    let identity = local_identity("a-made-up-key");
    let mut cache = Cache::new(
        &identity,
        "http://127.0.0.1:9",
        (0..tools)
            .map(|index| CachedTool {
                name: format!("runner-{index}"),
                transport: "api".to_string(),
                attachments: Vec::new(),
                hints: Hints {
                    argument: "command".to_string(),
                    cwd_argument: None,
                    never: Vec::new(),
                    patterns: vec![format!("^check{index}( |$)")],
                },
            })
            .collect(),
    );
    cache.settings_changed = None;
    let digest: String = identity
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(32)
        .collect();
    let path = home
        .join(".contextstream")
        .join(format!("hosted-command-hints-{digest}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    assert!(write_to(&path, &cache).unwrap());
}

fn claude_settings(home: &Home) -> Value {
    let path = home.home.join(".claude").join("settings.json");
    serde_json::from_str(&std::fs::read_to_string(&path).expect("Claude settings")).expect("JSON")
}

/// The arguments after the program of each ContextStream handler under
/// `event`: a shell command's words, or the exec form's `args`.
fn managed_arguments(settings: &Value, event: &str) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    for group in settings["hooks"][event].as_array().into_iter().flatten() {
        for handler in group["hooks"].as_array().into_iter().flatten() {
            let arguments: Vec<String> = if let Some(args) = handler["args"].as_array() {
                args.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            } else {
                let command = handler["command"].as_str().unwrap_or_default();
                let after_program = command.rsplit_once("\" ").map_or(command, |(_, rest)| rest);
                after_program
                    .split_whitespace()
                    .map(str::to_string)
                    .collect()
            };
            if arguments.iter().any(|argument| argument == MARKER) {
                found.push(arguments);
            }
        }
    }
    found
}

fn update_hooks(home: &Home) {
    let output = home.run(
        &["update-hooks", "--scope", "global", "--editors", "claude"],
        &[],
    );
    assert!(
        output.status.success(),
        "update-hooks failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn doctor_hooks_status(home: &Home) -> Value {
    doctor_hooks_check(home)["status"].clone()
}

/// Doctor's `hooks` check for Claude Code, whole.
fn doctor_hooks_check(home: &Home) -> Value {
    let output = home.run(
        &[
            "doctor",
            "--json",
            "--scope",
            "global",
            "--editors",
            "claude",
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
fn setup_marks_the_tool_hook_for_remote_checks_only_where_they_are_set_up() {
    let home = Home::new();
    let pre_tool_use = |home: &Home| managed_arguments(&claude_settings(home), "PreToolUse");

    // No tool has left hints here: the hook is not marked.
    update_hooks(&home);
    let unmarked = pre_tool_use(&home);
    assert_eq!(
        unmarked,
        vec![vec![
            "hook".to_string(),
            "pre-tool-use".to_string(),
            MARKER.to_string()
        ]],
        "{:#}",
        claude_settings(&home)
    );
    assert_eq!(doctor_hooks_status(&home), json!("pass"));

    // A tool of the account takes checks: the refresh marks the tool hook,
    // once, and no other hook.
    hints(&home.home, 1);
    update_hooks(&home);
    assert_eq!(
        pre_tool_use(&home),
        vec![vec![
            "hook".to_string(),
            "pre-tool-use".to_string(),
            MARK.to_string(),
            MARKER.to_string()
        ]],
        "{:#}",
        claude_settings(&home)
    );
    for event in ["PostToolUse", "UserPromptSubmit", "SessionStart", "Stop"] {
        for arguments in managed_arguments(&claude_settings(&home), event) {
            assert!(
                !arguments.iter().any(|argument| argument == MARK),
                "{event}: {arguments:?}"
            );
        }
    }
    // The marked form is current: doctor passes, and a second refresh
    // leaves it as it is.
    assert_eq!(doctor_hooks_status(&home), json!("pass"));
    let before = claude_settings(&home);
    update_hooks(&home);
    assert_eq!(claude_settings(&home), before);

    // The tools were taken away (the catalog left no hints): the refresh
    // takes the mark away.
    hints(&home.home, 0);
    update_hooks(&home);
    assert_eq!(pre_tool_use(&home), unmarked);
    assert_eq!(doctor_hooks_status(&home), json!("pass"));
}

/// A downgrade to 1.0.166 or earlier, then that release's `update-hooks`
/// (which its `update` runs, and its doctor names as the fix): it does not
/// know the marked tool hook as its own, keeps it, and adds its own beside
/// it, so every tool call runs the hook twice (measured with 1.0.166 on
/// Linux: two `PreToolUse` groups, and its doctor then passes). Back on this
/// release, doctor says the hooks need a refresh, and the refresh leaves one
/// tool hook, marked.
#[test]
fn review5_the_tool_hook_an_older_refresh_added_beside_the_marked_one_is_found_and_folded() {
    let home = Home::new();
    hints(&home.home, 1);
    update_hooks(&home);
    let path = home.home.join(".claude").join("settings.json");
    let mut settings = claude_settings(&home);
    let marked = settings["hooks"]["PreToolUse"][0]["hooks"][0].clone();
    let mut older = marked.clone();
    if let Some(args) = older.get_mut("args").and_then(Value::as_array_mut) {
        args.retain(|argument| argument != MARK);
    } else {
        let command = older["command"]
            .as_str()
            .unwrap()
            .replace(&format!(" {MARK}"), "");
        older["command"] = json!(command);
    }
    settings["hooks"]["PreToolUse"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "hooks": [older] }));
    std::fs::write(&path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    assert_eq!(
        managed_arguments(&claude_settings(&home), "PreToolUse").len(),
        2
    );

    let mut failures = Vec::new();
    let written = claude_settings(&home)["hooks"]["PreToolUse"].clone();
    let check = doctor_hooks_check(&home);
    if check["status"] == "pass" {
        failures.push(format!(
            "doctor passes two tool hooks, which run on every call: {check}"
        ));
    }
    update_hooks(&home);
    let after = managed_arguments(&claude_settings(&home), "PreToolUse");
    if after.len() != 1 {
        failures.push(format!("the refresh left {after:?}"));
    }
    assert!(
        failures.is_empty(),
        "{}\nPreToolUse as written: {written:#}\nafter the refresh: {:#}",
        failures.join("\n"),
        claude_settings(&home)["hooks"]["PreToolUse"]
    );
    assert_eq!(
        managed_arguments(&claude_settings(&home), "PreToolUse"),
        vec![vec![
            "hook".to_string(),
            "pre-tool-use".to_string(),
            MARK.to_string(),
            MARKER.to_string()
        ]],
        "{:#}",
        claude_settings(&home)
    );
    assert_eq!(doctor_hooks_status(&home), json!("pass"));
}

/// After a downgrade to 1.0.166 or earlier and that release's refresh, the
/// settings hold two tool hooks: the marked one this release wrote, which
/// the older release does not know as its own and keeps, and the older
/// release's own beside it. Nothing on this side can make the older refresh
/// fold them: it knows its hook only by the exact words `hook pre-tool-use
/// <marker>` after the program, and the mark is a word more. Back on this
/// release, doctor says in plain words what is wrong and what to run.
#[test]
fn doctor_says_plainly_what_to_run_for_the_tool_hook_an_older_refresh_added() {
    let home = Home::new();
    hints(&home.home, 1);
    update_hooks(&home);
    let path = home.home.join(".claude").join("settings.json");
    let mut settings = claude_settings(&home);
    let marked = settings["hooks"]["PreToolUse"][0]["hooks"][0].clone();
    let mut older = marked.clone();
    if let Some(args) = older.get_mut("args").and_then(Value::as_array_mut) {
        args.retain(|argument| argument != MARK);
    } else {
        let command = older["command"]
            .as_str()
            .unwrap()
            .replace(&format!(" {MARK}"), "");
        older["command"] = json!(command);
    }
    settings["hooks"]["PreToolUse"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "hooks": [older] }));
    std::fs::write(&path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

    let check = doctor_hooks_check(&home);
    let detail = check["detail"].as_str().unwrap_or_default();
    assert_ne!(check["status"], "pass", "{check}");
    assert!(
        detail.contains("2 ContextStream tool hooks")
            && detail.contains("runs twice")
            && detail.contains("contextstream-mcp update-hooks --scope global --editors claude"),
        "doctor's detail does not say plainly what is wrong and what to run: {check}"
    );
}
