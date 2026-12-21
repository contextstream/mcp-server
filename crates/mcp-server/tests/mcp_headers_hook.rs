//! `contextstream-mcp hook mcp-headers` as Claude Code runs it: the built
//! binary, started by a shell line, with nothing on its standard input that
//! ever ends.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HEADER: &str = "X-ContextStream-Client-Session";
/// Printed on every run: whether ContextStream is on in the session's folder.
const ACTIVE: &str = "x-contextstream-active";

struct Ran {
    stdout: String,
    stderr: String,
    success: bool,
    took: Duration,
    /// From its first output to the end of it (the command's end): `None`
    /// when it printed nothing.
    lingered: Option<Duration>,
}

/// Run the command with `env` in a clean environment whose home is `home`.
/// Its standard input is a pipe that stays open, as a host may leave it.
fn run(home: &std::path::Path, env: &[(&str, &str)]) -> Ran {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", "mcp-headers"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let started = Instant::now();
    let mut child = command.spawn().expect("the binary starts");
    let held_open = child.stdin.take();
    let mut pipe = child.stdout.take().expect("stdout");
    let mut printed = Vec::new();
    let mut first_output = None;
    let mut chunk = [0u8; 4096];
    loop {
        let read = pipe.read(&mut chunk).expect("read stdout");
        if read == 0 {
            break;
        }
        if first_output.is_none() {
            first_output = Some(Instant::now());
        }
        printed.extend_from_slice(&chunk[..read]);
    }
    let lingered = first_output.map(|at| at.elapsed());
    let stdout = String::from_utf8(printed).expect("UTF-8 output");
    let status = child.wait().expect("the command ends");
    let took = started.elapsed();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    drop(held_open);
    Ran {
        stdout,
        stderr,
        success: status.success(),
        took,
        lingered,
    }
}

fn token_of(ran: &Ran) -> String {
    let body: serde_json::Value =
        serde_json::from_str(ran.stdout.trim()).unwrap_or_else(|_| panic!("{:?}", ran.stdout));
    let fields = body.as_object().expect("one JSON object");
    // A temporary home that never chose: on, and nothing stated.
    assert_eq!(fields[ACTIVE], "default", "{body}");
    assert!(fields.contains_key(HEADER), "expected {HEADER} in {body}");
    let token = fields[HEADER].as_str().expect("a string").to_string();
    assert_eq!(token.len(), 32, "{token}");
    assert!(
        token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{token}"
    );
    token
}

#[test]
fn it_prints_one_header_with_a_random_id_and_does_not_wait_on_its_input() {
    let home = tempfile::tempdir().expect("a home");
    let first = run(home.path(), &[]);
    assert!(first.success, "{}", first.stderr);
    assert_eq!(first.stderr, "");
    let lingered = first.lingered.expect("the command printed its header");
    assert!(lingered < Duration::from_millis(1500), "{lingered:?}");
    let second = run(home.path(), &[]);
    // Nothing names the session's process: every connect has its own id.
    assert_ne!(token_of(&first), token_of(&second));
    // Stable cross-device machine id is persisted and matches across connects.
    let body1: serde_json::Value = serde_json::from_str(first.stdout.trim()).unwrap();
    let body2: serde_json::Value = serde_json::from_str(second.stdout.trim()).unwrap();
    assert!(
        body1["X-ContextStream-Device-Id"].as_str().is_some(),
        "expected device id header: {body1}"
    );
    assert_eq!(
        body1["X-ContextStream-Device-Id"], body2["X-ContextStream-Device-Id"],
        "device id must stay stable across connects"
    );
    // And no connection token was stored without CLAUDE_CODE_MESSAGING_SOCKET.
    assert!(!home
        .path()
        .join(".contextstream")
        .join("mcp-connections")
        .exists());
}

#[test]
fn it_sends_no_id_where_live_progress_is_turned_off() {
    let home = tempfile::tempdir().expect("a home");
    let ran = run(home.path(), &[("CONTEXTSTREAM_RUN_PROGRESS", "off")]);
    assert!(ran.success, "{}", ran.stderr);
    assert_eq!(ran.stdout.trim(), r#"{"x-contextstream-active":"default"}"#);
    // The hooks' own switch is another matter: the id is still sent.
    let ran = run(home.path(), &[("CONTEXTSTREAM_HOOK_ENABLED", "off")]);
    token_of(&ran);
}

#[test]
fn held_back_it_ends_itself_at_its_deadline_with_the_one_header_it_decided() {
    let home = tempfile::tempdir().expect("a home");
    // Held back a minute (the longest the command takes): a command that
    // waited that out would print its header (the output is checked empty)
    // and take a minute. One that ends at its deadline takes two seconds
    // after it started, plus however long a busy host takes to start it:
    // the upper bound sits well between the two.
    let ran = run(
        home.path(),
        &[("CONTEXTSTREAM_MCP_HEADERS_DELAY_MS", "60000")],
    );
    assert!(ran.success);
    // On or off is decided first and is said even then; the id is not.
    assert_eq!(ran.stdout, "{\"x-contextstream-active\":\"default\"}\n");
    assert_eq!(ran.stderr, "");
    assert!(ran.took >= Duration::from_millis(1900), "{:?}", ran.took);
    assert!(ran.took < Duration::from_secs(30), "{:?}", ran.took);
}

#[cfg(unix)]
#[test]
fn a_reconnect_of_the_same_session_process_sends_the_same_id() {
    let home = tempfile::tempdir().expect("a home");
    let sockets = tempfile::tempdir().expect("a folder");
    // Names with letters no hex digest has, so the check below that a kept
    // file's name holds nothing of the path cannot match by chance.
    let one = sockets.path().join("session-one.sock");
    let other = sockets.path().join("session-two.sock");
    let _one = std::os::unix::net::UnixListener::bind(&one).expect("a socket");
    let _other = std::os::unix::net::UnixListener::bind(&other).expect("a socket");
    let socket = |path: &std::path::Path| path.to_string_lossy().into_owned();

    let first = token_of(&run(
        home.path(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", &socket(&one))],
    ));
    let again = token_of(&run(
        home.path(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", &socket(&one))],
    ));
    assert_eq!(first, again);
    let another_session = token_of(&run(
        home.path(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", &socket(&other))],
    ));
    assert_ne!(first, another_session);
    // A socket that is not there names nothing: a new id, and no error.
    let gone = run(
        home.path(),
        &[(
            "CLAUDE_CODE_MESSAGING_SOCKET",
            &socket(&sockets.path().join("none.sock")),
        )],
    );
    assert_eq!(gone.stderr, "");
    assert_ne!(token_of(&gone), first);

    // What is kept: one small file per session process, holding the id only.
    let kept = home.path().join(".contextstream").join("mcp-connections");
    let files: Vec<_> = std::fs::read_dir(&kept)
        .expect("the folder")
        .flatten()
        .collect();
    assert_eq!(files.len(), 2);
    for file in files {
        let name = file.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains("session") && !name.contains("sock"),
            "{name}"
        );
        let text = std::fs::read_to_string(file.path()).expect("read");
        assert_eq!(text.len(), 32, "{text}");
    }
}

/// Agent name, human title (spaces allowed), and cross-device headers are
/// always forwarded when configured — never gated behind `CONTEXTSTREAM_RUN_PROGRESS_SIGNS`.
#[test]
fn agent_name_title_and_device_headers_are_always_sent_when_configured() {
    let home = tempfile::tempdir().expect("a home");
    let ran = run(
        home.path(),
        &[
            ("CONTEXTSTREAM_AGENT_NAME", "floor-live-runs"),
            ("CONTEXTSTREAM_AGENT_TITLE", "Lead Architect"),
            ("CONTEXTSTREAM_DEVICE_NAME", "workstation-1"),
        ],
    );
    assert!(ran.success, "{}", ran.stderr);
    let body: serde_json::Value =
        serde_json::from_str(ran.stdout.trim()).unwrap_or_else(|_| panic!("{:?}", ran.stdout));
    assert_eq!(
        body["X-ContextStream-Agent-Name"], "floor-live-runs",
        "{body}"
    );
    assert_eq!(
        body["X-ContextStream-Agent-Title"], "Lead Architect",
        "{body}"
    );
    assert_eq!(
        body["X-ContextStream-Device-Name"], "workstation-1",
        "{body}"
    );
    assert!(
        body["X-ContextStream-Device-Id"].as_str().is_some(),
        "{body}"
    );
    assert!(
        body["X-ContextStream-Device-Os"].as_str().is_some(),
        "{body}"
    );
    assert_eq!(body[HEADER].as_str().map(str::len), Some(32), "{body}");
}

/// The stand-in for Claude Code: a shell that runs in the session's folder
/// and starts the command line `"$2" hook mcp-headers` through `sh -c` in
/// its config folder, `$1`, staying above that shell as Claude Code does.
/// Claude Code 2.1.352 and 2.1.353 run their user entry's command so; the
/// command of any other entry they run in the session's folder.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const CLAUDE_CODE: &str = r#"(cd "$1" && exec sh -c '"$0" hook mcp-headers; status=$?; exit "$status"' "$2")
status=$?
exit "$status""#;

/// What the command says, run as Claude Code runs its user entry's for a
/// session in `session`, with its own config folder `config`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn as_user_entry(
    home: &std::path::Path,
    session: &std::path::Path,
    config: &std::path::Path,
    env: &[(&str, &std::ffi::OsStr)],
) -> String {
    let mut command = Command::new("sh");
    command
        .args(["-c", CLAUDE_CODE, "claude"])
        .arg(config)
        .arg(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .current_dir(session)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("CONTEXTSTREAM_WATCH", "0")
        // Nothing listens here: a request that is made fails at once.
        .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command.spawn().expect("the stand-in starts");
    let held_open = child.stdin.take();
    let output = child.wait_with_output().expect("it ends");
    drop(held_open);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(stderr, "");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 output");
    let body: serde_json::Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|_| panic!("{stdout:?}"));
    body[ACTIVE].as_str().expect("the word").to_string()
}

/// A machine whose list is `list` (`~/.contextstream/active.json`), with a
/// session's folder, another folder and Claude Code's config folder.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Machine {
    _temp: tempfile::TempDir,
    base: std::path::PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("a folder");
        let base = temp.path().canonicalize().expect("its path");
        for dir in [
            "home/.contextstream",
            "home/.claude",
            "code/app",
            "code/scratch",
            "claude-config",
        ] {
            std::fs::create_dir_all(base.join(dir)).expect("a folder");
        }
        Self { _temp: temp, base }
    }

    fn home(&self) -> std::path::PathBuf {
        self.base.join("home")
    }

    fn config(&self) -> std::path::PathBuf {
        self.home().join(".claude")
    }

    fn app(&self) -> std::path::PathBuf {
        self.base.join("code/app")
    }

    fn scratch(&self) -> std::path::PathBuf {
        self.base.join("code/scratch")
    }

    /// The setting `active`, and `app` in the list as `state`.
    fn list(&self, active: &str, state: &str) {
        std::fs::write(
            self.home().join(".contextstream/active.json"),
            serde_json::json!({"version": 1, "active": active,
                "folders": [{"path": self.app(), "state": state}]})
            .to_string(),
        )
        .expect("the list");
    }
}

/// Claude Code runs its user entry's command in `~/.claude`. Decided by that
/// folder, every connection of a machine under `projects` was off, and a
/// folder turned off under `everywhere` listed the tools: the command decides
/// for the session's folder instead, the one Claude Code itself runs in.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn run_in_claudes_config_folder_it_decides_for_the_sessions_folder() {
    let machine = Machine::new();
    let (home, config) = (machine.home(), machine.config());

    // Only in my projects, and `app` is on.
    machine.list("projects", "on");
    assert_eq!(as_user_entry(&home, &machine.app(), &config, &[]), "on");
    assert_eq!(
        as_user_entry(&home, &machine.scratch(), &config, &[]),
        "off"
    );

    // Everywhere, and `app` turned off.
    machine.list("everywhere", "off");
    assert_eq!(as_user_entry(&home, &machine.app(), &config, &[]), "off");
    assert_eq!(as_user_entry(&home, &machine.scratch(), &config, &[]), "on");

    // `CLAUDE_CONFIG_DIR` names Claude Code's config folder: there it runs
    // the command then.
    let custom = machine.base.join("claude-config");
    let named = [("CLAUDE_CONFIG_DIR", custom.as_os_str())];
    assert_eq!(as_user_entry(&home, &machine.app(), &custom, &named), "off");
    // Any other folder the command runs in is the one it decides for, as
    // before: Claude Code runs every other entry's command in the session's.
    assert_eq!(as_user_entry(&home, &machine.app(), &custom, &[]), "on");
}

/// A session in the config folder itself: the shell and Claude Code are both
/// there, and nothing else names the folder. The command says what a
/// connection that names no folder is told, not `off`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn where_nothing_names_the_sessions_folder_it_says_default() {
    let machine = Machine::new();
    machine.list("projects", "on");
    let (home, config) = (machine.home(), machine.config());
    assert_eq!(as_user_entry(&home, &config, &config, &[]), "default");
}

/// Where only the session's start names the folder, its record for the
/// session's process does: in an on folder and in an off one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_session_starts_record_names_the_folder_where_nothing_else_does() {
    let machine = Machine::new();
    machine.list("projects", "on");
    let (home, config) = (machine.home(), machine.config());
    let sockets = machine.base.join("s");
    std::fs::create_dir_all(&sockets).expect("a folder");
    let (one, two, three) = (sockets.join("1"), sockets.join("2"), sockets.join("3"));
    let _listening: Vec<_> = [&one, &two, &three]
        .into_iter()
        .map(|path| std::os::unix::net::UnixListener::bind(path).expect("a socket"))
        .collect();

    // Claude Code's session starts: one process in `app` (on), another in
    // `scratch` (off).
    for (socket, folder, session) in [
        (&one, machine.app(), "11111111-2222-4333-8444-555555555555"),
        (
            &two,
            machine.scratch(),
            "66666666-6666-4666-8666-666666666666",
        ),
    ] {
        let input = serde_json::json!({
            "session_id": session,
            "transcript_path": machine.base.join("transcript.jsonl"),
            "cwd": folder,
            "hook_event_name": "SessionStart",
            "source": "startup",
        })
        .to_string();
        let mut start = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        start
            .args(["hook", "session-start"])
            .current_dir(&folder)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            // No start text: only what the dispatcher does before it.
            .env("CONTEXTSTREAM_SESSION_INIT_ENABLED", "false")
            .env("CLAUDE_CODE_MESSAGING_SOCKET", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = start.spawn().expect("the hook starts");
        std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), input.as_bytes())
            .expect("its input");
        let output = child.wait_with_output().expect("the hook ends");
        assert!(output.status.success(), "{output:?}");
    }

    // The session's process connects, its command run where nothing names
    // the session's folder.
    fn socket(path: &std::path::Path) -> [(&'static str, &std::ffi::OsStr); 1] {
        [("CLAUDE_CODE_MESSAGING_SOCKET", path.as_os_str())]
    }
    assert_eq!(as_user_entry(&home, &config, &config, &socket(&one)), "on");
    assert_eq!(as_user_entry(&home, &config, &config, &socket(&two)), "off");
    // A process whose start recorded nothing: waited for, then unknown.
    let started = Instant::now();
    assert_eq!(
        as_user_entry(&home, &config, &config, &socket(&three)),
        "default"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );

    // The records: one small file per process, readable by the person alone,
    // named by a digest.
    let records = home.join(".contextstream/session-folders");
    let files: Vec<_> = std::fs::read_dir(&records)
        .expect("the records")
        .flatten()
        .collect();
    assert_eq!(files.len(), 2);
    for file in files {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().expect("its metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        let name = file.file_name().to_string_lossy().into_owned();
        assert_eq!(name.len(), 32, "{name}");
    }
}
