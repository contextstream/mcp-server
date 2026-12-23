//! The runs a session reported with `progress`, named beside what its hooks
//! send: in the journal upload and in the hosted call at stop, only where the
//! workspace's hook rules say that the server takes them, and only the
//! session's own.
//!
//! The hooks run as an editor runs them: the built binary and a temporary home
//! folder, against an API on this machine that keeps every request as it came.

use axum::{body::Bytes, http::Uri, Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{sleep, timeout},
};

const RUN: &str = "66666666-6666-4666-8666-666666666666";
const OTHER_RUN: &str = "77777777-7777-4777-8777-777777777777";
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

/// One request as it came: its target, and the bytes of its body.
type Request = (Uri, String);

/// An API on this machine, and what it was sent.
struct Api {
    url: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Api {
    /// Its hook rules name both endpoints and, with `takes`, say which
    /// optional parts of a body it takes.
    async fn new(takes: Option<Value>) -> Self {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let mut rules = json!({"version":1,"calls":{
            "stop":{"url":format!("{url}/stop"),"budget_ms":2000,"detail":"labels"},
            "upload":{"url":format!("{url}/upload")}}});
        if let Some(takes) = takes {
            rules["takes"] = takes;
        }
        let seen: Arc<Mutex<Vec<Request>>> = Arc::default();
        let log = seen.clone();
        let app = Router::new().fallback(move |uri: Uri, body: Bytes| {
            log.lock()
                .unwrap()
                .push((uri.clone(), String::from_utf8(body.to_vec()).unwrap()));
            let rules = rules.clone();
            async move {
                Json(if uri.path().ends_with("/mcp/hook-rules") {
                    rules
                } else {
                    json!({"data":{}})
                })
            }
        });
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        Self { url, seen }
    }

    /// The bodies sent to `path`, as they came.
    fn bodies(&self, path: &str) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(uri, _)| uri.path() == path)
            .map(|(_, body)| body.clone())
            .collect()
    }

    /// The bodies sent to `path` once there are `count`: an upload is sent by
    /// a process of its own after the hook has answered.
    async fn bodies_once(&self, path: &str, count: usize) -> Vec<String> {
        for _ in 0..600 {
            let bodies = self.bodies(path);
            if bodies.len() >= count {
                return bodies;
            }
            sleep(Duration::from_millis(25)).await;
        }
        panic!("{path}: {:?}", self.bodies(path));
    }
}

/// A folder set up for an account of its own, as an editor keeps one for each
/// project: the key and the API in `.mcp.json`, the workspace and project in
/// `.contextstream/config.json`.
struct Place {
    folder: PathBuf,
    api: Api,
}

struct Home {
    root: tempfile::TempDir,
    api: Api,
}

impl Home {
    async fn new(takes: Option<Value>) -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            api: Api::new(takes).await,
        }
    }

    /// A folder in this home of the account whose workspace is `workspace`,
    /// and whose API takes runs.
    async fn place(&self, name: &str, workspace: &str) -> Place {
        let folder = self.root.path().join(name);
        let api = Api::new(Some(json!(["runs"]))).await;
        std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
        // The folder's own key is used from a checkout that does not track it.
        let made = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&folder)
            .status()
            .unwrap();
        assert!(made.success());
        for (file, content) in [
            (
                ".contextstream/config.json",
                json!({"workspace_id":workspace,"project_id":PROJECT}),
            ),
            (
                ".mcp.json",
                json!({"mcpServers":{"contextstream":{"command":"contextstream-mcp","env":{
                    "CONTEXTSTREAM_API_KEY":format!("{name}-key"),
                    "CONTEXTSTREAM_API_URL":api.url}}}}),
            ),
        ] {
            std::fs::write(folder.join(file), content.to_string()).unwrap();
        }
        Place { folder, api }
    }

    fn dir(&self, session: &str) -> PathBuf {
        self.root
            .path()
            .join(".contextstream/journal")
            .join(hex::encode(Sha256::digest(format!("session:{session}"))))
    }

    /// Run one hook of `session`, with `CONTEXTSTREAM_HOOK_RULES` and
    /// `CONTEXTSTREAM_SESSION_JOURNAL` set to `rules` and `journal`.
    async fn hook_with(&self, session: &str, name: &str, switches: (&str, &str), input: Value) {
        let account = [
            ("CONTEXTSTREAM_API_URL", self.api.url.as_str()),
            ("CONTEXTSTREAM_API_KEY", "example-key"),
        ];
        self.run(session, name, switches, self.root.path(), &account, input)
            .await;
    }

    /// Run one hook of the session `example` in the folder of `place`, whose
    /// own files say which account it is.
    async fn hook_in(&self, place: &Place, name: &str, input: Value) {
        self.run("example", name, ("on", "on"), &place.folder, &[], input)
            .await;
    }

    async fn run(
        &self,
        session: &str,
        name: &str,
        (rules, journal): (&str, &str),
        folder: &Path,
        account: &[(&str, &str)],
        mut input: Value,
    ) {
        input["session_id"] = json!(session);
        input["cwd"] = json!(folder);
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
            .env("CONTEXTSTREAM_WATCH", "0")
            .envs(account.iter().copied())
            .env("CONTEXTSTREAM_SESSION_JOURNAL", journal)
            .env("CONTEXTSTREAM_HOOK_RULES", rules)
            // The list is the journal's own: it does not need the notices.
            .env("CONTEXTSTREAM_MID_RUN_NOTICES", "0")
            .current_dir(folder)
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

    async fn hook(&self, session: &str, name: &str, input: Value) {
        self.hook_with(session, name, ("on", "on"), input).await;
    }

    /// The session reported `run` with `progress`, answered in words as a
    /// local server does.
    async fn reported(&self, session: &str, run: &str) {
        self.progress(session, json!({"step":"Running the tests"}), recorded(run))
            .await;
    }

    /// The session reported `run` as finished.
    async fn finished(&self, session: &str, run: &str) {
        self.progress(
            session,
            json!({"status":"completed","summary":"Done."}),
            json!({"isError":false,"content":[{"type":"text","text":
                format!("[PROGRESS] Recorded: finished. state=finished run_id={run}")}]}),
        )
        .await;
    }

    async fn progress(&self, session: &str, input: Value, response: Value) {
        self.hook(session, "post-tool-use", progress_call(input, response))
            .await;
    }

    async fn stop(&self, session: &str) {
        self.hook(session, "stop", stop_call()).await;
    }

    /// The `runs` of the bodies sent to `path`.
    fn runs(bodies: &[String]) -> Vec<Value> {
        bodies
            .iter()
            .map(|body| serde_json::from_str::<Value>(body).unwrap()["runs"].clone())
            .collect()
    }

    /// Give the session one entry whose time is fixed, so that its upload is
    /// the same bytes every time. What else its state holds is kept.
    fn one_fixed_entry(&self, session: &str) {
        let path = self.dir(session).join("state.json");
        let mut state: Value = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| json!({}));
        state["seq"] = json!(1);
        std::fs::write(&path, state.to_string()).unwrap();
        let entry = json!({"seq":1,"at_ms":1000,"kind":"edit","tool":"private","path":"private"});
        std::fs::write(
            self.dir(session).join("entries.jsonl"),
            format!("{entry}\n"),
        )
        .unwrap();
    }
}

fn progress_call(input: Value, response: Value) -> Value {
    json!({"hook_event_name":"PostToolUse","tool_name":"mcp__contextstream__progress",
        "tool_input":input,"tool_response":response})
}

/// A report of `run`, as a local server answers it.
fn recorded(run: &str) -> Value {
    json!({"isError":false,"content":[{"type":"text","text":
        format!("[PROGRESS] Recorded: step. state=working run_id={run}")}]})
}

fn stop_call() -> Value {
    json!({"hook_event_name":"Stop","stop_hook_active":false,
        "last_assistant_message":"Ready.","transcripts_enabled":false})
}

/// The bytes of both requests to a server that takes nothing more.
const STOP: &str = r#"{"session_key":"example","turn":0,"message":"Ready.","stop_hook_active":false,"tree":null,"repo_key":null,"entries":[{"event_id":"a8f9436d-9119-81aa-b7b7-86dcd4c4424f","seq":1,"turn":0,"epoch":0,"write_seq":0,"kind":"edit","class":null,"ok":null,"exit_code":null,"duration_ms":null,"command_sha256":null,"at":"1970-01-01T00:00:01+00:00"}]}"#;
const UPLOAD: &str = r#"{"entries":[{"at":"1970-01-01T00:00:01+00:00","class":null,"command_sha256":null,"duration_ms":null,"epoch":0,"event_id":"a8f9436d-9119-81aa-b7b7-86dcd4c4424f","exit_code":null,"kind":"edit","ok":null,"seq":1,"turn":0,"write_seq":0}],"repo_key":null,"session_key":"example"}"#;

/// A server that says nothing of what it takes, and one that names only parts
/// this client does not know, get the same bytes, whatever the session
/// reported.
#[tokio::test]
async fn without_the_servers_word_every_request_is_byte_for_byte_as_it_was() {
    for takes in [
        None,
        Some(json!([])),
        Some(json!(["run", "Runs", "sessions"])),
    ] {
        let home = Home::new(takes.clone()).await;
        home.hook("example", "hook-rules-fetch", json!({})).await;
        home.reported("example", RUN).await;
        home.one_fixed_entry("example");
        home.hook("example", "journal-send", json!({})).await;
        assert_eq!(home.api.bodies("/upload"), [UPLOAD], "{takes:?}");
        home.stop("example").await;
        assert_eq!(home.api.bodies("/stop"), [STOP], "{takes:?}");
    }
}

/// Where the rules ask for them, both requests name the runs the session
/// reported, through a local server or the hosted gateway, and are otherwise
/// what they were. The request that fetches the rules never names one.
#[tokio::test]
async fn where_the_rules_ask_both_requests_name_the_runs_the_session_reported() {
    let home = Home::new(Some(json!(["runs"]))).await;
    home.hook("example", "hook-rules-fetch", json!({})).await;
    home.reported("example", RUN).await;
    // The hosted gateway answers with the run itself.
    home.progress(
        "example",
        json!({"action":"report","step":"Running the tests"}),
        json!({"isError":false,"content":[{"type":"text","text":"ok"}],
            "structuredContent":{"run":{"run_id":OTHER_RUN,"state":"working","liveness":"live"},
                "written":["run.step"]}}),
    )
    .await;
    // Not a report of its own: another run it looked at, and a report that was
    // not recorded.
    let third = "88888888-8888-4888-8888-888888888888";
    for (input, text) in [
        (
            json!({"action":"get","run_id":third}),
            format!("[PROGRESS] Another run state=working run_id={third}"),
        ),
        (
            json!({"step":"x"}),
            format!("[PROGRESS] Not recorded: the run {third} was not found."),
        ),
    ] {
        home.progress(
            "example",
            input,
            json!({"isError":false,"content":[{"type":"text","text":text}]}),
        )
        .await;
    }
    home.one_fixed_entry("example");
    home.hook("example", "journal-send", json!({})).await;
    home.stop("example").await;

    let named = json!([RUN, OTHER_RUN]);
    for (path, as_it_was) in [("/upload", UPLOAD), ("/stop", STOP)] {
        let bodies = home.api.bodies(path);
        assert_eq!(Home::runs(&bodies)[0], named, "{path}");
        let mut rest: Value = serde_json::from_str(&bodies[0]).unwrap();
        rest.as_object_mut().unwrap().remove("runs");
        assert_eq!(rest, serde_json::from_str::<Value>(as_it_was).unwrap());
    }

    // The rules are asked for again, and the request is the one it was.
    let path = home.dir("example").join("rules.json");
    let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache["written"] = json!(0);
    std::fs::write(&path, cache.to_string()).unwrap();
    home.hook("example", "hook-rules-fetch", json!({})).await;
    let fetches: Vec<Request> = home
        .api
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(uri, _)| uri.path().ends_with("/mcp/hook-rules"))
        .cloned()
        .collect();
    assert_eq!(fetches.len(), 2);
    assert_eq!(fetches[0], fetches[1]);
    assert_eq!(fetches[0].0.query(), Some("session_key=example"));
}

/// The last report of a job ends its run, and only then does the turn end and
/// its journal go out. The run is still named: also one whose only report was
/// its last.
#[tokio::test]
async fn a_run_that_ended_is_still_named_by_the_upload_that_follows() {
    for reports in [2, 1] {
        let home = Home::new(Some(json!(["runs"]))).await;
        home.hook("example", "hook-rules-fetch", json!({})).await;
        if reports == 2 {
            home.reported("example", RUN).await;
        }
        home.finished("example", RUN).await;
        home.stop("example").await;
        // The turn's end starts an upload of its own.
        let uploads = home.api.bodies_once("/upload", 1).await;
        for bodies in [home.api.bodies("/stop"), uploads] {
            assert_eq!(Home::runs(&bodies), [json!([RUN])], "{reports}");
        }
    }
}

#[tokio::test]
async fn a_session_names_no_run_of_another_session() {
    let home = Home::new(Some(json!(["runs"]))).await;
    for (session, run) in [
        ("one", Some(RUN)),
        ("two", Some(OTHER_RUN)),
        ("three", None),
    ] {
        home.hook(session, "hook-rules-fetch", json!({})).await;
        if let Some(run) = run {
            home.reported(session, run).await;
        }
        home.one_fixed_entry(session);
        home.hook(session, "journal-send", json!({})).await;
        home.stop(session).await;
    }
    for path in ["/upload", "/stop"] {
        // The first upload of each session; its turn's end sends another.
        for (session, runs) in [
            ("one", json!([RUN])),
            ("two", json!([OTHER_RUN])),
            // It reported none, and says nothing of runs at all.
            ("three", Value::Null),
        ] {
            let sent: Vec<Value> = home
                .api
                .bodies(path)
                .iter()
                .map(|body| serde_json::from_str::<Value>(body).unwrap())
                .filter(|body| body["session_key"] == session)
                .collect();
            assert!(!sent.is_empty(), "{path} {session}");
            for body in sent {
                assert_eq!(body["runs"], runs, "{path} {session}");
                assert_eq!(body.get("runs").is_some(), !runs.is_null());
            }
        }
    }
}

/// One session that goes on in a folder of another account, and comes back.
/// What it reported under one is named to that one's API and to no other's.
#[tokio::test]
async fn a_run_is_named_only_under_the_account_it_was_reported_under() {
    let home = Home::new(None).await;
    let one = home.place("one", WORKSPACE).await;
    let two = home.place("two", OTHER_WORKSPACE).await;
    for (turn, place, run) in [
        (1, &one, Some(RUN)),
        (1, &two, None),
        (2, &two, Some(OTHER_RUN)),
        (2, &one, None),
    ] {
        // A prompt in the folder fetches the rules there, and the turn's end
        // sends both requests.
        home.hook_in(place, "hook-rules-fetch", json!({})).await;
        if let Some(run) = run {
            let report = progress_call(json!({"step":"Running the tests"}), recorded(run));
            home.hook_in(place, "post-tool-use", report).await;
        }
        home.hook_in(place, "stop", stop_call()).await;
        place.api.bodies_once("/upload", turn).await;
    }
    for path in ["/stop", "/upload"] {
        for (place, own, others) in [(&one, RUN, OTHER_RUN), (&two, OTHER_RUN, RUN)] {
            let bodies = place.api.bodies(path);
            assert_eq!(bodies.len(), 2, "{path}");
            assert!(bodies.iter().all(|body| !body.contains(others)), "{path}");
            // Named in the turn it was reported in. In its other turn the
            // session has nothing to say of runs here, and says nothing.
            let named = |body: &String| body.contains(&format!(r#""runs":["{own}"]"#));
            let silent = |body: &String| !body.contains("runs");
            assert_eq!(bodies.iter().filter(|body| named(body)).count(), 1);
            assert_eq!(bodies.iter().filter(|body| silent(body)).count(), 1);
        }
    }
}

/// The editor's ContextStream server can go on under the account it started
/// with while the session works in a folder of another. A run that is known to
/// be in another workspace than the folder's is not the folder's to name,
/// whoever says so: the call, its answer, or the session's own `init`.
#[tokio::test]
async fn a_run_known_to_be_in_another_workspace_is_not_named() {
    for said_by in ["the call", "its answer", "init"] {
        let home = Home::new(None).await;
        let place = home.place("one", WORKSPACE).await;
        home.hook_in(&place, "hook-rules-fetch", json!({})).await;
        let (mut input, mut response) = (json!({"step":"Running the tests"}), recorded(RUN));
        match said_by {
            "the call" => input["workspace_id"] = json!(OTHER_WORKSPACE),
            "its answer" => {
                response["structuredContent"] = json!({"run":{"run_id":RUN,
                    "workspace_id":OTHER_WORKSPACE,"state":"working","liveness":"live"}});
            }
            _ => {
                let scope = json!({"workspace_id":OTHER_WORKSPACE,"project_id":PROJECT});
                let init = json!({"hook_event_name":"PostToolUse",
                    "tool_name":"mcp__contextstream__init","tool_input":{},
                    "tool_response":{"isError":false,"structuredContent":scope,
                        "content":[{"type":"text","text":"ok"}]}});
                home.hook_in(&place, "post-tool-use", init).await;
            }
        }
        for (input, response) in [
            (input, response),
            // And one the call names in the folder's own workspace.
            (
                json!({"step":"Running the tests","workspace_id":WORKSPACE}),
                recorded(OTHER_RUN),
            ),
        ] {
            home.hook_in(&place, "post-tool-use", progress_call(input, response))
                .await;
        }
        home.hook_in(&place, "stop", stop_call()).await;
        let bodies = place.api.bodies("/stop");
        assert_eq!(Home::runs(&bodies), [json!([OTHER_RUN])], "{said_by}");
    }
}

/// The server takes eight. The ones reported last are named, each once.
#[tokio::test]
async fn only_the_runs_reported_last_are_named() {
    let home = Home::new(Some(json!(["runs"]))).await;
    home.hook("example", "hook-rules-fetch", json!({})).await;
    let run = |n: u32| format!("{n:08x}-0000-4000-8000-000000000042");
    for n in (0..10).chain([3]) {
        home.reported("example", &run(n)).await;
    }
    home.one_fixed_entry("example");
    home.hook("example", "journal-send", json!({})).await;
    let newest: Vec<String> = [2, 4, 5, 6, 7, 8, 9, 3].map(run).to_vec();
    assert_eq!(Home::runs(&home.api.bodies("/upload")), [json!(newest)]);
}

/// The list is for the workspace's hook rules and follows their switch. The
/// call at stop goes out without a journal too, and names the runs then.
#[tokio::test]
async fn the_list_is_kept_only_where_hook_rules_are_on() {
    let home = Home::new(Some(json!(["runs"]))).await;
    let report = || progress_call(json!({"step":"Running the tests"}), recorded(RUN));
    home.hook_with("off", "post-tool-use", ("off", "on"), report())
        .await;
    assert!(!home.dir("off").exists());

    for (name, input) in [
        ("hook-rules-fetch", json!({})),
        ("post-tool-use", report()),
        ("stop", stop_call()),
    ] {
        home.hook_with("example", name, ("on", "off"), input).await;
    }
    assert_eq!(Home::runs(&home.api.bodies("/stop")), [json!([RUN])]);
    assert!(home.api.bodies("/upload").is_empty());
}
