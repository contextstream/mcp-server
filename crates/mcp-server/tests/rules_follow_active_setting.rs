//! Everything that writes rules follows the machine's setting `active`.
//!
//! An editor whose session-start hook always runs (Claude Code here) keeps its
//! global block under both settings, opening with the condition that makes it
//! apply only where a ContextStream hook has spoken. An editor that cannot
//! rely on a start line (Codex: hooks after approval; Windsurf and Cline: no
//! session-start hook) gets no global block under `projects`: its rules are
//! in the rules file of each project that is on. Under `everywhere`, and with
//! the setting unset, its files are what they were.
//!
//! The writers: `update-rules`, the refresh `contextstream-mcp update` runs
//! afterwards, and `doctor --repair` (setup is in
//! `setup_account_only_noninteractive.rs`). Each runs as the real binary in
//! a temporary home.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const WORKSPACE_ID: &str = "550e8400-e29b-41d4-a716-446655440000";
const CONDITION_WORDS: &str = "applies only in a session where a ContextStream hook has spoken";
const BLOCK_START: &str = "<contextstream>";

fn run(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        // No editor binaries on PATH: only the editors named take part.
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_KEY", "cs_test_rules_follow_setting")
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .stdin(Stdio::null())
        .output()
        .expect("run contextstream-mcp");
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        printed(&output)
    );
    output
}

fn printed(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn set(home: &Path, active_json: &str) {
    let dir = home.join(".contextstream");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("active.json"), active_json).unwrap();
}

fn unset(home: &Path) {
    let _ = std::fs::remove_file(home.join(".contextstream").join("active.json"));
}

/// Records `clients` as the editors setup configured on this machine.
fn record_setup_selection(home: &Path, clients: &[&str]) {
    let dir = home.join(".contextstream");
    std::fs::create_dir_all(&dir).unwrap();
    let clients = clients
        .iter()
        .map(|client| format!("\"{client}\""))
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(
        dir.join("installation.json"),
        format!(
            "{{\"schema_version\":1,\"installation_id\":\"{WORKSPACE_ID}\",\"created_at\":\"2026-11-03T00:00:00Z\",\"configured_clients\":[{clients}],\"last_install_completed_at\":\"2026-11-03T00:00:00Z\"}}\n"
        ),
    )
    .unwrap();
}

/// Every file under `root` that holds a ContextStream block, with its text;
/// ContextStream's own state folder and backups left out.
fn files_with_a_block(root: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(dir: &Path, root: &Path, found: &mut BTreeMap<PathBuf, String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if relative.starts_with(".contextstream") {
                continue;
            }
            if path.is_dir() {
                walk(&path, root, found);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                let backup = path.to_string_lossy().contains(".contextstream.bak");
                if text.contains(BLOCK_START) && !backup {
                    found.insert(relative, text);
                }
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(root, root, &mut found);
    found
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

const UPDATE_GLOBAL: [&str; 3] = [
    "update-rules",
    "--scope=global",
    "--editors=claude,codex,windsurf,cline",
];

#[test]
fn update_rules_keeps_the_global_block_only_where_the_start_line_is_dependable() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let claude = PathBuf::from(".claude/CLAUDE.md");
    let codex = PathBuf::from(".codex/AGENTS.md");

    // The setting unset: every editor gets its global block, and only
    // Claude Code's opens with the condition.
    run(&home, &home, &UPDATE_GLOBAL);
    let unset_files = files_with_a_block(&home);
    assert_eq!(unset_files.len(), 4, "{:?}", unset_files.keys());
    for (path, text) in &unset_files {
        assert_eq!(
            text.contains(CONDITION_WORDS),
            *path == claude,
            "{}",
            path.display()
        );
    }
    // The condition opens the block, right under its hash.
    let claude_text = &unset_files[&claude];
    let opening: Vec<&str> = claude_text.lines().take(4).collect();
    assert_eq!(opening[0], BLOCK_START, "{claude_text}");
    assert!(
        opening[1].starts_with("<!-- contextstream-rules-hash: "),
        "{claude_text}"
    );
    assert_eq!(opening[2], "");
    assert!(
        opening[3].starts_with("**Read this first.") && opening[3].contains(CONDITION_WORDS),
        "{claude_text}"
    );

    // `everywhere` is the same thing said aloud.
    set(&home, r#"{"version":1,"active":"everywhere"}"#);
    run(&home, &home, &UPDATE_GLOBAL);
    assert_eq!(files_with_a_block(&home), unset_files);

    // `projects`: only the editor with a dependable start line keeps it.
    set(&home, r#"{"version":1,"active":"projects"}"#);
    let output = run(&home, &home, &UPDATE_GLOBAL);
    let under_projects = files_with_a_block(&home);
    assert_eq!(
        under_projects.keys().collect::<Vec<_>>(),
        vec![&claude],
        "{}",
        printed(&output)
    );
    assert_eq!(under_projects[&claude], unset_files[&claude]);
    let said = printed(&output);
    assert!(
        said.contains("Codex CLI: no global ContextStream rules under `active: projects`"),
        "{said}"
    );
    // A file that held only the block is gone, not left empty.
    assert!(!home.join(&codex).exists());
    // Again: nothing to do, nothing written.
    run(&home, &home, &UPDATE_GLOBAL);
    assert_eq!(files_with_a_block(&home), under_projects);

    // Back to `everywhere`: every file is byte for byte what it was.
    set(&home, r#"{"version":1,"active":"everywhere"}"#);
    run(&home, &home, &UPDATE_GLOBAL);
    assert_eq!(files_with_a_block(&home), unset_files);
    unset(&home);
    run(&home, &home, &UPDATE_GLOBAL);
    assert_eq!(files_with_a_block(&home), unset_files);
}

#[test]
fn the_refresh_after_an_update_follows_the_setting_and_keeps_the_persons_text() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let codex = home.join(".codex/AGENTS.md");
    let own = "# My rules\n\nAlways run the tests.\n";
    std::fs::write(&codex, own).unwrap();
    // Setup's rules for the two editors, then its record of them.
    run(
        &home,
        &home,
        &["update-rules", "--scope=global", "--editors=claude,codex"],
    );
    record_setup_selection(&home, &["claude", "codex"]);
    // `UPDATE_GLOBAL_RULES_ARGS` in main.rs, as `contextstream-mcp update`
    // runs it.
    let refresh = ["update-rules", "--scope=global", "--only-configured"];

    run(&home, &home, &refresh);
    let with_block = read(&codex);
    assert!(with_block.starts_with(own), "{with_block}");
    assert!(with_block.contains(BLOCK_START));
    assert!(!with_block.contains(CONDITION_WORDS));
    let claude = read(&home.join(".claude/CLAUDE.md"));
    assert!(claude.contains(CONDITION_WORDS));

    set(&home, r#"{"version":1,"active":"projects"}"#);
    run(&home, &home, &refresh);
    // Only the block went: the person's file is theirs again, as it was.
    assert_eq!(read(&codex), own);
    assert_eq!(read(&home.join(".claude/CLAUDE.md")), claude);

    // The setting kept the block out, not the person: it returns.
    set(&home, r#"{"version":1,"active":"everywhere"}"#);
    run(&home, &home, &refresh);
    assert_eq!(read(&codex), with_block);
}

#[test]
fn a_block_the_person_took_out_stays_out_when_the_setting_goes_back() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    record_setup_selection(&home, &["codex"]);
    let codex = home.join(".codex/AGENTS.md");
    let own = "# My rules\n";
    // Set up earlier, and the block taken out by hand: this machine keeps
    // Codex's rules in project files.
    std::fs::write(&codex, own).unwrap();
    let refresh = ["update-rules", "--scope=global", "--only-configured"];

    set(&home, r#"{"version":1,"active":"projects"}"#);
    run(&home, &home, &refresh);
    assert_eq!(read(&codex), own);
    set(&home, r#"{"version":1,"active":"everywhere"}"#);
    let output = run(&home, &home, &refresh);
    assert_eq!(read(&codex), own, "{}", printed(&output));
}

fn doctor_check(home: &Path, cwd: &Path, editor: &str, scope: &str, surface: &str) -> Value {
    let args = ["doctor", "--json", "--editors", editor, "--scope", scope];
    // The report's exit code says whether anything failed; only its text is
    // read here.
    let output = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_KEY", "cs_test_rules_follow_setting")
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .stdin(Stdio::null())
        .output()
        .expect("run doctor");
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("doctor --json: {error}\n{}", printed(&output)));
    report["editors"]
        .as_array()
        .and_then(|editors| editors.iter().find(|entry| entry["editor"] == editor))
        .and_then(|entry| entry["checks"].as_array())
        .and_then(|checks| checks.iter().find(|check| check["surface"] == surface))
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn doctor_repair_follows_the_setting_and_does_not_call_the_absent_block_missing() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let codex = home.join(".codex/AGENTS.md");
    let repair = [
        "doctor",
        "--repair",
        "--scope",
        "global",
        "--editors",
        "claude,codex",
    ];

    // Unset: the repair writes Codex's global block, as before.
    run_allowing_findings(&home, &repair);
    let with_block = read(&codex);
    assert!(with_block.contains(BLOCK_START), "{with_block}");
    assert!(!with_block.contains(CONDITION_WORDS));
    assert_eq!(
        doctor_check(&home, &home, "codex", "global", "rules_global")["status"],
        "pass"
    );

    // `projects`: the block that is still there is a finding the repair
    // fixes, and its absence afterwards is not one.
    set(&home, r#"{"version":1,"active":"projects"}"#);
    let before = doctor_check(&home, &home, "codex", "global", "rules_global");
    assert_eq!(before["status"], "warn", "{before:#}");
    run_allowing_findings(&home, &repair);
    assert!(!read(&codex).contains(BLOCK_START));
    let after = doctor_check(&home, &home, "codex", "global", "rules_global");
    assert_eq!(after["status"], "pass", "{after:#}");
    assert!(
        after["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("on purpose"),
        "{after:#}"
    );
    // Claude Code keeps its block, with the condition.
    let claude = read(&home.join(".claude/CLAUDE.md"));
    assert!(claude.contains(CONDITION_WORDS), "{claude}");
    assert_eq!(
        doctor_check(&home, &home, "claude", "global", "rules_global")["status"],
        "pass"
    );
}

/// `doctor --repair` exits non-zero while anything it cannot repair is left
/// (no editor is installed in the temporary home): only its writes matter.
fn run_allowing_findings(home: &Path, args: &[&str]) {
    Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(args)
        .current_dir(home)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_KEY", "cs_test_rules_follow_setting")
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .stdin(Stdio::null())
        .output()
        .expect("run doctor --repair");
}

/// The entries of `dir`, by name.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn on_writes_project_rules_only_for_this_machines_editors_that_have_no_global_block() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    set(&home, r#"{"version":1,"active":"projects"}"#);

    // Only Claude Code is set up here. It keeps its global block, so turning
    // a folder on adds no rules file to the checkout: not its own, and not
    // one for any editor this machine does not use.
    record_setup_selection(&home, &["claude"]);
    let first = base.join("first");
    std::fs::create_dir_all(first.join(".git")).unwrap();
    let output = run(&home, &first, &["on"]);
    let added: Vec<String> = entries(&first)
        .into_iter()
        .filter(|name| name != ".git" && name != ".contextstream")
        .collect();
    assert_eq!(added, Vec::<String>::new(), "{}", printed(&output));
    assert_eq!(files_with_a_block(&first), BTreeMap::new());

    // Codex is set up as well. It has no global block under `projects`, so
    // its rules file is written, and still no other editor's.
    record_setup_selection(&home, &["claude", "codex"]);
    let second = base.join("second");
    std::fs::create_dir_all(second.join(".git")).unwrap();
    let output = run(&home, &second, &["on"]);
    assert!(
        read(&second.join("AGENTS.md")).contains(BLOCK_START),
        "{}",
        printed(&output)
    );
    for other in [
        ".aider.conf.yml",
        ".clinerules",
        ".github",
        ".kilo",
        ".roo",
        ".windsurf",
        "GEMINI.md",
        "CLAUDE.md",
    ] {
        assert!(
            !second.join(other).exists(),
            "{other} was written for an editor that is not set up, or that keeps its global block: {:?}",
            entries(&second)
        );
    }
}

#[test]
fn project_rules_are_written_only_where_contextstream_is_on() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let home = base.join("home");
    let project = base.join("app");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let agents = project.join("AGENTS.md");
    let own = "# Team notes\n";
    std::fs::write(&agents, own).unwrap();
    let update = [
        "update-rules",
        "--scope=project",
        "--editors=codex",
        &format!("--workspace-id={WORKSPACE_ID}"),
        "--workspace-name=Example Team",
    ];

    // `projects`, and the folder is not linked: off, so nothing is written.
    set(&home, r#"{"version":1,"active":"projects"}"#);
    let output = run(&home, &project, &update);
    assert_eq!(read(&agents), own, "{}", printed(&output));
    assert!(
        printed(&output).contains("Project rules: skipped. ContextStream is off in"),
        "{}",
        printed(&output)
    );
    let check = doctor_check(&home, &project, "codex", "project", "rules_project");
    assert_eq!(check["status"], "pass", "{check:#}");

    // Turned on for this machine: the project's own file carries the whole
    // block, since Codex has no global one under `projects`.
    let on = serde_json::json!({
        "version": 1,
        "active": "projects",
        "folders": [{ "path": project.to_str().unwrap(), "state": "on" }]
    });
    set(&home, &on.to_string());
    run(&home, &project, &update);
    let written = read(&agents);
    assert!(written.starts_with(own), "{written}");
    assert!(written.contains("Core ContextStream Workflow"), "{written}");
    assert!(written.contains(&format!("# Workspace ID: {WORKSPACE_ID}")));
    // A project's file never opens with the condition: Codex has no start
    // line to rely on.
    assert!(!written.contains(CONDITION_WORDS));

    // Off again: a refresh leaves the file alone, and doctor says the block
    // is still there.
    let off = serde_json::json!({
        "version": 1,
        "active": "projects",
        "folders": [{ "path": project.to_str().unwrap(), "state": "off" }]
    });
    set(&home, &off.to_string());
    run(&home, &project, &update);
    assert_eq!(read(&agents), written);
    let check = doctor_check(&home, &project, "codex", "project", "rules_project");
    assert_eq!(check["status"], "warn", "{check:#}");
}
