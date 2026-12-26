//! What the journal's two requests, the upload and the hosted call at stop,
//! say of the conversation they are from: its ids, and that it is not saved.
//! They say it only where the workspace's hook rules say that the server takes
//! it (`saving`). There no upload holds an entry of a conversation that is not
//! saved. The call at stop still holds its turn's: its answer goes by them.
//!
//! The hooks run as an editor runs them: the built binary and a temporary home
//! folder, against an API on this machine that keeps every request as it came.

use axum::{
    body::Bytes,
    http::{StatusCode, Uri},
    Json, Router,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{sleep, timeout},
};

/// ContextStream's id of the conversation. The editor's is `example`.
const CONVERSATION: &str = "11111111-1111-4111-8111-111111111111";
const PARENT: &str = "22222222-2222-4222-8222-222222222222";
const WORKSPACE: &str = "33333333-3333-4333-8333-333333333333";
const PROJECT: &str = "44444444-4444-4444-8444-444444444444";

/// The bytes of both requests to a server that takes nothing more.
const STOP: &str = r#"{"session_key":"example","turn":0,"message":"Ready.","stop_hook_active":false,"tree":null,"repo_key":null,"entries":[{"event_id":"a8f9436d-9119-81aa-b7b7-86dcd4c4424f","seq":1,"turn":0,"epoch":0,"write_seq":0,"kind":"edit","class":null,"ok":null,"exit_code":null,"duration_ms":null,"command_sha256":null,"at":"1970-01-01T00:00:01+00:00"}]}"#;
const UPLOAD: &str = r#"{"entries":[{"at":"1970-01-01T00:00:01+00:00","class":null,"command_sha256":null,"duration_ms":null,"epoch":0,"event_id":"a8f9436d-9119-81aa-b7b7-86dcd4c4424f","exit_code":null,"kind":"edit","ok":null,"seq":1,"turn":0,"write_seq":0}],"repo_key":null,"session_key":"example"}"#;

/// A home folder, a linked project with one session in it, and an API on this
/// machine.
struct Home {
    root: tempfile::TempDir,
    project: PathBuf,
    url: String,
    /// The path of each request, and the bytes of its body.
    seen: Arc<Mutex<Vec<(String, String)>>>,
    /// How many uploads the API refuses first.
    refusals: Arc<AtomicUsize>,
}

impl Home {
    /// The session has fetched its hook rules. They name both endpoints and,
    /// unless it is null, say in `takes` what a body may hold beside.
    async fn new(takes: Value) -> Self {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let mut rules = json!({"version":1,"calls":{
            "stop":{"url":format!("{url}/stop"),"budget_ms":2000},
            "upload":{"url":format!("{url}/upload")}}});
        if !takes.is_null() {
            rules["takes"] = takes;
        }
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let refusals = Arc::new(AtomicUsize::new(0));
        let (log, refuse) = (seen.clone(), refusals.clone());
        let app = Router::new().fallback(move |uri: Uri, body: Bytes| {
            let body = String::from_utf8(body.to_vec()).unwrap();
            log.lock().unwrap().push((uri.path().to_owned(), body));
            let fewer = |n: usize| n.checked_sub(1);
            let refused = uri.path() == "/upload"
                && refuse
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, fewer)
                    .is_ok();
            let rules = rules.clone();
            async move {
                if refused {
                    Err(StatusCode::SERVICE_UNAVAILABLE)
                } else if uri.path().ends_with("/mcp/hook-rules") {
                    Ok(Json(rules))
                } else {
                    Ok(Json(
                        json!({"success":true,"data":{"id":PROJECT,"items":[]}}),
                    ))
                }
            }
        });
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("shop");
        std::fs::create_dir_all(project.join(".contextstream")).unwrap();
        let ids = json!({"workspace_id":WORKSPACE,"project_id":PROJECT});
        std::fs::write(project.join(".contextstream/config.json"), ids.to_string()).unwrap();
        let home = Self {
            root,
            project,
            url,
            seen,
            refusals,
        };
        home.hook("hook-rules-fetch", json!({})).await;
        home
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root
            .path()
            .join(".contextstream/journal")
            .join(hex::encode(Sha256::digest("session:example")))
            .join(name)
    }

    fn read(&self, name: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.file(name)).unwrap()).unwrap()
    }

    /// Run one hook of the session.
    async fn hook(&self, name: &str, input: Value) {
        self.hook_with(name, input, &[]).await;
    }

    /// Run one hook of the session in an editor whose environment holds
    /// `settings` as well.
    async fn hook_with(&self, name: &str, mut input: Value, settings: &[(&str, &str)]) {
        input["session_id"] = json!("example");
        input["cwd"] = json!(self.project);
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_API_KEY", "example-key")
            .env("CONTEXTSTREAM_SESSION_JOURNAL", "on")
            .env("CONTEXTSTREAM_HOOK_RULES", "on")
            .env("CONTEXTSTREAM_MID_RUN_NOTICES", "0")
            .envs(settings.iter().copied())
            .current_dir(&self.project)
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

    /// The session called ContextStream's `tool`.
    async fn called(&self, tool: &str, input: Value, answer: Value) {
        let call = json!({"hook_event_name":"PostToolUse",
            "tool_name":format!("mcp__contextstream__{tool}"),"tool_input":input,
            "tool_response":{"isError":false,"structuredContent":answer,
                "content":[{"type":"text","text":"ok"}]}});
        self.hook("post-tool-use", call).await;
    }

    /// The session's `init` was answered with ContextStream's id for it.
    async fn began(&self) {
        let answer = json!({"workspace_id":WORKSPACE,"project_id":PROJECT,
            "session_id":CONVERSATION});
        self.called("init", json!({}), answer).await;
    }

    /// The person said "don't save this conversation", or to save it again.
    async fn person_says(&self, save: bool) {
        self.called("context", json!({"save_exchange":save}), json!({}))
            .await;
    }

    /// The session ran a command. An upload goes out only when it is due.
    async fn ran(&self, command: &str) {
        let call = json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
            "tool_input":{"command":command},
            "tool_response":{"stdout":"","interrupted":false}});
        self.hook("git-bash-observed", call).await;
    }

    /// The turn ended, `input` beside, and the process that sends its journal
    /// is through.
    async fn turn_ended(&self, mut input: Value, settings: &[(&str, &str)]) {
        input["hook_event_name"] = json!("Stop");
        input["stop_hook_active"] = json!(false);
        input["last_assistant_message"] = json!("Ready.");
        self.hook_with("stop", input, settings).await;
        timeout(Duration::from_secs(20), async {
            loop {
                let state = self.read("state.json");
                let lock = File::open(self.file("send.lock"));
                let through = lock.is_ok_and(|lock| lock.try_lock().is_ok());
                if state["sent_seq"] == state["seq"] && through {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("entries wait");
    }

    /// The bodies sent to `path`, as they came.
    fn bodies(&self, path: &str) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let sent = seen.iter().filter(|(to, _)| to == path);
        sent.map(|(_, body)| body.clone()).collect()
    }

    /// The bodies sent to `path`.
    fn sent(&self, path: &str) -> Vec<Value> {
        self.bodies(path)
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect()
    }

    /// For each upload: its entries by number, and whether it says that the
    /// conversation is not saved.
    fn uploads(&self) -> Vec<(Vec<u64>, bool)> {
        self.sent("/upload").iter().map(told).collect()
    }

    /// Give the session one entry whose time is fixed, so that each request is
    /// the same bytes every time.
    fn one_fixed_entry(&self) {
        std::fs::write(self.file("state.json"), r#"{"seq":1}"#).unwrap();
        let entry = json!({"seq":1,"at_ms":1000,"kind":"edit","tool":"private","path":"private"});
        std::fs::write(self.file("entries.jsonl"), format!("{entry}\n")).unwrap();
    }
}

/// The entries of `body` by number, and whether it says that the conversation
/// is not saved. It never says that it is.
fn told(body: &Value) -> (Vec<u64>, bool) {
    let entries = body["entries"].as_array().unwrap().iter();
    let off = body.get("transcripts_off");
    assert!(off.is_none_or(|off| off == &json!(true)), "{body}");
    (
        entries
            .map(|entry| entry["seq"].as_u64().unwrap())
            .collect(),
        off.is_some(),
    )
}

/// A server that does not say that it takes this gets the same bytes, whatever
/// else it names and whatever is known of the conversation. That includes the
/// entries.
#[tokio::test]
async fn without_the_servers_word_every_request_is_byte_for_byte_as_it_was() {
    for takes in [
        Value::Null,
        json!([]),
        json!(["runs", "parts", "docs"]),
        json!(["save", "Saving", "session"]),
    ] {
        let home = Home::new(takes.clone()).await;
        home.began().await;
        home.person_says(false).await;
        home.one_fixed_entry();
        let input = json!({"parent_session_id":PARENT,"transcripts_enabled":false});
        home.hook("journal-send", input.clone()).await;
        assert_eq!(home.bodies("/upload"), [UPLOAD], "{takes}");
        home.turn_ended(input, &[]).await;
        assert_eq!(home.bodies("/stop"), [STOP], "{takes}");
        assert!(home.read("state.json").get("unsaved_seq").is_none());
    }
}

/// Each thing is said once it is known, and never guessed. The rest of a
/// request is what it was.
#[tokio::test]
async fn where_the_rules_ask_both_requests_say_which_conversation_they_are_from() {
    for (began, input, said) in [
        (false, json!({}), json!({})),
        (true, json!({}), json!({"session_id":CONVERSATION})),
        (
            true,
            json!({"parent_session_id":PARENT}),
            json!({"session_id":CONVERSATION,"parent_session_id":PARENT}),
        ),
        (
            false,
            json!({"parent_conversation_id":PARENT}),
            json!({"parent_session_id":PARENT}),
        ),
        // Not an id.
        (
            false,
            json!({"parent_session_id":"the one before"}),
            json!({}),
        ),
        (false, json!({"parent_session_id":null}), json!({})),
        (
            false,
            json!({"transcripts_enabled":false}),
            json!({"transcripts_off":true}),
        ),
    ] {
        let home = Home::new(json!(["saving"])).await;
        if began {
            home.began().await;
        }
        home.one_fixed_entry();
        home.hook("journal-send", input.clone()).await;
        home.turn_ended(input.clone(), &[]).await;
        for (path, as_it_was) in [("/upload", UPLOAD), ("/stop", STOP)] {
            let mut expected: Value = serde_json::from_str(as_it_was).unwrap();
            for (field, value) in said.as_object().unwrap() {
                expected[field] = value.clone();
            }
            if path == "/upload" && said.get("transcripts_off").is_some() {
                expected["entries"] = json!([]);
            }
            assert_eq!(home.sent(path)[0], expected, "{path} {began} {input}");
        }
    }
}

/// What the hook at a turn's end is told of the conversation, the process that
/// sends its journal says too. What a subagent does in a session is the
/// session's own.
#[tokio::test]
async fn a_helper_session_names_its_parent_and_a_subagent_is_none() {
    let home = Home::new(json!(["saving"])).await;
    home.began().await;
    let step = |agent: Value| {
        let mut call = json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
            "tool_input":{"command":"echo one"},
            "tool_response":{"stdout":"","interrupted":false}});
        call.as_object_mut()
            .unwrap()
            .extend(agent.as_object().unwrap().clone());
        call
    };
    for (turn, input, parent) in [
        (0, json!({"parent_session_id":PARENT}), json!(PARENT)),
        (
            1,
            json!({"agent_id":"a1","agent_type":"Explore"}),
            Value::Null,
        ),
    ] {
        home.hook("git-bash-observed", step(input.clone())).await;
        home.turn_ended(input, &[]).await;
        for path in ["/upload", "/stop"] {
            let sent = home.sent(path);
            assert_eq!(sent.len(), turn + 1, "{path}");
            assert_eq!(sent[turn]["session_key"], "example");
            assert_eq!(sent[turn]["session_id"], CONVERSATION);
            assert_eq!(sent[turn]["parent_session_id"], parent, "{path}");
        }
    }
}

/// However it is said that a conversation is not saved: the call at stop goes
/// out with what its turn did, and no upload holds an entry of it, then or
/// once the conversation is saved again.
#[tokio::test]
async fn no_upload_holds_an_entry_of_a_conversation_that_is_not_saved() {
    let setting = |name: &'static str| (json!({}), vec![(name, "false")], false);
    for (input, settings, by_the_person) in [
        setting("CONTEXTSTREAM_TRANSCRIPTS_ENABLED"),
        setting("CONTEXTSTREAM_USER_PROMPT_SAVE_TRANSCRIPT"),
        setting("CONTEXTSTREAM_STOP_SAVE_TRANSCRIPT"),
        (json!({"transcripts_enabled":false}), vec![], false),
        (json!({"save_transcript":false}), vec![], false),
        (json!({}), vec![], true),
    ] {
        let case = format!("{input} {settings:?} {by_the_person}");
        let home = Home::new(json!(["saving"])).await;
        home.began().await;
        if by_the_person {
            home.person_says(false).await;
        }
        home.ran("echo one").await;
        home.turn_ended(input, &settings).await;
        assert_eq!(told(&home.sent("/stop")[0]), (vec![1], true), "{case}");
        assert_eq!(home.uploads(), [(vec![], true)], "{case}");
        // It says from which conversation all the same.
        assert_eq!(home.sent("/upload")[0]["session_id"], CONVERSATION);

        if by_the_person {
            home.person_says(true).await;
        }
        home.ran("echo two").await;
        home.turn_ended(json!({}), &[]).await;
        // The end of the turn before is the second entry.
        assert_eq!(told(&home.sent("/stop")[1]), (vec![2, 3], false), "{case}");
        assert_eq!(home.uploads()[1..], [(vec![3, 4], false)], "{case}");
    }
}

/// The API was away while the conversation was not saved. What waited is left
/// out later too, and the API hears of that first. Where it does not take the
/// word any more, it is only left out.
#[tokio::test]
async fn what_waited_while_it_was_not_saved_is_never_sent() {
    for still_taken in [true, false] {
        let home = Home::new(json!(["saving"])).await;
        home.refusals.store(1, Ordering::SeqCst);
        home.ran("echo one").await;
        home.hook("journal-send", json!({"transcripts_enabled":false}))
            .await;
        assert_eq!(home.uploads(), [(vec![], true)]);
        assert_eq!(home.read("state.json")["sent_seq"], 0);

        if !still_taken {
            let mut cache = home.read("rules.json");
            cache["rules"]["takes"] = json!([]);
            std::fs::write(home.file("rules.json"), cache.to_string()).unwrap();
        }
        home.ran("echo two").await;
        home.hook("journal-send", json!({})).await;
        let mut expected = vec![(vec![], true), (vec![2], false)];
        if still_taken {
            expected.insert(0, (vec![], true));
        }
        assert_eq!(home.uploads(), expected, "{still_taken}");
    }
}

/// The person has the conversation saved again before an upload was due. What
/// was done in between is left out all the same, the API hears once that it
/// was not saved, and the call at stop says it of the turn. A server that does
/// not take the word gets what it got before.
#[tokio::test]
async fn what_was_done_until_it_is_saved_again_is_never_sent() {
    for (takes, off) in [(json!(["saving"]), true), (json!([]), false)] {
        for (uploaded_meanwhile, interrupted) in [(false, false), (true, false), (false, true)] {
            let case = format!("{takes} {uploaded_meanwhile} {interrupted}");
            let home = Home::new(takes.clone()).await;
            home.person_says(false).await;
            home.ran("echo one").await;
            if uploaded_meanwhile {
                home.hook("journal-send", json!({})).await;
            }
            home.ran("echo two").await;
            if interrupted {
                // No hook runs at the end of such a turn.
                let next = json!({"hook_event_name":"UserPromptSubmit","prompt":"save it again"});
                home.hook("user-prompt-submit", next).await;
            }
            // The word may be repeated with every call.
            home.person_says(true).await;
            home.ran("echo three").await;
            home.person_says(true).await;
            home.turn_ended(json!({}), &[]).await;
            assert_eq!(told(&home.sent("/stop")[0]), (vec![1, 2, 3], off), "{case}");
            let expected = match (off, uploaded_meanwhile) {
                (true, _) => vec![(vec![], true), (vec![3, 4], false)],
                (false, false) => vec![(vec![1, 2, 3, 4], false)],
                (false, true) => vec![(vec![1], false), (vec![2, 3, 4], false)],
            };
            assert_eq!(home.uploads(), expected, "{case}");

            home.ran("echo four").await;
            home.turn_ended(json!({}), &[]).await;
            assert_eq!(told(&home.sent("/stop")[1]), (vec![4, 5], false), "{case}");
        }
    }
}

/// It is said once, until an entry was sent again.
#[tokio::test]
async fn that_it_is_not_saved_is_not_said_again_with_every_step() {
    let home = Home::new(json!(["saving"])).await;
    let mut expected = Vec::new();
    for (step, saved, upload) in [
        (1, false, Some((vec![], true))),
        (2, false, None),
        (3, false, None),
        (4, true, Some((vec![4], false))),
        (5, false, Some((vec![], true))),
        (6, false, None),
    ] {
        home.ran("echo one").await;
        home.hook("journal-send", json!({"transcripts_enabled":saved}))
            .await;
        expected.extend(upload);
        assert_eq!(home.uploads(), expected, "{step}");
        assert_eq!(home.read("state.json")["sent_seq"], step);
    }
}

/// A turn that was interrupted goes on with the next prompt. Where the first
/// part of it was not saved, the call at its end says that of the turn, and
/// the next turn's does not.
#[tokio::test]
async fn a_turn_that_was_not_saved_in_part_is_called_unsaved() {
    let home = Home::new(json!(["saving"])).await;
    home.ran("echo one").await;
    home.hook("journal-send", json!({"transcripts_enabled":false}))
        .await;
    home.ran("echo two").await;
    home.turn_ended(json!({}), &[]).await;
    home.ran("echo three").await;
    home.turn_ended(json!({}), &[]).await;
    let calls: Vec<_> = home.sent("/stop").iter().map(told).collect();
    assert_eq!(calls, [(vec![1, 2], true), (vec![3, 4], false)]);
    // From when it was saved again, its entries are sent.
    let uploads = [(vec![], true), (vec![2, 3], false), (vec![4, 5], false)];
    assert_eq!(home.uploads(), uploads);
}
