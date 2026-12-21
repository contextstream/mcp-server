//! `contextstream-mcp hook mcp-headers`: the headers that name one connection.
//!
//! Claude Code speaks the stateless MCP contract, so the hosted gateway
//! cannot tell two of a person's sessions apart: in live progress every
//! session of one API key was one agent. Claude Code runs a command when it
//! connects to a remote server and adds the headers that command prints
//! (`headersHelper`); setup writes this command there. It prints
//! [`mcp_client::client_session::HEADER`] with a random id: nothing of the
//! machine, the person, the folder or the key is in it. For coordination
//! between a person's agents on several machines it also prints which machine
//! this is (`mcp_client::agent_handle::HEADER_DEVICE_ID`, `HEADER_DEVICE_NAME`
//! and `HEADER_DEVICE_OS`): its random ID, the name the person gave it or a
//! neutral one (`mcp_client::agent_handle::local_device_name`), and its
//! operating system. The hostname is never sent. Where the session names its
//! agent the way a local server reads it (`CONTEXTSTREAM_AGENT_NAME` or
//! `AGENT_NAME`, else a session folder named `agent-<name>`), it prints
//! [`mcp_client::agent_handle::HEADER`] with that name and `HEADER_TITLE` with
//! its title (`CONTEXTSTREAM_AGENT_TITLE`, else the name), so the hosted
//! server reports the session's runs and messages under it. What is sent is
//! said in docs/data-handling.md.
//!
//! Claude Code runs the command again whenever it connects again. It names
//! the session's own process to the command by its messaging socket
//! (`CLAUDE_CODE_MESSAGING_SOCKET`), so the id made for that socket is kept
//! in `~/.contextstream/mcp-connections/` and a reconnect of the same
//! session sends the same id. Where the socket is not named or cannot be
//! read (Windows), every connect gets a new id.
//!
//! Every run also prints [`ACTIVE_HEADER`], `on`, `default` or `off`
//! ([`ActiveHeader`]): whether ContextStream is on in the folder the session
//! connects from (`mcp_session::active`), and, where it is on, whether this
//! machine decided that or has never chosen. The hosted gateway, which
//! cannot see the folder, lists and runs tools by this header. Claude Code
//! runs the command in that folder, except the command of its user entry,
//! which it runs in its own config folder: the folder is found as
//! `super::session_folder` says, and where it cannot be found the word is
//! `default`, as for a connection that names no folder. Only the word is
//! sent, never a path or a folder's name. It is decided first, from local
//! files, and it is printed where the command printed no header before (live
//! progress turned off). In an off folder it is the only header: no id is
//! made or kept and no agent is named. The answer is kept on this machine
//! for the session's process when it is `off`, and replaced when the process
//! connects again, so that the session's hooks know whether its connection
//! lists the tools (`super::connected_off`).
//!
//! The command never keeps a session waiting: it reads no network, and it
//! waits on two things only, together no longer than 1.2 seconds: the
//! session start's record of its folder, where nothing else names the folder
//! (`super::session_folder`), and, in a folder that is off for want of a
//! link while the session's start is linking it, or is about to
//! (`crate::first_session::wait_for_linking`), for that to end, so the
//! connection is made as the folder is after. It ends itself two seconds
//! after it started. A command
//! that prints nothing leaves Claude Code connecting with the headers the
//! config holds, as when the command is missing or fails, and the gateway
//! then cannot tell an off folder; so when the deadline comes and the
//! folder is decided, it prints that one header before it ends. Only a
//! command that could not even decide by then ends without a word.

use mcp_client::client_session;
use mcp_session::active::{ActiveDecision, ActiveReason};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::durable_capture::{sha256_hex, state_dir};

/// The hook's name on the command line.
pub(crate) const HOOK: &str = "mcp-headers";

/// How long the command may take before it ends itself without a word.
const DEADLINE: Duration = Duration::from_secs(2);

/// How long the command waits, at most, for the session's start: its record
/// of the session's folder (`super::session_folder`) and its link of the
/// folder (`crate::first_session`), together. Well within [`DEADLINE`].
const LINKING_WAIT: Duration = Duration::from_millis(1200);

/// Turns live progress off altogether; no id is sent then.
const ENABLED_ENV: &str = "CONTEXTSTREAM_RUN_PROGRESS";

/// For tests and proofs only: hold the command back this many milliseconds
/// before it prints, to show that it ends itself at its deadline.
const DELAY_ENV: &str = "CONTEXTSTREAM_MCP_HEADERS_DELAY_MS";

/// How Claude Code names the session's process to the command, and to every
/// hook of that process (`super::connected_off`).
pub(crate) const SOCKET_ENV: &str = "CLAUDE_CODE_MESSAGING_SOCKET";

/// Ids of sessions that connected longest ago are dropped after a week.
const STALE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Says whether ContextStream is on in the session's folder
/// ([`ActiveHeader`]). The hosted gateway reads it by this name.
pub(crate) use mcp_client::folder_active::ACTIVE_HEADER;

/// The value of [`ACTIVE_HEADER`]. This is the one place the decision for a
/// folder becomes the word the gateway reads ([`ActiveHeader::of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveHeader {
    /// On because this machine decided something: the environment says on,
    /// an entry of its list says on, the folder is linked to a project, or
    /// the person set the machine's setting to `everywhere`. The gateway
    /// reads it as a statement (creating a project is allowed).
    On,
    /// On only because this machine has never chosen (the setting is unset
    /// and nothing more specific decided). Nothing is stated: the account's
    /// own choice applies, as with no header.
    Default,
    /// Off in this folder.
    Off,
}

impl ActiveHeader {
    pub(crate) fn of(decision: &ActiveDecision) -> Self {
        if !decision.is_on() {
            Self::Off
        } else if decision.reason == ActiveReason::SettingEverywhere && !decision.setting_explicit {
            Self::Default
        } else {
            Self::On
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Default => "default",
            Self::Off => "off",
        }
    }

    pub(crate) const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }
}

/// Whether the command's one line is printed. Held while printing, so the
/// main thread and the deadline never both print and the deadline never
/// ends the process in the middle of the line.
static PRINTED: Mutex<bool> = Mutex::new(false);

/// What the folder was decided to be, once it is.
static DECIDED: OnceLock<ActiveHeader> = OnceLock::new();

/// Print `body` as the command's one line, unless it is printed already.
fn print_once(body: &serde_json::Value) {
    let mut printed = PRINTED.lock().unwrap_or_else(|err| err.into_inner());
    if *printed {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{body}");
    let _ = out.flush();
    *printed = true;
}

/// Print the headers of this connection as one JSON object.
pub fn handle() -> anyhow::Result<()> {
    let started = Instant::now();
    std::thread::spawn(|| {
        std::thread::sleep(DEADLINE);
        // Out of time. What is decided is said; the rest is not waited for.
        if let Some(state) = DECIDED.get() {
            // The saved key too: Claude Code's user entry keeps its own key
            // only as the fallback for a helper that prints nothing.
            let mut alone = active_alone(*state);
            crate::setup::mcp_config::old_keys::add_saved_key(&mut alone);
            print_once(&alone);
        }
        std::process::exit(0);
    });
    // First, before anything that can be slow: the folder the session
    // connects from, and whether ContextStream is on there.
    let folder = super::session_folder::of_connection(started + LINKING_WAIT);
    let state = match folder.as_deref() {
        Some(folder) => decided(folder, LINKING_WAIT.saturating_sub(started.elapsed())),
        // Not found: what a connection that names no folder is told.
        None => ActiveHeader::Default,
    };
    let _ = DECIDED.set(state);
    // What this process's hooks read: whether its connection lists the
    // tools (a local file, and only for a process that connected off).
    super::connected_off::answered(state, folder.as_deref());
    if let Some(delay) = std::env::var(DELAY_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
    {
        std::thread::sleep(Duration::from_millis(delay.min(60_000)));
    }
    let mut body = headers_with_identity(
        state,
        std::env::var(ENABLED_ENV).ok().as_deref(),
        connection_token,
        || agent_name(folder.as_deref()),
        || agent_title(folder.as_deref()),
        local_device_headers,
    );
    // The line in Claude Code's user entry also sends the saved key.
    crate::setup::mcp_config::old_keys::add_saved_key(&mut body);
    print_once(&body);
    Ok(())
}

/// What the header says for `folder`. Off for want of a link while the
/// session's start links the folder, or is about to (`crate::first_session`,
/// which starts about 60 ms before this command): the connection is made as
/// the folder is once that is done, waited for no longer than `wait`.
fn decided(folder: &Path, wait: Duration) -> ActiveHeader {
    let mut decision = super::folder::decide(folder);
    if !decision.is_on()
        && decision.reason == ActiveReason::SettingProjects
        && crate::first_session::wait_for_linking(&super::folder::context(), &decision, wait)
    {
        decision = super::folder::decide(folder);
    }
    ActiveHeader::of(&decision)
}

/// The session's agent name, by the rule a local server uses: its
/// `CONTEXTSTREAM_AGENT_NAME` (or `AGENT_NAME`), else the session's folder
/// (`folder`, as `super::session_folder` found it) where it is named
/// `agent-<name>` (`mcp_client::agent_handle::agent_handle`). Ungated so
/// hosted coordination always receives the caller's configured agent identity.
fn agent_name(folder: Option<&Path>) -> Option<String> {
    mcp_client::agent_handle::agent_handle(folder.and_then(Path::to_str))
}

/// The session's human-readable agent title (`CONTEXTSTREAM_AGENT_TITLE`,
/// spaces allowed, e.g. `"Lead Architect"`).
fn agent_title(folder: Option<&Path>) -> Option<String> {
    mcp_client::agent_handle::agent_title(folder.and_then(Path::to_str))
}

/// Stable per-device identity headers for cross-device coordination on the
/// hosted gateway.
fn local_device_headers() -> mcp_client::agent_handle::DeviceHeaders {
    mcp_client::agent_handle::DeviceHeaders {
        device_id: mcp_client::ContextStreamClient::local_machine_id(),
        device_name: mcp_client::agent_handle::local_device_name(),
        device_os: Some(mcp_client::agent_handle::local_device_os().to_string()),
    }
}

/// The one header that is always printed, by itself.
fn active_alone(state: ActiveHeader) -> serde_json::Value {
    serde_json::json!({ ACTIVE_HEADER: state.as_str() })
}

/// What the command prints: whether ContextStream is on in the folder, and,
/// where it is on, the connection's id (and the agent's name, when it is
/// given) unless live progress is turned off. In an off folder no id is
/// made and no name is read.
#[cfg(test)]
fn headers(
    state: ActiveHeader,
    enabled: Option<&str>,
    token: impl FnOnce() -> String,
    name: impl FnOnce() -> Option<String>,
) -> serde_json::Value {
    headers_with_identity(
        state,
        enabled,
        token,
        name,
        || None,
        mcp_client::agent_handle::DeviceHeaders::default,
    )
}

fn headers_with_identity(
    state: ActiveHeader,
    enabled: Option<&str>,
    token: impl FnOnce() -> String,
    name: impl FnOnce() -> Option<String>,
    title: impl FnOnce() -> Option<String>,
    device: impl FnOnce() -> mcp_client::agent_handle::DeviceHeaders,
) -> serde_json::Value {
    let progress_off = enabled.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | "disabled"
        )
    });
    let mut body = serde_json::Map::new();
    body.insert(ACTIVE_HEADER.to_string(), state.as_str().into());
    if progress_off || state.is_off() {
        return serde_json::Value::Object(body);
    }
    body.insert(client_session::HEADER.to_string(), token().into());
    if let Some(name) = name() {
        body.insert(mcp_client::agent_handle::HEADER.to_string(), name.into());
    }
    if let Some(title) = title() {
        body.insert(
            mcp_client::agent_handle::HEADER_TITLE.to_string(),
            title.into(),
        );
    }
    let device = device();
    if let Some(id) = device.device_id {
        body.insert(
            mcp_client::agent_handle::HEADER_DEVICE_ID.to_string(),
            id.into(),
        );
    }
    if let Some(dev_name) = device.device_name {
        body.insert(
            mcp_client::agent_handle::HEADER_DEVICE_NAME.to_string(),
            dev_name.into(),
        );
    }
    if let Some(dev_os) = device.device_os {
        body.insert(
            mcp_client::agent_handle::HEADER_DEVICE_OS.to_string(),
            dev_os.into(),
        );
    }
    serde_json::Value::Object(body)
}

/// The id of this connection: the one kept for the session's process when
/// Claude Code names it, else a new one.
fn connection_token() -> String {
    kept_token().unwrap_or_else(client_session::new_token)
}

fn kept_token() -> Option<String> {
    let socket = std::env::var_os(SOCKET_ENV).filter(|value| !value.is_empty())?;
    let anchor = process_anchor(Path::new(&socket))?;
    token_for(&state_dir()?.join("mcp-connections"), &anchor)
}

/// What tells one session process from every other, also from a later one
/// that was given the same process id: the socket's path and the file it is.
#[cfg(unix)]
pub(crate) fn process_anchor(socket: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(socket).ok()?;
    Some(format!(
        "{}\n{}\n{}\n{}\n{}",
        socket.display(),
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec()
    ))
}

#[cfg(not(unix))]
pub(crate) fn process_anchor(_socket: &Path) -> Option<String> {
    None
}

/// The random id kept under `anchor`, made now when there is none. The
/// anchor only picks the file: the id is random and nothing of the anchor
/// is in it.
fn token_for(dir: &Path, anchor: &str) -> Option<String> {
    let path = dir.join(&sha256_hex(anchor.as_bytes())[..32]);
    let kept = || {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| client_session::accepted(text.trim()).map(str::to_string))
    };
    if let Some(token) = kept() {
        // Still in use: keep it out of the weekly sweep.
        if let Ok(file) = std::fs::File::options().write(true).open(&path) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
        return Some(token);
    }
    std::fs::create_dir_all(dir).ok()?;
    prune(dir);
    let token = client_session::new_token();
    let mut options = std::fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(token.as_bytes()).ok()?;
            Some(token)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another connect of the same session is writing it, or the file
            // holds something else: read it once more, then replace it.
            std::thread::sleep(Duration::from_millis(20));
            kept().or_else(|| {
                std::fs::write(&path, token.as_bytes()).ok()?;
                Some(token)
            })
        }
        Err(_) => None,
    }
}

/// Drop the ids nothing has used for a week.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: ActiveHeader = ActiveHeader::On;
    const OFF: ActiveHeader = ActiveHeader::Off;
    const DEFAULT: ActiveHeader = ActiveHeader::Default;

    /// The three words, from the decision of a folder on a machine with a
    /// temporary home.
    #[test]
    fn the_word_says_whether_this_machine_decided_or_never_chose() {
        use mcp_session::active::{resolve_active_in, ActiveContext};
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let state = base.join("home/.contextstream");
        let folder = base.join("work");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let word = |env: Option<&str>| {
            let decision = resolve_active_in(
                &folder,
                &ActiveContext {
                    env_value: env.map(str::to_string),
                    home: Some(base.join("home")),
                },
            );
            (ActiveHeader::of(&decision).as_str(), decision.reason.code())
        };
        let list = |text: String| std::fs::write(state.join("active.json"), text).unwrap();

        // Never chosen: no file, and a file that holds no setting.
        assert_eq!(word(None), ("default", "setting_everywhere"));
        list(r#"{"version":1,"folders":[]}"#.to_string());
        assert_eq!(word(None), ("default", "setting_everywhere"));
        // The person set `everywhere`.
        list(r#"{"version":1,"active":"everywhere"}"#.to_string());
        assert_eq!(word(None), ("on", "setting_everywhere"));
        // The environment says on, or off.
        list(r#"{"version":1}"#.to_string());
        assert_eq!(word(Some("on")), ("on", "env"));
        assert_eq!(word(Some("off")), ("off", "env"));
        // An entry of the list says on, under `projects`.
        list(
            serde_json::json!({"version": 1, "active": "projects",
                "folders": [{"path": folder, "state": "on"}]})
            .to_string(),
        );
        assert_eq!(word(None), ("on", "machine_list"));
        // `projects` and nothing else: off. A list that cannot be read: off.
        list(r#"{"version":1,"active":"projects"}"#.to_string());
        assert_eq!(word(None), ("off", "setting_projects"));
        list("not json".to_string());
        assert_eq!(word(None), ("off", "list_unreadable"));
    }

    #[test]
    fn a_machine_that_never_chose_sends_what_an_on_folder_sends_with_its_own_word() {
        assert_eq!(
            headers(DEFAULT, None, || "a".repeat(32), || None),
            serde_json::json!({ ACTIVE_HEADER: "default", client_session::HEADER: "a".repeat(32) })
        );
        assert_eq!(
            active_alone(DEFAULT).to_string(),
            r#"{"x-contextstream-active":"default"}"#
        );
    }

    #[test]
    fn the_command_prints_the_state_and_a_token_the_gateway_accepts() {
        let body = headers(ON, None, client_session::new_token, || None);
        let fields = body.as_object().expect("an object");
        assert_eq!(fields.len(), 2, "{body}");
        assert_eq!(fields[ACTIVE_HEADER], "on");
        let token = fields[client_session::HEADER].as_str().expect("a string");
        assert_eq!(client_session::accepted(token), Some(token));
        for on in ["on", "1", "true", "", "auto"] {
            assert_eq!(
                headers(ON, Some(on), || "t".repeat(32), || None)
                    .as_object()
                    .map(|o| o.len()),
                Some(2),
                "{on:?}"
            );
        }
    }

    #[test]
    fn the_header_the_gateway_reads_is_spelled_as_agreed() {
        assert_eq!(ACTIVE_HEADER, "x-contextstream-active");
        assert_eq!(
            active_alone(ON).to_string(),
            r#"{"x-contextstream-active":"on"}"#
        );
        assert_eq!(
            active_alone(OFF).to_string(),
            r#"{"x-contextstream-active":"off"}"#
        );
    }

    #[test]
    fn only_the_state_is_sent_where_live_progress_is_turned_off() {
        for off in ["off", "OFF", " 0 ", "false", "no", "disabled"] {
            for state in [ON, DEFAULT, OFF] {
                let body = headers(
                    state,
                    Some(off),
                    || panic!("no token is made when it is off"),
                    || panic!("no name is read when it is off"),
                );
                assert_eq!(body, active_alone(state), "{off:?}");
            }
        }
    }

    #[test]
    fn in_an_off_folder_only_the_state_is_sent_and_nothing_is_made_or_read() {
        for enabled in [None, Some("on")] {
            let body = headers(
                OFF,
                enabled,
                || panic!("no token is made in an off folder"),
                || panic!("no name is read in an off folder"),
            );
            assert_eq!(body, serde_json::json!({ ACTIVE_HEADER: "off" }));
        }
    }

    #[test]
    fn a_named_agent_goes_beside_the_token_and_an_unnamed_one_sends_what_it_did() {
        let named = headers(
            ON,
            None,
            || "a".repeat(32),
            || Some("floor-live-runs".to_string()),
        );
        assert_eq!(
            named,
            serde_json::json!({
                ACTIVE_HEADER: "on",
                client_session::HEADER: "a".repeat(32),
                mcp_client::agent_handle::HEADER: "floor-live-runs",
            })
        );
        // No name: the state and the id.
        assert_eq!(
            headers(ON, None, || "a".repeat(32), || None),
            serde_json::json!({ ACTIVE_HEADER: "on", client_session::HEADER: "a".repeat(32) })
        );
    }

    #[test]
    fn headers_with_identity_includes_title_and_device_headers_when_enabled() {
        let device = mcp_client::agent_handle::DeviceHeaders {
            device_id: Some("dev-123".into()),
            device_name: Some("macbook-pro".into()),
            device_os: Some("macos".into()),
        };
        let device_for_on = device.clone();
        let out = headers_with_identity(
            ON,
            None,
            || "b".repeat(32),
            || Some("lead-architect".into()),
            || Some("Lead Architect".into()),
            move || device_for_on,
        );
        assert_eq!(
            out,
            serde_json::json!({
                ACTIVE_HEADER: "on",
                client_session::HEADER: "b".repeat(32),
                mcp_client::agent_handle::HEADER: "lead-architect",
                mcp_client::agent_handle::HEADER_TITLE: "Lead Architect",
                mcp_client::agent_handle::HEADER_DEVICE_ID: "dev-123",
                mcp_client::agent_handle::HEADER_DEVICE_NAME: "macbook-pro",
                mcp_client::agent_handle::HEADER_DEVICE_OS: "macos",
            })
        );
        assert_eq!(
            headers_with_identity(
                ON,
                Some("off"),
                || panic!("no token when disabled"),
                || Some("lead-architect".into()),
                || Some("Lead Architect".into()),
                move || device,
            ),
            serde_json::json!({ ACTIVE_HEADER: "on" })
        );
        assert_eq!(
            headers_with_identity(
                OFF,
                None,
                || panic!("no token in off folder"),
                || panic!("no name in off folder"),
                || panic!("no title in off folder"),
                || panic!("no device in off folder"),
            ),
            serde_json::json!({ ACTIVE_HEADER: "off" })
        );
    }

    #[test]
    fn one_session_process_keeps_its_id_and_another_gets_its_own() {
        let dir = tempfile::tempdir().expect("a folder");
        let store = dir.path().join("mcp-connections");
        let first = token_for(&store, "socket-a\n1\n2\n3\n4").expect("an id");
        assert_eq!(client_session::accepted(&first), Some(first.as_str()));
        // A reconnect of the same session reads the same id.
        assert_eq!(
            token_for(&store, "socket-a\n1\n2\n3\n4").as_deref(),
            Some(first.as_str())
        );
        // Another process, or a later one with the same path, has its own.
        let other = token_for(&store, "socket-a\n1\n2\n3\n5").expect("an id");
        assert_ne!(first, other);
        // Nothing of the anchor is in the id or in the file's name.
        let names: Vec<String> = std::fs::read_dir(&store)
            .expect("the store")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(
            names.iter().all(|name| !name.contains("socket")),
            "{names:?}"
        );
        assert!(!first.contains("socket"));
    }

    #[test]
    fn a_kept_file_that_holds_no_token_is_replaced() {
        let dir = tempfile::tempdir().expect("a folder");
        let store = dir.path().join("mcp-connections");
        let made = token_for(&store, "anchor").expect("an id");
        let path = std::fs::read_dir(&store)
            .expect("the store")
            .flatten()
            .next()
            .expect("one file")
            .path();
        std::fs::write(&path, "not a token").expect("write");
        let again = token_for(&store, "anchor").expect("an id");
        assert_ne!(again, made);
        assert_eq!(token_for(&store, "anchor").as_deref(), Some(again.as_str()));
    }

    #[cfg(unix)]
    #[test]
    fn the_session_process_is_told_apart_by_the_file_its_socket_is() {
        let dir = tempfile::tempdir().expect("a folder");
        let socket = dir.path().join("1234.sock");
        assert_eq!(process_anchor(&socket), None, "no socket, no anchor");
        std::fs::write(&socket, b"").expect("a file standing in for the socket");
        let first = process_anchor(&socket).expect("an anchor");
        assert_eq!(process_anchor(&socket).as_deref(), Some(first.as_str()));
        // A later process given the same path makes a new file. A second
        // link keeps the first file's inode in use, so the new file cannot
        // be given it back (a file system may reuse a freed inode at once,
        // and its change time may not move within one clock tick).
        std::fs::hard_link(&socket, dir.path().join("keeps-the-inode-busy")).expect("link");
        std::fs::remove_file(&socket).expect("remove");
        std::fs::write(&socket, b"").expect("a new file");
        assert_ne!(process_anchor(&socket).expect("an anchor"), first);
    }
}
