use axum::{http::Uri, Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{sleep, timeout},
};

const SESSION: &str = "example";

struct Home {
    root: tempfile::TempDir,
    url: String,
    requests: Arc<Mutex<Vec<Uri>>>,
}

impl Home {
    async fn new() -> Self {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let app = Router::new().fallback(move |uri: Uri| {
            seen.lock().unwrap().push(uri.clone());
            async move {
                if uri.path().ends_with("/mcp/hook-rules") {
                    Json(json!({"version":1,"classes":[{"id":"t","patterns":["^echo "]}]}))
                } else {
                    Json(json!({"data":{}}))
                }
            }
        });
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        Self {
            root: tempfile::tempdir().unwrap(),
            url,
            requests,
        }
    }

    fn dir(&self) -> PathBuf {
        self.root
            .path()
            .join(".contextstream/journal")
            .join(hex::encode(Sha256::digest(format!("session:{SESSION}"))))
    }

    fn count(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.path().ends_with("/mcp/hook-rules"))
            .count()
    }

    async fn hook(&self, name: &str, switch: &str, key: &str, mut input: Value) {
        input["session_id"] = json!(SESSION);
        input["cwd"] = json!(self.root.path());
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_API_KEY", key)
            .env("CONTEXTSTREAM_SESSION_JOURNAL", "on")
            .env("CONTEXTSTREAM_HOOK_RULES", switch)
            .current_dir(self.root.path())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .await;
        let out = timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn a_prompt_fetches_rules_for_later_commands_in_this_session_only() {
    let home = Home::new().await;
    let prompt = json!({"hook_event_name":"UserPromptSubmit","prompt":"hello"});
    home.hook("user-prompt-submit", "off", "example-key", prompt.clone())
        .await;
    home.hook("hook-rules-fetch", "off", "example-key", json!({}))
        .await;
    assert_eq!(home.count(), 0);
    home.hook("user-prompt-submit", "on", "example-key", prompt.clone())
        .await;
    let rules = home.dir().join("rules.json");
    timeout(Duration::from_secs(5), async {
        while !rules.is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("prompt did not cache rules");
    assert!(!std::fs::read_to_string(&rules)
        .unwrap()
        .contains("example-key"));
    home.hook("user-prompt-submit", "on", "example-key", prompt)
        .await;
    let input = json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
        "tool_input":{"command":"echo hi"},"tool_response":{"stdout":"hi","interrupted":false}});
    for (switch, key) in [
        ("on", "example-key"),
        ("off", "example-key"),
        ("on", "another-key"),
    ] {
        home.hook("git-bash-observed", switch, key, input.clone())
            .await;
    }
    let entries: Vec<Value> = std::fs::read_to_string(home.dir().join("entries.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries[0]["class"], "t");
    assert_eq!(entries[1]["class"], "shell");
    assert_eq!(entries[2]["class"], "shell");
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(state["last_ok"]["t"]["seq"], 1);
    assert_eq!(state["last_ok"]["shell"]["seq"], 3);
    assert_eq!(home.count(), 1);
}
