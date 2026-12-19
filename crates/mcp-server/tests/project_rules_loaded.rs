//! Under the setting `projects` an editor that cannot rely on a start line
//! (Codex, Gemini CLI, Kimi Code) has no global rules block: its rules are in
//! the rules file of each project where ContextStream is on, which it reads
//! in that folder. Its session start leaves the workflow out where that file
//! holds the block, and still gives it where there is no rules file at all.

use serde_json::{json, Value};

#[path = "support/context_hook_clients.rs"]
mod clients;
#[path = "support/codex_home.rs"]
mod test_home;

use clients::run_hook;
use test_home::Home;

/// What the workflow the hooks give opens with.
const WORKFLOW: &str = "CONTEXTSTREAM WORKFLOW";
const WORKSPACE: &str = "550e8400-e29b-41d4-a716-446655440000";
/// Two sessions: the one before the project's rules file is written and the
/// one after it.
const BEFORE: &str = "11111111-2222-4333-8444-555555555555";
const AFTER: &str = "22222222-2222-4222-8222-222222222222";

/// The setting `projects`, with the home's project folder turned on.
fn on_in_the_project_only(home: &Home) {
    let project = std::fs::canonicalize(&home.project).unwrap();
    std::fs::write(
        home.home.join(".contextstream").join("active.json"),
        json!({"version": 1, "active": "projects",
            "folders": [{"path": project, "state": "on"}]})
        .to_string(),
    )
    .unwrap();
}

/// `update-rules` for `editor` in the project, as `on` writes them under
/// `projects`.
fn project_rules(home: &Home, editor: &str) {
    let output = home.run(
        &[
            "update-rules",
            "--scope=project",
            &format!("--editors={editor}"),
            &format!("--workspace-id={WORKSPACE}"),
            "--workspace-name=Example Team",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The text an answer gives the model.
fn model_text(answer: &Value) -> String {
    answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// What the model of `editor`'s client is given when a session (`session`)
/// starts in the home's project: the session start's text, and for Gemini
/// CLI, which takes that text with the first message, the text of the hook
/// of that message, where the session start's text arrives.
fn session_text(home: &Home, editor: &str, session: &str) -> String {
    let (hook, input) = match editor {
        "codex" => (
            "session-start",
            json!({
                "session_id": session,
                "transcript_path": home.home.join(format!(".codex/sessions/rollout-2026-12-03T13-16-28-{session}.jsonl")),
                "cwd": home.project,
                "hook_event_name": "SessionStart",
                "model": "gpt-6.1-sol",
                "permission_mode": "default",
                "source": "startup"
            }),
        ),
        "gemini" => (
            "gemini-session-start",
            json!({"session_id": session, "cwd": home.project,
                "hook_event_name": "SessionStart", "source": "startup"}),
        ),
        "kimi" => (
            "kimi-session-start",
            json!({"hook_event_name": "SessionStart", "session_id": format!("session_{session}"),
                "cwd": home.project, "client_type": "kimi_code_cli", "source": "startup"}),
        ),
        other => panic!("no session start for {other}"),
    };
    let started = model_text(&run_hook(home, hook, &input, &[]));
    if editor != "gemini" {
        return started;
    }
    assert_eq!(started, "", "Gemini CLI takes it with the first message");
    model_text(&run_hook(
        home,
        "gemini-user-prompt-submit",
        &json!({"session_id": session, "cwd": home.project,
            "hook_event_name": "BeforeAgent", "prompt": "which constant holds the header name"}),
        &[],
    ))
}

#[test]
fn the_session_start_leaves_out_the_workflow_the_projects_rules_file_holds() {
    for (editor, file) in [
        ("codex", "AGENTS.md"),
        ("gemini", "GEMINI.md"),
        ("kimi", "AGENTS.md"),
    ] {
        let home = Home::new();
        on_in_the_project_only(&home);

        // No rules file at all, global or the project's: the workflow comes
        // with the session start.
        let without = session_text(&home, editor, BEFORE);
        assert!(without.contains(WORKFLOW), "{editor}: {without}");

        // The project's rules file with the whole block, as `on` writes it
        // for an editor with no global block under `projects`.
        project_rules(&home, editor);
        let rules = std::fs::read_to_string(home.project.join(file)).unwrap();
        assert!(rules.contains("<contextstream>"), "{editor}: {rules}");
        let with = session_text(&home, editor, AFTER);
        assert!(!with.contains(WORKFLOW), "{editor}: {with}");
        assert!(with.contains("ContextStream"), "{editor}: {with}");
    }
}

#[test]
fn a_rules_file_with_only_the_projects_header_does_not_count() {
    let home = Home::new();
    on_in_the_project_only(&home);
    // A header that points at the global rules, which this machine does not
    // have under `projects` (as an earlier release wrote it).
    std::fs::write(
        home.project.join("AGENTS.md"),
        format!(
            "# Team notes\n\n<contextstream>\n<!-- contextstream-rules-hash: 0123456789abcdef -->\n<!-- contextstream-project-header -->\n# Workspace: Example Team\n# Project: project\n# Workspace ID: {WORKSPACE}\n\nThe rules are in `~/.codex/AGENTS.md`.\n</contextstream>\n"
        ),
    )
    .unwrap();
    let text = session_text(&home, "codex", BEFORE);
    assert!(text.contains(WORKFLOW), "{text}");
}
