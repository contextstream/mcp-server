//! A folder `contextstream-mcp on --yes` linked to a project it created has
//! a project with no path and no repository: neither the hosted gateway nor
//! `contextstream-mcp relay` can read the folder, and an `init` that names
//! only `folder_path` does not find it. Each client whose hook text reaches
//! the model is given the folder's `init` call with the workspace and
//! project its `.contextstream/config.json` names, as Claude Code's and
//! Codex's session start is: Antigravity's session start and pre-invocation
//! reminder, Cursor's session start (whose input names the workspace, not a
//! `cwd`, and whose process need not run in it), and the prompt hook of
//! Cline and Roo Code, which have no session start. A folder linked to no
//! project keeps the text it had. The built program against a temporary home
//! folder and an API address nothing answers at.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const WORKSPACE: &str = "77777777-7777-4777-8777-777777777777";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const CONVERSATION: &str = "550e8400-e29b-41d4-a716-446655440000";

/// A machine set up with ContextStream (a saved key for an API that does
/// not answer), with a folder linked to a project and a plain folder.
struct Machine {
    _base: tempfile::TempDir,
    home: PathBuf,
    linked: PathBuf,
    plain: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let base = tempfile::tempdir().expect("a temporary folder");
        let root = std::fs::canonicalize(base.path()).unwrap();
        let home = root.join("home");
        let state = home.join(".contextstream");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("credentials.json"),
            json!({"api_key": "a-made-up-key", "api_url": "http://127.0.0.1:9"}).to_string(),
        )
        .unwrap();
        let linked = root.join("notes");
        std::fs::create_dir_all(linked.join(".contextstream")).unwrap();
        std::fs::write(
            linked.join(".contextstream").join("config.json"),
            json!({"workspace_id": WORKSPACE, "project_id": PROJECT, "project_name": "notes"})
                .to_string(),
        )
        .unwrap();
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        Self {
            _base: base,
            home,
            linked,
            plain,
        }
    }

    /// What hook `name` prints for `input`, its process run in `process_folder`.
    fn hook(&self, name: &str, process_folder: &Path, input: &Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .current_dir(process_folder)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env("CONTEXTSTREAM_API_KEY", "a-made-up-key")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the hook starts");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().expect("the hook ends");
        assert!(output.status.success(), "{name}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        serde_json::from_str(stdout.trim()).unwrap_or_else(|_| panic!("{name}: {stdout}"))
    }

    /// Antigravity's hooks run in the plugin's folder and name the session's
    /// folder in `workspacePaths`.
    fn plugin(&self) -> PathBuf {
        let plugin = self.home.join(".gemini/config/plugins/contextstream");
        std::fs::create_dir_all(&plugin).unwrap();
        plugin
    }
}

/// The JSON object a text gives as `init`'s arguments, after `opening`.
fn arguments_after(text: &str, opening: &str) -> Value {
    let start = text
        .find(opening)
        .unwrap_or_else(|| panic!("no {opening:?} in {text}"))
        + opening.len();
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<Value>()
        .next()
        .expect("an object")
        .expect("valid JSON")
}

/// The ephemeral message of Antigravity's pre-invocation answer.
fn ephemeral(answer: &Value) -> &str {
    answer["injectSteps"]
        .as_array()
        .and_then(|steps| {
            steps
                .iter()
                .find_map(|step| step["ephemeralMessage"].as_str())
        })
        .unwrap_or_else(|| panic!("no ephemeral message in {answer}"))
}

/// The `init` call a text names, unprefixed.
fn linked_call(folder: &Path) -> String {
    format!(
        "`init(folder_path=\"{}\", workspace_id=\"{WORKSPACE}\", project_id=\"{PROJECT}\", context_hint=\"<the user's message>\")`",
        folder.display()
    )
}

#[test]
fn antigravity_names_a_linked_folders_workspace_and_project() {
    let machine = Machine::new();
    let plugin = machine.plugin();
    let input = |folder: &Path| json!({"conversationId": CONVERSATION, "workspacePaths": [folder], "invocationNum": 0});

    let started = machine.hook("agy-session-start", &plugin, &input(&machine.linked));
    let message = started["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("{started}"));
    assert_eq!(
        arguments_after(message, "First, `init` with "),
        json!({"folder_path": machine.linked, "workspace_id": WORKSPACE, "project_id": PROJECT}),
        "{message}"
    );
    let invoked = machine.hook("agy-pre-invocation", &plugin, &input(&machine.linked));
    let reminder = ephemeral(&invoked);
    assert_eq!(
        arguments_after(reminder, "ToolName=\"init\", Arguments="),
        json!({"folder_path": machine.linked, "workspace_id": WORKSPACE, "project_id": PROJECT}),
        "{reminder}"
    );

    // A folder linked to no project: the path alone, as before.
    let other = "660e8400-e29b-41d4-a716-446655440000";
    let input =
        json!({"conversationId": other, "workspacePaths": [machine.plain], "invocationNum": 0});
    let started = machine.hook("agy-session-start", &plugin, &input);
    let message = started["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("{started}"));
    assert_eq!(
        arguments_after(message, "First, `init` with "),
        json!({"folder_path": machine.plain}),
        "{message}"
    );
    let invoked = machine.hook("agy-pre-invocation", &plugin, &input);
    let reminder = ephemeral(&invoked);
    assert_eq!(
        arguments_after(reminder, "ToolName=\"init\", Arguments="),
        json!({"folder_path": machine.plain}),
        "{reminder}"
    );
}

#[test]
fn cursor_starts_in_the_workspace_it_names() {
    let machine = Machine::new();
    // A hook in `~/.cursor/hooks.json`, its process outside the workspace.
    let cursor_home = machine.home.join(".cursor");
    std::fs::create_dir_all(&cursor_home).unwrap();
    let start = |folder: &Path| {
        json!({"hook_event_name": "sessionStart", "session_id": "cursor-1",
            "conversation_id": "cursor-1", "workspace_roots": [folder]})
    };

    let answer = machine.hook("session-start", &cursor_home, &start(&machine.linked));
    let text = answer["additional_context"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"));
    assert!(text.contains(&linked_call(&machine.linked)), "{text}");
    assert!(!text.contains("mcp__contextstream__init"), "{text}");

    let answer = machine.hook("session-start", &cursor_home, &start(&machine.plain));
    let text = answer["additional_context"].as_str().unwrap();
    assert!(
        !text.contains(PROJECT) && !text.contains(WORKSPACE),
        "{text}"
    );
    assert!(
        !text.contains("This folder is linked to a project"),
        "{text}"
    );
}

#[test]
fn cline_and_roo_prompts_name_a_linked_folders_init_call() {
    let machine = Machine::new();
    let prompt = |folder: &Path| {
        json!({"hookName": "UserPromptSubmit", "sessionId": "cline-1",
            "workspaceRoots": [folder], "prompt": "Explain this module."})
    };

    let answer = machine.hook(
        "user-prompt-submit",
        &machine.home,
        &prompt(&machine.linked),
    );
    assert_eq!(answer["cancel"], false, "{answer}");
    let text = answer["contextModification"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"));
    assert!(
        text.contains(&format!(
            "This folder is linked to a project. Start with exactly this call: {}.",
            linked_call(&machine.linked)
        )),
        "{text}"
    );

    let answer = machine.hook("user-prompt-submit", &machine.home, &prompt(&machine.plain));
    let text = answer["contextModification"].as_str().unwrap();
    assert!(
        !text.contains(PROJECT) && !text.contains(WORKSPACE),
        "{text}"
    );
    assert!(
        !text.contains("This folder is linked to a project"),
        "{text}"
    );
}
