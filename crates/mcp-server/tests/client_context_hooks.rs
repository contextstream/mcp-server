//! Setup and the hooks that give a session its ContextStream context at its
//! start and with each message, in Qwen Code, Gemini CLI, GitHub Copilot CLI
//! and Kimi Code.
//!
//! Each client reads its hooks from a place of its own, runs them in its own
//! way and takes their text in its own shape. All of it was measured with
//! the client's binary and a local stand-in for the model on 2026-12-03
//! (Qwen Code 0.29.3, Gemini CLI 0.72.0, Copilot CLI 1.0.119, Kimi Code
//! 2.9.0), and the inputs the tests feed the hooks are the ones those
//! clients sent, with the ids changed.

use std::path::PathBuf;

use serde_json::{json, Value};

#[path = "support/context_hook_clients.rs"]
mod clients;
#[path = "support/codex_home.rs"]
mod test_home;

use clients::{
    assert_refuses_nothing, doctor_hooks, read_json, run_hook, run_hook_with_open_input,
    run_hook_without_output, said, setup, write_json,
};
use test_home::{commands, managed, the_handler, Home, MARKER};

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

/// The text a client hands the model from an answer in Claude Code's shape.
fn specific_context<'a>(answer: &'a Value, event: &str) -> &'a str {
    assert_refuses_nothing(answer);
    let specific = answer["hookSpecificOutput"]
        .as_object()
        .unwrap_or_else(|| panic!("hookSpecificOutput in {answer:#}"));
    assert_eq!(specific["hookEventName"], event, "{answer:#}");
    specific["additionalContext"]
        .as_str()
        .expect("additionalContext")
}

mod qwen {
    use super::*;

    /// `(event, the hook it runs, its timeout in seconds)`.
    const HOOKS: [(&str, &str, u64); 2] = [
        ("SessionStart", "qwen-session-start", 15),
        ("UserPromptSubmit", "qwen-user-prompt-submit", 10),
    ];

    fn settings_path(home: &Home) -> PathBuf {
        home.home.join(".qwen").join("settings.json")
    }

    fn own_settings() -> Value {
        json!({
            "model": {"name": "qwen3-coder-plus"},
            "mcpServers": {"own": {"command": "own-server"}},
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo done"}]}]}
        })
    }

    #[test]
    fn setup_writes_both_hooks_beside_the_persons_settings() {
        let home = Home::new();
        let own = own_settings();
        write_json(settings_path(&home), &own);

        setup(&home, "update-hooks", "qwen");
        let doc = read_json(settings_path(&home));
        assert_eq!(doc["model"], own["model"]);
        assert_eq!(doc["mcpServers"], own["mcpServers"]);
        assert_eq!(doc["hooks"]["Stop"], own["hooks"]["Stop"]);

        for (event, hook, timeout) in HOOKS {
            let ours = managed(&doc, event);
            assert_eq!(ours.len(), 1, "{event}: {doc:#}");
            assert!(
                ours[0].contains(&format!(" hook {hook} {MARKER}")),
                "{event}: {}",
                ours[0]
            );
            let (group, handler) = the_handler(&doc, event);
            // Every start (startup, resume, clear, compact), every message.
            assert!(group.get("matcher").is_none(), "{event}: {group:#}");
            assert_eq!(handler["type"], "command");
            // Qwen Code's default is 60 seconds, and a prompt hook that takes
            // that long fails the person's message: the timeout is written.
            assert_eq!(handler["timeout"], timeout, "{event}");
        }

        let before = std::fs::read(settings_path(&home)).unwrap();
        setup(&home, "update-hooks", "qwen");
        assert_eq!(std::fs::read(settings_path(&home)).unwrap(), before);
    }

    #[test]
    fn doctor_says_when_a_hook_is_missing_or_every_hook_is_off() {
        let home = Home::new();
        assert_eq!(doctor_hooks(&home, "qwen")["status"], "fail");

        setup(&home, "update-hooks", "qwen");
        let check = doctor_hooks(&home, "qwen");
        assert_eq!(check["status"], "pass", "{check:#}");
        assert!(check.to_string().contains("2 current"), "{check:#}");

        // Qwen Code's own switch for all hooks.
        let mut doc = read_json(settings_path(&home));
        doc["disableAllHooks"] = json!(true);
        write_json(settings_path(&home), &doc);
        let check = doctor_hooks(&home, "qwen");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(check.to_string().contains("disableAllHooks"), "{check:#}");
        // Setup leaves the person's switch alone, so the fix is theirs to
        // make: a command that changes nothing is no fix.
        let fix = check["fix"].as_str().expect("fix");
        assert!(fix.contains("disableAllHooks"), "{fix}");
        assert!(!fix.contains("update-hooks"), "{fix}");

        doc.as_object_mut().unwrap().remove("disableAllHooks");
        doc["hooks"].as_object_mut().unwrap().remove("SessionStart");
        write_json(settings_path(&home), &doc);
        let check = doctor_hooks(&home, "qwen");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(check.to_string().contains("SessionStart"), "{check:#}");

        setup(&home, "update-hooks", "qwen");
        assert_eq!(doctor_hooks(&home, "qwen")["status"], "pass");
    }

    #[test]
    fn uninstall_takes_only_the_hooks_out() {
        let home = Home::new();
        let own = own_settings();
        write_json(settings_path(&home), &own);
        setup(&home, "update-hooks", "qwen");
        setup(&home, "uninstall", "qwen");
        assert_eq!(read_json(settings_path(&home)), own);

        // A file setup made goes with them.
        let home = Home::new();
        setup(&home, "update-hooks", "qwen");
        assert!(settings_path(&home).exists());
        setup(&home, "uninstall", "qwen");
        assert!(!settings_path(&home).exists());
    }

    /// What Qwen Code 0.29.3 sends a `SessionStart` hook.
    fn session_start(home: &Home) -> Value {
        json!({
            "session_id": SESSION,
            "transcript_path": home.home.join(format!(".qwen/projects/-work-project/chats/{SESSION}.jsonl")),
            "cwd": home.project,
            "hook_event_name": "SessionStart",
            "timestamp": "2026-12-03T15:13:24.936Z",
            "permission_mode": "auto",
            "source": "startup",
            "model": "qwen3-coder-plus"
        })
    }

    /// What it sends a `UserPromptSubmit` hook.
    fn prompt(home: &Home, text: &str) -> Value {
        json!({
            "session_id": SESSION,
            "transcript_path": home.home.join(format!(".qwen/projects/-work-project/chats/{SESSION}.jsonl")),
            "cwd": home.project,
            "hook_event_name": "UserPromptSubmit",
            "timestamp": "2026-12-03T15:13:25.025Z",
            "permission_mode": "auto",
            "prompt_id": format!("{SESSION}########0"),
            "prompt": text,
            "submitted_prompt": text
        })
    }

    #[test]
    fn the_hooks_answer_qwen_with_calls_qwen_can_make() {
        let home = Home::new();
        let answer = run_hook(&home, "qwen-session-start", &session_start(&home), &[]);
        let text = specific_context(&answer, "SessionStart");
        // Qwen Code names an MCP tool as Claude Code does, and keeps it
        // behind its tool search: the text says how to reach it.
        assert!(text.contains("mcp__contextstream__init("), "{text}");
        assert!(text.contains("tool_search"), "{text}");
        // Qwen Code wraps a hook's text in a tag of its own and turns `<`
        // into `&lt;`: a frame of ours would arrive as noise.
        assert!(!text.contains("<system-reminder>"), "{text}");
        assert!(text.contains("CONTEXTSTREAM WORKFLOW"), "{text}");

        let answer = run_hook(
            &home,
            "qwen-user-prompt-submit",
            &prompt(&home, "which constant holds the header name"),
            &[],
        );
        let text = specific_context(&answer, "UserPromptSubmit");
        assert!(text.contains("mcp__contextstream__context("), "{text}");
    }
}

mod gemini {
    use super::*;

    /// `(event, the hook it runs, its name in Gemini CLI, its timeout in
    /// milliseconds)`.
    const HOOKS: [(&str, &str, &str, u64); 2] = [
        (
            "SessionStart",
            "gemini-session-start",
            "contextstream-session-start",
            15_000,
        ),
        (
            "BeforeAgent",
            "gemini-user-prompt-submit",
            "contextstream-user-prompt-submit",
            10_000,
        ),
    ];

    fn settings_path(home: &Home) -> PathBuf {
        home.home.join(".gemini").join("settings.json")
    }

    fn own_settings() -> Value {
        json!({
            "security": {"auth": {"selectedType": "gemini-api-key"}},
            "mcpServers": {"own": {"command": "own-server"}},
            "hooks": {
                "BeforeAgent": [{"hooks": [{"type": "command", "command": "echo before"}]}]
            }
        })
    }

    #[test]
    fn setup_writes_both_hooks_under_gemini_clis_event_names() {
        let home = Home::new();
        let own = own_settings();
        write_json(settings_path(&home), &own);

        let told = setup(&home, "update-hooks", "gemini");
        // Gemini CLI runs no hook in a folder the person has not trusted,
        // and says nothing about it: setup does.
        assert!(told.contains("trusted"), "{told}");

        let doc = read_json(settings_path(&home));
        assert_eq!(doc["security"], own["security"]);
        assert_eq!(doc["mcpServers"], own["mcpServers"]);
        assert_eq!(commands(&doc, "BeforeAgent")[0], "echo before");
        // `UserPromptSubmit` is no event of Gemini CLI's: it would warn
        // about the name at every start.
        assert!(doc["hooks"].get("UserPromptSubmit").is_none(), "{doc:#}");

        for (event, hook, name, timeout) in HOOKS {
            let ours = managed(&doc, event);
            assert_eq!(ours.len(), 1, "{event}: {doc:#}");
            assert!(
                ours[0].contains(&format!(" hook {hook} {MARKER}")),
                "{event}: {}",
                ours[0]
            );
            let (group, handler) = the_handler(&doc, event);
            assert!(group.get("matcher").is_none(), "{event}: {group:#}");
            assert_eq!(handler["type"], "command");
            assert_eq!(handler["name"], name);
            // Gemini CLI counts a timeout in milliseconds.
            assert_eq!(handler["timeout"], timeout, "{event}");
        }

        let before = std::fs::read(settings_path(&home)).unwrap();
        let told = setup(&home, "update-hooks", "gemini");
        assert_eq!(std::fs::read(settings_path(&home)).unwrap(), before);
        // Said once, when the hooks were written.
        assert!(!told.contains("trusted"), "{told}");
    }

    #[test]
    fn doctor_says_when_a_hook_is_missing_or_switched_off() {
        let home = Home::new();
        assert_eq!(doctor_hooks(&home, "gemini")["status"], "fail");

        setup(&home, "update-hooks", "gemini");
        let check = doctor_hooks(&home, "gemini");
        assert_eq!(check["status"], "pass", "{check:#}");
        assert!(check.to_string().contains("2 current"), "{check:#}");

        // `/hooks disable <name>` in Gemini CLI writes this.
        let mut doc = read_json(settings_path(&home));
        doc["hooksConfig"] = json!({"disabled": ["contextstream-session-start"]});
        write_json(settings_path(&home), &doc);
        let check = doctor_hooks(&home, "gemini");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(
            check.to_string().contains("contextstream-session-start"),
            "{check:#}"
        );
        let fix = check["fix"].as_str().expect("fix");
        assert!(fix.contains("/hooks enable"), "{fix}");
        assert!(!fix.contains("update-hooks"), "{fix}");

        doc["hooksConfig"] = json!({"enabled": false});
        write_json(settings_path(&home), &doc);
        let check = doctor_hooks(&home, "gemini");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(
            check.to_string().contains("hooksConfig.enabled"),
            "{check:#}"
        );
        let fix = check["fix"].as_str().expect("fix");
        assert!(fix.contains("hooksConfig.enabled"), "{fix}");
        assert!(!fix.contains("update-hooks"), "{fix}");

        doc.as_object_mut().unwrap().remove("hooksConfig");
        doc["hooks"].as_object_mut().unwrap().remove("BeforeAgent");
        write_json(settings_path(&home), &doc);
        let check = doctor_hooks(&home, "gemini");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(check.to_string().contains("BeforeAgent"), "{check:#}");
    }

    #[test]
    fn uninstall_takes_only_the_hooks_out() {
        let home = Home::new();
        let own = own_settings();
        write_json(settings_path(&home), &own);
        setup(&home, "update-hooks", "gemini");
        setup(&home, "uninstall", "gemini");
        assert_eq!(read_json(settings_path(&home)), own);

        let home = Home::new();
        setup(&home, "update-hooks", "gemini");
        assert!(settings_path(&home).exists());
        setup(&home, "uninstall", "gemini");
        assert!(!settings_path(&home).exists());
    }

    /// What Gemini CLI 0.72.0 sends a `SessionStart` hook.
    fn session_start(home: &Home) -> Value {
        json!({
            "session_id": SESSION,
            "transcript_path": home.home.join(".gemini/tmp/project/chats/session-2026-12-03T15-16-11111111.jsonl"),
            "cwd": home.project,
            "hook_event_name": "SessionStart",
            "timestamp": "2026-12-03T15:16:09.887Z",
            "source": "startup"
        })
    }

    /// What it sends a `BeforeAgent` hook.
    fn before_agent(home: &Home, prompt: &str) -> Value {
        json!({
            "session_id": SESSION,
            "transcript_path": home.home.join(".gemini/tmp/project/chats/session-2026-12-03T15-16-11111111.jsonl"),
            "cwd": home.project,
            "hook_event_name": "BeforeAgent",
            "timestamp": "2026-12-03T18:56:17.537Z",
            "prompt": prompt
        })
    }

    #[test]
    fn the_hooks_answer_gemini_cli_with_calls_it_can_make() {
        let home = Home::new();
        run_hook(&home, "gemini-session-start", &session_start(&home), &[]);
        // The answer names the event Gemini CLI asked about, not Claude
        // Code's name for it. In a run without a terminal the prompt can
        // arrive with another hook's text in front of it.
        let answer = run_hook(
            &home,
            "gemini-user-prompt-submit",
            &before_agent(
                &home,
                "<hook_context>earlier text</hook_context>\n\nwhich constant holds the header name",
            ),
            &[],
        );
        let text = specific_context(&answer, "BeforeAgent");
        // Gemini CLI names an MCP tool `mcp_<server>_<tool>`.
        assert!(text.contains("mcp_contextstream_init("), "{text}");
        assert!(text.contains("mcp_contextstream_context("), "{text}");
        assert!(!text.contains("mcp__contextstream__"), "{text}");
        // It wraps the text in `<hook_context>` itself.
        assert!(!text.contains("<system-reminder>"), "{text}");
    }

    #[test]
    fn the_session_start_text_reaches_gemini_cli_with_the_next_message() {
        // Gemini CLI 0.72.0 writes a session-start hook's text in front of
        // the prompt of a run without a terminal, as one string, and leaves
        // out of a resumed session every message of the person's that starts
        // with `<hook_context>`: the person's own words go with it. A
        // `BeforeAgent` hook's text is a part of its own after the prompt,
        // so the session-start text waits for that hook.
        let home = Home::new();
        let answer = run_hook(&home, "gemini-session-start", &session_start(&home), &[]);
        assert!(answer.get("hookSpecificOutput").is_none(), "{answer:#}");
        assert!(answer.get("additionalContext").is_none(), "{answer:#}");

        // Another session's message does not take it.
        let mut other = before_agent(&home, "say hi");
        other["session_id"] = json!("22222222-2222-4222-8222-222222222222");
        let answer = run_hook(&home, "gemini-user-prompt-submit", &other, &[]);
        let text = specific_context(&answer, "BeforeAgent");
        assert!(!text.contains("⬡ ContextStream"), "{text}");

        let answer = run_hook(
            &home,
            "gemini-user-prompt-submit",
            &before_agent(&home, "which constant holds the header name"),
            &[],
        );
        let text = specific_context(&answer, "BeforeAgent");
        assert!(text.starts_with("⬡ ContextStream"), "{text}");
        // Its own text follows.
        let own = text
            .rfind("[CONTEXTSTREAM WORKFLOW")
            .expect("the prompt hook's text");
        assert!(own > 0, "{text}");

        // Once: the message after it has only its own text.
        let answer = run_hook(
            &home,
            "gemini-user-prompt-submit",
            &before_agent(&home, "and its test"),
            &[],
        );
        let again = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(!again.contains("⬡ ContextStream"), "{again}");

        // A resumed session gets it again the same way.
        let mut resumed = session_start(&home);
        resumed["source"] = json!("resume");
        let answer = run_hook(&home, "gemini-session-start", &resumed, &[]);
        assert!(answer.get("hookSpecificOutput").is_none(), "{answer:#}");
        let answer = run_hook(
            &home,
            "gemini-user-prompt-submit",
            &before_agent(&home, "where were we"),
            &[],
        );
        let text = specific_context(&answer, "BeforeAgent");
        assert!(text.starts_with("⬡ ContextStream"), "{text}");
    }

    /// Review 2's nit: the prompt hook took the held session-start text
    /// (and removed it) before its answer was printed. An answer that is
    /// never printed (the client has gone, the output fails) lost it, and
    /// the session never got it. It is given up only once the answer that
    /// carries it is printed.
    #[test]
    fn a_held_session_start_text_the_prompt_hook_could_not_print_is_kept() {
        let home = Home::new();
        run_hook(&home, "gemini-session-start", &session_start(&home), &[]);
        run_hook_without_output(
            &home,
            "gemini-user-prompt-submit",
            &before_agent(&home, "which constant holds the header name"),
            &[],
        );
        let answer = run_hook(
            &home,
            "gemini-user-prompt-submit",
            &before_agent(&home, "which constant holds the header name"),
            &[],
        );
        let text = specific_context(&answer, "BeforeAgent");
        assert!(
            text.starts_with("⬡ ContextStream"),
            "the session-start text went with an answer that was never printed: {text}"
        );
    }
}

mod copilot_cli {
    use super::*;

    /// `(event, the hook it runs, its timeout in seconds)`.
    const HOOKS: [(&str, &str, u64); 2] = [
        ("sessionStart", "copilot-session-start", 15),
        ("userPromptSubmitted", "copilot-user-prompt-submit", 10),
    ];

    fn hooks_dir(home: &Home) -> PathBuf {
        home.home.join(".copilot").join("hooks")
    }

    fn hooks_path(home: &Home) -> PathBuf {
        hooks_dir(home).join("contextstream.json")
    }

    #[test]
    fn setup_writes_a_hooks_file_of_its_own_that_starts_the_helper_with_no_shell() {
        let home = Home::new();
        // A person's own hooks are another file in the folder.
        let own = json!({"version": 1, "hooks": {"sessionEnd": [{"type": "command", "bash": "echo bye"}]}});
        write_json(hooks_dir(&home).join("mine.json"), &own);

        setup(&home, "update-hooks", "copilot-cli");
        let doc = read_json(hooks_path(&home));
        assert_eq!(doc["version"], 1);
        assert_eq!(doc.as_object().unwrap().len(), 2, "{doc:#}");
        assert_eq!(doc["hooks"].as_object().unwrap().len(), 2, "{doc:#}");
        for (event, hook, timeout) in HOOKS {
            let handlers = doc["hooks"][event].as_array().expect(event);
            assert_eq!(handlers.len(), 1, "{event}: {doc:#}");
            let handler = &handlers[0];
            assert_eq!(handler["type"], "command");
            // `exec` and `args`: no shell reads the path, on any system.
            // A `command` string runs in PowerShell on Windows, where a
            // quoted path is not a call.
            assert!(
                handler["exec"]
                    .as_str()
                    .is_some_and(|program| program.contains("contextstream-mcp")),
                "{handler:#}"
            );
            assert_eq!(handler["args"], json!(["hook", hook, MARKER]));
            assert_eq!(handler["timeoutSec"], timeout, "{event}");
            for shell_key in ["command", "bash", "powershell"] {
                assert!(handler.get(shell_key).is_none(), "{handler:#}");
            }
        }
        assert_eq!(read_json(hooks_dir(&home).join("mine.json")), own);

        let before = std::fs::read(hooks_path(&home)).unwrap();
        setup(&home, "update-hooks", "copilot-cli");
        assert_eq!(std::fs::read(hooks_path(&home)).unwrap(), before);
    }

    #[test]
    fn a_file_of_that_name_with_someone_elses_hooks_is_left_alone() {
        let home = Home::new();
        let own = json!({"version": 1, "hooks": {"sessionStart": [{"type": "command", "bash": "echo hello"}]}});
        write_json(hooks_path(&home), &own);

        let output = home.run(
            &[
                "update-hooks",
                "--scope",
                "global",
                "--editors",
                "copilot-cli",
            ],
            &[],
        );
        assert!(!output.status.success(), "{}", said(&output));
        assert!(said(&output).contains("did not write"), "{}", said(&output));
        assert_eq!(read_json(hooks_path(&home)), own);

        setup(&home, "uninstall", "copilot-cli");
        assert_eq!(read_json(hooks_path(&home)), own);
    }

    #[test]
    fn doctor_says_when_a_hook_is_missing() {
        let home = Home::new();
        assert_eq!(doctor_hooks(&home, "copilot-cli")["status"], "fail");

        setup(&home, "update-hooks", "copilot-cli");
        let check = doctor_hooks(&home, "copilot-cli");
        assert_eq!(check["status"], "pass", "{check:#}");
        assert!(check.to_string().contains("2 current"), "{check:#}");

        let mut doc = read_json(hooks_path(&home));
        doc["hooks"]
            .as_object_mut()
            .unwrap()
            .remove("userPromptSubmitted");
        write_json(hooks_path(&home), &doc);
        let check = doctor_hooks(&home, "copilot-cli");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(
            check.to_string().contains("userPromptSubmitted"),
            "{check:#}"
        );

        setup(&home, "update-hooks", "copilot-cli");
        assert_eq!(doctor_hooks(&home, "copilot-cli")["status"], "pass");
    }

    #[test]
    fn uninstall_takes_the_file_and_an_empty_folder_with_it() {
        let home = Home::new();
        setup(&home, "update-hooks", "copilot-cli");
        assert!(hooks_path(&home).exists());
        setup(&home, "uninstall", "copilot-cli");
        assert!(!hooks_path(&home).exists());
        assert!(!hooks_dir(&home).exists());

        // The folder stays while a person's file is in it.
        let home = Home::new();
        write_json(
            hooks_dir(&home).join("mine.json"),
            &json!({"version": 1, "hooks": {}}),
        );
        setup(&home, "update-hooks", "copilot-cli");
        setup(&home, "uninstall", "copilot-cli");
        assert!(!hooks_path(&home).exists());
        assert!(hooks_dir(&home).join("mine.json").exists());
    }

    /// The text Copilot CLI hands the model from this answer: only a
    /// top-level `additionalContext` counts there.
    fn context(answer: &Value) -> &str {
        assert_refuses_nothing(answer);
        answer["additionalContext"]
            .as_str()
            .unwrap_or_else(|| panic!("additionalContext in {answer:#}"))
    }

    #[test]
    fn the_hooks_answer_copilot_cli_in_the_one_shape_it_reads() {
        let home = Home::new();
        // What Copilot CLI 1.0.119 sends: its own field names, no event name.
        let answer = run_hook(
            &home,
            "copilot-session-start",
            &json!({
                "sessionId": SESSION,
                "timestamp": 1796310728142u64,
                "cwd": home.project,
                "source": "new",
                "initialPrompt": "say hi"
            }),
            &[],
        );
        let text = context(&answer);
        // Copilot CLI names an MCP tool `<server>-<tool>`.
        assert!(text.contains("contextstream-init("), "{text}");
        assert!(!text.contains("mcp__contextstream__"), "{text}");
        // The session-start text arrives as a message of the person's with
        // nothing around it: it says itself what it is.
        assert!(text.starts_with("<system-reminder>\n"), "{text}");

        let answer = run_hook(
            &home,
            "copilot-user-prompt-submit",
            &json!({
                "sessionId": SESSION,
                "timestamp": 1796310728146u64,
                "cwd": home.project,
                "prompt": "which constant holds the header name"
            }),
            &[],
        );
        let text = context(&answer);
        assert!(text.contains("contextstream-context("), "{text}");
        assert!(!text.contains("mcp__contextstream__"), "{text}");
        // Copilot CLI puts the per-message text in a `<system_reminder>` of
        // its own, after the person's message.
        assert!(!text.starts_with("<system-reminder>"), "{text}");
    }
}

mod kimi {
    use super::*;

    /// `(event, the hook it runs, its timeout in seconds)`.
    const HOOKS: [(&str, &str, i64); 2] = [
        ("SessionStart", "kimi-session-start", 15),
        ("UserPromptSubmit", "kimi-user-prompt-submit", 10),
    ];

    /// What a person's config holds: their model, and a hook of their own.
    const OWN: &str = "# my models\ndefault_model = \"k2\"\n\n[models.k2]\nprovider = \"moonshot\"\nmodel = \"kimi-k2\"\n\n[[hooks]]\nevent = \"Stop\"\ncommand = \"echo done\"\n";

    fn config_path(home: &Home) -> PathBuf {
        home.home.join(".kimi-code").join("config.toml")
    }

    fn write_config(home: &Home, text: &str) {
        std::fs::create_dir_all(config_path(home).parent().unwrap()).unwrap();
        std::fs::write(config_path(home), text).unwrap();
    }

    fn config(home: &Home) -> toml_edit::DocumentMut {
        std::fs::read_to_string(config_path(home))
            .expect("config.toml")
            .parse()
            .expect("TOML")
    }

    /// The `[[hooks]]` tables of ours for `event`.
    fn ours<'a>(doc: &'a toml_edit::DocumentMut, event: &str) -> Vec<&'a toml_edit::Table> {
        doc["hooks"]
            .as_array_of_tables()
            .expect("[[hooks]]")
            .iter()
            .filter(|table| {
                table["event"].as_str() == Some(event)
                    && table["command"]
                        .as_str()
                        .is_some_and(|command| command.contains(MARKER))
            })
            .collect()
    }

    #[test]
    fn setup_adds_two_hook_tables_with_only_the_keys_kimi_code_accepts() {
        let home = Home::new();
        write_config(&home, OWN);

        setup(&home, "update-hooks", "kimi");
        let text = std::fs::read_to_string(config_path(&home)).unwrap();
        // Everything the person wrote is still there, as they wrote it.
        assert!(text.starts_with(OWN), "{text}");
        let doc = config(&home);
        assert_eq!(doc["hooks"].as_array_of_tables().unwrap().len(), 3);
        for (event, hook, timeout) in HOOKS {
            let tables = ours(&doc, event);
            assert_eq!(tables.len(), 1, "{event}: {text}");
            let table = tables[0];
            assert!(
                table["command"]
                    .as_str()
                    .unwrap()
                    .contains(&format!(" hook {hook} {MARKER}")),
                "{text}"
            );
            assert_eq!(table["timeout"].as_integer(), Some(timeout));
            // One entry with any other key (`type`, say) makes Kimi Code
            // ignore every hook.
            let mut keys: Vec<&str> = table.iter().map(|(key, _)| key).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["command", "event", "timeout"], "{text}");
        }

        setup(&home, "update-hooks", "kimi");
        assert_eq!(std::fs::read_to_string(config_path(&home)).unwrap(), text);
    }

    #[test]
    fn doctor_says_when_a_hook_is_missing_or_an_entry_turns_all_hooks_off() {
        let home = Home::new();
        assert_eq!(doctor_hooks(&home, "kimi")["status"], "fail");

        setup(&home, "update-hooks", "kimi");
        let check = doctor_hooks(&home, "kimi");
        assert_eq!(check["status"], "pass", "{check:#}");
        assert!(check.to_string().contains("2 current"), "{check:#}");

        // A hook copied from Claude Code's settings: Kimi Code then runs
        // none, ours included.
        let installed = std::fs::read_to_string(config_path(&home)).unwrap();
        write_config(
            &home,
            &format!("{installed}\n[[hooks]]\nevent = \"Stop\"\ntype = \"command\"\ncommand = \"echo done\"\n"),
        );
        let check = doctor_hooks(&home, "kimi");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(check.to_string().contains("type"), "{check:#}");
        // Kimi Code calls that entry `hooks[2]`.
        assert!(
            check["detail"].as_str().unwrap().contains("hooks[2]"),
            "{check:#}"
        );
        // The entry is the person's: setup does not touch it, and says so
        // instead of reporting that all is well.
        let fix = check["fix"].as_str().expect("fix");
        assert!(fix.contains("\"type\""), "{fix}");
        assert!(!fix.contains("update-hooks"), "{fix}");
        // (Setup writes its two tables last, so the person's is the first.)
        let printed = setup(&home, "update-hooks", "kimi");
        assert!(printed.contains("hooks[0]"), "{printed}");
        assert!(printed.contains("runs no hook"), "{printed}");
        assert!(printed.contains("take \"type\" out"), "{printed}");
        assert_eq!(doctor_hooks(&home, "kimi")["status"], "fail");

        write_config(&home, "default_model = \"k2\"\n");
        let check = doctor_hooks(&home, "kimi");
        assert_eq!(check["status"], "fail", "{check:#}");
        assert!(check.to_string().contains("SessionStart"), "{check:#}");
    }

    #[test]
    fn uninstall_gives_the_config_back_as_it_was() {
        let home = Home::new();
        write_config(&home, OWN);
        setup(&home, "update-hooks", "kimi");
        setup(&home, "uninstall", "kimi");
        assert_eq!(std::fs::read_to_string(config_path(&home)).unwrap(), OWN);
        let backup = config_path(&home).with_file_name("config.toml.contextstream.bak");
        assert!(!backup.exists(), "{}", backup.display());

        let home = Home::new();
        setup(&home, "update-hooks", "kimi");
        assert!(config_path(&home).exists());
        setup(&home, "uninstall", "kimi");
        assert!(!config_path(&home).exists());
    }

    #[test]
    fn a_config_keeps_its_line_ends_and_its_last_line() {
        // Windows line ends, and no line end after the last line.
        for own in [OWN.replace('\n', "\r\n"), OWN.trim_end().to_string()] {
            let home = Home::new();
            write_config(&home, &own);
            setup(&home, "update-hooks", "kimi");
            let installed = std::fs::read_to_string(config_path(&home)).unwrap();
            assert!(installed.starts_with(own.trim_end()), "{installed:?}");
            assert_eq!(
                installed.contains("\r\n"),
                own.contains("\r\n"),
                "{installed:?}"
            );
            assert_eq!(
                installed.matches("\r\n").count(),
                if own.contains("\r\n") {
                    installed.matches('\n').count()
                } else {
                    0
                },
                "{installed:?}"
            );
            assert_eq!(ours(&config(&home), "SessionStart").len(), 1);

            // Untouched since setup: the file goes back byte for byte.
            setup(&home, "uninstall", "kimi");
            assert_eq!(std::fs::read_to_string(config_path(&home)).unwrap(), own);
            let backup = config_path(&home).with_file_name("config.toml.contextstream.bak");
            assert!(!backup.exists(), "{}", backup.display());

            // The person changes a setting after setup, so the copy from
            // before setup is not what goes back: only our tables come out,
            // and the line ends stay the person's.
            setup(&home, "update-hooks", "kimi");
            let installed = std::fs::read_to_string(config_path(&home)).unwrap();
            write_config(&home, &installed.replacen("\"k2\"", "\"k3\"", 1));
            setup(&home, "uninstall", "kimi");
            let left = std::fs::read_to_string(config_path(&home)).unwrap();
            assert_eq!(
                left.trim_end(),
                own.replacen("\"k2\"", "\"k3\"", 1).trim_end(),
                "{left:?}"
            );
        }
    }

    #[test]
    fn a_config_that_is_not_toml_is_left_as_it_is() {
        let home = Home::new();
        write_config(&home, "default_model = \n");
        let output = home.run(
            &["update-hooks", "--scope", "global", "--editors", "kimi"],
            &[],
        );
        assert!(!output.status.success(), "{}", said(&output));
        assert_eq!(
            std::fs::read_to_string(config_path(&home)).unwrap(),
            "default_model = \n"
        );
    }

    #[test]
    fn the_hooks_answer_kimi_code_and_read_its_prompt_parts() {
        let home = Home::new();
        // What Kimi Code 2.9.0 sends: no transcript path, a session id with
        // a prefix, and the prompt as a list of parts.
        let answer = run_hook(
            &home,
            "kimi-session-start",
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": format!("session_{SESSION}"),
                "cwd": home.project,
                "client_type": "kimi_code_cli",
                "source": "startup",
                "model": "k2",
                "profile": "agent"
            }),
            &[],
        );
        let text = specific_context(&answer, "SessionStart");
        assert!(text.contains("mcp__contextstream__init("), "{text}");
        // Kimi Code wraps the text in `<hook_result>` itself.
        assert!(!text.contains("<system-reminder>"), "{text}");

        let answer = run_hook(
            &home,
            "kimi-user-prompt-submit",
            &json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": format!("session_{SESSION}"),
                "cwd": home.project,
                "client_type": "kimi_code_cli",
                "session_title": "say hi",
                "prompt": [{"type": "text", "text": "which constant holds the header name"}],
                "is_steer": false
            }),
            &[],
        );
        let text = specific_context(&answer, "UserPromptSubmit");
        assert!(text.contains("mcp__contextstream__context("), "{text}");
    }
}

/// The text of an answer, in whichever of the two shapes it came.
fn any_context(answer: &Value) -> String {
    assert_refuses_nothing(answer);
    answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .or(answer["additionalContext"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_resumed_session_is_not_handed_the_whole_prompt_text_again() {
    // Seen with each client's own program: a resumed session of each still
    // holds what the prompt hook said earlier (Gemini CLI since the
    // session-start text goes after the person's words, with the prompt
    // hook's text).
    for (client, keeps_it) in [
        ("qwen", true),
        ("copilot", true),
        ("kimi", true),
        ("gemini", true),
    ] {
        let home = Home::new();
        let start = |source: &str| {
            run_hook(
                &home,
                &format!("{client}-session-start"),
                &json!({
                    "session_id": SESSION,
                    "sessionId": SESSION,
                    "cwd": home.project,
                    "hook_event_name": "SessionStart",
                    "source": source
                }),
                &[],
            );
        };
        let prompt = |text: &str| {
            any_context(&run_hook(
                &home,
                &format!("{client}-user-prompt-submit"),
                &json!({
                    "session_id": SESSION,
                    "sessionId": SESSION,
                    "cwd": home.project,
                    "prompt": text
                }),
                &[],
            ))
        };
        start("startup");
        let first = prompt("say hi");
        assert!(first.contains("EXTENDED GUIDANCE"), "{client}: {first}");

        start("resume");
        let resumed = prompt("say hi again");
        assert_eq!(
            !resumed.contains("EXTENDED GUIDANCE"),
            keeps_it,
            "{client}: {resumed}"
        );
        if keeps_it {
            assert!(resumed.contains("still applies"), "{client}: {resumed}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_hook_ends_itself_before_its_client_gives_up_on_it() {
    // An API that takes the connection and never answers, and an input that
    // never ends: whatever the hook waits on, only its own deadline ends it.
    // A client ends a hook that runs past its time only by ending the shell
    // that started it; Gemini CLI then still waits for the helper itself
    // (seen with Gemini CLI 0.72.0), and Droid shows the person an error.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let keep = std::sync::Arc::clone(&held);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            keep.lock().unwrap().push(stream);
        }
    });

    for client in ["droid", "gemini"] {
        for (event, name) in [
            ("SessionStart", "session-start"),
            ("UserPromptSubmit", "user-prompt-submit"),
        ] {
            let home = Home::new();
            let started = std::time::Instant::now();
            // A hook that kept waiting would wait for ever (it is stopped
            // after a minute); one that keeps its deadline of a millisecond
            // ends as soon as it has started, which a busy host may stretch
            // to seconds. The bound sits well between the two.
            let answer = run_hook_with_open_input(
                &home,
                &format!("{client}-{name}"),
                &json!({
                    "session_id": SESSION,
                    "cwd": home.project,
                    "hook_event_name": event,
                    "source": "startup",
                    "prompt": "say hi"
                }),
                &[
                    ("CONTEXTSTREAM_API_URL", url.as_str()),
                    ("CONTEXTSTREAM_HOOK_DEADLINE_MS", "1"),
                ],
                std::time::Duration::from_secs(60),
            );
            assert_eq!(answer, json!({}), "{client} {name}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "{client} {name}: {:?}",
                started.elapsed()
            );
        }
    }
}

#[test]
fn every_hook_says_nothing_when_hooks_are_switched_off() {
    let home = Home::new();
    for client in ["qwen", "gemini", "copilot", "kimi"] {
        for event in ["session-start", "user-prompt-submit"] {
            let answer = run_hook(
                &home,
                &format!("{client}-{event}"),
                &json!({"session_id": SESSION, "cwd": home.project, "prompt": "hello"}),
                &[("CONTEXTSTREAM_HOOK_ENABLED", "false")],
            );
            assert_eq!(answer, json!({}), "{client}-{event}");
        }
    }
}

#[test]
fn a_hook_that_cannot_read_its_input_still_lets_the_message_through() {
    // Exit code 2 refuses the person's message in every one of these
    // clients, and Gemini CLI refuses it for any code but 0 and 1 when the
    // hook printed text: whatever goes wrong, the hook exits with 0.
    let home = Home::new();
    for client in ["qwen", "gemini", "copilot", "kimi", "droid"] {
        let answer = run_hook(
            &home,
            &format!("{client}-user-prompt-submit"),
            &json!("not an object"),
            &[],
        );
        assert_refuses_nothing(&answer);
    }
}

/// The command setup wrote for `event` of a client that runs it in a shell.
#[cfg(unix)]
fn shell_command_of(home: &Home, editor: &str, event: &str) -> String {
    if editor == "kimi" {
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(home.home.join(".kimi-code/config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        return doc["hooks"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .find(|table| table["event"].as_str() == Some(event))
            .and_then(|table| table["command"].as_str())
            .expect("command")
            .to_string();
    }
    let settings = match editor {
        "droid" => ".factory/settings.json",
        "qwen" => ".qwen/settings.json",
        "gemini" => ".gemini/settings.json",
        other => panic!("{other} runs no shell command"),
    };
    managed(&read_json(home.home.join(settings)), event).remove(0)
}

/// A person who deletes `~/.contextstream` without running `uninstall`
/// leaves hooks behind that point at nothing. The shell then exits with 127
/// and a "No such file" line, which Gemini CLI takes as a refusal of the
/// person's message: the command answers with an empty result instead.
#[cfg(unix)]
#[test]
fn a_hook_whose_helper_is_gone_answers_with_nothing_and_exit_code_0() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    for (editor, event) in [
        ("droid", "UserPromptSubmit"),
        ("qwen", "UserPromptSubmit"),
        ("gemini", "BeforeAgent"),
        ("kimi", "UserPromptSubmit"),
    ] {
        let home = Home::new();
        setup(&home, "update-hooks", editor);
        let command = shell_command_of(&home, editor, event);
        std::fs::remove_dir_all(home.home.join(".contextstream")).unwrap();

        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(&home.project)
            .env("HOME", &home.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("sh");
        // The shell answers without reading its input when the helper is
        // gone, and may be done before this write on a busy host: a closed
        // pipe is then part of that answer, not a failure.
        match child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"prompt":"hello"}"#)
        {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
            written => written.expect("write the hook's input"),
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{editor}: {command}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "{}",
            "{editor}: {command}"
        );
        assert!(output.stderr.is_empty(), "{editor}: {command}");
    }
}
