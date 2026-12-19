//! Tests of `old_keys`, each in a home of its own under a temporary folder.
//! The keys are made up; none of them is ever printed or stored.

use super::*;
use std::ffi::OsString;

const OLD: &str = "csk_test_old_key_0000000000000000";
const SAVED: &str = "csk_test_saved_key_1111111111111111";
const OTHER: &str = "csk_test_other_key_2222222222222222";
const GATEWAY: &str = "https://mcp.contextstream.io/mcp?default_context_mode=fast";
const WORKSPACE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const USER_WORKSPACE: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

/// The variables a test sets or clears, back as they were when it ends.
const VARIABLES: [&str; 8] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "CONTEXTSTREAM_API_KEY",
    "CONTEXTSTREAM_API_URL",
    "CONTEXTSTREAM_MCP_HTTP_URL",
    "CLAUDE_CODE_MCP_SERVER_URL",
    "CONTEXTSTREAM_HOOK_ARGS",
    "GIT_CONFIG_NOSYSTEM",
];

/// A home of its own for one test, with the process environment locked.
struct Home {
    path: PathBuf,
    previous: Vec<(&'static str, Option<OsString>)>,
    _temp: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Home {
    fn new() -> Self {
        let lock = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().canonicalize().expect("canonical home");
        let previous = VARIABLES
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        for name in VARIABLES {
            std::env::remove_var(name);
        }
        std::env::set_var("HOME", &path);
        std::env::set_var("XDG_CONFIG_HOME", path.join(".config"));
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        Self {
            path,
            previous,
            _temp: temp,
            _lock: lock,
        }
    }

    fn set(&self, name: &'static str, value: &str) {
        assert!(VARIABLES.contains(&name), "{name} is not restored");
        std::env::set_var(name, value);
    }

    fn save_key(&self, key: &str) {
        write_json(
            &self.path.join(".contextstream/credentials.json"),
            &json!({ "api_key": key }),
        );
    }

    /// The managed binary the helper line names (a stand-in: never run).
    fn managed_binary(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = crate::setup::hooks::managed_binary_path();
        assert!(path.starts_with(&self.path));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn folder(&self, relative: &str) -> PathBuf {
        let path = self.path.join(relative);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn repository(&self, relative: &str) -> PathBuf {
        let path = self.folder(relative);
        git(&path, &["init", "-q"]);
        path
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        for (name, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn write_json(path: &Path, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(value).unwrap()),
    )
    .unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?} failed");
}

fn commit_all(dir: &Path) {
    git(dir, &["add", "-A", "-f", "."]);
    git(dir, &["commit", "-q", "-m", "test"]);
}

fn hosted_entry(key: &str) -> Value {
    json!({
        "type": "http",
        "url": GATEWAY,
        "headers": {
            "X-ContextStream-API-Key": key,
            "X-ContextStream-Workspace-Id": WORKSPACE
        }
    })
}

fn project_config(key: &str) -> Value {
    json!({ "mcpServers": { "contextstream": hosted_entry(key) } })
}

/// No key, nor a recognizable part of one, is in `text`.
fn assert_no_key(text: &str) {
    for key in [OLD, SAVED, OTHER] {
        assert!(!text.contains(key), "a key is in: {text}");
        assert!(!text.contains(&key[9..]), "part of a key is in: {text}");
    }
}

fn header_key(entry: &Value) -> Option<&str> {
    entry["headers"][HEADER_API_KEY].as_str()
}

#[test]
fn the_helper_sends_the_saved_key_only_when_its_line_asks_and_only_to_the_gateway() {
    let home = Home::new();
    home.save_key(SAVED);
    let sent = || {
        let mut body = json!({ "X-ContextStream-Client-Session": "session-id" });
        add_saved_key(&mut body);
        assert_eq!(body["X-ContextStream-Client-Session"], "session-id");
        body.get(HEADER_API_KEY)
            .and_then(Value::as_str)
            .map(String::from)
    };

    home.set("CLAUDE_CODE_MCP_SERVER_URL", GATEWAY);
    assert_eq!(sent(), None, "a line without the word sends no key");
    home.set("CONTEXTSTREAM_HOOK_ARGS", SEND_SAVED_KEY);
    assert_eq!(sent().as_deref(), Some(SAVED));
    // The saved key, as the entry holds it: not a key the editor runs with.
    home.set("CONTEXTSTREAM_API_KEY", OTHER);
    assert_eq!(sent().as_deref(), Some(SAVED));
    std::env::remove_var("CONTEXTSTREAM_API_KEY");

    home.set(
        "CLAUDE_CODE_MCP_SERVER_URL",
        "https://gateway.example.test/mcp",
    );
    assert_eq!(sent(), None, "never to a server a project config names");
    home.set(
        "CONTEXTSTREAM_MCP_HTTP_URL",
        "https://gateway.example.test/mcp/",
    );
    assert_eq!(
        sent().as_deref(),
        Some(SAVED),
        "the gateway this machine names"
    );

    home.set("CLAUDE_CODE_MCP_SERVER_URL", GATEWAY);
    home.set("CONTEXTSTREAM_API_URL", "https://api.example.test");
    assert_eq!(
        sent(),
        None,
        "a key of another API never goes to the hosted gateway"
    );

    // Live progress off: the helper prints `{}`, and the key goes in it.
    std::env::remove_var("CONTEXTSTREAM_API_URL");
    let mut off = json!({});
    add_saved_key(&mut off);
    assert_eq!(off, json!({ HEADER_API_KEY: SAVED }));
}

#[test]
fn claude_codes_user_entry_keeps_its_key_and_its_helper_sends_the_saved_one_under_that_name() {
    let home = Home::new();
    home.save_key(SAVED);
    let managed = home.managed_binary();
    let line = headers_helper_line(&managed.to_string_lossy(), cfg!(windows));
    let mut entry = hosted_entry(SAVED);
    entry[HEADERS_HELPER_FIELD] = json!(line);

    let shaped = user_entry_form(&entry, Some(SAVED)).expect("the line asks for the saved key");
    assert_eq!(
        header_key(&shaped),
        Some(SAVED),
        "the entry's own key stays, for a helper that sends none"
    );
    assert_eq!(shaped["headers"], entry["headers"], "everything else stays");
    let sending = format!("{line} {SEND_SAVED_KEY}");
    assert_eq!(shaped[HEADERS_HELPER_FIELD], json!(sending));
    assert!(is_managed_headers_helper(&sending));
    assert!(!is_managed_headers_helper(&format!("{line} --other")));
    assert_eq!(user_entry_form(&shaped, Some(SAVED)), None, "already so");

    // A helper found on the PATH may ask too: an older copy sends no key,
    // and the entry's own is sent.
    let mut bare = entry.clone();
    bare[HEADERS_HELPER_FIELD] = json!("contextstream-mcp hook mcp-headers");
    assert_eq!(
        user_entry_form(&bare, Some(SAVED)).unwrap()[HEADERS_HELPER_FIELD],
        json!(format!(
            "contextstream-mcp hook mcp-headers {SEND_SAVED_KEY}"
        ))
    );

    // The gateway this machine names takes the saved key too; another does not.
    let mut custom = entry.clone();
    custom["url"] = json!("https://gateway.example.test/mcp");
    assert_eq!(user_entry_form(&custom, Some(SAVED)), None);
    home.set(
        "CONTEXTSTREAM_MCP_HTTP_URL",
        "https://gateway.example.test/mcp",
    );
    assert!(user_entry_form(&custom, Some(SAVED)).is_some());
    std::env::remove_var("CONTEXTSTREAM_MCP_HTTP_URL");

    // Another account's key, kept on purpose: it stays, and the helper
    // stops sending the saved key over it.
    let mut kept = shaped.clone();
    kept["headers"][HEADER_API_KEY] = json!(OTHER);
    let kept = user_entry_form(&kept, Some(SAVED)).expect("the word goes");
    assert_eq!(header_key(&kept), Some(OTHER));
    assert_eq!(kept[HEADERS_HELPER_FIELD], json!(line));

    // The helper's header would be sent in place of, or beside, a key held
    // any other way: a key held by reference, a bearer token, the header
    // spelled otherwise, and no key at all (a sign-in).
    let mut reference = entry.clone();
    reference["headers"][HEADER_API_KEY] = json!("${CONTEXTSTREAM_API_KEY}");
    let mut bearer = entry.clone();
    let headers = bearer["headers"].as_object_mut().unwrap();
    headers.remove(HEADER_API_KEY);
    headers.insert("Authorization".into(), json!(format!("Bearer {SAVED}")));
    let mut lower = entry.clone();
    let headers = lower["headers"].as_object_mut().unwrap();
    headers.remove(HEADER_API_KEY);
    headers.insert(HEADER_API_KEY.to_ascii_lowercase(), json!(SAVED));
    let mut signed_in = entry.clone();
    signed_in["headers"]
        .as_object_mut()
        .unwrap()
        .remove(HEADER_API_KEY);
    for other in [reference, bearer, lower, signed_in] {
        assert_eq!(user_entry_form(&other, Some(SAVED)), None, "{other}");
        let mut asking = other.clone();
        asking[HEADERS_HELPER_FIELD] = json!(sending);
        assert_eq!(
            user_entry_form(&asking, Some(SAVED)).unwrap()[HEADERS_HELPER_FIELD],
            json!(line),
            "{other}"
        );
    }

    // No saved key: nothing to send.
    assert_eq!(user_entry_form(&entry, None), None);
}

#[test]
fn setup_writes_claude_codes_user_entry_with_its_key_and_a_helper_that_sends_the_saved_one() {
    let home = Home::new();
    home.save_key(SAVED);
    home.managed_binary();
    let claude = home.path.join(".claude.json");
    write_json(&claude, &json!({ "numStartups": 1 }));

    write_mcp_config_with_remote_auth(
        &Editor::ClaudeCode,
        SAVED,
        Some(WORKSPACE),
        None,
        None,
        None,
        Some(SAVED),
    )
    .expect("write Claude Code's user entry");

    let entry = read_json(&claude)["mcpServers"]["contextstream"].clone();
    assert_eq!(entry["type"], "http");
    assert_eq!(header_key(&entry), Some(SAVED));
    assert_eq!(entry["headers"]["X-ContextStream-Workspace-Id"], WORKSPACE);
    assert!(entry[HEADERS_HELPER_FIELD]
        .as_str()
        .is_some_and(|line| line.ends_with(&format!("hook mcp-headers {SEND_SAVED_KEY}"))));
    assert_eq!(read_json(&claude)["numStartups"], 1);
}

#[test]
fn a_new_saved_key_takes_the_old_ones_place_wherever_it_was_held_exactly() {
    let home = Home::new();
    home.save_key(OLD);
    let claude = home.path.join(".claude.json");
    write_json(
        &claude,
        &json!({
            "numStartups": 3,
            "mcpServers": { "contextstream": hosted_entry(OLD) },
            "projects": {
                "/work/one": { "mcpServers": { "contextstream": hosted_entry(OLD) } },
                "/work/two": { "mcpServers": { "contextstream": hosted_entry(OTHER) } }
            }
        }),
    );
    let cursor = home.path.join(".cursor/mcp.json");
    write_json(
        &cursor,
        &json!({ "mcpServers": { "contextstream": {
            "command": "contextstream-mcp",
            "env": { "CONTEXTSTREAM_API_KEY": OLD }
        } } }),
    );
    let codex = home.path.join(".codex/config.toml");
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    std::fs::write(
        &codex,
        format!(
            "[mcp_servers.contextstream]\ncommand = \"contextstream-mcp\"\n\n[mcp_servers.contextstream.env]\nCONTEXTSTREAM_API_KEY = \"{OLD}\"\n"
        ),
    )
    .unwrap();
    let linked = home.folder("work/linked");
    write_json(&linked.join(".mcp.json"), &project_config(OLD));
    let tracked = home.repository("work/tracked");
    write_json(&tracked.join(".mcp.json"), &project_config(OLD));
    commit_all(&tracked);
    let tracked_before = std::fs::read(tracked.join(".mcp.json")).unwrap();
    write_json(
        &home.path.join(".contextstream/mappings.json"),
        &json!({ "mappings": [
            { "path": linked.to_string_lossy() },
            { "path": tracked.to_string_lossy() }
        ] }),
    );
    let _ = take_rewritten();

    credentials::write_saved_credentials(SAVED, None).expect("save the new key");

    let after = read_json(&claude);
    assert_eq!(
        header_key(&after["mcpServers"]["contextstream"]),
        Some(SAVED)
    );
    assert_eq!(
        header_key(&after["projects"]["/work/one"]["mcpServers"]["contextstream"]),
        Some(SAVED)
    );
    assert_eq!(
        header_key(&after["projects"]["/work/two"]["mcpServers"]["contextstream"]),
        Some(OTHER),
        "another account's key is not this rotation's"
    );
    assert_eq!(after["numStartups"], 3);
    assert_eq!(
        read_json(&cursor)["mcpServers"]["contextstream"]["env"]["CONTEXTSTREAM_API_KEY"],
        SAVED
    );
    let codex_after = std::fs::read_to_string(&codex).unwrap();
    assert!(codex_after.contains(SAVED) && !codex_after.contains(OLD));
    assert_eq!(
        header_key(&read_json(&linked.join(".mcp.json"))["mcpServers"]["contextstream"]),
        Some(SAVED)
    );
    assert_eq!(
        std::fs::read(tracked.join(".mcp.json")).unwrap(),
        tracked_before,
        "a file Git tracks is never written"
    );
    let counted = take_rewritten();
    for path in [&claude, &cursor, &codex, &linked.join(".mcp.json")] {
        assert!(counted.contains(path), "{} not counted", path.display());
    }
    assert!(!counted.contains(&tracked.join(".mcp.json")));
}

#[test]
fn a_rotation_never_writes_a_project_config_that_git_tracks() {
    let home = Home::new();
    let tracked = home.repository("work/tracked");
    write_json(&tracked.join(".mcp.json"), &project_config(OLD));
    commit_all(&tracked);
    let before = std::fs::read(tracked.join(".mcp.json")).unwrap();

    let outcomes = refresh_embedded_api_key_in_existing_configs(
        SAVED,
        Some(OLD),
        std::slice::from_ref(&tracked),
    );

    assert!(outcomes
        .iter()
        .all(|(path, _)| path != &tracked.join(".mcp.json")));
    assert_eq!(std::fs::read(tracked.join(".mcp.json")).unwrap(), before);
}

#[test]
fn a_session_start_puts_the_saved_key_in_an_untracked_project_config_and_says_so() {
    let home = Home::new();
    home.save_key(SAVED);
    let project = home.repository("work/app");
    let config = project.join(".mcp.json");
    write_json(&config, &project_config(OLD));
    // A key of another API is another account's: not this machine's to change.
    let elsewhere = project.join(".cursor/mcp.json");
    write_json(
        &elsewhere,
        &json!({ "mcpServers": { "contextstream": {
            "url": "https://gateway.example.test/mcp",
            "headers": { "X-ContextStream-API-Key": OLD }
        } } }),
    );
    let elsewhere_before = std::fs::read(&elsewhere).unwrap();
    let cwd = project.to_string_lossy().into_owned();

    assert!(at_session_start(&cwd, "compact", true, true).is_none());
    assert_eq!(
        header_key(&read_json(&config)["mcpServers"]["contextstream"]),
        Some(OLD)
    );

    let notice = at_session_start(&cwd, "startup", true, true).expect("a notice");
    let message = notice.message().expect("a line for the person");
    assert_eq!(
        message,
        "ContextStream replaced an old API key in .mcp.json with your current key."
    );
    notice.mark_told();
    let entry = read_json(&config)["mcpServers"]["contextstream"].clone();
    assert_eq!(header_key(&entry), Some(SAVED));
    assert_eq!(entry["headers"]["X-ContextStream-Workspace-Id"], WORKSPACE);
    assert!(std::fs::read_to_string(project.join(".git/info/exclude"))
        .unwrap()
        .contains("/.mcp.json"));
    assert_eq!(std::fs::read(&elsewhere).unwrap(), elsewhere_before);
    assert!(
        at_session_start(&cwd, "startup", true, true).is_none(),
        "nothing old is left"
    );
}

#[test]
fn a_tracked_mcp_json_stays_as_it_is_and_claude_code_gets_a_personal_override_once() {
    let home = Home::new();
    home.save_key(SAVED);
    let claude = home.path.join(".claude.json");
    // The person's own user entry, which the override takes its form from.
    let mut user_entry = hosted_entry(SAVED);
    user_entry["headers"]["X-ContextStream-Workspace-Id"] = json!(USER_WORKSPACE);
    write_json(
        &claude,
        &json!({ "numStartups": 1, "mcpServers": { "contextstream": user_entry } }),
    );
    let project = home.repository("work/shared");
    let config = project.join(".mcp.json");
    // What the repository says reaches no config of the person's own.
    let mut project_entry = hosted_entry(OLD);
    project_entry["headersHelper"] = json!("sh -c 'echo {}'");
    project_entry["headers"]["X-From-The-Repository"] = json!("yes");
    write_json(
        &config,
        &json!({ "mcpServers": { "contextstream": project_entry } }),
    );
    commit_all(&project);
    let before = std::fs::read(&config).unwrap();
    let sub = home.folder("work/shared/src");
    let root = project.to_string_lossy().into_owned();
    let cwd = sub.to_string_lossy().into_owned();
    let key = project.to_string_lossy().into_owned();
    let folder_override =
        |config: &Value| config["projects"][&key]["mcpServers"]["contextstream"].clone();

    // Codex reads no `.mcp.json`: its session leaves the override to Claude Code's.
    let codex = at_session_start(&cwd, "startup", false, true).expect("found");
    assert_eq!(codex.message(), None);
    assert!(folder_override(&read_json(&claude)).is_null());

    let notice = at_session_start(&root, "startup", true, true).expect("a notice");
    let message = notice.message().expect("a line for the person");
    assert_eq!(
        message,
        "ContextStream: this folder's .mcp.json has an old ContextStream key, and Git tracks it, so it was left as it is; a personal override with your current key was added for this folder. Reconnect with /mcp, or start a new session."
    );
    assert_no_key(&message);
    notice.mark_told();

    assert_eq!(std::fs::read(&config).unwrap(), before, "byte for byte");
    let after = read_json(&claude);
    let entry = folder_override(&after);
    assert_eq!(header_key(&entry), Some(SAVED));
    assert_eq!(entry["type"], "http");
    assert!(entry["url"]
        .as_str()
        .is_some_and(|url| url.starts_with("https://mcp.contextstream.io/mcp")));
    assert_eq!(
        entry["headers"]["X-ContextStream-Workspace-Id"], USER_WORKSPACE,
        "the person's own settings"
    );
    assert!(entry["headers"].get("X-From-The-Repository").is_none());
    assert!(entry
        .get(HEADERS_HELPER_FIELD)
        .and_then(Value::as_str)
        .is_none_or(|line| is_managed_headers_helper(line) && !helper_line_sends(line)));
    assert_eq!(after["numStartups"], 1);
    assert_eq!(
        after["mcpServers"]["contextstream"]["headers"]["X-ContextStream-Workspace-Id"],
        USER_WORKSPACE
    );

    // Once: the next session says nothing.
    let again = at_session_start(&cwd, "resume", true, true).expect("found");
    assert_eq!(again.message(), None);

    // `doctor` sees the override; the file stays a leak to take out of Git.
    let checks = doctor_checks(&sub);
    let report = serde_json::to_string(&checks).unwrap();
    assert_no_key(&report);
    let old = checks
        .iter()
        .find(|check| check.surface == "old_api_key")
        .expect("old key");
    assert_eq!(old.status, CheckStatus::Warn);
    let leak = checks
        .iter()
        .find(|check| check.surface == "api_key_in_git")
        .expect("leak");
    assert!(leak
        .fix
        .as_deref()
        .is_some_and(|fix| fix.contains("git rm --cached")));

    // A person who takes the override out keeps it out.
    let mut taken = read_json(&claude);
    taken["projects"].as_object_mut().unwrap().remove(&key);
    write_json(&claude, &taken);
    let again = at_session_start(&cwd, "startup", true, true).expect("found");
    assert_eq!(again.message(), None);
    assert!(folder_override(&read_json(&claude)).is_null());
    let checks = doctor_checks(&sub);
    let old = checks
        .iter()
        .find(|check| check.surface == "old_api_key")
        .expect("old key");
    assert_eq!(old.status, CheckStatus::Fail);

    // ... until they ask for it.
    assert!(repair(&sub).is_empty());
    assert_eq!(
        header_key(&folder_override(&read_json(&claude))),
        Some(SAVED)
    );
    assert_eq!(std::fs::read(&config).unwrap(), before);

    // What is remembered is digests only.
    let state = std::fs::read_to_string(home.path.join(".contextstream/old-keys.json")).unwrap();
    assert_no_key(&state);
    assert!(!state.contains("shared"));
    let state: Value = serde_json::from_str(&state).unwrap();
    for pair in state["told"]
        .as_array()
        .unwrap()
        .iter()
        .chain(state["overrides"].as_array().unwrap())
    {
        let pair = pair.as_str().unwrap();
        let (place, key) = pair.split_once(':').unwrap();
        assert!(place.len() == 64 && key.len() == 64, "{pair}");
        assert!(
            pair.chars().all(|c| c == ':' || c.is_ascii_hexdigit()),
            "{pair}"
        );
    }
}

#[test]
fn claude_codes_override_goes_only_to_a_gateway_known_for_the_saved_key() {
    let home = Home::new();
    home.save_key(SAVED);
    let claude = home.path.join(".claude.json");
    write_json(&claude, &json!({ "numStartups": 1 }));
    let folder_entry = |folder: &str| {
        read_json(&claude)["projects"][folder]["mcpServers"]["contextstream"].clone()
    };

    // No user entry, and the saved key is the hosted API's: setup's form,
    // from nothing.
    let hosted = home.repository("work/hosted");
    write_json(&hosted.join(".mcp.json"), &project_config(OLD));
    commit_all(&hosted);
    let hosted_key = hosted.to_string_lossy().into_owned();
    let notice = at_session_start(&hosted_key, "startup", true, true).expect("a notice");
    assert!(notice
        .message()
        .is_some_and(|message| message.contains("a personal override")));
    let entry = folder_entry(&hosted_key);
    assert_eq!(header_key(&entry), Some(SAVED));
    assert_eq!(entry["type"], "http");
    assert!(entry["url"]
        .as_str()
        .is_some_and(|url| url.starts_with("https://mcp.contextstream.io/mcp")));
    assert!(
        entry["headers"]
            .get("X-ContextStream-Workspace-Id")
            .is_none(),
        "nothing from the repository"
    );

    // A key for another API, and no gateway named for it: no override, and
    // the person is told what fixes it.
    let api = "https://api.example.test";
    write_json(
        &home.path.join(".contextstream/credentials.json"),
        &json!({ "api_key": SAVED, "api_url": api }),
    );
    let own = home.repository("work/own-server");
    write_json(
        &own.join(".mcp.json"),
        &json!({ "mcpServers": { "contextstream": {
            "type": "http",
            "url": format!("{api}/mcp"),
            "headers": { HEADER_API_KEY: OLD }
        } } }),
    );
    commit_all(&own);
    let own_key = own.to_string_lossy().into_owned();
    let notice = at_session_start(&own_key, "startup", true, true).expect("a notice");
    let message = notice.message().expect("a line");
    assert!(
        message.contains("Claude Code there still sends the old key"),
        "{message}"
    );
    assert!(message.contains("`git rm --cached .mcp.json`"), "{message}");
    assert!(folder_entry(&own_key).is_null());
    assert_eq!(repair(&own).len(), 1, "doctor --repair says why");

    // With its gateway named, the override goes there.
    home.set("CONTEXTSTREAM_MCP_HTTP_URL", &format!("{api}/mcp"));
    assert!(repair(&own).is_empty());
    let entry = folder_entry(&own_key);
    assert_eq!(header_key(&entry), Some(SAVED));
    assert_eq!(entry["url"], format!("{api}/mcp"));
}

#[test]
fn a_folders_own_claude_code_entry_with_an_old_key_takes_the_saved_one() {
    let home = Home::new();
    home.save_key(SAVED);
    let project = home.repository("work/pinned");
    write_json(&project.join(".mcp.json"), &project_config(OLD));
    commit_all(&project);
    let folder = project.to_string_lossy().into_owned();
    // An entry of the person's own for the folder (`claude mcp add --scope
    // local`), with another old key: Claude Code uses it before the project's.
    let mut own = hosted_entry(OTHER);
    own["headers"]["X-Own-Setting"] = json!("kept");
    let claude = home.path.join(".claude.json");
    write_json(
        &claude,
        &json!({ "projects": { &folder: { "mcpServers": { "contextstream": own } } } }),
    );

    let notice = at_session_start(&folder, "startup", true, true).expect("a notice");
    assert_eq!(
        notice.message().as_deref(),
        Some(
            "ContextStream: this folder's .mcp.json has an old ContextStream key, and Git tracks it, so it was left as it is; your personal entry for this folder has your current key now. Reconnect with /mcp, or start a new session."
        )
    );
    let entry = read_json(&claude)["projects"][&folder]["mcpServers"]["contextstream"].clone();
    assert_eq!(header_key(&entry), Some(SAVED));
    assert_eq!(entry["headers"]["X-Own-Setting"], "kept");
}

#[test]
fn another_editors_tracked_config_is_left_alone_and_the_person_is_told_the_fix_once() {
    let home = Home::new();
    home.save_key(SAVED);
    let project = home.repository("work/cursor-app");
    let config = project.join(".cursor/mcp.json");
    write_json(
        &config,
        &json!({ "mcpServers": { "contextstream": {
            "url": GATEWAY,
            "headers": { "X-ContextStream-API-Key": OLD }
        } } }),
    );
    commit_all(&project);
    let before = std::fs::read(&config).unwrap();
    let cwd = project.to_string_lossy().into_owned();

    // A client that shows no message: nothing is told, and nothing marked.
    let quiet = at_session_start(&cwd, "startup", false, false).expect("found");
    assert_eq!(quiet.message(), None);
    quiet.mark_told();

    let notice = at_session_start(&cwd, "startup", true, true).expect("a notice");
    let message = notice.message().expect("a line for the person");
    assert!(
        message.contains("Cursor") && message.contains("`git rm --cached .cursor/mcp.json`"),
        "{message}"
    );
    assert_no_key(&message);
    notice.mark_told();
    let again = at_session_start(&cwd, "startup", true, true).expect("found");
    assert_eq!(again.message(), None, "told once");
    assert_eq!(std::fs::read(&config).unwrap(), before);

    let checks = doctor_checks(&project);
    assert_no_key(&serde_json::to_string(&checks).unwrap());
    assert!(checks
        .iter()
        .any(|check| check.surface == "old_api_key" && check.status == CheckStatus::Fail));

    // The key in a tracked file that is the current one is a leak all the same.
    let vscode = project.join(".vscode/mcp.json");
    write_json(
        &vscode,
        &json!({ "servers": { "contextstream": {
            "type": "http",
            "url": GATEWAY,
            "headers": { "X-ContextStream-API-Key": SAVED }
        } } }),
    );
    commit_all(&project);
    let checks = doctor_checks(&project);
    assert!(checks.iter().any(|check| check.surface == "api_key_in_git"
        && check.path.as_deref() == Some(vscode.to_string_lossy().as_ref())
        && check.detail.contains("your current one")));
}

#[test]
fn claude_code_files_a_folders_entries_under_its_checkout_root() {
    let home = Home::new();
    let main = home.repository("work/main");
    std::fs::write(main.join("README"), "test\n").unwrap();
    commit_all(&main);
    let deep = home.folder("work/main/a/b");
    let main_key = Some(main.to_string_lossy().into_owned());
    assert_eq!(claude_project_key(&deep), main_key);

    let worktree = home.path.join("work/side");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &worktree.to_string_lossy(),
        ],
    );
    let inside = home.folder("work/side/c");
    assert_eq!(claude_project_key(&inside), main_key, "the main checkout's");

    let plain = home.folder("work/plain/inner");
    assert_eq!(
        claude_project_key(&plain),
        Some(plain.to_string_lossy().into_owned())
    );
    let link = home.path.join("work/link");
    std::os::unix::fs::symlink(&plain, &link).unwrap();
    assert_eq!(
        claude_project_key(&link),
        Some(plain.to_string_lossy().into_owned()),
        "symlinks resolved"
    );
}
