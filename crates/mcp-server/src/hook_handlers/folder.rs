//! Whether ContextStream is on in the folder a hook runs for.
//!
//! In a folder where ContextStream is off (`mcp_session::active`), a hook
//! answers what it answers with `CONTEXTSTREAM_HOOK_ENABLED=false`: nothing
//! injected, read, captured or sent. The dispatcher decides before any
//! handler runs, so it has to know the folder first: the hook input's `cwd`,
//! else the process's folder. It therefore reads the hook's standard input
//! itself, once, and keeps the text here; every handler takes its input from
//! here ([`stdin_text`]) instead of reading the stream a second time.

use mcp_session::active::{ActiveContext, ActiveDecision, ActiveReason};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// The hook's standard input, once the dispatcher has it whole.
static STDIN_TEXT: Mutex<Option<String>> = Mutex::new(None);

fn kept() -> Option<String> {
    STDIN_TEXT
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
}

/// What the dispatcher's reader has taken from the stream so far.
#[derive(Default)]
struct Taken {
    bytes: Vec<u8>,
    ended: bool,
}

type Shared = Arc<(Mutex<Taken>, Condvar)>;

/// The reader the dispatcher started, when it started one: from then on the
/// stream is its own, and whoever wants the input takes it from here.
static READER: OnceLock<Shared> = OnceLock::new();

/// How long the dispatcher waits for a hook's input to be whole. An editor
/// writes it at once; one that never does keeps the hook no longer than
/// this, and the process's folder decides.
#[cfg(not(test))]
const INPUT_WAIT: Duration = Duration::from_secs(2);

fn read_stdin_now() -> std::io::Result<String> {
    let mut body = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut body)?;
    Ok(body)
}

/// The hook's standard input as text: what the dispatcher read, or, when it
/// read nothing (a handler called on its own), the stream itself. Where the
/// dispatcher gave up waiting for an input that was not whole, this waits
/// for its end, as a handler that reads the stream itself does.
pub(crate) fn stdin_text() -> std::io::Result<String> {
    if let Some(text) = kept() {
        return Ok(text);
    }
    let Some(shared) = READER.get() else {
        return read_stdin_now();
    };
    let (taken, changed) = &**shared;
    let mut taken = taken.lock().unwrap_or_else(|err| err.into_inner());
    while !taken.ended {
        taken = changed.wait(taken).unwrap_or_else(|err| err.into_inner());
    }
    String::from_utf8(taken.bytes.clone())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// [`stdin_text`] parsed as JSON; `fallback` when it is not JSON.
pub(crate) fn stdin_json_or(fallback: Value) -> Value {
    stdin_text()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(fallback)
}

/// Read the hook's standard input for the dispatcher and keep it for the
/// handler. A terminal is never read (a hook run by hand has no input; its
/// handler decides what to do about that, as before). The input is taken as
/// soon as it is one whole JSON value: a client may leave the stream open
/// after it, and the hook does not wait for an end that never comes.
#[cfg(not(test))]
fn take_stdin() -> Option<String> {
    use std::io::{IsTerminal, Read};
    if let Some(text) = kept() {
        return Some(text);
    }
    if std::io::stdin().is_terminal() {
        return None;
    }
    let shared = READER.get_or_init(|| {
        let shared: Shared = Arc::default();
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || {
            let (taken, changed) = &*reader;
            let mut chunk = [0u8; 16 * 1024];
            loop {
                let read = std::io::stdin().lock().read(&mut chunk);
                let mut taken = taken.lock().unwrap_or_else(|err| err.into_inner());
                match read {
                    Ok(0) => taken.ended = true,
                    Ok(read) => taken.bytes.extend_from_slice(&chunk[..read]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => taken.ended = true,
                }
                changed.notify_all();
                if taken.ended {
                    return;
                }
            }
        });
        shared
    });
    let (taken, changed) = &**shared;
    let give_up = std::time::Instant::now() + INPUT_WAIT;
    let mut taken = taken.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        let whole =
            taken.ended || serde_json::from_slice::<serde::de::IgnoredAny>(&taken.bytes).is_ok();
        if whole {
            let text = String::from_utf8(taken.bytes.clone()).ok()?;
            *STDIN_TEXT.lock().unwrap_or_else(|err| err.into_inner()) = Some(text.clone());
            return Some(text);
        }
        let left = give_up.checked_duration_since(std::time::Instant::now())?;
        taken = changed
            .wait_timeout(taken, left)
            .unwrap_or_else(|err| err.into_inner())
            .0;
    }
}

/// In unit tests the process's standard input belongs to the test runner and
/// is never read by the dispatcher: a test gives the input ([`testing`]).
#[cfg(test)]
fn take_stdin() -> Option<String> {
    kept()
}

/// The folder a hook's input names: `cwd` (for a directory change the new
/// one), else where the editor says its workspace is.
pub(super) fn folder_in(input: &Value) -> Option<PathBuf> {
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let first = |field: &str| {
        text(
            input
                .get(field)
                .and_then(Value::as_array)
                .and_then(|list| list.first()),
        )
    };
    text(input.get("new_cwd"))
        .or_else(|| text(input.get("cwd")))
        .or_else(|| text(input.get("tool_info").and_then(|info| info.get("cwd"))))
        .or_else(|| first("workspace_roots"))
        .or_else(|| first("workspaceRoots"))
        .or_else(|| first("workspacePaths"))
}

/// Where the process-level inputs of the decision come from.
#[cfg(not(test))]
pub(crate) fn context() -> ActiveContext {
    ActiveContext::from_process()
}

/// Unit tests never read the real home folder or the runner's environment:
/// they decide from what the test set ([`testing`]), else from the checkout
/// alone.
#[cfg(test)]
pub(crate) fn context() -> ActiveContext {
    testing::CONTEXT
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
        .unwrap_or_default()
}

/// Whether ContextStream is on in `folder`.
pub(crate) fn decide(folder: &Path) -> ActiveDecision {
    mcp_session::active::resolve_active_in(folder, &context())
}

/// How long a hook waits for the decision. It reads a few small local files
/// (about half a millisecond); a disk that does not answer must not keep a
/// hook past its own deadline, which starts only in its handler.
const DECIDE_WAIT: Duration = Duration::from_millis(200);

/// [`decide`], given up after [`DECIDE_WAIT`]: `None` when the files that
/// decide could not be read in time. A hook then runs as it did before
/// folders could be off, with its handler's own deadline over the same
/// slow disk.
pub(crate) fn decide_in_time(folder: &Path) -> Option<ActiveDecision> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let (folder, context) = (folder.to_path_buf(), context());
    std::thread::spawn(move || {
        let _ = sender.send(mcp_session::active::resolve_active_in(&folder, &context));
    });
    receiver.recv_timeout(DECIDE_WAIT).ok()
}

/// Whether ContextStream is on in `folder`, for code that only asks. On
/// when it cannot be decided in time.
pub(crate) fn is_on(folder: impl AsRef<Path>) -> bool {
    decide_in_time(folder.as_ref()).is_none_or(|decision| decision.is_on())
}

/// What the dispatcher knows of a hook before its handler runs.
pub(crate) struct HookFolder {
    /// The hook's input, when it is a JSON object.
    pub input: Option<Value>,
    /// `None`: not decided in time ([`decide_in_time`]).
    pub decision: Option<ActiveDecision>,
}

impl HookFolder {
    /// The decision, when it is that ContextStream is off in the folder.
    pub(crate) fn off(&self) -> Option<&ActiveDecision> {
        self.decision.as_ref().filter(|decision| !decision.is_on())
    }
}

/// The folder this hook was decided for, for the jobs it starts.
static DECIDED_FOR: OnceLock<HookIdentity> = OnceLock::new();

struct HookIdentity {
    folder: PathBuf,
    session: Option<String>,
    mapping: Option<(String, String)>,
}

fn identity_for(cwd: &str) -> Option<&'static HookIdentity> {
    DECIDED_FOR
        .get()
        .filter(|identity| identity.folder == Path::new(cwd))
}

pub(super) fn session_for(cwd: &str) -> Option<&'static str> {
    identity_for(cwd)?.session.as_deref()
}

/// The folder this hook was decided for, where it belongs to `session`.
pub(super) fn of_session(session: &str) -> Option<&'static Path> {
    let identity = DECIDED_FOR.get()?;
    (identity.session.as_deref() == Some(session)).then_some(identity.folder.as_path())
}

/// The top folder of the checkout that holds `folder`, without asking git.
pub(super) fn checkout_of(folder: &Path) -> Option<&Path> {
    folder.ancestors().find(|dir| dir.join(".git").exists())
}

/// Only the mapping verified against this checkout by the folder decision.
pub(super) fn mapped_scope(cwd: &str) -> Option<(Option<String>, Option<String>)> {
    let (workspace, project) = identity_for(cwd)?.mapping.as_ref()?;
    Some((Some(workspace.clone()), Some(project.clone())))
}

/// Tells a detached job the folder of the hook that started it, where the
/// job's own input does not carry one.
const JOB_FOLDER_ENV: &str = "CONTEXTSTREAM_HOOK_JOB_FOLDER";

/// Hand the folder this hook was decided for to a detached job it starts,
/// so the job is decided by the session's folder and not by wherever its
/// process happens to run.
pub(crate) fn hand_on(command: &mut std::process::Command) {
    match DECIDED_FOR.get() {
        Some(identity) => command.env(JOB_FOLDER_ENV, &identity.folder),
        None => command.env_remove(JOB_FOLDER_ENV),
    };
}

/// The folder a starting hook handed on ([`hand_on`]).
pub(crate) fn handed_on() -> Option<PathBuf> {
    std::env::var_os(JOB_FOLDER_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Decide for the hook this process runs. `reads_input`: the hook is given
/// JSON on its standard input (an editor's hook, a detached job). Git's own
/// hooks and the ones given their input as an argument are decided by the
/// process's folder, which is the checkout Git runs them in. `job_folder`:
/// the folder of a detached job whose input does not name it.
pub(crate) fn of_hook(reads_input: bool, job_folder: Option<PathBuf>) -> HookFolder {
    let input = reads_input
        .then(take_stdin)
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object);
    let folder = job_folder
        .or_else(|| input.as_ref().and_then(folder_in))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let decision = decide_in_time(&folder);
    let mapping = decision.as_ref().and_then(|decision| {
        let link = decision.link.as_ref()?;
        if link.source != mcp_session::active::LinkSource::Mapping {
            return None;
        }
        Some((link.workspace_id?.to_string(), link.project_id.to_string()))
    });
    let _ = DECIDED_FOR.set(HookIdentity {
        folder,
        session: input.as_ref().and_then(super::common::host_session_key),
        mapping,
    });
    HookFolder { input, decision }
}

/// One line for the model when it calls a ContextStream tool from a folder
/// where ContextStream is off.
pub(crate) fn tool_refusal(decision: &ActiveDecision) -> String {
    if decision.reason == ActiveReason::ListUnreadable {
        return "ContextStream is off in this folder: this machine's list of folders cannot be read. Run `contextstream-mcp where` to see why.".to_string();
    }
    // The line the local server and the hosted gateway refuse with: a
    // session that connected while the folder was off keeps its tool list
    // until it is started again.
    mcp_client::folder_active::OFF_FOLDER_REFUSAL.to_string()
}

/// What the person is told, once a session, when this machine's list cannot
/// be read: ContextStream is then off in every folder and nothing else says
/// so. `None` for every other reason, which stays silent.
pub(crate) fn unreadable_list_notice(decision: &ActiveDecision) -> Option<String> {
    if decision.is_on() || decision.reason != ActiveReason::ListUnreadable {
        return None;
    }
    let file = decision
        .file
        .as_ref()
        .map(|file| file.display().to_string())
        .unwrap_or_else(|| "~/.contextstream/active.json".to_string());
    Some(format!(
        "ContextStream is off in every folder on this machine: {file} cannot be read. Run `contextstream-mcp where` to see why."
    ))
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub(super) static CONTEXT: Mutex<Option<ActiveContext>> = Mutex::new(None);

    /// Give the dispatcher its input and its home folder for one test; both
    /// are taken back when the value is dropped. Hold the crate's
    /// environment lock around it: the two are process-wide.
    pub(crate) struct Given;

    pub(crate) fn given(stdin: Option<&str>, context: Option<ActiveContext>) -> Given {
        *STDIN_TEXT.lock().unwrap_or_else(|err| err.into_inner()) = stdin.map(str::to_string);
        *CONTEXT.lock().unwrap_or_else(|err| err.into_inner()) = context;
        Given
    }

    impl Drop for Given {
        fn drop(&mut self) {
            *STDIN_TEXT.lock().unwrap_or_else(|err| err.into_inner()) = None;
            *CONTEXT.lock().unwrap_or_else(|err| err.into_inner()) = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_folder_is_the_inputs_cwd_and_for_a_directory_change_the_new_one() {
        assert_eq!(
            folder_in(&json!({"cwd": "/work/app"})),
            Some(PathBuf::from("/work/app"))
        );
        assert_eq!(
            folder_in(&json!({"cwd": "/work/app", "old_cwd": "/work/app", "new_cwd": "/tmp/x"})),
            Some(PathBuf::from("/tmp/x"))
        );
        assert_eq!(
            folder_in(&json!({"workspace_roots": ["/work/cursor"]})),
            Some(PathBuf::from("/work/cursor"))
        );
        assert_eq!(
            folder_in(&json!({"tool_info": {"cwd": "/work/windsurf"}})),
            Some(PathBuf::from("/work/windsurf"))
        );
        assert_eq!(folder_in(&json!({"cwd": "  "})), None);
        assert_eq!(folder_in(&json!({})), None);
    }

    /// A detached job whose input names no folder is decided by the folder
    /// it was started for, before its input's and before the process's.
    #[test]
    fn a_job_is_decided_by_the_folder_it_was_started_for() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let (on, off) = (base.join("app"), base.join("scratch"));
        for dir in [&on, &off, &base.join("home/.contextstream")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            base.join("home/.contextstream/active.json"),
            json!({"version": 1, "active": "projects",
                "folders": [{"path": on, "state": "on"}]})
            .to_string(),
        )
        .unwrap();
        let context = ActiveContext {
            env_value: None,
            home: Some(base.join("home")),
        };
        let input = json!({ "cwd": on }).to_string();
        let _given = testing::given(Some(&input), Some(context));
        // The input's folder, when nothing else is given.
        assert!(of_hook(true, None).off().is_none());
        // The folder it was started for comes first.
        assert!(of_hook(true, Some(off.clone())).off().is_some());
        let none = json!({}).to_string();
        *STDIN_TEXT.lock().unwrap() = Some(none);
        assert!(of_hook(true, Some(on.clone())).off().is_none());
        assert!(of_hook(true, Some(off)).off().is_some());
    }

    #[test]
    fn only_an_unreadable_list_is_told_to_the_person_and_no_folder_is_named() {
        let home = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(home.path()).unwrap();
        let state = home_path.join(".contextstream");
        std::fs::create_dir_all(&state).unwrap();
        let folder = home_path.join("secret-client");
        std::fs::create_dir_all(&folder).unwrap();
        let context = ActiveContext {
            env_value: None,
            home: Some(home_path.clone()),
        };
        let decide = |folder: &Path| mcp_session::active::resolve_active_in(folder, &context);

        std::fs::write(state.join("active.json"), r#"{"active":"projects"}"#).unwrap();
        let off = decide(&folder);
        assert!(!off.is_on());
        assert_eq!(unreadable_list_notice(&off), None);
        assert!(!tool_refusal(&off).contains("secret-client"));
        assert!(tool_refusal(&off).contains("contextstream-mcp on"));
        assert_eq!(tool_refusal(&off).lines().count(), 1);

        std::fs::write(state.join("active.json"), "not json").unwrap();
        let unreadable = decide(&folder);
        assert_eq!(unreadable.reason, ActiveReason::ListUnreadable);
        let notice = unreadable_list_notice(&unreadable).expect("a notice");
        assert!(notice.contains("active.json"), "{notice}");
        assert!(notice.contains("contextstream-mcp where"), "{notice}");
        assert!(!notice.contains("secret-client"), "{notice}");
        assert!(tool_refusal(&unreadable).contains("contextstream-mcp where"));

        std::fs::remove_file(state.join("active.json")).unwrap();
        let on = decide(&folder);
        assert!(on.is_on());
        assert_eq!(unreadable_list_notice(&on), None);
    }
}
