//! A check is about the checkout it names, whatever folder the server was started in, and a model
//! can read what came of it. The built binary, spoken to over stdio as the clients speak to it (in
//! the revision that begins with `initialize`, and in the one where each request says who asks),
//! with two checkouts of one repository on the machine and a stand-in API and service that say
//! which of them they were sent.
#![cfg(unix)]

use axum::routing::{get, post};
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use mcp_client::frames::{encode_frame, FrameBuffer};
use mcp_session::checkout_identity::ensure_repository_fingerprint;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_tungstenite::tungstenite::Message;

/// The session's workspace and project, and those of another repository on the machine.
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const THEIR_WORKSPACE: &str = "44444444-4444-4444-8444-444444444444";
const THEIR_PROJECT: &str = "55555555-5555-4555-8555-555555555555";
const ASKS: &str = "Call it again with `cwd`: the absolute path of the folder you are working in";

fn git(folder: &Path, args: &[&str]) {
    let mut git = std::process::Command::new("git");
    for set in [
        "user.name=t",
        "user.email=t@t.example",
        "commit.gpgsign=false",
    ] {
        git.args(["-c", set]);
    }
    for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(variable);
    }
    let out = git.args(args).current_dir(folder).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
}

/// Two checkouts of one repository, each with a new file that says which it is.
struct Desk {
    _temp: tempfile::TempDir,
    home: PathBuf,
    shop: PathBuf,
    side: PathBuf,
}

impl Desk {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(temp.path()).unwrap();
        let (home, shop, side) = (top.join("home"), top.join("shop"), top.join("side"));
        std::fs::create_dir_all(shop.join("web")).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(shop.join("web/a.txt"), "a\n").unwrap();
        git(&shop, &["init", "-q", "-b", "main"]);
        git(&shop, &["add", "-A"]);
        git(&shop, &["commit", "-q", "-m", "start"]);
        git(&shop, &["worktree", "add", "-q", "-b", "side", "../side"]);
        std::fs::write(shop.join("of-the-shop.txt"), "shop\n").unwrap();
        std::fs::write(side.join("of-the-side.txt"), "side\n").unwrap();
        Self {
            _temp: temp,
            home,
            shop,
            side,
        }
    }
}

/// What the stand-ins were sent.
#[derive(Default)]
struct Seen {
    /// Each call the API was asked for.
    calls: Vec<Value>,
    /// The new files of each checkout the service was sent.
    checkouts: Vec<Vec<String>>,
    /// Each question about what to run.
    plans: Vec<Value>,
    /// Each question about who else uses what was changed.
    users: Vec<Value>,
}

/// A command that fails, and one the service does not run.
const FAILS: &str = "npm run broken";
const DECLINED: &str = "npm run elsewhere";

/// What the service says of `command`: any but those two passes.
fn result_of(command: &str) -> Value {
    if command == DECLINED {
        return json!({"type": "result", "ran": false, "exit": 75, "refused_code": "node_version_mismatch",
            "refused_class": "session", "host": "mc-0123456789ab",
            "refused": "the session runs Node 26 and this host runs Node 22, so it runs in the session"});
    }
    let (exit, text) = match command {
        FAILS => (1, "1 failed: the sum is wrong"),
        _ => (0, "12 passed"),
    };
    json!({"type": "result", "ran": true, "exit": exit, "tool_result": {
        "content": [{"type": "text", "text": text}],
        "structuredContent": {"ran": true, "exit": exit}, "isError": exit != 0}})
}

/// A service that looks at the command it is sent alone ([`result_of`]).
async fn service(seen: Arc<Mutex<Seen>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/run", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut buffer = FrameBuffer::default();
                let mut frames = Vec::new();
                while frames.len() < 2 {
                    let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
                        return;
                    };
                    buffer.push(&bytes);
                    while let Some(frame) = buffer.next_frame().unwrap() {
                        frames.push(frame);
                    }
                }
                let hello: Value = serde_json::from_slice(&frames[0].1).unwrap();
                let overlay = hello["overlay"].as_array().unwrap();
                let files = overlay
                    .iter()
                    .map(|file| file[2].as_str().unwrap().to_string());
                seen.lock().unwrap().checkouts.push(files.collect());
                let result = result_of(hello["command"].as_str().unwrap());
                let frame = encode_frame(b'J', result.to_string().as_bytes());
                let _ = socket.send(Message::binary(frame)).await;
                while socket.next().await.is_some() {}
            });
        }
    });
    url
}

async fn api(seen: Arc<Mutex<Seen>>) -> String {
    let service = service(seen.clone()).await;
    let (asked, of_users) = (seen.clone(), seen.clone());
    let call = post(move |Json(body): Json<Value>| async move {
        let arguments = &body["arguments"];
        let request = json!({"id": "22222222-2222-4222-8222-222222222222", "repo_key": "shop",
            "command": arguments["command"], "cwd": arguments["cwd"].as_str().unwrap_or(""),
            "timeout_s": 60, "wait_s": 5, "tool_result": true});
        asked.lock().unwrap().calls.push(body);
        Json(json!({"success": true, "data": {
            "call": {"id": request["id"]},
            "stream": {"url": service, "token": "one-call", "protocol": "frames/1",
                "request": request}}}))
    });
    let plan = post(move |Json(body): Json<Value>| async move {
        seen.lock().unwrap().plans.push(body);
        Json(
            json!({"success": true, "data": {"tier": "targeted", "reason": "one test",
            "escalation_reasons": [], "commands": [{"command": "npm test", "cwd": "web",
                "language": "typescript", "targets": [], "tier": "targeted"}]}}),
        )
    });
    let users = post(move |Json(body): Json<Value>| async move {
        of_users.lock().unwrap().users.push(body);
        Json(json!({"success": true, "data": {"consumers": []}}))
    });
    let catalog = json!({"success": true, "data": {"tools": [{
        "name": "check", "description": "Runs a check on another machine.",
        "input_schema": {"type": "object", "additionalProperties": false,
            "properties": {"command": {"type": "string"}, "cwd": {"type": "string"}},
            "required": ["command"]},
        "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"]}]}});
    let api = Router::new()
        .route("/api/v1/mcp/hosted-tools", get(|| async { Json(catalog) }))
        .route("/api/v1/mcp/hosted-tools/check/call", call)
        .route("/api/v1/mcp/hosted-tools/plan-check", plan)
        .route("/api/v1/mcp/hosted-tools/contract-check", users);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    url
}

/// The server started in the shop, and what its client says to it.
struct Server {
    /// Whether the client is a coding agent's, which shows an answer to its model.
    is_an_agents: bool,
    /// What each request says beside its own, in the revision without `initialize`.
    beside: Option<Value>,
    desk: Desk,
    seen: Arc<Mutex<Seen>>,
    _child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    asked: i64,
    capabilities: Value,
}

impl Server {
    /// The server as `client` starts it, in each revision a client may speak.
    async fn both(client: &str) -> [Self; 2] {
        [
            Self::new(client, false).await,
            Self::new(client, true).await,
        ]
    }

    async fn new(client: &str, stateless: bool) -> Self {
        Self::started(client, stateless, |desk| desk.shop.clone(), json!({})).await
    }

    /// The server started in the folder `from` picks, for a client that `can` do these things.
    async fn started(
        client: &str,
        stateless: bool,
        from: fn(&Desk) -> PathBuf,
        can: Value,
    ) -> Self {
        let desk = Desk::new();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let api = api(seen.clone()).await;
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .current_dir(from(&desk))
            .env_clear()
            .env("HOME", &desk.home)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("CONTEXTSTREAM_API_URL", api)
            .env("CONTEXTSTREAM_API_KEY", "a-key")
            .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
            .env("CONTEXTSTREAM_PROJECT_ID", PROJECT)
            .env("CONTEXTSTREAM_WATCH", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut server = Self {
            is_an_agents: ["claude-code", "codex-mcp-client"].contains(&client),
            beside: None,
            desk,
            seen,
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            _child: child,
            asked: 0,
            capabilities: Value::Null,
        };
        let who = json!({"name": client, "version": "1.0"});
        if stateless {
            server.beside = Some(json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": who,
                "io.modelcontextprotocol/clientCapabilities": can}));
            let mut said = server.ask("server/discover", json!({})).await;
            server.capabilities = said["capabilities"].take();
            return server;
        }
        let hello =
            json!({"protocolVersion": "2025-11-25", "capabilities": can, "clientInfo": who});
        server.capabilities = server.ask("initialize", hello).await["capabilities"].take();
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        server.say(ready).await;
        server
    }

    async fn say(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.input.write_all(line.as_bytes()).await.unwrap();
        self.input.flush().await.unwrap();
    }

    async fn ask(&mut self, method: &str, mut params: Value) -> Value {
        self.asked += 1;
        let id = self.asked;
        for (key, value) in self
            .beside
            .iter()
            .flat_map(|beside| beside.as_object().unwrap())
        {
            params["_meta"][key] = value.clone();
        }
        self.say(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let answer = async {
            loop {
                let line = self.output.next_line().await.unwrap().expect("an answer");
                let mut message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == json!(id) {
                    assert!(message.get("error").is_none(), "{message}");
                    return message["result"].take();
                }
            }
        };
        let answer = tokio::time::timeout(Duration::from_secs(60), answer).await;
        answer.expect("an answer within a minute")
    }

    /// Calls `tool`, with what the client says beside it.
    async fn call(&mut self, tool: &str, arguments: Value, meta: Value) -> Answer {
        let call = json!({"name": tool, "arguments": arguments, "_meta": meta});
        let answer = self.ask("tools/call", call).await;
        // An agent's client may show its model the fields alone, and the output is in the text.
        if self.is_an_agents {
            assert_eq!(answer.get("structuredContent"), None, "{answer}");
            assert!(!answer.to_string().contains("text_is_the_answer"));
        }
        let texts = answer["content"].as_array().unwrap().iter();
        Answer {
            texts: texts
                .map(|item| item["text"].as_str().unwrap().to_string())
                .collect(),
            fields: answer.get("structuredContent").cloned(),
            is_error: answer["isError"] == json!(true),
        }
    }

    /// The arguments the API was sent and the files the service was sent, both since the last look
    /// at what the stand-ins were sent.
    fn sent(&self) -> (Vec<Value>, Vec<Vec<String>>) {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        let calls = seen.calls.into_iter();
        let arguments = calls.map(|mut call| call["arguments"].take());
        (arguments.collect(), seen.checkouts)
    }
}

#[derive(Debug)]
struct Answer {
    texts: Vec<String>,
    fields: Option<Value>,
    is_error: bool,
}

impl Answer {
    /// The answer is about the checkout `top`: it says so after its own text.
    fn is_about(&self, top: &Path, below: &str) {
        let line = match below {
            "" => format!("[checkout: {}]", top.display()),
            below => format!("[checkout: {}, in {below}]", top.display()),
        };
        assert_eq!(self.texts.last(), Some(&line), "{self:?}");
        if let Some(fields) = &self.fields {
            assert_eq!(fields["checkout"], json!(top), "{self:?}");
        }
    }
}

fn file(name: &str) -> Vec<Vec<String>> {
    vec![vec![name.to_string()]]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_from_claude_code_runs_in_the_checkout_it_names_and_not_without_a_name() {
    for server in Server::both("claude-code").await {
        runs_in_the_checkout_it_names(server).await;
    }
}

async fn runs_in_the_checkout_it_names(mut server: Server) {
    assert_eq!(server.capabilities.get("experimental"), None);
    let listed = server.ask("tools/list", json!({})).await;
    for name in ["check", "verify"] {
        let tools = listed["tools"].as_array().unwrap();
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        let schema = &tool["inputSchema"];
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&json!("cwd")), "{name}: {schema}");
        let asked = schema["properties"]["cwd"]["description"].as_str().unwrap();
        assert!(asked.contains("absolute path"), "{name}: {asked}");
    }

    for (tool, arguments) in [
        ("check", json!({"command": "npm test"})),
        ("check", json!({"command": "npm test", "cwd": "web"})),
        (
            "check",
            json!({"command": "npm test", "cwd": "/no/such/folder"}),
        ),
        ("verify", json!({})),
        ("verify", json!({"cwd": "."})),
    ] {
        let answer = server.call(tool, arguments.clone(), json!({})).await;
        let [text] = &answer.texts[..] else {
            panic!("{arguments}: {answer:?}");
        };
        assert!(text.starts_with(&format!("{tool} was not run: ")), "{text}");
        assert!(text.ends_with(&format!("{ASKS}.")), "{arguments}: {text}");
        assert!(answer.is_error);
        assert_eq!(server.sent(), (vec![], vec![]), "{arguments}");
    }
    assert!(server.seen.lock().unwrap().plans.is_empty());

    let (shop, side) = (server.desk.shop.clone(), server.desk.side.clone());
    for (folder, top, below, new) in [
        (side.clone(), &side, "", "of-the-side.txt"),
        (side.join("web"), &side, "web", "of-the-side.txt"),
        (shop.clone(), &shop, "", "of-the-shop.txt"),
    ] {
        let arguments = json!({"command": "npm test", "cwd": folder});
        let answer = server.call("check", arguments, json!({})).await;
        assert_eq!(answer.texts[0], "12 passed", "{answer:?}");
        assert!(!answer.is_error);
        answer.is_about(top, below);
        // The service is told the folder from the top of the checkout, and none for the top.
        let told = match below {
            "" => json!({"command": "npm test"}),
            below => json!({"command": "npm test", "cwd": below}),
        };
        assert_eq!(server.sent(), (vec![told], file(new)));
    }

    // The whole checkout is verified, and the plan's own folder is one below that.
    for folder in [&side, &side.join("web")] {
        let arguments = json!({"cwd": folder});
        let answer = server.call("verify", arguments, json!({})).await;
        assert!(!answer.is_error, "{answer:?}");
        let line = "\n- `npm test` in web: passed, ran remotely in ";
        assert!(answer.texts[0].contains(line), "{answer:?}");
        answer.is_about(&side, "");
        let changed = server.seen.lock().unwrap().plans[0]["changed_paths"].take();
        assert_eq!(changed, json!(["of-the-side.txt"]));
        let told = json!({"command": "npm test", "cwd": "web"});
        assert_eq!(server.sent(), (vec![told], file("of-the-side.txt")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_of_another_repository_is_of_the_workspace_that_one_is_linked_to() {
    let mut server = Server::new("claude-code", true).await;
    let (home, shop) = (server.desk.home.clone(), server.desk.shop.clone());
    let side = server.desk.side.clone();
    let [theirs, loose] = ["theirs", "loose"].map(|name| {
        let folder = shop.with_file_name(name);
        std::fs::create_dir(&folder).unwrap();
        git(&folder, &["init", "-q", "-b", "main"]);
        git(&folder, &["commit", "-q", "--allow-empty", "-m", "start"]);
        std::fs::write(folder.join("new.txt"), "new\n").unwrap();
        folder
    });
    let fingerprint = ensure_repository_fingerprint(&theirs).unwrap();
    let link = json!({"path": theirs, "workspace_id": THEIR_WORKSPACE, "project_id": THEIR_PROJECT,
        "repository_fingerprint": fingerprint.as_str()});
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    let links = json!({"mappings": [link]}).to_string();
    std::fs::write(home.join(".contextstream/mappings.json"), links).unwrap();

    // One that is linked to nothing has the session's workspace, not its project. (The session has
    // its own only once an `init` has said so, which the question about users goes by.)
    let nobodys = Value::Null;
    for (folder, workspace, project, users_project) in [
        (&shop, WORKSPACE, json!(PROJECT), &nobodys),
        (&side, WORKSPACE, json!(PROJECT), &nobodys),
        (
            &theirs,
            THEIR_WORKSPACE,
            json!(THEIR_PROJECT),
            &json!(THEIR_PROJECT),
        ),
        (&loose, WORKSPACE, Value::Null, &nobodys),
    ] {
        let check = json!({"command": "npm test", "cwd": folder});
        for (tool, arguments) in [("check", check), ("verify", json!({"cwd": folder}))] {
            let answer = server.call(tool, arguments, json!({})).await;
            assert!(!answer.is_error, "{answer:?}");
            answer.is_about(folder, "");
            let seen = std::mem::take(&mut *server.seen.lock().unwrap());
            assert_eq!((seen.calls.len(), seen.users.len()), (1, 1));
            assert_eq!(seen.plans.len(), usize::from(tool == "verify"));
            for asked in seen.calls.iter().chain(&seen.plans).chain(&seen.users) {
                assert_eq!(asked["workspace_id"], workspace, "{tool} {asked}");
            }
            assert!(seen
                .plans
                .iter()
                .all(|asked| asked["project_id"] == project));
            assert_eq!(&seen.users[0]["project_id"], users_project);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_says_from_which_checkout_a_check_comes() {
    for server in Server::both("codex-mcp-client").await {
        says_from_which_checkout_it_comes(server).await;
    }
}

async fn says_from_which_checkout_it_comes(mut server: Server) {
    let asked = &server.capabilities["experimental"];
    assert_eq!(asked, &json!({"codex/sandbox-state-meta": {}}));
    let (shop, side) = (server.desk.shop.clone(), server.desk.side.clone());
    let from = |folder: &Path| json!({"codex/sandbox-state-meta": {"sandboxCwd": folder}});
    let check = json!({"command": "npm test"});

    for (tool, folder, top, new) in [
        ("check", &side, &side, "of-the-side.txt"),
        ("check", &side.join("web"), &side, "of-the-side.txt"),
        ("verify", &side, &side, "of-the-side.txt"),
        ("check", &shop, &shop, "of-the-shop.txt"),
    ] {
        let arguments = match tool {
            "verify" => json!({}),
            _ => check.clone(),
        };
        let answer = server.call(tool, arguments, from(folder)).await;
        assert!(!answer.is_error, "{answer:?}");
        answer.is_about(top, "");
        assert_eq!(
            server.sent().1,
            file(new),
            "{tool} from {}",
            folder.display()
        );
    }
    // What the call itself names counts before that.
    let named = json!({"command": "npm test", "cwd": side});
    let answer = server.call("check", named, from(&shop)).await;
    answer.is_about(&side, "");
    assert_eq!(server.sent().1, file("of-the-side.txt"));

    // An older Codex says nothing: with two checkouts nobody knows which is meant.
    let answer = server.call("check", check, json!({})).await;
    assert!(answer.is_error, "{answer:?}");
    assert!(
        answer.texts[0].contains("more than one on this machine"),
        "{answer:?}"
    );
    assert!(answer.texts[0].contains(ASKS), "{answer:?}");
    assert_eq!(server.sent(), (vec![], vec![]));
}

/// It is asked before the server knows the session's folder too, which its roots may say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_is_asked_for_its_folder_wherever_the_server_was_started() {
    for stateless in [false, true] {
        let started = |client: &'static str| {
            let can = json!({"roots": {}});
            Server::started(client, stateless, |desk| desk.home.clone(), can)
        };
        let asked = &started("codex-mcp-client").await.capabilities["experimental"];
        assert_eq!(asked, &json!({"codex/sandbox-state-meta": {}}));
        let nobody = started("claude-code").await.capabilities;
        assert_eq!(nobody.get("experimental"), None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_client_is_served_as_before_while_there_is_one_checkout() {
    let mut server = Server::new("some-editor", true).await;
    assert_eq!(server.capabilities.get("experimental"), None);
    let side = server.desk.side.clone();
    let shop = server.desk.shop.clone();
    git(
        &shop,
        &["worktree", "remove", "--force", side.to_str().unwrap()],
    );
    for (cwd, below) in [(json!(null), ""), (json!("web"), "web"), (json!(shop), "")] {
        let arguments = json!({"command": "npm test", "cwd": cwd});
        let answer = server.call("check", arguments, json!({})).await;
        assert!(!answer.is_error, "{answer:?}");
        answer.is_about(&shop, below);
        assert_eq!(server.sent().1, file("of-the-shop.txt"), "{cwd}");
    }
}

/// `Server::call` looks for the fields, which only a program gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_model_reads_the_output_and_a_program_gets_the_fields_too() {
    let why = "check has no remote result: the remote machine can't stand in for this one (the session runs Node 26 and this host runs Node 22). Run it yourself: npm run elsewhere";
    for (client, stateless) in [
        ("claude-code", false),
        ("claude-code", true),
        ("codex-mcp-client", true),
        ("some-editor", false),
        ("some-editor", true),
    ] {
        let mut server = Server::new(client, stateless).await;
        let side = server.desk.side.clone();
        for (command, text, fields) in [
            (
                "npm test",
                "12 passed",
                json!({"ran": true, "exit": 0, "checkout": side}),
            ),
            (
                FAILS,
                "1 failed: the sum is wrong",
                json!({"ran": true, "exit": 1, "checkout": side}),
            ),
            (
                DECLINED,
                why,
                json!({"ran": false, "reason": why, "checkout": side,
                    "refused_code": "node_version_mismatch", "refused_class": "session", "declined_reason":
                    "the session runs Node 26 and this host runs Node 22, so it runs in the session"}),
            ),
        ] {
            let arguments = json!({"command": command, "cwd": side});
            let answer = server.call("check", arguments, json!({})).await;
            assert_eq!(answer.texts[0], text, "{client}: {answer:?}");
            assert_eq!(answer.is_error, command != "npm test", "{answer:?}");
            answer.is_about(&side, "");
            assert_eq!(answer.fields, (client == "some-editor").then_some(fields));
        }
        // The same of a call that names no folder here.
        let arguments = json!({"command": "npm test", "cwd": "/no/such/folder"});
        let answer = server.call("check", arguments, json!({})).await;
        let reason = &answer.texts[0];
        assert!(reason.contains("there is no folder /no/such/folder"));
        let fields = json!({"ran": false, "reason": reason});
        assert_eq!(answer.fields, (client == "some-editor").then_some(fields));
        // And of what `verify` ran.
        let answer = server.call("verify", json!({"cwd": side}), json!({})).await;
        assert!(answer.texts[0].contains("- `npm test` in web: passed"));
        let ran = answer.fields.map(|fields| fields["ran_remotely"].clone());
        assert_eq!(ran, (client == "some-editor").then_some(json!(true)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_of_a_folder_where_contextstream_is_off_is_refused_and_sends_nothing() {
    let mut server = Server::new("claude-code", true).await;
    let kept = server.desk.home.join(".contextstream");
    std::fs::create_dir_all(&kept).unwrap();
    let side = server.desk.side.clone();
    let off = json!({"version": 1, "folders": [{"path": side, "state": "off"}]});
    std::fs::write(kept.join("active.json"), off.to_string()).unwrap();
    for tool in ["check", "verify"] {
        let arguments = json!({"command": "npm test", "cwd": side.join("web")});
        let answer = server.call(tool, arguments, json!({})).await;
        assert!(answer.is_error, "{answer:?}");
        assert!(answer.texts[0].starts_with("ContextStream is off in this folder."));
    }
    assert_eq!(server.sent(), (vec![], vec![]));
    let shop = json!({"command": "npm test", "cwd": server.desk.shop});
    assert!(!server.call("check", shop, json!({})).await.is_error);
}
