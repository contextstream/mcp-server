//! The hook ahead of a ContextStream search sends what changed in the
//! session's folder, so that the search finds it: an edit of the agent, and
//! what changed on disk without it. Where nothing changed it sends nothing.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const FINGERPRINT: &str = "git-common-dir-v1:22222222-2222-4222-8222-222222222222";

/// An API that takes every upload at once, and remembers what it held.
#[derive(Clone)]
struct Api {
    url: String,
    uploads: Arc<Mutex<Vec<Value>>>,
}

impl Api {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let api = Self {
            url: format!("http://{}", listener.local_addr().expect("address")),
            uploads: Arc::default(),
        };
        let server = api.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let api = server.clone();
                std::thread::spawn(move || api.answer(stream));
            }
        });
        api
    }

    fn answer(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream);
        let mut call = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if call.is_empty() {
                call = line;
                continue;
            }
            if line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let answer = if call.contains("/files/ingest") {
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            let files = body["files"].as_array().map_or(0, Vec::len);
            self.uploads.lock().expect("uploads").push(body);
            json!({"files_indexed": files, "committed": true, "errors": 0})
        } else {
            json!({"success": true, "data": {
                "id": PROJECT, "name": "shop", "workspace_id": WORKSPACE,
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            }})
        }
        .to_string();
        let _ = write!(
            reader.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        );
    }

    /// What the uploads held since the last look.
    fn uploaded(&self) -> Vec<String> {
        std::mem::take(&mut *self.uploads.lock().expect("uploads"))
            .iter()
            .flat_map(|upload| upload["files"].as_array().cloned().unwrap_or_default())
            .map(|file| file["content"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

/// A home with one folder, bound to its project as setup binds it.
struct Machine {
    _root: tempfile::TempDir,
    home: PathBuf,
    shop: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        let home = std::fs::canonicalize(root.path()).expect("home");
        let shop = home.join("shop");
        std::fs::create_dir_all(shop.join(".contextstream")).expect("folder");
        std::fs::create_dir_all(home.join(".contextstream")).expect("state");
        std::fs::write(
            shop.join(".contextstream/folder-id"),
            format!("{FINGERPRINT}\n"),
        )
        .expect("marker");
        std::fs::write(
            shop.join(".contextstream/config.json"),
            json!({
                "workspace_id": WORKSPACE, "project_id": PROJECT, "checkout_root": shop,
                "checkout_identity_kind": "folder", "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        )
        .expect("config");
        Self {
            _root: root,
            home,
            shop,
        }
    }

    fn hook(&self, api: &Api, name: &str, event: &str, tool: &str, input: Value) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", &api.url)
            .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
            .current_dir(&self.shop)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("hook");
        let input = json!({
            "session_id": "a-session", "cwd": self.shop, "hook_event_name": event,
            "tool_name": tool, "tool_input": input, "tool_response": {"success": true},
        });
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(input.to_string().as_bytes())
            .expect("input");
        drop(stdin);
        assert!(child.wait().expect("hook").success(), "{name}");
    }

    fn before_a_search(&self, api: &Api) {
        self.hook(
            api,
            "pre-tool-use",
            "PreToolUse",
            "mcp__contextstream__search",
            json!({"query": "where is the total"}),
        );
    }

    fn after_an_edit(&self, api: &Api, file: &Path) {
        self.hook(
            api,
            "post-tool-use",
            "PostToolUse",
            "Edit",
            json!({"file_path": file, "old_string": "one", "new_string": "two"}),
        );
    }
}

#[test]
fn a_search_sends_what_changed_in_the_folder_and_nothing_else() {
    let machine = Machine::new();
    let api = Api::start();
    let cart = machine.shop.join("cart.rs");

    // Nothing was edited here yet.
    machine.before_a_search(&api);
    assert_eq!(api.uploaded(), Vec::<String>::new());

    // The edit's own upload, or the one ahead of the search: it is there.
    std::fs::write(&cart, "pub fn two() {}\n").expect("edit");
    machine.after_an_edit(&api, &cart);
    machine.before_a_search(&api);
    let sent = api.uploaded();
    assert!(sent.contains(&"pub fn two() {}\n".to_string()), "{sent:?}");

    for _ in 0..2 {
        machine.before_a_search(&api);
        assert_eq!(api.uploaded(), Vec::<String>::new());
    }

    // Changed in a terminal: no hook told of it.
    std::fs::write(&cart, "pub fn three() {}\n").expect("change");
    machine.before_a_search(&api);
    assert_eq!(api.uploaded(), ["pub fn three() {}\n"]);
    machine.before_a_search(&api);
    assert_eq!(api.uploaded(), Vec::<String>::new());
}
