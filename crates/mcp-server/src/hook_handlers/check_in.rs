//! What the hooks of a session tell the API of its agent: that it works, waits
//! for its person, rests or is gone.

use std::time::Duration;

use serde_json::{json, Value};

use super::common::{host_session_key, ApiConfig};
use super::{durable_capture, mid_run_notices as notices};

/// Most of these hooks answer their client right after.
const TIMEOUT: Duration = Duration::from_millis(800);

/// Checks the session of `input` in with what `says`: its `status`, what it
/// waits for (`waiting`; without it, for nothing any more), and the
/// `session_id` it has where `input` names none. Whether the API took it.
pub(super) async fn check_in(config: &ApiConfig, input: &Value, cwd: &str, says: Value) -> bool {
    if !notices::mid_run_notices_enabled() {
        return false;
    }
    let Some(says) = body(config, input, cwd, says) else {
        return false;
    };
    let answer = super::api_http_client()
        .post(format!("{}/api/v1/coordination/check-in", config.api_url))
        .header("X-API-Key", &config.api_key)
        .json(&says)
        .timeout(TIMEOUT)
        .send()
        .await;
    answer.is_ok_and(|answer| mcp_client::http::taken(&answer))
}

/// What the hook `says`, and of whom. It names the client and the branch each
/// time: the API may not have had the call that brings a prompt, and the
/// session's card would have neither.
fn body(config: &ApiConfig, input: &Value, cwd: &str, mut says: Value) -> Option<Value> {
    let host = host_session_key(input);
    let session = host
        .as_deref()
        .and_then(durable_capture::session_api_session_id)
        .or_else(|| host.clone());
    for (name, value) in [
        ("session_id", session),
        ("host_session_id", host),
        ("workspace_id", config.workspace_id.clone()),
        ("project_id", config.project_id.clone()),
        (
            "device_id",
            mcp_client::ContextStreamClient::local_machine_id(),
        ),
        ("device_name", mcp_client::agent_handle::local_device_name()),
        ("title", notices::derive_agent_title(input, cwd)),
        ("harness", Some(client(input).to_string())),
        ("git_branch", super::git_common::branch_to_send(cwd)),
    ] {
        if let Some(value) = value {
            says[name] = json!(value);
        }
    }
    says["transport"] = json!("hook");
    says.get("session_id").is_some().then_some(says)
}

fn client(input: &Value) -> &'static str {
    super::client_name(input).unwrap_or(if super::input_is_cursor(input) {
        "cursor"
    } else {
        "claude-code"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_in_names_the_client_and_the_branch_of_the_folder() {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::create_dir(folder.path().join(".git")).expect("a .git");
        std::fs::write(
            folder.path().join(".git/HEAD"),
            "ref: refs/heads/feat/labels\n",
        )
        .expect("a HEAD");
        let cwd = folder.path().to_string_lossy();
        let config = ApiConfig {
            api_key: "key".into(),
            api_url: "http://127.0.0.1:9".into(),
            workspace_id: Some("shop".into()),
            project_id: None,
        };
        let says = |input: Value| body(&config, &input, &cwd, json!({"status": "idle"}));

        let claude = says(json!({"session_id": "one", "hook_event_name": "Stop"}));
        let claude = claude.expect("a session");
        assert_eq!(claude["harness"], "claude-code");
        assert_eq!(claude["git_branch"], "feat/labels");
        assert_eq!(claude["status"], "idle");
        assert_eq!(claude["workspace_id"], "shop");
        assert!(claude.get("project_id").is_none());

        let codex = json!({"session_id": "two", "turn_id": "t", "model": "gpt-6.3-astra"});
        assert_eq!(says(codex).expect("a session")["harness"], "codex");
        assert_eq!(says(json!({})), None, "nobody can say whose it is");
    }
}
