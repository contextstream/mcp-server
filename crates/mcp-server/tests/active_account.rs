//! A machine that has not chosen where ContextStream is on follows the
//! account's choice. The built program against a temporary home folder and
//! a local stub in place of the API.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FINGERPRINT: &str = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const ROUTE: &str = "/api/v1/users/me/active";

/// A local API. It answers the route of the account's choice with what the
/// test set, and everything else with 404. It keeps every request line.
struct Api {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
    answer: Arc<Mutex<(u16, String)>>,
}

impl Api {
    fn new(status: u16, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let answer = Arc::new(Mutex::new((status, body.to_string())));
        let (seen, given) = (asked.clone(), answer.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (seen, given) = (seen.clone(), given.clone());
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let text = String::from_utf8_lossy(&request).to_string();
                    let line = text.lines().next().unwrap_or("").to_string();
                    let (status, body) = if line.contains(ROUTE) {
                        given.lock().unwrap().clone()
                    } else {
                        (404, "{}".to_string())
                    };
                    seen.lock().unwrap().push(line);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                });
            }
        });
        Self { url, asked, answer }
    }

    /// The API of an account that chose `active` (`null`: never chose).
    fn choosing(active: Value) -> Self {
        Self::new(200, &Self::body(active))
    }

    fn body(active: Value) -> String {
        let effective = active.as_str().unwrap_or("everywhere").to_string();
        json!({"success": true, "data": {"active": active, "effective": effective, "updated_at": null}})
            .to_string()
    }

    fn choose(&self, active: Value) {
        *self.answer.lock().unwrap() = (200, Self::body(active));
    }

    /// How often the account's choice was asked for.
    fn asked_for_the_choice(&self) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(ROUTE))
            .count()
    }

    fn requests(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

struct Machine {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(base.join("home/.contextstream")).unwrap();
        let machine = Self { _temp: temp, base };
        std::fs::create_dir_all(machine.plain().join(".git")).unwrap();
        std::fs::create_dir_all(machine.project().join(".git")).unwrap();
        let linked = machine.linked();
        std::fs::create_dir_all(linked.join(".git/contextstream")).unwrap();
        std::fs::create_dir_all(linked.join(".contextstream")).unwrap();
        std::fs::write(linked.join(".git/contextstream/repository-id"), FINGERPRINT).unwrap();
        std::fs::write(
            linked.join(".contextstream/config.json"),
            json!({
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "project_name": "app",
                "checkout_root": linked,
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        )
        .unwrap();
        machine
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    /// Linked to a project: on under either setting.
    fn linked(&self) -> PathBuf {
        self.base.join("work/app")
    }

    /// A checkout linked to nothing: off under `projects`.
    fn plain(&self) -> PathBuf {
        self.base.join("work/tool")
    }

    /// A checkout linked to nothing in the home folder, where the person
    /// works: off under `projects`, and offered to be turned on. A checkout
    /// in a temporary folder, as [`Machine::plain`] is, is a throwaway one,
    /// which gets no offer.
    fn project(&self) -> PathBuf {
        self.home().join("code/tool")
    }

    fn active_file(&self) -> PathBuf {
        self.home().join(".contextstream/active.json")
    }

    fn list(&self) -> Value {
        std::fs::read_to_string(self.active_file())
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap_or(Value::Null)
    }

    fn account_file(&self) -> PathBuf {
        self.home().join(".contextstream/active-account.json")
    }

    /// The account's choice as this machine keeps it; `null` without one.
    fn account(&self) -> Value {
        std::fs::read_to_string(self.account_file())
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap_or(Value::Null)
    }

    /// The program's own record beside it (not part of the contract).
    fn state_file(&self) -> PathBuf {
        self.home().join(".contextstream/active-account-state.json")
    }

    fn state(&self) -> Value {
        std::fs::read_to_string(self.state_file())
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or(Value::Null)
    }

    fn command(&self, cwd: &Path, args: &[&str], api: Option<&Api>) -> Command {
        let home = self.home();
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1");
        match api {
            // Signed in, to the stub.
            Some(api) => command
                .env("CONTEXTSTREAM_API_URL", &api.url)
                .env("CONTEXTSTREAM_API_KEY", "test-key"),
            // No credentials: nothing is asked of anyone.
            None => command.env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9"),
        };
        command
    }

    fn run(&self, cwd: &Path, args: &[&str], api: Option<&Api>) -> Output {
        self.command(cwd, args, api)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn where_json(&self, cwd: &Path, api: Option<&Api>) -> Value {
        let output = self.run(cwd, &["where", "--json"], api);
        assert!(output.status.success(), "{}", text(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn where_lines(&self, cwd: &Path, api: Option<&Api>) -> Vec<String> {
        let output = self.run(cwd, &["where"], api);
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout).lines().map(str::to_string).collect()
    }

    /// Run `hook <name>` as an editor does, for a session in `cwd`.
    fn hook(&self, cwd: &Path, name: &str, api: Option<&Api>) -> String {
        let input = json!({
            "session_id": "11111111-2222-4333-8444-555555555555",
            "transcript_path": cwd.join("transcript.jsonl"),
            "cwd": cwd,
            "hook_event_name": "SessionStart",
            "source": "startup",
        })
        .to_string();
        let mut child = self
            .command(cwd, &["hook", name], api)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        text(&child.wait_with_output().unwrap().stdout)
    }

    /// What a session start in `cwd` tells the person only, if anything.
    fn session_start_message(&self, cwd: &Path, api: Option<&Api>) -> Option<String> {
        let out = self.hook(cwd, "session-start", api);
        let answer: Value = serde_json::from_str(out.trim()).unwrap_or(Value::Null);
        answer["systemMessage"].as_str().map(str::to_string)
    }

    /// Wait for the process a session start left behind to have kept the
    /// account's `projects` and the line for the person. That session start
    /// may have told it already (`told`): the process can be done before
    /// the hook ends.
    fn wait_for_the_session_starts_refresh(&self, told: bool) {
        wait_until("the session start's refresh", || {
            self.account()["active"] == "projects"
                && (told || self.state()["notice"]["setting"] == "projects")
        });
    }
}

/// Whether a session start's line for the person is the change of the
/// account's choice.
fn told_of_the_change(message: Option<String>) -> bool {
    message.is_some_and(|message| message.contains("follows your account's choice"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

/// The permission bits of `path`.
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waited 30 s for {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_machine_that_has_not_chosen_follows_the_accounts_choice_and_where_says_so() {
    let machine = Machine::new();
    let api = Api::choosing(json!("projects"));
    let (plain, linked) = (machine.plain(), machine.linked());

    let json = machine.where_json(&plain, Some(&api));
    assert_eq!(json["state"], "off");
    assert_eq!(json["reason"], "setting_projects");
    assert_eq!(json["setting"], "projects");
    assert_eq!(json["setting_source"], "account");
    assert_eq!(json["setting_explicit"], false);
    assert_eq!(json["account"]["active"], "projects");
    let read_at = json["account"]["read_at"].as_str().expect("a read time");
    assert!(
        chrono::DateTime::parse_from_rfc3339(read_at).is_ok(),
        "{read_at}"
    );
    // Kept in a file of its own. This machine's list is not written.
    assert_eq!(
        machine.account(),
        json!({"version": 1, "active": "projects", "read_at": read_at})
    );
    assert!(!machine.active_file().exists());

    let lines = machine.where_lines(&plain, Some(&api));
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        lines[0].ends_with(
            "it is not linked to a project, and your account has ContextStream on only in projects, and this machine follows it."
        ),
        "{lines:?}"
    );
    assert!(
        lines[2]
            .starts_with("Setting: on only in your projects, your account's choice (last read ")
            && lines[2].contains("this machine has not chosen")
            && lines[2].contains("contextstream-mcp configure --active"),
        "{lines:?}"
    );
    // A linked folder is on under the account's projects.
    let json = machine.where_json(&linked, Some(&api));
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("on"), Some("linked_project"))
    );
    assert_eq!(json["setting_source"], "account");

    // The person is told once, at the next session start, and only they
    // are: here in a folder the change turned off.
    let message = machine
        .session_start_message(&plain, Some(&api))
        .expect("a line for the person");
    assert!(
        message
            .contains("this machine now follows your account's choice, on only in your projects"),
        "{message}"
    );
    assert!(
        message.ends_with("contextstream-mcp configure --active everywhere"),
        "{message}"
    );
    assert_eq!(message.lines().count(), 1, "{message}");
    // The next one tells them, once, how to turn it on in a checkout of
    // theirs (a session start says one line at most), and the one after
    // says nothing.
    let project = machine.project();
    assert_eq!(
        machine
            .session_start_message(&project, Some(&api))
            .as_deref(),
        Some("ContextStream is off in this folder. Turn it on: contextstream-mcp on")
    );
    assert_eq!(machine.hook(&project, "session-start", Some(&api)), "{}\n");

    // The account's everywhere: on, by the account's choice. This machine
    // itself has still not decided, and the connect-time header says so.
    api.choose(json!("everywhere"));
    let json = machine.where_json(&plain, Some(&api));
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("on"), Some("setting_everywhere"))
    );
    assert_eq!(json["setting_source"], "account");
    assert_eq!(json["setting_explicit"], false);
    assert!(
        json["summary"].as_str().unwrap().ends_with(
            "your account has ContextStream on everywhere, and this machine follows it."
        ),
        "{json}"
    );
    let headers: Value =
        serde_json::from_str(machine.hook(&plain, "mcp-headers", Some(&api)).trim()).unwrap();
    assert_eq!(headers["x-contextstream-active"], "default", "{headers}");

    // The account has no choice any more: the file goes, and the default
    // applies.
    api.choose(Value::Null);
    let json = machine.where_json(&plain, Some(&api));
    assert_eq!(json["setting_source"], "default");
    assert_eq!(json.get("account"), None);
    assert!(!machine.account_file().exists());
    assert!(!machine.active_file().exists());

    // This machine chooses for itself: that wins, and the account's choice
    // is still shown beside it.
    api.choose(json!("projects"));
    let output = machine.run(&plain, &["configure", "--active", "everywhere"], Some(&api));
    assert!(output.status.success(), "{}", text(&output.stderr));
    let json = machine.where_json(&plain, Some(&api));
    assert_eq!(json["state"], "on");
    assert_eq!(json["setting"], "everywhere");
    assert_eq!(json["setting_source"], "machine");
    assert_eq!(json["setting_explicit"], true);
    assert_eq!(json["account"]["active"], "projects");
    let lines = machine.where_lines(&plain, Some(&api));
    assert!(
        lines[2].starts_with(
            "Setting: on everywhere, chosen on this machine. (Your account's choice, last read "
        ) && lines[2].ends_with(
            ": on only in your projects.) To follow your account's choice instead: contextstream-mcp configure --active account"
        ),
        "{lines:?}"
    );
    let headers: Value =
        serde_json::from_str(machine.hook(&plain, "mcp-headers", Some(&api)).trim()).unwrap();
    assert_eq!(headers["x-contextstream-active"], "on", "{headers}");
    // Nothing more to tell: the setting in effect is this machine's own.
    assert_eq!(machine.session_start_message(&plain, None), None);
}

#[test]
fn unknown_keys_survive_on_off_and_configure_and_the_account_file_is_only_read() {
    let machine = Machine::new();
    let plain = machine.plain();
    // An `account` key in the list is not the account's choice: it is kept
    // like any key this version does not know, and decides nothing.
    let stale = json!({"active": "projects", "read_at": "2026-12-01T10:00:00Z"});
    let offers = json!({"declined": ["/somewhere"], "version": 3});
    let noted =
        json!({"path": "/elsewhere/client", "state": "off", "note": "kept <as it is> & whole"});
    std::fs::write(
        machine.active_file(),
        json!({"version": 1, "account": stale, "offers": offers, "folders": [noted], "zeta": 7})
            .to_string(),
    )
    .unwrap();
    let kept = |after: &str| {
        let list = machine.list();
        assert_eq!(list["account"], stale, "{after}: {list}");
        assert_eq!(list["offers"], offers, "{after}: {list}");
        assert_eq!(list["zeta"], 7, "{after}: {list}");
        assert_eq!(list["folders"][0], noted, "{after}: {list}");
    };
    let json = machine.where_json(&plain, None);
    assert_eq!(
        (json["state"].as_str(), json["setting_source"].as_str()),
        (Some("on"), Some("default"))
    );

    // No credentials: nothing is asked, and the account file as it is
    // decides.
    let choice = r#"{"version":1,"active":"everywhere","read_at":"2026-12-17T10:00:00Z"}"#;
    std::fs::write(machine.account_file(), choice).unwrap();
    assert_eq!(
        machine.where_json(&plain, None)["setting_source"],
        "account"
    );
    kept("where");

    let output = machine.run(&plain, &["off"], None);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(machine.list()["folders"][1]["state"], "off");
    kept("off");

    let output = machine.run(&plain, &["on"], None);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(machine.where_json(&plain, None)["state"], "on");
    kept("on");

    let output = machine.run(&plain, &["configure", "--active", "projects"], None);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(machine.list()["active"], "projects");
    kept("configure --active");
    assert_eq!(
        machine.where_json(&plain, None)["setting_source"],
        "machine"
    );
    assert_eq!(
        std::fs::read_to_string(machine.account_file()).unwrap(),
        choice
    );
}

#[test]
fn an_account_file_that_cannot_be_read_counts_as_never_read_not_as_off() {
    let machine = Machine::new();
    let plain = machine.plain();
    std::fs::write(machine.account_file(), r#"{"version":1,"active":"proj"#).unwrap();
    let json = machine.where_json(&plain, None);
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("on"), Some("setting_everywhere"))
    );
    assert_eq!(json["setting_source"], "default");
    assert_eq!(json.get("account"), None);

    // The next answer of the API takes its place.
    let api = Api::choosing(json!("projects"));
    let json = machine.where_json(&plain, Some(&api));
    assert_eq!(
        (json["state"].as_str(), json["setting_source"].as_str()),
        (Some("off"), Some("account"))
    );
    assert_eq!(machine.account()["active"], "projects");
}

#[test]
fn a_refresh_never_writes_the_list_and_every_file_is_the_persons_alone() {
    use std::os::unix::fs::MetadataExt;
    let machine = Machine::new();
    let api = Api::choosing(json!("everywhere"));
    let (plain, linked) = (machine.plain(), machine.linked());

    // The person's own command writes the list and its record of changes.
    let output = machine.run(&plain, &["off"], None);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let audit = machine.home().join(".contextstream/active-audit.json");
    assert_eq!(mode(&machine.active_file()), 0o600);
    assert_eq!(mode(&audit), 0o600);
    let list = std::fs::read(machine.active_file()).unwrap();
    let inode = std::fs::metadata(machine.active_file()).unwrap().ino();
    let audit_bytes = std::fs::read(&audit).unwrap();

    // Refreshes by commands and after a session start, each changing the
    // account's choice.
    machine.where_json(&plain, Some(&api));
    assert_eq!(machine.account()["active"], "everywhere");
    api.choose(json!("projects"));
    let told = told_of_the_change(machine.session_start_message(&linked, Some(&api)));
    machine.wait_for_the_session_starts_refresh(told);
    assert_eq!(api.asked_for_the_choice(), 2);

    // The list and its record are the very files the person's command
    // wrote, byte for byte.
    assert_eq!(std::fs::read(machine.active_file()).unwrap(), list);
    assert_eq!(
        std::fs::metadata(machine.active_file()).unwrap().ino(),
        inode
    );
    assert_eq!(std::fs::read(&audit).unwrap(), audit_bytes);
    assert_eq!(mode(&machine.account_file()), 0o600);
    assert_eq!(mode(&machine.state_file()), 0o600);
    // Nothing is left half written beside them.
    let mut names: Vec<String> = std::fs::read_dir(machine.home().join(".contextstream"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("active"))
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "active-account-state.json",
            "active-account.json",
            "active-audit.json",
            "active.json"
        ]
    );
}

#[test]
fn with_an_unreadable_list_no_setting_is_stated() {
    let machine = Machine::new();
    let api = Api::choosing(json!("projects"));
    std::fs::write(machine.active_file(), "{ nope").unwrap();

    let json = machine.where_json(&machine.plain(), Some(&api));
    assert_eq!(json["state"], "off");
    assert_eq!(json["reason"], "list_unreadable");
    // Present and null: not known, and not `everywhere`.
    assert_eq!(json.get("setting"), Some(&Value::Null));
    assert_eq!(json.get("setting_source"), Some(&Value::Null));
    assert_eq!(json["setting_explicit"], false);
    // The account's choice is shown as the account's, not as the setting.
    assert_eq!(json["account"]["active"], "projects");

    let lines = machine.where_lines(&machine.plain(), Some(&api));
    assert_eq!(
        lines[2],
        "Setting: not known, because this machine's active.json cannot be read."
    );
    let said = lines.join("\n");
    assert!(!said.contains("everywhere"), "{said}");
    assert!(!said.contains("only in"), "{said}");
    // The file is the person's to fix: it is left exactly as it is.
    assert_eq!(
        std::fs::read_to_string(machine.active_file()).unwrap(),
        "{ nope"
    );
}

#[test]
fn an_api_without_the_route_changes_nothing_and_says_nothing() {
    for (status, body) in [
        (404, r#"{"success":false,"error":{"message":"Not found"}}"#),
        (
            401,
            r#"{"success":false,"error":{"message":"Unauthorized"}}"#,
        ),
    ] {
        let machine = Machine::new();
        let api = Api::new(status, body);
        let output = machine.run(&machine.plain(), &["where"], Some(&api));
        assert!(output.status.success());
        assert_eq!(text(&output.stderr), "", "{status}");
        let lines: Vec<String> = text(&output.stdout).lines().map(str::to_string).collect();
        assert_eq!(
            lines[2],
            "Setting: on everywhere, the default: this machine has not chosen, and no choice of your account is known here.",
            "{status}"
        );
        assert_eq!(api.asked_for_the_choice(), 1, "{status}");
        assert!(!machine.active_file().exists(), "{status}");
        assert!(!machine.account_file().exists(), "{status}");
        assert!(!machine.state_file().exists(), "{status}");
    }
}

#[test]
fn a_session_start_in_an_on_folder_asks_beside_the_hook_at_most_once_in_six_hours() {
    let machine = Machine::new();
    let api = Api::choosing(json!("projects"));
    let (plain, linked) = (machine.plain(), machine.linked());

    // The first session start, in a folder that is on: the process it
    // leaves behind asks, and keeps the answer.
    let first = machine.session_start_message(&linked, Some(&api));
    machine.wait_for_the_session_starts_refresh(told_of_the_change(first.clone()));
    assert_eq!(api.asked_for_the_choice(), 1);
    assert!(!machine.active_file().exists());
    assert_eq!(machine.where_json(&plain, None)["state"], "off");
    assert_eq!(
        machine.where_json(&plain, None)["setting_source"],
        "account"
    );

    // The next ones do not ask again, in a folder that is on or off, and
    // the person is told of the change exactly once.
    let second = machine.session_start_message(&linked, Some(&api));
    let third = machine.session_start_message(&plain, Some(&api));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(api.asked_for_the_choice(), 1);
    let told: Vec<String> = [first, second, third]
        .into_iter()
        .flatten()
        .filter(|message| told_of_the_change(Some(message.clone())))
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].lines().count(), 1, "{told:?}");
}

#[test]
fn a_session_start_in_an_off_folder_asks_nothing() {
    let machine = Machine::new();
    let api = Api::choosing(json!("everywhere"));
    std::fs::write(
        machine.active_file(),
        json!({"version": 1, "active": "projects", "folders": []}).to_string(),
    )
    .unwrap();
    let before = std::fs::read_to_string(machine.active_file()).unwrap();
    // A checkout: the person alone is told, once, how to turn it on.
    let answer: Value = serde_json::from_str(
        machine
            .hook(&machine.project(), "session-start", Some(&api))
            .trim(),
    )
    .unwrap();
    assert_eq!(
        answer,
        json!({"systemMessage": "ContextStream is off in this folder. Turn it on: contextstream-mcp on"})
    );
    assert_eq!(
        machine.hook(&machine.project(), "session-start", Some(&api)),
        "{}\n"
    );
    // A detached process would ask a moment later.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(api.requests(), 0);
    assert_eq!(
        std::fs::read_to_string(machine.active_file()).unwrap(),
        before
    );
    assert!(!machine.account_file().exists());
    assert!(!machine.state_file().exists());
}

#[test]
fn doctor_reports_the_setting_its_source_and_the_accounts_choice() {
    let machine = Machine::new();
    let api = Api::choosing(json!("projects"));
    let output = machine.run(&machine.plain(), &["doctor", "--json"], Some(&api));
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", text(&output.stderr)));
    let active = &report["active"];
    assert_eq!(active["setting"], "projects", "{active}");
    assert_eq!(active["setting_source"], "account", "{active}");
    assert_eq!(active["account"]["active"], "projects", "{active}");
    assert!(active["account"]["read_at"].is_string(), "{active}");
    assert!(
        active["summary"]
            .as_str()
            .unwrap()
            .starts_with("Setting: on only in your projects, your account's choice (last read "),
        "{active}"
    );

    // The same in the text report, in its section.
    let output = machine.run(&machine.plain(), &["doctor"], Some(&api));
    let said = text(&output.stdout);
    let section = said
        .split_once("WHERE CONTEXTSTREAM IS ON")
        .map(|(_, section)| section)
        .unwrap_or_else(|| panic!("{said}"));
    assert!(
        section
            .trim_start()
            .starts_with("Setting: on only in your projects, your account's choice (last read "),
        "{said}"
    );
}
