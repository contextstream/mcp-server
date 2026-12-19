//! A stdio client's roots, for the local server's gate (`active_gate`).
//!
//! Started in the home folder or the filesystem root, the local server does
//! not know its session's folder. A client that declares roots says it: the
//! gate takes its one root that names a folder (`LocalActiveGate::note_roots`).
//! The client is asked `roots/list` once it can answer (after
//! `notifications/initialized`, or when it says its roots changed), and before
//! tools are listed or called, so that the first listing of a session in an
//! off folder is already empty. `agy` asks for the tools before its workspace
//! is set: until then it answers with no roots, and then says they changed.
//! The listing waits for that, at most [`ROOTS_WAIT`].
//!
//! Nothing here runs for a server started in a folder that says where its
//! session is, nor for a client that declares no roots.

use crate::active_gate::LocalActiveGate;
use mcp_tools::peer::PeerChannel;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

/// The notification a client sends when its roots changed.
pub(crate) const ROOTS_LIST_CHANGED: &str = "notifications/roots/list_changed";

/// How long a listing waits for a client that answered with no roots to say
/// its roots changed. `agy` says so within a few milliseconds of its first
/// request.
const ROOTS_WAIT: Duration = Duration::from_secs(1);

/// How long the client has to answer `roots/list`.
const ROOTS_ANSWER_WAIT: Duration = Duration::from_secs(2);

/// Whether a client message declares that the client has roots: the
/// capabilities of `initialize`, or those a stateless (2026-07-28) request
/// carries in its `_meta`.
pub(crate) fn declares_roots(method: Option<&str>, params: &Value) -> bool {
    let initialize = (method == Some("initialize"))
        .then(|| params.get("capabilities"))
        .flatten();
    let stateless = params
        .get("_meta")
        .and_then(|meta| meta.get(mcp_types::MCP_META_CLIENT_CAPABILITIES));
    initialize
        .into_iter()
        .chain(stateless)
        .any(|capabilities| capabilities.get("roots").is_some_and(Value::is_object))
}

/// What the stdio loop knows of its client's roots.
pub(crate) struct ClientRoots {
    /// The client declared roots.
    declared: bool,
    /// A listing or call already waited for them once.
    waited: bool,
    /// Said by the reader as soon as the client says its roots changed.
    changed: Arc<Notify>,
}

impl ClientRoots {
    pub(crate) fn new(changed: Arc<Notify>) -> Self {
        Self {
            declared: false,
            waited: false,
            changed,
        }
    }

    /// Note whether a client message declares roots.
    pub(crate) fn note(&mut self, method: Option<&str>, params: &Value) {
        if !self.declared && declares_roots(method, params) {
            self.declared = true;
        }
    }

    /// After a client message: ask for the roots when the client can now
    /// answer (`notifications/initialized`) or says they changed.
    pub(crate) async fn after(&self, method: Option<&str>, peer: &dyn PeerChannel) {
        let ask = match method {
            Some(ROOTS_LIST_CHANGED) => true,
            Some("notifications/initialized") => self.declared,
            _ => false,
        };
        if !ask {
            return;
        }
        if let Some(gate) = crate::active_gate::current().filter(|gate| gate.reads_roots()) {
            ask_roots(peer, &gate).await;
        }
    }

    /// Before tools are listed or called: when the client declared roots and
    /// has not named them yet, ask; when it answers with none, wait at most
    /// [`ROOTS_WAIT`] for it to say they changed, and ask again. Once per
    /// session: a client that never names its roots is not waited for twice.
    pub(crate) async fn settle(&mut self, peer: &dyn PeerChannel) {
        if !self.declared || self.waited {
            return;
        }
        let Some(gate) = crate::active_gate::current()
            .filter(|gate| gate.reads_roots() && !gate.roots_settled())
        else {
            return;
        };
        self.waited = true;
        let deadline = tokio::time::Instant::now() + ROOTS_WAIT;
        loop {
            ask_roots(peer, &gate).await;
            if gate.roots_settled() {
                return;
            }
            if tokio::time::timeout_at(deadline, self.changed.notified())
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// Ask the client for its roots and give its answer to the gate.
async fn ask_roots(peer: &dyn PeerChannel, gate: &LocalActiveGate) {
    let answer = peer
        .request("roots/list", json!({}), ROOTS_ANSWER_WAIT)
        .await;
    gate.note_roots(answer.as_ref().ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active_gate::run_with_gate;
    use async_trait::async_trait;
    use mcp_session::active::{ActiveContext, ActiveEntry, ActiveFile, ActiveState};
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// One answer to `roots/list`, and whether the client then says its
    /// roots changed (as the reader says it, `stdio_peer::read_client`).
    type Step = (Result<Value, String>, bool);

    /// A client that answers `roots/list` from a script, one step per
    /// request and the last one again once the script is used up, and
    /// counts what it was asked.
    struct ScriptedClient {
        script: Mutex<VecDeque<Step>>,
        asked: Mutex<Vec<String>>,
        changed: Arc<Notify>,
    }

    impl ScriptedClient {
        fn new(script: Vec<Step>, changed: Arc<Notify>) -> Self {
            Self {
                script: Mutex::new(script.into()),
                asked: Mutex::new(Vec::new()),
                changed,
            }
        }

        fn asked(&self) -> usize {
            self.asked.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl PeerChannel for ScriptedClient {
        async fn notify(&self, _method: &str, _params: Value) {}

        async fn request(
            &self,
            method: &str,
            _params: Value,
            _timeout: Duration,
        ) -> Result<Value, String> {
            self.asked.lock().unwrap().push(method.to_string());
            let (answer, changes) = {
                let mut script = self.script.lock().unwrap();
                if script.len() > 1 {
                    script.pop_front().unwrap()
                } else {
                    script.front().cloned().unwrap()
                }
            };
            if changes {
                self.changed.notify_one();
            }
            answer
        }
    }

    /// A temporary home under the setting `projects`, with `off` turned off
    /// and `on` turned on by this machine's list.
    struct Machine {
        _base: tempfile::TempDir,
        home: PathBuf,
        on: PathBuf,
        off: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let base = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(base.path()).unwrap();
            let (home, on, off) = (root.join("home"), root.join("app"), root.join("notes"));
            for folder in [&home.join(".contextstream"), &on, &off] {
                std::fs::create_dir_all(folder).unwrap();
            }
            let file = ActiveFile {
                active: Some(mcp_session::active::ActiveSetting::Projects),
                folders: vec![
                    ActiveEntry::path(on.to_string_lossy(), ActiveState::On),
                    ActiveEntry::path(off.to_string_lossy(), ActiveState::Off),
                ],
                ..ActiveFile::default()
            };
            std::fs::write(
                home.join(".contextstream")
                    .join(mcp_session::active::ACTIVE_FILE_NAME),
                serde_json::to_string(&file).unwrap(),
            )
            .unwrap();
            Self {
                _base: base,
                home,
                on,
                off,
            }
        }

        fn gate(&self, start: &Path) -> LocalActiveGate {
            LocalActiveGate::new(
                Some(start.to_path_buf()),
                ActiveContext {
                    env_value: None,
                    home: Some(self.home.clone()),
                },
            )
        }
    }

    fn roots_of(folders: &[&PathBuf]) -> Value {
        let roots: Vec<Value> = folders
            .iter()
            .map(|folder| json!({ "uri": format!("file://{}", folder.display()) }))
            .collect();
        json!({ "roots": roots })
    }

    /// What `agy` declares in each stateless request.
    fn agy_meta() -> Value {
        json!({ "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "antigravity", "version": "1.6.0" },
            "io.modelcontextprotocol/clientCapabilities": {
                "elicitation": { "form": {}, "url": {} },
                "roots": { "listChanged": true }
            }
        }})
    }

    #[test]
    fn roots_are_declared_at_initialize_or_in_a_stateless_request() {
        assert!(declares_roots(Some("server/discover"), &agy_meta()));
        assert!(declares_roots(Some("tools/list"), &agy_meta()));
        assert!(declares_roots(
            Some("initialize"),
            &json!({ "capabilities": { "roots": { "listChanged": true } } })
        ));
        assert!(declares_roots(
            Some("initialize"),
            &json!({ "capabilities": { "roots": {} } })
        ));
        // Codex declares none; a tool's own `capabilities` argument is not
        // the client's.
        assert!(!declares_roots(
            Some("server/discover"),
            &json!({ "_meta": {
                "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} }
            }})
        ));
        assert!(!declares_roots(
            Some("tools/call"),
            &json!({ "capabilities": { "roots": {} } })
        ));
        assert!(!declares_roots(
            Some("initialize"),
            &json!({ "capabilities": { "roots": true } })
        ));
        assert!(!declares_roots(None, &Value::Null));
    }

    /// `agy` started in the home folder with `--add-dir`: no roots at first,
    /// then the home folder and the session's. The listing waits for them.
    #[tokio::test]
    async fn a_listing_waits_for_the_roots_agy_names_a_moment_later() {
        let machine = Machine::new();
        for (folder, on) in [(&machine.off, false), (&machine.on, true)] {
            let changed = Arc::new(Notify::new());
            let client = ScriptedClient::new(
                vec![
                    (Ok(json!({ "roots": [] })), true),
                    (Ok(roots_of(&[&machine.home, folder])), false),
                ],
                changed.clone(),
            );
            let gate = machine.gate(&machine.home);
            let mut roots = ClientRoots::new(changed);
            let (roots, client_ref) = (&mut roots, &client);
            let session_on = run_with_gate(gate, move || async move {
                roots.note(Some("server/discover"), &agy_meta());
                roots.settle(client_ref).await;
                crate::active_gate::current().unwrap().session_is_on()
            })
            .await;
            assert_eq!(session_on, on, "{folder:?}");
            assert_eq!(client.asked(), 2);
        }
    }

    #[tokio::test]
    async fn a_client_that_never_names_roots_is_waited_for_once_and_served_as_before() {
        let machine = Machine::new();
        let changed = Arc::new(Notify::new());
        let client =
            ScriptedClient::new(vec![(Ok(json!({ "roots": [] })), false)], changed.clone());
        let gate = machine.gate(&machine.home);
        let mut roots = ClientRoots::new(changed);
        let (roots, client_ref) = (&mut roots, &client);
        let (on, waited) = run_with_gate(gate, move || async move {
            roots.note(Some("server/discover"), &agy_meta());
            let started = tokio::time::Instant::now();
            roots.settle(client_ref).await;
            // Not again.
            roots.settle(client_ref).await;
            (
                crate::active_gate::current().unwrap().session_is_on(),
                started.elapsed(),
            )
        })
        .await;
        assert!(on);
        assert_eq!(client.asked(), 1);
        assert!(waited >= ROOTS_WAIT, "{waited:?}");
    }

    #[tokio::test]
    async fn nothing_is_asked_where_the_start_folder_decides_or_no_roots_were_declared() {
        let machine = Machine::new();
        let changed = Arc::new(Notify::new());
        let client =
            ScriptedClient::new(vec![(Ok(roots_of(&[&machine.on])), false)], changed.clone());

        // Started in a folder: its roots are not asked for.
        let mut started_in_off = ClientRoots::new(changed.clone());
        let (started_in_off, client_ref) = (&mut started_in_off, &client);
        let on = run_with_gate(machine.gate(&machine.off), move || async move {
            started_in_off.note(Some("server/discover"), &agy_meta());
            started_in_off.settle(client_ref).await;
            started_in_off
                .after(Some(ROOTS_LIST_CHANGED), client_ref)
                .await;
            crate::active_gate::current().unwrap().session_is_on()
        })
        .await;
        assert!(!on);
        assert_eq!(client.asked(), 0);

        // Codex: no roots declared, nothing asked before a listing.
        let mut codex = ClientRoots::new(changed.clone());
        let codex_ref = &mut codex;
        run_with_gate(machine.gate(&machine.home), move || async move {
            codex_ref.note(
                Some("server/discover"),
                &json!({ "_meta": { "io.modelcontextprotocol/clientCapabilities": {} } }),
            );
            codex_ref.settle(client_ref).await;
            codex_ref
                .after(Some("notifications/initialized"), client_ref)
                .await;
        })
        .await;
        assert_eq!(client.asked(), 0);

        // No gate (the hosted gateway, a hook): nothing.
        let mut no_gate = ClientRoots::new(changed);
        no_gate.note(Some("server/discover"), &agy_meta());
        no_gate.settle(&client).await;
        no_gate.after(Some(ROOTS_LIST_CHANGED), &client).await;
        assert_eq!(client.asked(), 0);
    }

    /// An initialize-era client is asked once initialized, and again each
    /// time it says its roots changed.
    #[tokio::test]
    async fn an_initialized_client_is_asked_and_asked_again_when_its_roots_change() {
        let machine = Machine::new();
        let changed = Arc::new(Notify::new());
        let client = ScriptedClient::new(
            vec![
                (Ok(roots_of(&[&machine.off])), false),
                (Ok(roots_of(&[&machine.on])), false),
                (Err("the client went away".to_string()), false),
            ],
            changed.clone(),
        );
        let mut roots = ClientRoots::new(changed);
        let (roots, client_ref) = (&mut roots, &client);
        let states = run_with_gate(machine.gate(&machine.home), move || async move {
            let gate = crate::active_gate::current().unwrap();
            roots.note(
                Some("initialize"),
                &json!({ "capabilities": { "roots": { "listChanged": true } } }),
            );
            roots
                .after(Some("notifications/initialized"), client_ref)
                .await;
            let first = gate.session_is_on();
            // Settled already: the listing asks nothing more.
            roots.settle(client_ref).await;
            roots.after(Some(ROOTS_LIST_CHANGED), client_ref).await;
            let second = gate.session_is_on();
            // A client that cannot answer leaves the folder it named.
            roots.after(Some(ROOTS_LIST_CHANGED), client_ref).await;
            (first, second, gate.session_is_on())
        })
        .await;
        assert_eq!(states, (false, true, true));
        assert_eq!(client.asked(), 3);
    }
}
