//! `doctor`'s readiness check and the repair it suggests, with the real binary in an isolated
//! home and no reachable API: the steps in their real order (the repair rewrites the MCP config
//! and the rules, retires what the editor recorded under an older rules bundle, and the report
//! reads the ledger again), then a session that loads a project's rules file an older release
//! wrote, and the fix doctor names for that file.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

const OLDER_RULES: &str = "0123456789abcdef";
const MARKER: &str = "contextstream-rules-hash: ";

fn command(home: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("CONTEXTSTREAM_") {
            command.env_remove(key);
        }
    }
    command
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_API_KEY", "cs_test_doctor_readiness")
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .env("CONTEXTSTREAM_WATCH", "0")
        .current_dir(cwd);
    command
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(home, cwd, args)
        .stdin(Stdio::null())
        .output()
        .expect("run contextstream-mcp")
}

fn shown(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// `doctor --json` for Claude Code in `cwd`.
fn doctor(home: &Path, cwd: &Path, scope: &str) -> Value {
    let args = ["doctor", "--json", "--editors", "claude", "--scope", scope];
    let output = run(home, cwd, &args);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("doctor --json: {error}\n{}", shown(&output)))
}

/// Claude Code's check on `surface` in a doctor report.
fn check(report: &Value, surface: &str) -> Value {
    report["editors"]
        .as_array()
        .and_then(|editors| editors.iter().find(|editor| editor["editor"] == "claude"))
        .and_then(|editor| editor["checks"].as_array())
        .and_then(|checks| checks.iter().find(|check| check["surface"] == surface))
        .cloned()
        .unwrap_or(Value::Null)
}

/// The rules bundle a managed block names.
fn marker(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let at = text.find(MARKER)? + MARKER.len();
    text.get(at..at + 16).map(str::to_string)
}

/// The rules bundle the ledger holds as Claude Code's `loaded` evidence.
fn loaded(home: &Path) -> Option<String> {
    let path = home.join(".contextstream").join("harness-readiness.json");
    let ledger: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    ledger["evidence"]
        .as_array()?
        .iter()
        .find(|evidence| evidence["harness_id"] == "claude" && evidence["stage"] == "loaded")
        .and_then(|evidence| evidence["rules_hash"].as_str())
        .map(str::to_string)
}

/// Claude Code loads `file` in a session: its InstructionsLoaded hook runs.
fn session_loads(home: &Path, file: &Path) {
    let args = [
        "hook",
        "instructions-loaded",
        "--contextstream-managed-hook=v1",
    ];
    let mut child = command(home, home, &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the hook");
    let input = json!({
        "hook_event_name": "InstructionsLoaded",
        "file_path": file,
        "session_id": "doctor-readiness-e2e",
    });
    child
        .stdin
        .take()
        .expect("hook stdin")
        .write_all(input.to_string().as_bytes())
        .expect("write the hook's input");
    child.wait().expect("the hook ends");
}

/// Name Claude Code among the configured clients, as setup does.
fn configure_claude(home: &Path) {
    let path = home.join(".contextstream").join("installation.json");
    let bytes = std::fs::read(&path).expect("installation state");
    let mut state: Value = serde_json::from_slice(&bytes).expect("installation JSON");
    let mut clients: Vec<Value> = state["configured_clients"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !clients.contains(&json!("claude")) {
        clients.push(json!("claude"));
    }
    state["configured_clients"] = Value::Array(clients);
    std::fs::write(&path, serde_json::to_vec_pretty(&state).expect("JSON")).expect("write");
}

#[test]
fn the_suggested_repair_turns_readiness_green_and_an_older_project_file_keeps_it_green() {
    let temp = tempfile::tempdir().expect("isolated home");
    let home = temp.path();

    // Setup's steps for Claude Code: MCP config, global rules, hooks.
    let setup = [
        "doctor",
        "--repair",
        "--scope",
        "global",
        "--editors",
        "claude",
    ];
    let output = run(home, home, &setup);
    let global = home.join(".claude").join("CLAUDE.md");
    let Some(current) = marker(&global) else {
        panic!("no global rules\n{}", shown(&output));
    };
    assert_ne!(current, OLDER_RULES);
    configure_claude(home);

    // A session loads global rules an older release wrote.
    let text = std::fs::read_to_string(&global).expect("global rules");
    std::fs::write(&global, text.replace(&current, OLDER_RULES)).expect("older global rules");
    session_loads(home, &global);
    assert_eq!(loaded(home).as_deref(), Some(OLDER_RULES));
    let report = doctor(home, home, "global");
    let readiness = check(&report, "readiness_local");
    assert_eq!(readiness["status"], "fail", "{readiness}");
    let fix = readiness["fix"].as_str().expect("the check names a fix");
    assert!(
        fix.starts_with("contextstream-mcp doctor --repair"),
        "{fix}"
    );

    // The person runs the fix doctor names, as it is written.
    let fix_args: Vec<&str> = fix.split_whitespace().skip(1).collect();
    let output = run(home, home, &fix_args);
    assert_eq!(marker(&global), Some(current.clone()), "{}", shown(&output));
    assert_eq!(
        loaded(home),
        None,
        "the stale load stays\n{}",
        shown(&output)
    );
    let readiness = check(&doctor(home, home, "global"), "readiness_local");
    assert_ne!(readiness["status"], "fail", "{readiness}");

    // A new session loads the global rules, then a project's CLAUDE.md an older release wrote.
    let project = home.join("work").join("app");
    std::fs::create_dir_all(project.join(".contextstream")).expect("project");
    let older_block = std::fs::read_to_string(&global)
        .expect("global rules")
        .replace(&current, OLDER_RULES);
    std::fs::write(project.join("CLAUDE.md"), older_block).expect("older project rules");
    session_loads(home, &global);
    session_loads(home, &project.join("CLAUDE.md"));
    assert_eq!(loaded(home), Some(current.clone()));
    let readiness = check(&doctor(home, home, "global"), "readiness_local");
    assert_ne!(readiness["status"], "fail", "{readiness}");

    // In that project, doctor names the fix for its rules, and the person runs it there.
    let config = json!({
        "workspace_id": "11111111-1111-4111-8111-111111111111",
        "workspace_name": "Doctor test",
        "project_name": "app",
    });
    let config_path = project.join(".contextstream").join("config.json");
    std::fs::write(config_path, config.to_string()).expect("project config");
    let rules = check(&doctor(home, &project, "project"), "rules_project");
    assert_ne!(rules["status"], "pass", "{rules}");
    let fix = rules["fix"].as_str().expect("the check names a fix");
    assert_eq!(
        fix,
        "contextstream-mcp update-rules --scope project --editors claude"
    );
    let fix_args: Vec<&str> = fix.split_whitespace().skip(1).collect();
    let output = run(home, &project, &fix_args);
    let left = std::fs::read_to_string(project.join("CLAUDE.md")).unwrap_or_default();
    assert!(!left.contains(OLDER_RULES), "{}", shown(&output));
    let rules = check(&doctor(home, &project, "project"), "rules_project");
    assert_eq!(rules["status"], "pass", "{rules}\n{}", shown(&output));
    let readiness = check(&doctor(home, &project, "project"), "readiness_local");
    assert_ne!(readiness["status"], "fail", "{readiness}");
}
