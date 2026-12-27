//! An update that takes over in the middle of a session.
//!
//! A local server installs a new release of itself in the background and then
//! goes on as that release in its own process (`exec`): the pipes to the
//! client stay open, and the session has the new release without a restart.
//! What the old program held in memory ends with it, and the client knows
//! nothing of all this. So:
//!
//! - It happens between two messages of the client: with nothing in hand that
//!   was read and not answered. What the client sends meanwhile waits in the
//!   pipe (`transport::stdio_feed`). Work that a call left running, an upload
//!   above all, is waited for as well, though not without limit.
//! - The new program gets a [`Note`] of what the client says only once and
//!   what the session has come to: the handshake, the workspace and project,
//!   a person's choice not to save the conversation, the runs it reported.
//!   The handshake is gone through again, without an answer to the client.
//!
//! The program that is replaced does all of this, so a release changes how
//! the update after it is taken over, not its own.

use crate::transport::stdio_peer::ClientLine;
use mcp_client::ContextStreamClient;
use mcp_session::{Conversation, SessionManager, SessionState};
use mcp_tools::domains::progress::KeptRuns;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where the new program finds the note. It takes it out of its environment
/// before it does anything else.
const NOTE_ENV: &str = "CONTEXTSTREAM_HANDOVER";

/// The longest note that is written: Linux passes at most 128 KiB in one
/// variable.
#[cfg(unix)]
const NOTE_LIMIT: usize = 96 * 1024;

/// A note this old is not for the program that finds it: that one starts as
/// soon as it is written.
const NOTE_FRESH_SECS: u64 = 10 * 60;

/// What the client said of itself, once, at the start of its session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Handshake {
    /// The parameters of its `initialize`; none from a client that sends its
    /// context with every request.
    initialize: Option<Value>,
    /// Whether `notifications/initialized` followed.
    initialized: bool,
}

impl Handshake {
    pub(crate) fn note(&mut self, method: Option<&str>, params: &Value) {
        match method {
            Some("initialize") => {
                *self = Self {
                    initialize: Some(params.clone()),
                    initialized: false,
                }
            }
            Some("notifications/initialized") => self.initialized = true,
            _ => {}
        }
    }

    /// The handshake as the client sent it, to go through without an answer.
    pub(crate) fn lines(&self) -> Vec<ClientLine> {
        let Some(params) = &self.initialize else {
            return Vec::new();
        };
        let mut messages =
            vec![json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params})];
        if self.initialized {
            messages.push(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        }
        messages
            .into_iter()
            .map(|message| ClientLine {
                text: message.to_string(),
                silent: true,
                held: None,
            })
            .collect()
    }
}

/// What the new program is told. It may be a later release than the one that
/// wrote it: a field keeps its name and its meaning, and one that is missing
/// or not understood counts as nothing said.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Note {
    /// The process it was written in, which goes on under the same number: a
    /// note found in any other process is not for it.
    process: u32,
    /// When it was written, in seconds since 1970.
    written_at: u64,
    #[serde(deserialize_with = "or_nothing")]
    pub(crate) handshake: Handshake,
    /// The number the next request to the client gets.
    #[serde(deserialize_with = "or_nothing")]
    pub(crate) next_request: u64,
    /// The session, and a digest of the credential it belongs to.
    #[serde(deserialize_with = "or_nothing")]
    session: Option<SessionState>,
    /// The session that the calls of a client belong to which keeps no state
    /// between them.
    #[serde(deserialize_with = "or_nothing")]
    conversation: Option<Conversation>,
    #[serde(deserialize_with = "or_nothing")]
    credential: Option<String>,
    /// The session is in a folder where ContextStream is off.
    #[serde(deserialize_with = "or_nothing")]
    refused: bool,
    #[serde(deserialize_with = "or_nothing")]
    runs: KeptRuns,
}

/// A value that is not understood is as good as none.
fn or_nothing<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Which credential requests are sent with: a digest, never the credential.
async fn credential_digest(client: &ContextStreamClient) -> Option<String> {
    client.credential_fingerprint().await.map(hex::encode)
}

impl Note {
    /// All but what the client says, which [`exchange`] adds.
    #[cfg(unix)]
    async fn of_session(client: &ContextStreamClient, session: &SessionManager) -> Self {
        let state = session.state().await;
        Self {
            process: std::process::id(),
            written_at: now(),
            session: state.initialized.then_some(state),
            conversation: session.kept_conversation(),
            credential: credential_digest(client).await,
            refused: crate::active_gate::current().is_some_and(|gate| gate.session_was_refused()),
            runs: mcp_tools::domains::progress::kept_runs(),
            ..Self::default()
        }
    }

    /// The note as it is passed on. One that is too long says less: the
    /// related projects are found again by the next `init`, and the rest is
    /// what the new program can go without.
    #[cfg(unix)]
    fn text(mut self) -> Option<String> {
        let fits = |note: &Self| {
            serde_json::to_string(note)
                .ok()
                .filter(|text| text.len() <= NOTE_LIMIT)
        };
        if let Some(text) = fits(&self) {
            return Some(text);
        }
        if let Some(session) = &mut self.session {
            session.project_relations.clear();
        }
        if let Some(text) = fits(&self) {
            return Some(text);
        }
        self.runs = KeptRuns::default();
        if let Some(text) = fits(&self) {
            return Some(text);
        }
        self.handshake = Handshake::default();
        fits(&self)
    }

    fn is_for_this_process(&self) -> bool {
        self.process == std::process::id()
            && now().saturating_sub(self.written_at) <= NOTE_FRESH_SECS
    }

    /// Go on with the session of the program before this one. Called before
    /// the client's next message is read.
    pub(crate) async fn resume(self, client: &ContextStreamClient, session: &SessionManager) {
        mcp_tools::domains::session::note_update_applied();
        if self.refused {
            if let Some(gate) = crate::active_gate::current() {
                gate.note_session_refused();
            }
        }
        // A session belongs to the login it began with, and the new program
        // has that one, also when somebody signed in as another account
        // since: it is in the environment that is passed on. Should it ever
        // have another, the session and its runs are not theirs.
        if self.credential != credential_digest(client).await {
            return;
        }
        mcp_tools::domains::progress::resume_runs(self.runs);
        if let Some(conversation) = self.conversation {
            session.resume_conversation(conversation);
        }
        if let Some(state) = self.session {
            session.resume(state).await;
        }
    }
}

static RECEIVED: Mutex<Option<Note>> = Mutex::new(None);

fn received() -> MutexGuard<'static, Option<Note>> {
    RECEIVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes a note for this process out of its environment, so that no program
/// started from here finds it. `main` calls this before there is any other
/// thread.
pub fn receive() {
    let Some(text) = std::env::var_os(NOTE_ENV) else {
        return;
    };
    // SAFETY: `main` calls this before any other thread exists.
    unsafe { std::env::remove_var(NOTE_ENV) };
    *received() = text
        .to_str()
        .and_then(|text| serde_json::from_str::<Note>(text).ok())
        .filter(Note::is_for_this_process);
}

/// The note this process was started with, once.
pub(crate) fn take() -> Option<Note> {
    received().take()
}

#[cfg(unix)]
pub(crate) use exchange::Exchange;

#[cfg(unix)]
mod exchange {
    use super::{Handshake, Note, NOTE_ENV};
    use crate::transport::stdio_feed::InHand;
    use crate::transport::stdio_peer::{LineWriter, StdioPeer};
    use mcp_client::ContextStreamClient;
    use mcp_session::SessionManager;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};
    use tokio::io::Stdout;

    /// How often it is looked whether the moment has come.
    const LOOK_AGAIN: Duration = Duration::from_millis(25);

    /// How long small work that the last call left running (a check-in, a
    /// mark) is waited for.
    const SMALL_WORK_WAIT: Duration = Duration::from_secs(3);

    /// How long an installed update waits for uploads to end, for a client to
    /// fetch the result of a call it gave up on, and for the user to sign in
    /// in the browser.
    const LONG_WORK_WAIT: Duration = Duration::from_secs(10 * 60);

    /// What it takes to put the new program in the place of this one.
    pub(crate) struct Exchange {
        pub(crate) in_hand: Arc<InHand>,
        pub(crate) handshake: Arc<Mutex<Handshake>>,
        pub(crate) writer: Arc<LineWriter<Stdout>>,
        pub(crate) peer: Arc<StdioPeer<Stdout>>,
    }

    impl Exchange {
        /// Waits for the moment in which the update that was `installed` can
        /// take over, and starts it. Returns only when it could not be
        /// started; this program then goes on. A call that arrives meanwhile
        /// comes first: its caller drops this.
        pub(crate) async fn run(
            &self,
            client: &ContextStreamClient,
            session: &SessionManager,
            installed: Instant,
        ) {
            let answered = Instant::now();
            loop {
                if !work_is_left(answered.elapsed(), installed.elapsed()) {
                    let mut note = Note::of_session(client, session).await;
                    let writing = self.writer.hold().await;
                    let tried = self.in_hand.while_empty(|| {
                        note.handshake = self
                            .handshake
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        note.next_request = self.peer.next_id();
                        if mcp_tools::domains::should_exec_after_update() {
                            crate::server::exec_updated_binary(NOTE_ENV, note.text());
                        }
                    });
                    drop(writing);
                    if tried.is_some() {
                        return;
                    }
                }
                tokio::time::sleep(LOOK_AGAIN).await;
            }
        }
    }

    /// Whether something of this program is worth waiting for, so long after
    /// the last answer and after the update was installed.
    fn work_is_left(since_answer: Duration, since_installed: Duration) -> bool {
        (since_answer < SMALL_WORK_WAIT && mcp_client::background_tasks_running())
            || (since_installed < LONG_WORK_WAIT
                && (mcp_client::any_project_ingest_running_here()
                    || mcp_tools::domains::hosted_tools::keeps_given_up_results()
                    || crate::account_tool::sign_in_is_under_way()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn work_that_a_call_left_running_is_waited_for_but_not_for_ever() {
            let (end, ended) = tokio::sync::oneshot::channel::<()>();
            let work = mcp_client::spawn_with_task_context(ended);
            assert!(work_is_left(Duration::ZERO, Duration::ZERO));
            // Nothing else counts so late, whatever other tests do meanwhile.
            assert!(!work_is_left(SMALL_WORK_WAIT, LONG_WORK_WAIT));
            drop(end);
            let _ = work.await;

            let upload = mcp_client::client::hold_project_ingest_for_test(uuid::Uuid::new_v4())
                .expect("a lease");
            assert!(work_is_left(SMALL_WORK_WAIT, Duration::ZERO));
            assert!(work_is_left(SMALL_WORK_WAIT, LONG_WORK_WAIT / 2));
            assert!(!work_is_left(SMALL_WORK_WAIT, LONG_WORK_WAIT));
            drop(upload);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::active_gate::{current, run_with_gate, LocalActiveGate};
    use mcp_session::active::ActiveContext;
    use mcp_session::{ProjectRelationKind, RelatedProjectInfo};
    use mcp_types::Config;
    use uuid::Uuid;

    fn signed_in_with(key: &str) -> (ContextStreamClient, SessionManager) {
        let config = Config {
            api_key: Some(key.to_string()),
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = SessionManager::new(client.clone(), config);
        (client, session)
    }

    /// A session under way in a workspace and a project, the ids of both.
    async fn begin(session: &SessionManager) -> (Uuid, Uuid) {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        session
            .initialize(Some(workspace), Some(project), Some("/repo".into()), None)
            .await;
        session.say_save_choice(None, false).await;
        (workspace, project)
    }

    fn handshake() -> Handshake {
        let mut handshake = Handshake::default();
        handshake.note(Some("initialize"), &json!({"clientInfo": {"name": "ada"}}));
        handshake.note(Some("notifications/initialized"), &Value::Null);
        handshake
    }

    fn passed_on(note: Note) -> Note {
        serde_json::from_str(&note.text().expect("a note")).expect("the same note")
    }

    #[tokio::test]
    async fn the_new_program_goes_on_with_the_session() {
        let (client, session) = signed_in_with("not-a-real-key");
        let (workspace, project) = begin(&session).await;
        let mut note = Note::of_session(&client, &session).await;
        note.handshake = handshake();
        note.next_request = 7;
        assert_eq!(note.conversation, None);
        session.note_conversation(Some("cs-1")).await;
        note.conversation = session.kept_conversation();
        let text = serde_json::to_string(&note).expect("text");
        assert!(!text.contains("not-a-real-key"), "{text}");

        let note = passed_on(note);
        assert!(note.is_for_this_process());
        assert_eq!(note.handshake, handshake());
        assert_eq!(note.next_request, 7);
        let (new_client, new_session) = signed_in_with("not-a-real-key");
        note.resume(&new_client, &new_session).await;

        let (before, after) = (session.state().await, new_session.state().await);
        assert_eq!(
            serde_json::to_value(before).expect("state"),
            serde_json::to_value(&after).expect("state")
        );
        assert!(after.initialized);
        assert_eq!(new_session.conversation().as_deref(), Some("cs-1"));
        assert_eq!(new_session.save_choice(None).await.save(), Some(false));
        let config = new_client.config().await;
        assert_eq!(config.default_workspace_id, Some(workspace));
        assert_eq!(config.default_project_id, Some(project));
    }

    #[tokio::test]
    async fn a_session_is_not_gone_on_with_under_another_login() {
        let (client, session) = signed_in_with("not-a-real-key");
        begin(&session).await;
        session.note_conversation(Some("cs-1")).await;
        let note = passed_on(Note::of_session(&client, &session).await);

        let (new_client, new_session) = signed_in_with("not-a-real-key-either");
        note.resume(&new_client, &new_session).await;
        let after = new_session.state().await;
        assert!(!after.initialized);
        assert_eq!((after.workspace_id, after.project_id), (None, None));
        assert_eq!(new_session.conversation(), None);
    }

    /// What its refused `init` showed, the new program cannot know.
    #[tokio::test]
    async fn a_session_in_an_off_folder_stays_there() {
        let gate = || LocalActiveGate::new(None, ActiveContext::default());
        let (client, session) = signed_in_with("not-a-real-key");
        for refused in [false, true] {
            let note = run_with_gate(gate(), || async {
                if refused {
                    current().expect("gate").note_session_refused();
                }
                passed_on(Note::of_session(&client, &session).await)
            })
            .await;
            let after = run_with_gate(gate(), || async {
                note.resume(&client, &session).await;
                current().expect("gate").session_was_refused()
            })
            .await;
            assert_eq!(after, refused);
        }
    }

    #[test]
    fn a_note_is_only_for_the_process_it_was_written_in_and_not_for_long() {
        let note = |process: u32, written_at: u64| Note {
            process,
            written_at,
            ..Note::default()
        };
        let this = std::process::id();
        assert!(note(this, now()).is_for_this_process());
        assert!(!note(this + 1, now()).is_for_this_process());
        assert!(!note(this, now() - NOTE_FRESH_SECS - 1).is_for_this_process());
    }

    #[test]
    fn what_is_not_understood_counts_as_nothing_said() {
        let note: Note = serde_json::from_value(json!({
            "process": std::process::id(),
            "written_at": now(),
            "handshake": 7,
            "next_request": "many",
            "session": {"initialized": true, "active_execution_mode": "a mode of its own"},
            "refused": true,
            "something_later": {"it": "says"},
        }))
        .expect("a note");
        assert!(note.is_for_this_process());
        assert_eq!(note.handshake, Handshake::default());
        assert_eq!(note.next_request, 0);
        assert!(note.session.is_none());
        assert!(note.refused);

        // What only one of the two programs knows is no reason to forget the rest.
        let note: Note = serde_json::from_value(json!({
            "session": {"initialized": true, "folder_path": "/repo", "something_later": 1},
        }))
        .expect("a note");
        let session = note.session.expect("a session");
        assert!(session.initialized);
        assert_eq!(session.folder_path.as_deref(), Some("/repo"));
    }

    #[tokio::test]
    async fn a_note_that_is_too_long_says_less() {
        let (client, session) = signed_in_with("not-a-real-key");
        begin(&session).await;
        let related = (0..1000).map(|number| {
            let name = format!("a-project-of-the-workspace-{number}");
            let project = RelatedProjectInfo {
                project_id: Uuid::new_v4().to_string(),
                name: name.clone(),
                path: format!("/work/{name}"),
                relation: ProjectRelationKind::Sibling,
            };
            (name, project)
        });
        session.set_project_relations(related.collect()).await;
        let mut note = Note::of_session(&client, &session).await;
        note.handshake = handshake();
        let whole = serde_json::to_string(&note).expect("text").len();
        assert!(whole > NOTE_LIMIT, "{whole}");
        let shorter = passed_on(note);
        assert_eq!(shorter.handshake, handshake());
        let state = shorter.session.expect("a session");
        assert!(state.initialized && state.project_relations.is_empty());

        let mut note = Note::of_session(&client, &session).await;
        note.handshake
            .note(Some("initialize"), &json!({"more": "x".repeat(NOTE_LIMIT)}));
        let shorter = passed_on(note);
        assert_eq!(shorter.handshake, Handshake::default());
        assert!(shorter.session.expect("a session").initialized);
    }

    #[test]
    fn the_handshake_is_gone_through_as_the_client_sent_it_and_not_answered() {
        assert!(Handshake::default().lines().is_empty());
        let mut handshake = Handshake::default();
        // A client that sends its context with every request says no `initialize`.
        handshake.note(Some("notifications/initialized"), &Value::Null);
        assert!(handshake.lines().is_empty());

        let params = json!({"clientInfo": {"name": "ada"}, "capabilities": {"roots": {}}});
        handshake.note(Some("initialize"), &params);
        assert_eq!(handshake.lines().len(), 1);
        handshake.note(Some("notifications/initialized"), &Value::Null);
        let lines = handshake.lines();
        assert!(lines.iter().all(|line| line.silent && line.held.is_none()));
        let messages: Vec<Value> = lines
            .iter()
            .map(|line| serde_json::from_str(&line.text).expect("a message"))
            .collect();
        assert_eq!(messages[0]["method"], "initialize");
        assert_eq!(messages[0]["params"], params);
        assert_eq!(messages[1]["method"], "notifications/initialized");
        assert_eq!(messages.len(), 2);
    }
}
