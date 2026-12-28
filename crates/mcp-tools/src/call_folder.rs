//! Which folder a call that checks code is about.
//!
//! One local server serves a session and all its agents, and each of them may work in a folder
//! of its own: the session moved into a worktree, or an agent was given one. Nothing in the
//! protocol says which of them calls, or from where, and the server stays where it was started.
//! A check of that folder then says "passed" of files that nobody changed.
//!
//! So the call says it: `cwd` is asked for, as an absolute path ([`ask_for_it`]). A call that
//! leaves it out all the same, or names a folder by a relative path, does nothing in doubt:
//!
//! - Codex says beside each call where it comes from ([`mcp_client::host_session::folder`]).
//! - Claude Code has agents with folders of their own and tells each of them which it is, so the
//!   call can say it.
//! - Elsewhere it is about the session's folder, unless the repository has another checkout on
//!   this machine.
//!
//! An answer names the checkout it is about ([`CallFolder::name_in`]), also one that says why
//! nothing was run.

use crate::client_identity::current_client_name;
use mcp_client::checkouts::{checkout_of, has_others, real, repository_of};
use mcp_client::folder_active::OFF_FOLDER_REFUSAL;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::harness::HarnessId;
use mcp_types::tool::{ContentItem, ToolResult};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The argument that says it.
pub const ARGUMENT: &str = "cwd";

/// What a tool's schema says of [`ARGUMENT`].
const ASKED: &str = "The absolute path of the folder you are working in, which need not be the one the session started in. The checkout it is in is the one that is checked, and the command runs in that folder.";

/// The end of an answer to a call that did not say it.
const SAY_IT: &str = "Call it again with `cwd`: the absolute path of the folder you are working in";

/// Asks for the folder in a tool's input schema.
pub fn ask_for_it(schema: &mut Value) {
    let Some(schema) = schema.as_object_mut() else {
        return;
    };
    let properties = schema.entry("properties").or_insert_with(|| json!({}));
    if let Some(properties) = properties.as_object_mut() {
        let asked = json!({"type": "string", "description": ASKED});
        properties.insert(ARGUMENT.to_string(), asked);
    }
    let required = schema.entry("required").or_insert_with(|| json!([]));
    if let Some(required) = required.as_array_mut() {
        if !required.iter().any(|name| name == ARGUMENT) {
            required.push(json!(ARGUMENT));
        }
    }
}

/// What the arguments of a call say of its folder.
pub fn named_in(arguments: &Value) -> Option<&Value> {
    arguments.get(ARGUMENT).filter(|cwd| !cwd.is_null())
}

/// The folder a call is about. Links are followed in both paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFolder {
    pub folder: PathBuf,
    /// The top folder of its checkout, when it is in one.
    pub checkout: Option<PathBuf>,
}

impl CallFolder {
    /// `folder`, which is there.
    pub fn at(folder: &Path) -> Option<Self> {
        let folder = real(folder).filter(|folder| folder.is_dir())?;
        let checkout = checkout_of(&folder).map(Path::to_path_buf);
        Some(Self { folder, checkout })
    }

    /// The checkout, or the folder itself where it is in none.
    pub fn top(&self) -> &Path {
        self.checkout.as_deref().unwrap_or(&self.folder)
    }

    /// The checkout as a whole.
    pub fn whole(&self) -> Self {
        Self {
            folder: self.top().to_path_buf(),
            checkout: self.checkout.clone(),
        }
    }

    /// The folder as it is named from [`CallFolder::top`], with `/` between its parts: `""` for
    /// the top itself.
    pub fn below_top(&self) -> String {
        let below = self
            .folder
            .strip_prefix(self.top())
            .unwrap_or(Path::new(""));
        let parts = below
            .components()
            .map(|part| part.as_os_str().to_string_lossy());
        parts.collect::<Vec<_>>().join("/")
    }

    /// Names the checkout in an answer: after its text, and in its structured part.
    pub fn name_in(&self, result: &mut ToolResult) {
        let top = self.top().display().to_string();
        let below = self.below_top();
        let line = match below.is_empty() {
            true => format!("[checkout: {top}]"),
            false => format!("[checkout: {top}, in {below}]"),
        };
        result.content.push(ContentItem::text(line));
        if let Some(Value::Object(fields)) = &mut result.structured_content {
            fields.insert("checkout".to_string(), json!(top));
        }
    }
}

/// Why a call does nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unplaced {
    /// ContextStream is off in the folder.
    Off,
    /// What is wrong with what the call says of its folder, and what to do.
    Because(String),
}

impl Unplaced {
    /// What `tool` answers.
    pub fn words(self, tool: &str) -> String {
        match self {
            Self::Off => OFF_FOLDER_REFUSAL.to_string(),
            Self::Because(why) => format!("{tool} was not run: {why}."),
        }
    }
}

/// What there is to know of a call beside its arguments.
#[derive(Debug, Clone, Default)]
struct Caller {
    /// The folder the call comes from, as its client says.
    said: Option<PathBuf>,
    /// The session's folder.
    session: Option<PathBuf>,
    is_claude_code: bool,
}

impl Caller {
    fn place(&self, cwd: Option<&str>) -> Result<CallFolder, Unplaced> {
        let cwd = cwd.map(str::trim).filter(|cwd| !cwd.is_empty());
        let folder = match (cwd.and_then(absolute), cwd) {
            (Some(folder), _) => folder,
            // As the tools took it before they asked for the whole path: from the top of the
            // checkout, which is also where a command ran that named no folder.
            (None, below) => {
                let own = self.beyond_doubt()?;
                let own = CallFolder::at(&own).ok_or_else(|| is_missing(&own))?;
                own.top().join(below.unwrap_or_default())
            }
        };
        CallFolder::at(&folder).ok_or_else(|| is_missing(&folder))
    }

    /// The folder of a call that does not say it, where there is no doubt.
    fn beyond_doubt(&self) -> Result<PathBuf, Unplaced> {
        if let Some(said) = &self.said {
            return Ok(said.clone());
        }
        let unclear = |why: &str, hint: &str| {
            Unplaced::Because(format!(
                "the call does not say which checkout it is about{why}. {SAY_IT}{hint}"
            ))
        };
        if self.is_claude_code {
            let why = ", and an agent may work in one of its own";
            return Err(unclear(why, ""));
        }
        let session = self.session.as_ref().ok_or_else(|| unclear("", ""))?;
        let place = CallFolder::at(session);
        if place.is_some_and(|place| place.checkout.is_some_and(|top| has_others(&top))) {
            let why = ", and its repository has more than one on this machine";
            let hint = format!(", which need not be the session's ({})", session.display());
            return Err(unclear(why, &hint));
        }
        Ok(session.clone())
    }
}

fn is_missing(folder: &Path) -> Unplaced {
    let folder = folder.display();
    Unplaced::Because(format!(
        "there is no folder {folder} on this machine. {SAY_IT}"
    ))
}

/// The absolute path `cwd` stands for. `None` for a relative one.
pub fn absolute(cwd: &str) -> Option<PathBuf> {
    let path = match cwd.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', std::path::MAIN_SEPARATOR]) => {
            dirs::home_dir()?.join(rest.trim_start_matches(['/', std::path::MAIN_SEPARATOR]))
        }
        _ => PathBuf::from(cwd),
    };
    path.is_absolute().then_some(path)
}

/// The session's folder: the one it named, else the one this server was started in.
async fn session_folder(client: &ContextStreamClient, session: &SessionManager) -> Option<PathBuf> {
    match session.state().await.folder_path {
        Some(folder) => Some(folder.into()),
        None => mcp_client::own_folder(&client.config().await),
    }
}

/// The folder of the call in hand, whose arguments say `cwd` ([`named_in`]).
pub async fn of_call(
    client: &ContextStreamClient,
    session: &SessionManager,
    cwd: Option<&Value>,
) -> Result<CallFolder, Unplaced> {
    if mcp_client::local_files_denied() || !client.config().await.local_files_allowed() {
        let why = "it is about files on your machine, and this connection has none";
        return Err(Unplaced::Because(why.to_string()));
    }
    let cwd = match cwd {
        None => None,
        Some(Value::String(cwd)) => Some(cwd.as_str()),
        Some(_) => {
            let why = format!("`{ARGUMENT}` is no text. {SAY_IT}");
            return Err(Unplaced::Because(why));
        }
    };
    let client_name = current_client_name();
    let harness = client_name.as_deref().and_then(HarnessId::from_client_hint);
    let caller = Caller {
        said: mcp_client::host_session::folder(),
        session: session_folder(client, session).await,
        is_claude_code: harness == Some(HarnessId::ClaudeCode),
    };
    let place = caller.place(cwd)?;
    if !mcp_session::active::resolve_active(&place.folder).is_on() {
        return Err(Unplaced::Off);
    }
    Ok(place)
}

/// Whether `place` is in the session's own repository: its folder's, or one of the other checkouts
/// of that.
pub async fn is_the_sessions(
    client: &ContextStreamClient,
    session: &SessionManager,
    place: &CallFolder,
) -> bool {
    let Some(own) = session_folder(client, session).await else {
        return false;
    };
    let Some(own) = CallFolder::at(&own) else {
        return false;
    };
    let repository = |place: &CallFolder| place.checkout.as_deref().and_then(repository_of);
    match (repository(&own), repository(place)) {
        (Some(own), Some(its)) => own == its,
        _ => own.top() == place.top(),
    }
}

#[cfg(test)]
#[path = "call_folder_tests.rs"]
mod tests;
