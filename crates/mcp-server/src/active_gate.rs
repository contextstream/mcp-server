//! What the server answers from a folder where ContextStream is off.
//!
//! In an off folder the tools are not listed, and a tool call gets one line
//! back ([`OFF_FOLDER_REFUSAL`]): nothing is read or written for it and no
//! request is sent to the API.
//!
//! - **The local server** ([`LocalActiveGate`]) asks the machine's own rule
//!   (`mcp_session::active`) for the folder it was started in (else for its
//!   client's one root), and for a folder a call names: in `folder_path`, or
//!   a check in `cwd`. It also says what a session init states about creating
//!   a project.
//! - **The hosted gateway** cannot read the caller's disk; the caller's
//!   machine states its answer in a header
//!   (`mcp_client::folder_active::ACTIVE_HEADER`) and `transport::http`
//!   answers with the same results from here.

use mcp_client::checkouts::folder_of_uri;
use mcp_client::folder_active::OFF_FOLDER_REFUSAL;
use mcp_session::active::{
    parse_active_env, resolve_active_in, ActiveContext, ActiveDecision, ActiveReason,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

/// How deep a call's arguments are searched for a folder: the call's own, and
/// those of an operation it carries (`execute_operation`, `batch_operations`).
const FOLDER_ARGUMENT_DEPTH: usize = 5;

/// The `tools/list` result of an off folder.
pub fn empty_tools_list() -> Value {
    json!({ "tools": [] })
}

/// The `tools/call` result of an off folder: the one line, as an error
/// result so the agent reads it and does not retry.
pub fn refused_call_result() -> Value {
    json!({
        "content": [{ "type": "text", "text": OFF_FOLDER_REFUSAL }],
        "isError": true
    })
}

/// What a call says in every argument `name`, its own and those of the
/// operations it carries.
fn said_in<'a>(name: &str, value: &'a Value, depth: usize, found: &mut Vec<&'a str>) {
    if depth == 0 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                match value {
                    Value::String(said) if key == name => {
                        if !said.trim().is_empty() {
                            found.push(said);
                        }
                    }
                    _ => said_in(name, value, depth - 1, found),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                said_in(name, item, depth - 1, found);
            }
        }
        _ => {}
    }
}

/// Every `folder_path` a call names.
fn named_folders(arguments: &Value) -> Vec<&str> {
    let mut found = Vec::new();
    said_in("folder_path", arguments, FOLDER_ARGUMENT_DEPTH, &mut found);
    found
}

/// The folders of the checks a call asks for (`mcp_tools::call_folder`). One
/// named by a relative path is no other folder than the session's.
fn checked_folders(arguments: &Value) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let argument = mcp_tools::call_folder::ARGUMENT;
    said_in(argument, arguments, FOLDER_ARGUMENT_DEPTH, &mut found);
    let folders = found
        .into_iter()
        .filter_map(|cwd| mcp_tools::call_folder::absolute(cwd.trim()));
    folders.collect()
}

/// The first `folder_path` a call names, its own or an operation's it
/// carries (the same search [`LocalActiveGate::call_is_refused`] makes).
pub(crate) fn first_named_folder(arguments: &Value) -> Option<String> {
    let named = named_folders(arguments);
    named.first().map(|folder| folder.trim().to_string())
}

/// Whether a call runs `init`: the tool itself, or an operation a router
/// call carries (`execute_operation(name="init", …)`).
pub(crate) fn is_init_call(tool_name: &str, arguments: &Value) -> bool {
    tool_name == "init"
        || (tool_name == "execute_operation"
            && arguments.get("name").and_then(Value::as_str) == Some("init"))
}

/// Whether `folder` says where a session is: an absolute folder that is
/// neither the home folder nor the filesystem root. A client with no folder
/// of its own starts there (a desktop app, an editor that starts every
/// server from one place, `agy` run from the home folder).
pub(crate) fn names_a_session_folder(folder: &Path, home: Option<&Path>) -> bool {
    if !folder.is_absolute() {
        return false;
    }
    let resolved = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    if resolved.parent().is_none() {
        return false;
    }
    let home = home.map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()));
    home.as_deref() != Some(resolved.as_path())
}

/// The one folder among `folders` that says where a session is
/// ([`names_a_session_folder`]); none when no folder or more than one does.
/// A client started in the home folder lists it beside the folder it was
/// given (`agy --add-dir`), which is the session's.
pub(crate) fn the_one_session_folder(
    folders: impl IntoIterator<Item = PathBuf>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let mut found: Vec<(PathBuf, PathBuf)> = Vec::new();
    for folder in folders {
        if !names_a_session_folder(&folder, home) {
            continue;
        }
        let resolved = std::fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone());
        if !found.iter().any(|(_, seen)| *seen == resolved) {
            found.push((folder, resolved));
        }
    }
    match found.len() {
        1 => found.pop().map(|(folder, _)| folder),
        _ => None,
    }
}

/// What the client said its roots are (`roots/list`).
#[derive(Debug, Default)]
struct ClientRoots {
    /// The client named its roots, or could not answer: the server waits for
    /// them no longer.
    settled: bool,
    /// Its one root that says where the session is.
    folder: Option<PathBuf>,
}

/// The local server's answer to "is ContextStream on here".
///
/// The server learns the session's folder from the `folder_path` a call
/// names (an `init` stores it as the session's folder), and otherwise from
/// the folder the process was started in. A start folder that is the home
/// folder or the filesystem root ([`names_a_session_folder`]) says nothing
/// about the session: there, a client that declares roots is asked for them
/// (`transport::stdio_roots`), and its one root that names a folder is the
/// session's folder ([`Self::note_roots`]). Otherwise the folder is unknown
/// until a call names one. It reads no editor variable.
///
/// Every question reads the machine's files again, so `contextstream-mcp on`
/// and `off` take effect without a restart of the server.
#[derive(Debug)]
pub struct LocalActiveGate {
    start_folder: Option<PathBuf>,
    context: ActiveContext,
    /// An `init` for an off folder was refused, and no `init` for a folder
    /// that is on has succeeded since: the session is in an off folder.
    session_refused: AtomicBool,
    roots: RwLock<ClientRoots>,
}

impl LocalActiveGate {
    /// The folder this process was started in, its environment and its home.
    pub fn from_process() -> Self {
        Self::new(std::env::current_dir().ok(), ActiveContext::from_process())
    }

    pub fn new(start_folder: Option<PathBuf>, context: ActiveContext) -> Self {
        Self {
            start_folder,
            context,
            session_refused: AtomicBool::new(false),
            roots: RwLock::new(ClientRoots::default()),
        }
    }

    pub fn decision(&self, folder: &Path) -> ActiveDecision {
        resolve_active_in(folder, &self.context)
    }

    pub fn folder_is_on(&self, folder: &str) -> bool {
        self.decision(Path::new(folder.trim())).is_on()
    }

    fn names_a_session_folder(&self, folder: &Path) -> bool {
        names_a_session_folder(folder, self.context.home.as_deref())
    }

    /// The folder the server was started in, when it says where the session
    /// is.
    fn known_start_folder(&self) -> Option<&Path> {
        self.start_folder
            .as_deref()
            .filter(|folder| self.names_a_session_folder(folder))
    }

    /// Whether the client's roots can say where the session is: the folder
    /// the server was started in does not.
    pub fn reads_roots(&self) -> bool {
        self.known_start_folder().is_none()
    }

    /// Take the client's answer to `roots/list`: its result, or `None` when
    /// it could not answer. A client that answers with no roots may not have
    /// its folders yet (`agy` answers none until its workspace is set, then
    /// says its roots changed), so no roots settle nothing until the client
    /// has named some once.
    pub fn note_roots(&self, answer: Option<&Value>) {
        let mut roots = self
            .roots
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match answer
            .and_then(|result| result.get("roots"))
            .and_then(Value::as_array)
        {
            Some(listed) if listed.is_empty() && !roots.settled => {}
            Some(listed) => {
                roots.settled = true;
                roots.folder = the_one_session_folder(
                    listed
                        .iter()
                        .filter_map(|root| root.get("uri").and_then(Value::as_str))
                        .filter_map(folder_of_uri),
                    self.context.home.as_deref(),
                );
            }
            None => roots.settled = true,
        }
    }

    /// Whether the client has named its roots, or could not.
    pub fn roots_settled(&self) -> bool {
        self.roots
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settled
    }

    /// The client's one root, when the start folder says nothing.
    fn roots_folder(&self) -> Option<PathBuf> {
        if !self.reads_roots() {
            return None;
        }
        self.roots
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .folder
            .clone()
    }

    /// The folder that says where the session is before a call names one:
    /// the folder the server was started in, else its client's one root.
    pub(crate) fn known_folder(&self) -> Option<PathBuf> {
        self.known_start_folder()
            .map(Path::to_path_buf)
            .or_else(|| self.roots_folder())
    }

    /// The decision for the folder that says where the session is before a
    /// call names one (the start folder, else the client's one root). `None`
    /// while no folder says it.
    pub fn session_decision(&self) -> Option<ActiveDecision> {
        self.known_folder().map(|folder| self.decision(&folder))
    }

    /// Whether ContextStream is on where the session is, as far as the
    /// server knows before a call names a folder: where it was started, else
    /// its client's one root. This decides the tool listing, the handshake
    /// and (at start, before any root is known) background work.
    ///
    /// A server that does not know its session's folder (started in no
    /// folder, the home folder or the filesystem root, with no one root) is
    /// not in an off folder: it lists its tools as before, and each call is
    /// judged by the folder it names. Only `CONTEXTSTREAM_ACTIVE` set to off,
    /// which is about every folder, turns such a server off.
    pub fn session_is_on(&self) -> bool {
        if let Some(folder) = self.known_folder() {
            return self.decision(&folder).is_on();
        }
        self.context
            .env_value
            .as_deref()
            .and_then(parse_active_env)
            .is_none_or(|state| state.is_on())
    }

    /// Whether a tool call comes from an off folder.
    ///
    /// - It names folders (`folder_path`): refused when one of them is off.
    ///   So is a check of an off folder (`cwd`).
    /// - It names none: it follows the session. Refused after an `init` for
    ///   an off folder was refused, until an `init` for a folder that is on
    ///   succeeds ([`Self::note_call_answered`]). Otherwise judged by the
    ///   session's folder (`session_folder`, what the last `init` stored),
    ///   else by the start folder, else by the client's one root, where one
    ///   of them says where the session is; with none, served as before.
    pub fn call_is_refused(
        &self,
        tool_name: &str,
        arguments: &Value,
        session_folder: Option<&str>,
    ) -> bool {
        let named = named_folders(arguments);
        if !named.is_empty() {
            let refused = named.into_iter().any(|folder| !self.folder_is_on(folder));
            if refused && is_init_call(tool_name, arguments) {
                self.session_refused.store(true, Ordering::SeqCst);
            }
            return refused;
        }
        let checked = checked_folders(arguments);
        if !checked.is_empty() && !is_init_call(tool_name, arguments) {
            return checked.iter().any(|folder| !self.decision(folder).is_on());
        }
        if self.session_refused.load(Ordering::SeqCst) {
            return true;
        }
        let session_folder = session_folder
            .map(|folder| Path::new(folder.trim()))
            .filter(|folder| !folder.as_os_str().is_empty())
            .filter(|folder| self.names_a_session_folder(folder));
        match session_folder {
            Some(folder) => !self.decision(folder).is_on(),
            None => !self.session_is_on(),
        }
    }

    /// Whether the session is in an off folder, as its refused `init` showed.
    #[cfg(unix)]
    pub(crate) fn session_was_refused(&self) -> bool {
        self.session_refused.load(Ordering::SeqCst)
    }

    /// The program before this one refused the session's `init`
    /// (`crate::handover`), and the session is still where it was.
    pub(crate) fn note_session_refused(&self) {
        self.session_refused.store(true, Ordering::SeqCst);
    }

    /// A call that was not refused has been answered. An `init` that named a
    /// folder (all of them on, or it would have been refused) and succeeded
    /// puts the session in an on folder again.
    pub fn note_call_answered(&self, tool_name: &str, arguments: &Value, succeeded: bool) {
        if !succeeded || !is_init_call(tool_name, arguments) {
            return;
        }
        if !named_folders(arguments).is_empty() {
            self.session_refused.store(false, Ordering::SeqCst);
        }
    }

    /// What a session init for `folder` states about creating a project
    /// when the caller stated nothing (`skip_project_creation`).
    ///
    /// - Folder off: never create. A call from an off folder is refused
    ///   before any request; this is for an init that reaches the client
    ///   some other way.
    /// - Folder on only because this machine has never chosen (the setting
    ///   is unset): nothing, the request of before the setting existed. The
    ///   account's saved choice, if any, then decides at the API.
    /// - Folder linked: nothing. The link names the project, so init
    ///   resolves it as before.
    /// - Otherwise this machine decided the folder is on (the environment,
    ///   an entry of its own, or the setting `everywhere` chosen here): the
    ///   person asked for it, so creating is allowed and the request says
    ///   so, whatever the account's saved choice is.
    pub fn skip_project_creation(&self, folder: &str) -> Option<bool> {
        let decision = self.decision(Path::new(folder.trim()));
        if !decision.is_on() {
            return Some(true);
        }
        let never_chosen =
            decision.reason == ActiveReason::SettingEverywhere && !decision.setting_explicit;
        if never_chosen || decision.link.is_some() {
            return None;
        }
        Some(false)
    }
}

static PROCESS_GATE: RwLock<Option<Arc<LocalActiveGate>>> = RwLock::new(None);

tokio::task_local! {
    /// A test's own gate in place of the process's.
    static TASK_GATE: Arc<LocalActiveGate>;
}

fn project_creation_of(
    gate: Arc<LocalActiveGate>,
) -> Arc<mcp_client::folder_active::LocalProjectCreation> {
    Arc::new(move |folder: &str| gate.skip_project_creation(folder))
}

/// Make `gate` this process's answer. Called once by the local (stdio)
/// server before it serves; the hosted gateway and the hooks never call it.
pub fn install(gate: LocalActiveGate) -> Arc<LocalActiveGate> {
    let gate = Arc::new(gate);
    mcp_client::folder_active::set_local_project_creation(project_creation_of(gate.clone()));
    *PROCESS_GATE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate.clone());
    gate
}

/// Run a future as a local server with `gate`, whatever the process
/// installed. Tests use it with a temporary home so that none of them
/// changes what another is answered.
pub async fn run_with_gate<F, Fut>(gate: LocalActiveGate, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    let gate = Arc::new(gate);
    mcp_client::folder_active::run_with_local_project_creation(
        project_creation_of(gate.clone()),
        || TASK_GATE.scope(gate, f()),
    )
    .await
}

/// The gate of the local server serving this request. None in a process
/// that is not the local server: there the folder is not this machine's to
/// judge.
pub fn current() -> Option<Arc<LocalActiveGate>> {
    if let Ok(gate) = TASK_GATE.try_with(Arc::clone) {
        return Some(gate);
    }
    PROCESS_GATE
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Whether the local server serving this request knows its session is in an
/// off folder ([`LocalActiveGate::session_is_on`]).
pub fn session_is_off() -> bool {
    current().is_some_and(|gate| !gate.session_is_on())
}

/// Whether the local server serving this request must refuse this tool
/// call ([`LocalActiveGate::call_is_refused`]).
pub fn call_is_refused(tool_name: &str, arguments: &Value, session_folder: Option<&str>) -> bool {
    current().is_some_and(|gate| gate.call_is_refused(tool_name, arguments, session_folder))
}

/// Tell the local server's gate how a call it let through was answered
/// ([`LocalActiveGate::note_call_answered`]).
pub fn note_call_answered(tool_name: &str, arguments: &Value, succeeded: bool) {
    if let Some(gate) = current() {
        gate.note_call_answered(tool_name, arguments, succeeded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_session::active::{
        ActiveEntry, ActiveFile, ActiveSetting, ActiveState, ACTIVE_FILE_NAME,
    };

    /// A temporary home with its own `active.json`, and folders beside it.
    /// Nothing here reads the real home folder.
    struct Machine {
        _base: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
    }

    impl Machine {
        fn new(setting: Option<ActiveSetting>, folders: Vec<ActiveEntry>) -> Self {
            let base = tempfile::tempdir().expect("tempdir");
            let root = std::fs::canonicalize(base.path()).expect("canonical base");
            let home = root.join("home");
            std::fs::create_dir_all(home.join(".contextstream")).expect("home");
            if setting.is_some() || !folders.is_empty() {
                let file = ActiveFile {
                    active: setting,
                    folders,
                    ..ActiveFile::default()
                };
                std::fs::write(
                    home.join(".contextstream").join(ACTIVE_FILE_NAME),
                    serde_json::to_string(&file).expect("active.json"),
                )
                .expect("write active.json");
            }
            Self {
                _base: base,
                root,
                home,
            }
        }

        fn folder(&self, name: &str) -> PathBuf {
            let folder = self.root.join(name);
            std::fs::create_dir_all(&folder).expect("folder");
            folder
        }

        fn write(&self, setting: Option<ActiveSetting>, folders: Vec<ActiveEntry>) {
            let file = ActiveFile {
                active: setting,
                folders,
                ..ActiveFile::default()
            };
            std::fs::write(
                self.home.join(".contextstream").join(ACTIVE_FILE_NAME),
                serde_json::to_string(&file).expect("active.json"),
            )
            .expect("write active.json");
        }

        fn gate(&self, start: Option<&Path>, env: Option<&str>) -> LocalActiveGate {
            LocalActiveGate::new(
                start.map(Path::to_path_buf),
                ActiveContext {
                    env_value: env.map(str::to_string),
                    home: Some(self.home.clone()),
                },
            )
        }
    }

    fn text(path: &Path) -> String {
        path.to_string_lossy().to_string()
    }

    /// A call that names no folder, in a session with no folder yet.
    fn folderless(gate: &LocalActiveGate) -> bool {
        gate.call_is_refused("search", &json!({ "query": "x" }), None)
    }

    fn init_of(gate: &LocalActiveGate, folder: &Path) -> bool {
        gate.call_is_refused("init", &json!({ "folder_path": text(folder) }), None)
    }

    #[test]
    fn with_nothing_set_every_folder_is_on_and_nothing_is_stated() {
        let machine = Machine::new(None, Vec::new());
        let work = machine.folder("work");
        let gate = machine.gate(Some(&work), None);
        assert!(gate.session_is_on());
        assert!(!folderless(&gate));
        assert!(!init_of(&gate, &machine.folder("other")));
        assert_eq!(gate.skip_project_creation(&text(&work)), None);
        // The setting chosen as `everywhere` on this machine is the same for
        // the tools, and the machine has now said so: creating is allowed
        // whatever the account's saved choice is.
        let machine = Machine::new(Some(ActiveSetting::Everywhere), Vec::new());
        let work = machine.folder("work");
        let gate = machine.gate(Some(&work), None);
        assert!(gate.session_is_on());
        assert_eq!(gate.skip_project_creation(&text(&work)), Some(false));
    }

    #[test]
    fn a_check_is_judged_by_the_folder_it_is_about() {
        let machine = Machine::new(None, Vec::new());
        let on = machine.folder("on");
        let off = machine.folder("off");
        machine.write(None, vec![ActiveEntry::path(text(&off), ActiveState::Off)]);
        let check = |cwd: &str| json!({ "command": "npm test", "cwd": cwd });
        for start in [&on, &off] {
            let gate = machine.gate(Some(start), None);
            let refused = |call: Value| gate.call_is_refused("check", &call, None);
            assert!(!refused(check(&text(&on.join("web")))));
            assert!(refused(check(&text(&off.join("web")))));
            let routed =
                |folder: &Path| json!({ "name": "verify", "arguments": { "cwd": text(folder) } });
            assert!(!gate.call_is_refused("execute_operation", &routed(&on), None));
            assert!(gate.call_is_refused("execute_operation", &routed(&off), None));
            let both = json!({ "operations": [routed(&on), routed(&off)] });
            assert!(gate.call_is_refused("batch_operations", &both, None));
            // A relative path and none are the session's folder.
            for cwd in ["web", "", " "] {
                assert_eq!(refused(check(cwd)), start == &off, "{cwd:?}");
            }
            // A folder named the other tools' way decides, and an init knows no other.
            let both = json!({ "cwd": text(&off), "folder_path": text(&on) });
            assert!(!gate.call_is_refused("project", &both, None));
            let init = json!({ "cwd": text(&off) });
            assert_eq!(gate.call_is_refused("init", &init, None), start == &off);
        }
        assert_eq!(first_named_folder(&check(&text(&on))), None);

        // After a refused init a check of a folder that is on is served, and moves nothing.
        let gate = machine.gate(Some(&machine.home), None);
        assert!(init_of(&gate, &off));
        assert!(!gate.call_is_refused("check", &check(&text(&on)), None));
        gate.note_call_answered("check", &check(&text(&on)), true);
        assert!(folderless(&gate));
    }

    #[test]
    fn a_call_is_judged_by_the_folder_it_names_else_by_the_start_folder() {
        let machine = Machine::new(None, Vec::new());
        let on = machine.folder("on");
        let off = machine.folder("off");
        machine.write(None, vec![ActiveEntry::path(text(&off), ActiveState::Off)]);

        let started_on = machine.gate(Some(&on), None);
        assert!(started_on.session_is_on());
        assert!(!folderless(&started_on));
        let named = |arguments: Value| started_on.call_is_refused("project", &arguments, None);
        assert!(named(json!({ "folder_path": text(&off) })));
        assert!(named(json!({ "folder_path": text(&off.join("src")) })));
        // An operation a call carries names its folder one level down.
        assert!(named(json!({
            "name": "project", "arguments": { "folder_path": text(&off) }
        })));
        assert!(named(json!({
            "operations": [
                { "name": "project", "arguments": { "folder_path": text(&on) } },
                { "name": "project", "arguments": { "folder_path": text(&off) } }
            ]
        })));
        // None of these was an `init`: the session is where it was.
        assert!(!folderless(&started_on));

        let started_off = machine.gate(Some(&off), None);
        assert!(!started_off.session_is_on());
        assert!(folderless(&started_off));
        assert!(started_off.call_is_refused("init", &json!({ "folder_path": "  " }), None));
        assert!(!started_off.call_is_refused(
            "project",
            &json!({ "folder_path": text(&on) }),
            None
        ));
    }

    #[test]
    fn under_projects_an_unlinked_folder_is_off_and_an_entry_turns_it_on() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let plain = machine.folder("plain");
        let gate = machine.gate(Some(&plain), None);
        assert!(!gate.session_is_on());
        assert!(folderless(&gate));
        // Off: never create, should an init be built all the same.
        assert_eq!(gate.skip_project_creation(&text(&plain)), Some(true));

        let asked = machine.folder("asked");
        machine.write(
            Some(ActiveSetting::Projects),
            vec![ActiveEntry::path(text(&asked), ActiveState::On)],
        );
        let gate = machine.gate(Some(&asked), None);
        assert!(gate.session_is_on());
        // On through an entry of its own, not linked: creating is allowed
        // and the request says so.
        assert_eq!(gate.skip_project_creation(&text(&asked)), Some(false));
        assert_eq!(
            gate.skip_project_creation(&text(&machine.folder("elsewhere"))),
            Some(true)
        );
        // The home folder is never a project of its own under `projects`.
        assert_eq!(gate.skip_project_creation(&text(&machine.home)), Some(true));
    }

    #[test]
    fn the_environment_decides_before_the_setting() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let plain = machine.folder("plain");
        let gate = machine.gate(Some(&plain), Some("on"));
        assert!(gate.session_is_on());
        assert_eq!(gate.skip_project_creation(&text(&plain)), Some(false));

        let machine = Machine::new(None, Vec::new());
        let plain = machine.folder("plain");
        let gate = machine.gate(Some(&plain), Some("off"));
        assert!(!gate.session_is_on());
        assert!(init_of(&gate, &plain));
    }

    #[test]
    fn a_server_started_in_no_folder_the_home_folder_or_the_root_is_not_in_an_off_folder() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let home = machine.home.clone();
        for start in [None, Some(home.as_path()), Some(Path::new("/"))] {
            let gate = machine.gate(start, None);
            assert!(gate.session_is_on(), "{start:?}");
            // Before any init, a call that names no folder is served.
            assert!(!folderless(&gate), "{start:?}");
            // A session whose folder is the home folder (an init the server
            // ran for itself from where it was started) says nothing either.
            assert!(
                !gate.call_is_refused("search", &json!({}), Some(&text(&home))),
                "{start:?}"
            );
            // `CONTEXTSTREAM_ACTIVE` is about every folder.
            let off = machine.gate(start, Some("off"));
            assert!(!off.session_is_on(), "{start:?}");
            assert!(folderless(&off), "{start:?}");
        }
        // An unreadable list does not turn such a server off; a folder a
        // call names is still off under it.
        std::fs::write(
            machine.home.join(".contextstream").join(ACTIVE_FILE_NAME),
            "[]",
        )
        .unwrap();
        let gate = machine.gate(Some(&home), None);
        assert!(gate.session_is_on());
        assert!(init_of(&gate, &machine.folder("anything")));

        // No home folder known: nothing says off.
        let homeless = LocalActiveGate::new(None, ActiveContext::default());
        assert!(homeless.session_is_on());
    }

    #[test]
    fn calls_that_name_no_folder_follow_the_session() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let on = machine.folder("asked");
        let other_on = machine.folder("asked-too");
        let off = machine.folder("plain");
        machine.write(
            Some(ActiveSetting::Projects),
            vec![
                ActiveEntry::path(text(&on), ActiveState::On),
                ActiveEntry::path(text(&other_on), ActiveState::On),
            ],
        );
        let gate = machine.gate(Some(&machine.home), None);
        assert!(!folderless(&gate));

        // An init for an off folder is refused, and so is what follows it.
        assert!(init_of(&gate, &off));
        assert!(folderless(&gate));
        // A call for an on folder is served, but only an init that succeeds
        // moves the session.
        assert!(!gate.call_is_refused("project", &json!({ "folder_path": text(&on) }), None));
        gate.note_call_answered("project", &json!({ "folder_path": text(&on) }), true);
        assert!(folderless(&gate));
        assert!(!init_of(&gate, &on));
        gate.note_call_answered("init", &json!({ "folder_path": text(&on) }), false);
        assert!(folderless(&gate), "an init that failed moved nothing");
        gate.note_call_answered("init", &json!({ "folder_path": text(&on) }), true);
        assert!(!folderless(&gate));

        // The same through a router call.
        let routed =
            |folder: &Path| json!({ "name": "init", "arguments": { "folder_path": text(folder) } });
        assert!(gate.call_is_refused("execute_operation", &routed(&off), None));
        assert!(folderless(&gate));
        assert!(!gate.call_is_refused("execute_operation", &routed(&other_on), None));
        gate.note_call_answered("execute_operation", &routed(&other_on), true);
        assert!(!folderless(&gate));

        // The session's folder, once an init stored it, is asked each time:
        // turned off later, its calls are refused.
        assert!(!gate.call_is_refused("search", &json!({}), Some(&text(&on))));
        machine.write(Some(ActiveSetting::Projects), Vec::new());
        assert!(gate.call_is_refused("search", &json!({}), Some(&text(&on))));
    }

    /// A checkout linked to a project the way `contextstream-mcp on` links
    /// one (the `linked_app` fixture of the shared cases).
    fn linked_checkout(machine: &Machine, name: &str) -> PathBuf {
        const FINGERPRINT: &str = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
        let folder = machine.folder(name);
        std::fs::create_dir_all(folder.join(".git/contextstream")).unwrap();
        std::fs::write(
            folder.join(".git/contextstream/repository-id"),
            format!("{FINGERPRINT}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
        std::fs::write(
            folder.join(".contextstream/config.json"),
            json!({
                "workspace_id": "22222222-2222-4222-8222-222222222222",
                "workspace_name": "Engineering",
                "project_id": "33333333-3333-4333-8333-333333333333",
                "project_name": "app",
                "checkout_root": text(&folder),
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        )
        .unwrap();
        folder
    }

    #[test]
    fn started_in_the_home_folder_under_projects_each_init_is_judged_by_its_folder() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let linked = linked_checkout(&machine, "app");
        let also_linked = linked_checkout(&machine, "site");
        let unlinked = machine.folder("notes");
        let gate = machine.gate(Some(&machine.home), None);

        // The tools are listed: the server does not know its folder.
        assert!(gate.session_is_on());
        // An init that names a linked folder is served, with the request of
        // before: the link names the project.
        assert!(
            gate.decision(&linked).link.is_some(),
            "the fixture is a link"
        );
        assert!(!init_of(&gate, &linked));
        assert_eq!(gate.skip_project_creation(&text(&linked)), None);
        gate.note_call_answered("init", &json!({ "folder_path": text(&linked) }), true);
        assert!(!folderless(&gate));
        assert!(!gate.call_is_refused("search", &json!({}), Some(&text(&linked))));

        // An init that names an unlinked folder is refused, and then a call
        // that names no folder is refused too.
        assert!(init_of(&gate, &unlinked));
        assert!(folderless(&gate));
        assert!(gate.call_is_refused("search", &json!({}), Some(&text(&linked))));

        // An init for a linked folder succeeds: folderless calls are served.
        assert!(!init_of(&gate, &also_linked));
        gate.note_call_answered("init", &json!({ "folder_path": text(&also_linked) }), true);
        assert!(!folderless(&gate));
        assert!(!gate.call_is_refused("search", &json!({}), Some(&text(&also_linked))));
    }

    /// The `roots/list` result of a client whose roots are `folders`.
    fn roots<P: AsRef<Path>>(folders: impl IntoIterator<Item = P>) -> Value {
        let roots: Vec<Value> = folders
            .into_iter()
            .map(|folder| {
                json!({ "uri": format!("file://{}", folder.as_ref().display()), "name": "x" })
            })
            .collect();
        json!({ "roots": roots })
    }

    #[test]
    fn started_in_the_home_folder_the_clients_one_root_is_the_sessions_folder() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let linked = linked_checkout(&machine, "app");
        let plain = machine.folder("notes");
        let home = machine.home.clone();
        let gate = machine.gate(Some(&home), None);
        assert!(gate.reads_roots());
        assert!(!gate.roots_settled());
        assert!(gate.session_is_on(), "no root yet: served as before");

        // No roots yet (`agy` before its workspace is set) settle nothing.
        gate.note_roots(Some(&json!({ "roots": [] })));
        assert!(!gate.roots_settled());
        assert!(gate.session_is_on());

        // `agy --add-dir` from the home folder: the home folder and the
        // session's. The session is in the unlinked folder, off here.
        gate.note_roots(Some(&roots([&home, &plain])));
        assert!(gate.roots_settled());
        assert!(!gate.session_is_on());
        assert!(folderless(&gate));
        // A call that names a folder is still judged by that folder.
        assert!(!gate.call_is_refused("project", &json!({ "folder_path": text(&linked) }), None));
        // So is a session whose init stored a folder.
        assert!(!gate.call_is_refused("search", &json!({}), Some(&text(&linked))));

        // Its roots change to the linked checkout: on.
        gate.note_roots(Some(&roots([&home, &linked])));
        assert!(gate.session_is_on());
        assert!(!folderless(&gate));
        // The same folder twice is one root.
        gate.note_roots(Some(&roots([&linked, &linked.join("."), &home])));
        assert!(gate.session_is_on());
        gate.note_roots(Some(&roots([&plain, &plain])));
        assert!(!gate.session_is_on());

        // Two folders: no one root, so the folder is unknown again.
        gate.note_roots(Some(&roots([&linked, &plain])));
        assert!(gate.session_is_on());
        assert!(!folderless(&gate));
        // Once roots were named, none at all is no folder either.
        gate.note_roots(Some(&roots([&plain])));
        assert!(!gate.session_is_on());
        gate.note_roots(Some(&json!({ "roots": [] })));
        assert!(gate.session_is_on());

        // A client that cannot answer settles what it said before.
        gate.note_roots(Some(&roots([&plain])));
        gate.note_roots(None);
        assert!(!gate.session_is_on());
        let gate = machine.gate(Some(&home), None);
        gate.note_roots(None);
        assert!(gate.roots_settled());
        assert!(gate.session_is_on());

        // The filesystem root is no folder of a session either.
        let gate = machine.gate(Some(Path::new("/")), None);
        assert!(gate.reads_roots());
        gate.note_roots(Some(&roots([Path::new("/"), plain.as_path()])));
        assert!(!gate.session_is_on());
    }

    #[test]
    fn a_server_started_in_a_folder_takes_no_root_for_it() {
        let machine = Machine::new(Some(ActiveSetting::Projects), Vec::new());
        let linked = linked_checkout(&machine, "app");
        let plain = machine.folder("notes");
        let gate = machine.gate(Some(&linked), None);
        assert!(!gate.reads_roots());
        gate.note_roots(Some(&roots([&plain])));
        assert!(gate.session_is_on(), "the start folder decides");
        assert!(!folderless(&gate));
        let gate = machine.gate(Some(&plain), None);
        gate.note_roots(Some(&roots([&linked])));
        assert!(!gate.session_is_on());
        assert!(folderless(&gate));
    }

    #[test]
    fn a_root_names_a_folder_by_its_file_uri() {
        let folder = folder_of_uri;
        assert_eq!(folder("file:///work/app"), Some(PathBuf::from("/work/app")));
        assert_eq!(
            folder("file://localhost/work/app"),
            Some(PathBuf::from("/work/app"))
        );
        assert_eq!(
            folder("file:///work/my%20app/%E2%9C%93"),
            Some(PathBuf::from("/work/my app/\u{2713}"))
        );
        // Another machine's folder, another scheme, a broken escape.
        assert_eq!(folder("file://server/share/app"), None);
        assert_eq!(folder("https://example.com/work/app"), None);
        assert_eq!(folder("/work/app"), None);
        assert_eq!(folder("file:///work/app%2"), None);
        assert_eq!(folder("file:///work/app%+1"), None);
        assert_eq!(folder("file:///work/app%FF"), None, "not UTF-8");

        // Of a list, the one folder that says where a session is.
        let machine = Machine::new(None, Vec::new());
        let home = machine.home.clone();
        let app = machine.folder("app");
        let one = |folders: Vec<PathBuf>| the_one_session_folder(folders, Some(&home));
        assert_eq!(one(vec![home.clone(), app.clone()]), Some(app.clone()));
        assert_eq!(one(vec![app.clone(), app.join(".")]), Some(app.clone()));
        assert_eq!(one(vec![home.clone(), PathBuf::from("/")]), None);
        assert_eq!(one(vec![PathBuf::from("app")]), None, "not absolute");
        assert_eq!(one(vec![app.clone(), machine.folder("site")]), None);
        assert_eq!(one(Vec::new()), None);
    }

    #[test]
    fn no_gate_means_no_refusal() {
        // A process that installed none (the gateway, the hooks): this test
        // runs outside `run_with_gate`, and no test installs a process gate.
        assert!(current().is_none());
        assert!(!session_is_off());
        assert!(!call_is_refused(
            "init",
            &json!({ "folder_path": "/anywhere" }),
            None
        ));
        note_call_answered("init", &json!({ "folder_path": "/anywhere" }), true);
    }

    #[test]
    fn the_refusal_is_an_error_result_of_one_line() {
        let result = refused_call_result();
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["text"], OFF_FOLDER_REFUSAL);
        assert_eq!(empty_tools_list(), json!({ "tools": [] }));
    }
}
