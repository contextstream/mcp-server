//! What the server knows, while it serves one request, about ContextStream
//! being on or off in the caller's folder.
//!
//! Two sources, one per way the server runs:
//!
//! - **The hosted gateway** cannot read the caller's disk. The caller's
//!   machine decides, and says so in the [`ACTIVE_HEADER`] header its
//!   connect-time command prints (`contextstream-mcp hook mcp-headers`). The
//!   transport reads it into a task-local for the request. A request with no
//!   such header, or with any other value, is served as before the header
//!   existed.
//! - **The local server** reads the machine's own files. It registers one
//!   function here ([`set_local_project_creation`]) that says, for a folder,
//!   what a session init must state about creating a project. Nothing is
//!   registered in a process that is not the local server (the gateway, the
//!   hooks, tests), and then nothing is stated.
//!
//! The rule that decides on or off lives in `mcp_session::active`; this
//! module only carries its answer to the one request every session init
//! builds (`SessionInitParams::with_defaults`).

use std::sync::{Arc, RwLock};

/// The header a hosted client states its folder's answer in: `on` or `off`.
pub const ACTIVE_HEADER: &str = "x-contextstream-active";

/// The one line a tool call from an off folder is answered with, by the local
/// server, the hosted gateway and the hooks alike.
pub const OFF_FOLDER_REFUSAL: &str = "ContextStream is off in this folder. To turn it on, run `contextstream-mcp on` in this folder, then start a new session.";

/// What the caller's machine said about the folder of this request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerActive {
    On,
    Off,
}

impl CallerActive {
    /// `on` or `off`, surrounding spaces and ASCII case ignored. Any other
    /// value says nothing: the request is served as if no header was sent.
    pub fn from_header(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("on") {
            Some(Self::On)
        } else if value.eq_ignore_ascii_case("off") {
            Some(Self::Off)
        } else {
            None
        }
    }

    pub const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }
}

tokio::task_local! {
    /// The answer the caller's machine sent with this request. Unset when it
    /// sent none, and outside a hosted request.
    static TASK_CALLER_ACTIVE: CallerActive;
}

/// Run a future for a request whose caller stated its folder's answer.
pub async fn run_with_caller_active<F, Fut>(active: CallerActive, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_CALLER_ACTIVE.scope(active, f()).await
}

/// The answer the caller's machine sent with the current request, if any.
pub fn get_task_caller_active() -> Option<CallerActive> {
    TASK_CALLER_ACTIVE.try_with(|active| *active).ok()
}

/// For a folder, what this machine states about creating a project at
/// session init: `Some(false)` creating is allowed, `Some(true)` never
/// create, `None` state nothing.
pub type LocalProjectCreation = dyn Fn(&str) -> Option<bool> + Send + Sync;

static LOCAL_PROJECT_CREATION: RwLock<Option<Arc<LocalProjectCreation>>> = RwLock::new(None);

tokio::task_local! {
    /// A test's own answer in place of the process's.
    static TASK_LOCAL_PROJECT_CREATION: Arc<LocalProjectCreation>;
}

/// Register this machine's answer. Called once, by the local server, before
/// it serves.
pub fn set_local_project_creation(decide: Arc<LocalProjectCreation>) {
    *LOCAL_PROJECT_CREATION
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(decide);
}

/// Run a future with its own answer for the machine, whatever the process
/// registered. Tests use it so that none of them changes another's requests.
pub async fn run_with_local_project_creation<F, Fut>(
    decide: Arc<LocalProjectCreation>,
    f: F,
) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_LOCAL_PROJECT_CREATION.scope(decide, f()).await
}

fn local_project_creation(folder: &str) -> Option<bool> {
    if let Ok(decided) = TASK_LOCAL_PROJECT_CREATION.try_with(|decide| decide(folder)) {
        return decided;
    }
    let decide = LOCAL_PROJECT_CREATION
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()?;
    decide(folder)
}

/// What a session init for `folder_path` states about creating a project
/// when neither the caller nor the unreadable-folder rule
/// (`session_init_withholds_project_creation`) stated anything.
///
/// - The caller's machine said the folder is on (hosted): creating is
///   allowed, `Some(false)`. The API would otherwise apply the account's
///   saved choice, which may be `projects`.
/// - The caller's machine said off: never create. A call from an off folder
///   is refused before any request is built; this covers work that outlives
///   such a request.
/// - The local server (`local_files_allowed`): what the machine registered.
/// - Otherwise nothing, as before.
pub fn project_creation_statement(
    local_files_allowed: bool,
    folder_path: Option<&str>,
) -> Option<bool> {
    let folder = folder_path.map(str::trim).filter(|path| !path.is_empty())?;
    match get_task_caller_active() {
        Some(CallerActive::On) => return Some(false),
        Some(CallerActive::Off) => return Some(true),
        None => {}
    }
    if !local_files_allowed {
        return None;
    }
    local_project_creation(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_says_on_or_off_and_anything_else_says_nothing() {
        for (value, expected) in [
            ("on", Some(CallerActive::On)),
            ("off", Some(CallerActive::Off)),
            (" Off ", Some(CallerActive::Off)),
            ("ON", Some(CallerActive::On)),
            ("", None),
            ("true", None),
            ("0", None),
            ("offline", None),
            ("on,off", None),
            // On only because the caller's machine never chose: served as a
            // request with no header, so nothing is stated about creating
            // a project and the account's saved choice decides.
            ("default", None),
        ] {
            assert_eq!(CallerActive::from_header(value), expected, "{value:?}");
        }
    }

    #[test]
    fn the_refusal_is_one_line_and_names_the_command() {
        assert!(!OFF_FOLDER_REFUSAL.contains('\n'));
        assert!(OFF_FOLDER_REFUSAL.starts_with("ContextStream is off in this folder."));
        assert!(OFF_FOLDER_REFUSAL.contains("`contextstream-mcp on`"));
    }

    #[tokio::test]
    async fn nothing_is_stated_without_a_header_or_a_registered_answer() {
        assert_eq!(get_task_caller_active(), None);
        assert_eq!(project_creation_statement(false, Some("/work/app")), None);
        // No folder: nothing to create a project from, whatever was said.
        let stated = run_with_caller_active(CallerActive::On, || async {
            (
                project_creation_statement(false, None),
                project_creation_statement(false, Some("  ")),
            )
        })
        .await;
        assert_eq!(stated, (None, None));
    }

    #[tokio::test]
    async fn the_callers_header_decides_on_the_gateway() {
        let on = run_with_caller_active(CallerActive::On, || async {
            project_creation_statement(false, Some("/work/app"))
        })
        .await;
        assert_eq!(on, Some(false));
        let off = run_with_caller_active(CallerActive::Off, || async {
            project_creation_statement(false, Some("/work/app"))
        })
        .await;
        assert_eq!(off, Some(true));
    }

    #[tokio::test]
    async fn the_machines_answer_is_used_only_where_local_files_are_read() {
        let decide: Arc<LocalProjectCreation> =
            Arc::new(|folder: &str| (folder == "/work/asked").then_some(false));
        let stated = run_with_local_project_creation(decide, || async {
            (
                project_creation_statement(true, Some("/work/asked")),
                project_creation_statement(true, Some("/work/other")),
                project_creation_statement(false, Some("/work/asked")),
            )
        })
        .await;
        assert_eq!(stated, (Some(false), None, None));
    }
}
