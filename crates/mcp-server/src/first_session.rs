//! The first session in a folder where ContextStream is off only because
//! the folder is linked to no project (the setting `projects`).
//!
//! What a session start there does depends on the folder:
//!
//! - **Plainly one of the person's projects**: its Git repository is the one
//!   a project of the account tracks, by the bar the automatic repair uses
//!   (`LinkAssessment::safe_to_auto_fix`: strong evidence, not a workspace of
//!   benchmarks or test data; never a pinned folder, never a throwaway clone
//!   or an agent's worktree). The folder is linked and ContextStream is on in
//!   it, without asking, at the session start of any client that runs one.
//!   The match is made against the account's projects as this machine last
//!   saw them (`crate::known_projects`): nothing is asked of the API, and
//!   nothing of the folder leaves the machine. What the person is told
//!   depends on the client:
//!   - Claude Code connects as the folder is after the link (its connect-time
//!     command waits for it), so it is on now ([`linked_line`]); its hooks
//!     know whether the session's connection lists the tools
//!     (`crate::hook_handlers::connected_off`), and a session that connected
//!     while the folder was off anyway is told once how to get them.
//!   - Every other client keeps the tools its session connected with, none
//!     here (Codex never lists them again; Antigravity does, but the model's
//!     next request in the same prompt still has none): it is on from the
//!     next session, which the person is told where the client shows a
//!     message the model does not read (Codex, Gemini CLI:
//!     [`linked_from_next_session_line`]), and nothing is said elsewhere
//!     (`contextstream-mcp where` says it). The session's own hooks stay as
//!     quiet as in an off folder until it ends or starts again
//!     ([`quiet_session`]), so the model is never sent to tools it does not
//!     have.
//! - **Looks like a project** (a Git checkout, or a folder with a package
//!   manifest) and matches none: it stays off, and the person is told once
//!   for that folder how to turn it on ([`OFFER_LINE`]), where the client has
//!   a place for a message the model does not read (Claude Code, Codex and
//!   Gemini CLI show a hook's `systemMessage` to the person alone).
//! - **Everything else**: nothing.
//!
//! Never a link and never an offer ([`never_here`]): a home folder (the
//! person's, or one whose `.contextstream` holds ContextStream's account
//! data), a folder that holds the home folder (`/`, `/home`), a temporary
//! folder itself, Downloads, Desktop and Documents themselves, and a folder
//! whose name says nothing of a project (`work`, `tmp`). The rules for home
//! folders and for names are ContextCode's (`internal/contextstream/
//! scope_home.go` and `generic_folder.go`), kept the same here, and are the
//! ones setup uses (`crate::project_folder`). Nor a folder nothing that runs
//! by itself may touch ([`left_alone`]): a throwaway clone (in a temporary
//! folder, or with a generated name), an agent's worktree, or a folder the
//! person pinned. A project inside Downloads, Desktop or Documents may get
//! both.
//!
//! What this remembers is in `~/.contextstream/first-sessions.json`, readable
//! by the person alone, which no other program reads: the folders offered
//! and the folders given project rules (a digest of the folder's path, never
//! the path), and whether offers are off (`contextstream-mcp configure
//! --offers off`). While a session start links a folder it keeps a marker,
//! named by the same digest, in `~/.contextstream/linking/`. The command
//! Claude Code runs when it connects (`hook mcp-headers`) waits for the link
//! instead of connecting off, when that marker is there or the same local
//! files say the folder is about to be linked ([`wait_for_linking`]). A
//! session linked at its start by another client is marked in
//! `~/.contextstream/quiet-sessions/`, by a digest of the client's id for the
//! session.

use crate::known_projects;
use crate::project_folder::{self, canonical, generic_folder_name, Broad, Places};
use mcp_session::active::{
    resolve_active_in, ActiveContext, ActiveDecision, ActiveReason, ActiveSetting, LinkSource,
};
use mcp_session::project_link::{
    assess_known, gather_checkout_facts, is_generated_path, LinkStatus, ScoredProject,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

/// What the person is told, once for a folder, in a folder that looks like
/// a project and is off.
pub const OFFER_LINE: &str =
    "ContextStream is off in this folder. Turn it on: contextstream-mcp on";

/// What the person is told when a session start in Claude Code linked its
/// folder.
pub fn linked_line(project_name: &str) -> String {
    format!(
        "ContextStream is on in this folder: it is your project {project_name}. Turn it off: contextstream-mcp off"
    )
}

/// What the person is told when a session start in a client that keeps the
/// tools its session connected with (Codex, Gemini CLI) linked its folder.
pub fn linked_from_next_session_line(project_name: &str) -> String {
    format!(
        "ContextStream is on in this folder from your next session: it is your project {project_name}. Turn it off: contextstream-mcp off"
    )
}

/// The file of what this remembers, in `~/.contextstream`.
pub const FILE_NAME: &str = "first-sessions.json";

/// The folder of linking markers, in `~/.contextstream`.
const LINKING_DIR: &str = "linking";

/// The folder of the marks of sessions whose hooks stay quiet, in
/// `~/.contextstream`.
const QUIET_DIR: &str = "quiet-sessions";

/// A mark older than this is left from a session that ended without a word:
/// it is dropped.
const QUIET_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A marker older than this is left from a session start that ended before
/// it could take it away: nothing waits for it.
const LINKING_FRESH: Duration = Duration::from_secs(5);

/// How many folders are remembered for each purpose; the oldest go first.
const MAX_REMEMBERED: usize = 2000;

// ============================================================================
// Folders that never get a link or an offer
// ============================================================================

/// Why a folder never gets a link or an offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Never {
    /// The person's home folder, or a folder whose `.contextstream` is
    /// ContextStream's account data folder (another account's home).
    HomeFolder,
    /// A folder that holds the home folder: `/`, `/home`.
    HoldsHomeFolder,
    /// A temporary folder itself (`/tmp`, `/var/tmp`, `$TMPDIR`).
    Temporary,
    /// Downloads, Desktop or Documents itself.
    PersonalFolder,
    /// A name that says nothing of a project (`work`, `tmp`).
    GenericName,
}

/// Why the folder `root` (canonical) never gets a link or an offer. `None`:
/// it may. The broad folders and the names are the ones setup knows too
/// (`crate::project_folder`).
pub fn never_here(root: &Path, places: &Places) -> Option<Never> {
    if let Some(broad) = project_folder::broad_folder(root, places) {
        return Some(match broad {
            Broad::HomeFolder => Never::HomeFolder,
            Broad::HoldsHomeFolder => Never::HoldsHomeFolder,
            Broad::Temporary => Never::Temporary,
            Broad::PersonalFolder => Never::PersonalFolder,
        });
    }
    generic_folder_name(root).then_some(Never::GenericName)
}

/// Whether the folder `root` looks like a project, for the home folder
/// `home`: inside a Git checkout below it, or holding a package manifest
/// (`crate::project_folder::looks_like_a_project`, with this machine's
/// temporary and personal folders).
pub fn looks_like_a_project(root: &Path, home: Option<&Path>) -> bool {
    let context = ActiveContext {
        env_value: None,
        home: home.map(Path::to_path_buf),
    };
    project_folder::looks_like_a_project(root, &Places::of(&context))
}

// ============================================================================
// What is remembered
// ============================================================================

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Remembered {
    #[serde(default)]
    version: u32,
    /// `off`: no offer anywhere (`contextstream-mcp configure --offers off`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offers: Option<String>,
    /// The folders offered: digests of their paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    offered: Vec<String>,
    /// The linked folders whose project rules were seen to at a session
    /// start: digests of their paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rules: Vec<String>,
}

impl Remembered {
    fn offers_off(&self) -> bool {
        self.offers.as_deref() == Some("off")
    }
}

fn file_path(context: &ActiveContext) -> Option<PathBuf> {
    context.contextstream_dir().map(|dir| dir.join(FILE_NAME))
}

fn read(context: &ActiveContext) -> Remembered {
    file_path(context)
        .filter(|path| path.is_file())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write(context: &ActiveContext, remembered: &Remembered) -> bool {
    let mut remembered = remembered.clone();
    remembered.version = 1;
    file_path(context)
        .is_some_and(|path| crate::active::write_json_file(&path, &remembered).is_ok())
}

/// Add `key` to `list` unless it is there; the oldest go past the bound.
fn remember(list: &mut Vec<String>, key: String) {
    if list.contains(&key) {
        return;
    }
    list.push(key);
    if list.len() > MAX_REMEMBERED {
        let extra = list.len() - MAX_REMEMBERED;
        list.drain(..extra);
    }
}

/// The digest a folder is remembered by: never its path.
fn digest(path: &Path) -> String {
    digest_text(&path.to_string_lossy())
}

fn digest_text(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..32].to_string()
}

/// The digest of the folder an offer is for: a Git worktree is offered with
/// the checkout it belongs to, once for all of them.
fn offer_key(root: &Path) -> String {
    let main = mcp_session::checkout_identity::checkout_repository_layout(root)
        .and_then(|layout| layout.main_checkout)
        .map(|main| canonical(&main));
    digest(main.as_deref().unwrap_or(root))
}

/// Whether offers are off on this machine.
pub fn offers_are_off(context: &ActiveContext) -> bool {
    read(context).offers_off()
}

/// `contextstream-mcp configure --offers on|off`: whether a session start
/// in a folder that looks like a project, where ContextStream is off, says
/// once how to turn it on. Nothing else changes: where ContextStream is on
/// stays as it is.
pub fn run_configure_offers(on: bool) -> anyhow::Result<()> {
    let context = ActiveContext::from_process();
    let mut remembered = read(&context);
    remembered.offers = (!on).then(|| "off".to_string());
    if !write(&context, &remembered) {
        anyhow::bail!(
            "Could not save the choice in {}",
            file_path(&context)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("~/.contextstream/{FILE_NAME}"))
        );
    }
    if on {
        println!("Offers are on: the first session in a folder that looks like a project, where ContextStream is off, says once how to turn it on.");
        println!("Turn them off: contextstream-mcp configure --offers off");
    } else {
        println!("Offers are off: a session in a folder where ContextStream is off says nothing about it.");
        println!("Turn them on: contextstream-mcp configure --offers on");
    }
    Ok(())
}

// ============================================================================
// Linking marker
// ============================================================================

fn marker_path(context: &ActiveContext, root: &Path) -> Option<PathBuf> {
    context
        .contextstream_dir()
        .map(|dir| dir.join(LINKING_DIR).join(digest(root)))
}

/// A session start is linking a folder: kept while it lasts.
struct Linking {
    path: PathBuf,
}

impl Linking {
    fn begin(context: &ActiveContext, root: &Path) -> Option<Self> {
        let path = marker_path(context, root)?;
        std::fs::create_dir_all(path.parent()?).ok()?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).ok()?;
        // One left from before, made readable by others, is the person's
        // alone again.
        crate::active::keep_private(&path);
        Some(Self { path })
    }
}

impl Drop for Linking {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether a session start is linking `root` now.
fn linking_now(context: &ActiveContext, root: &Path) -> bool {
    marker_path(context, root)
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
        // A time ahead of the clock is a marker made just now.
        .map(|at| at.elapsed().unwrap_or(Duration::ZERO))
        .is_some_and(|age| age < LINKING_FRESH)
}

/// For the command Claude Code runs when it connects, about as the session
/// start runs (at startup, some 60 ms after it), in the folder `decision`
/// is for, off for want of a link: wait, at most `wait`, while the session
/// start links the folder. It is linking it (its marker is there), or it
/// will: the folder is plainly one of the person's projects
/// ([`plain_match`], the same local files). Returns whether it waited: the
/// folder is then decided again. Local files only.
pub(crate) fn wait_for_linking(
    context: &ActiveContext,
    decision: &ActiveDecision,
    wait: Duration,
) -> bool {
    let root = decision.root.as_path();
    let mut marked = linking_now(context, root);
    if !marked {
        let places = Places::of(context);
        let will_link = linkable_root(decision, &places)
            .and_then(|root| plain_match(root, places.home.as_deref(), decision, context))
            .is_some();
        if !will_link {
            return false;
        }
    }
    let started = std::time::Instant::now();
    while started.elapsed() < wait {
        std::thread::sleep(Duration::from_millis(15));
        if resolve_active_in(root, context).is_on() {
            break;
        }
        // A marker that went away: the session start is done, linked or
        // not.
        let marker = linking_now(context, root);
        if marked && !marker {
            break;
        }
        marked |= marker;
    }
    true
}

// ============================================================================
// Sessions whose hooks stay quiet
// ============================================================================

/// The mark of the session `input` is for, named by a digest of the client's
/// id for it (`session_id`, `sessionId`, `conversation_id`,
/// `conversationId`). `None` when the input names no session.
fn quiet_mark(context: &ActiveContext, input: &Value) -> Option<PathBuf> {
    let session = crate::hook_handlers::common::host_session_key(input)?;
    let dir = context.contextstream_dir()?;
    Some(dir.join(QUIET_DIR).join(digest_text(&session)))
}

/// How long ago `path` was last written; a time ahead of the clock is now.
fn age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.elapsed().unwrap_or(Duration::ZERO))
}

/// Mark the session `input` is for as one whose hooks stay quiet. Marks older
/// than [`QUIET_FOR`] go. Returns whether it is marked.
fn keep_quiet(context: &ActiveContext, input: &Value) -> bool {
    let Some(path) = quiet_mark(context, input) else {
        return false;
    };
    let Some(dir) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if age(&entry.path()).is_some_and(|age| age > QUIET_FOR) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let marked = options.open(&path).is_ok();
    // A mark left from before, made readable by others, is the person's
    // alone again.
    crate::active::keep_private(&path);
    marked
}

/// Whether the hooks of the session `input` is for stay quiet: a session
/// start of a client other than Claude Code linked its folder
/// ([`link_at_session_start`]), and the session's connection, made while the
/// folder was off, lists no ContextStream tool. Its hooks answer as in an off
/// folder, so the model is never sent to tools it does not have and nothing
/// is sent or captured for it, until it ends or starts again
/// ([`end_quiet_session`]). Reads one file's metadata.
pub fn quiet_session(context: &ActiveContext, input: &Value) -> bool {
    quiet_mark(context, input)
        .and_then(|path| age(&path))
        .is_some_and(|age| age <= QUIET_FOR)
}

/// The session `input` is for ended, or starts again (a resumed session
/// connects again: in a folder that is on now, it lists the tools): its
/// hooks are no longer quiet.
pub fn end_quiet_session(context: &ActiveContext, input: &Value) {
    if let Some(path) = quiet_mark(context, input) {
        let _ = std::fs::remove_file(path);
    }
}

/// Whether the session start `input` is for starts the session's connection:
/// a startup or a resume (not a compaction or a `/clear`, which keep it).
pub fn starts_a_connection(input: &Value) -> bool {
    matches!(source_of(input), "startup" | "resume")
}

// ============================================================================
// The session start
// ============================================================================

/// What the session's client can be told, and whether its session can have
/// the tools of a folder linked at its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    /// Claude Code: a message to the person alone, and a record of whether
    /// its connection lists the tools; its connect-time command waits for a
    /// link its session start makes.
    ClaudeCode,
    /// A message to the person alone (Codex, Gemini CLI); the session keeps
    /// the tools it connected with.
    ShowsMessages,
    /// No place for a message the model does not read (Cursor, Kimi Code,
    /// Qwen Code, Droid, Copilot CLI, Antigravity); the session keeps the
    /// tools it connected with.
    NoPlace,
}

/// A folder a session start linked: ContextStream is on in it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Linked {
    /// What the person is told ([`linked_line`],
    /// [`linked_from_next_session_line`]); `None` where the client has no
    /// place for it.
    pub line: Option<String>,
    /// The folder's decision now.
    pub decision: Box<ActiveDecision>,
    /// Whether ContextStream is on for the session only from its next start:
    /// its client keeps the tools the session connected with, none, and the
    /// session's hooks stay quiet ([`quiet_session`]).
    pub from_next_session: bool,
}

/// What started the session (`source`, or `trigger`): `startup` when the
/// input does not say.
fn source_of(input: &Value) -> &str {
    input
        .get("source")
        .or_else(|| input.get("trigger"))
        .and_then(Value::as_str)
        .unwrap_or("startup")
}

/// The root of the folder `decision` is for, where it is off for want of a
/// link and may get a link or an offer.
fn linkable_root<'a>(decision: &'a ActiveDecision, places: &Places) -> Option<&'a Path> {
    if decision.is_on() || decision.reason != ActiveReason::SettingProjects {
        return None;
    }
    let root = decision.root.as_path();
    never_here(root, places).is_none().then_some(root)
}

/// The folder of a session start in a folder that is off for want of a
/// link, where something may be said to the person: its root, unless it
/// never gets a link or an offer.
fn first_session_root<'a>(
    input: &Value,
    client: Client,
    decision: &'a ActiveDecision,
    places: &Places,
) -> Option<&'a Path> {
    if client == Client::NoPlace || source_of(input) == "compact" {
        return None;
    }
    linkable_root(decision, places)
}

/// The session start of `client` in the folder `decision` is for, where it
/// is off: linked when it is plainly one of the person's projects
/// ([`plain_match`]). Only at a startup or a resume, which start the
/// session's connection. Claude Code connects as the folder is when it does,
/// so its session has the tools ([`wait_for_linking`]). Any other client's
/// session keeps the connection it made while the folder was off: it is
/// marked quiet first ([`quiet_session`]), and the folder's project rules are
/// seen to now ([`project_rules_once`]), for its next session, as nothing
/// else of this one runs. Local files only: no request is made.
pub async fn link_at_session_start(
    input: &Value,
    client: Client,
    decision: &ActiveDecision,
    context: &ActiveContext,
) -> Option<Linked> {
    if !starts_a_connection(input) {
        return None;
    }
    let places = Places::of(context);
    let root = linkable_root(decision, &places)?;
    let target = plain_match(root, places.home.as_deref(), decision, context)?;
    let from_next_session = client != Client::ClaudeCode;
    // Before the link: no hook of the session finds its folder on without
    // finding the session quiet.
    if from_next_session && !keep_quiet(context, input) {
        return None;
    }
    let Some(after) = link_to(root, &target, context).await else {
        if from_next_session {
            end_quiet_session(context, input);
        }
        return None;
    };
    if from_next_session {
        project_rules_once(&after, context);
    }
    let line = match client {
        Client::ClaudeCode => Some(linked_line(&target.project_name)),
        Client::ShowsMessages => Some(linked_from_next_session_line(&target.project_name)),
        Client::NoPlace => None,
    };
    Some(Linked {
        line,
        decision: Box::new(after),
        from_next_session,
    })
}

/// The session start of `client` in the folder `decision` is for, where it
/// is off: the offer ([`OFFER_LINE`]), once for the folder, where it looks
/// like a project and offers are on. Remembered as made when it is
/// returned. Local files only.
pub fn offer_at_session_start(
    input: &Value,
    client: Client,
    decision: &ActiveDecision,
    context: &ActiveContext,
) -> Option<String> {
    let places = Places::of(context);
    let root = first_session_root(input, client, decision, &places)?;
    // Where nothing links a folder by itself, nothing offers to either.
    if left_alone(root, places.home.as_deref(), context)
        || !project_folder::looks_like_a_project(root, &places)
    {
        return None;
    }
    let mut remembered = read(context);
    let key = offer_key(root);
    if remembered.offers_off() || remembered.offered.contains(&key) {
        return None;
    }
    remember(&mut remembered.offered, key);
    // Said only when it is remembered: otherwise it would be said again.
    write(context, &remembered).then(|| OFFER_LINE.to_string())
}

/// The mappings this machine keeps (`~/.contextstream/mappings.json`).
fn mappings(context: &ActiveContext) -> Value {
    context
        .contextstream_dir()
        .map(|dir| dir.join("mappings.json"))
        .filter(|path| path.is_file())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

/// Whether the folder `root` is a throwaway copy by its path, as the
/// automatic repair judges one (`is_generated_path`: in a temporary folder,
/// or with a generated name). A folder in the home folder is judged by its
/// path there: a home that is itself in a temporary folder (a container's,
/// a sandbox's) does not make every project in it a throwaway one.
fn throwaway_path(root: &Path, home: Option<&Path>) -> bool {
    let in_home = home
        .and_then(|home| root.strip_prefix(home).ok())
        .map(|relative| Path::new("/").join(relative));
    is_generated_path(&in_home.as_deref().unwrap_or(root).to_string_lossy())
}

/// Whether nothing that runs by itself may link the folder `root`, or offer
/// to: a throwaway copy by its path ([`throwaway_path`]), an agent's
/// worktree, or a folder the person pinned (`contextstream-mcp link --pin`),
/// as the automatic repair never links them either.
fn left_alone(root: &Path, home: Option<&Path>, context: &ActiveContext) -> bool {
    throwaway_path(root, home)
        || crate::link::is_agent_worktree(&root.to_string_lossy())
        || context
            .contextstream_dir()
            .is_some_and(|dir| crate::link::is_pinned_in(&dir, root))
}

/// The project the folder `root` is plainly a checkout of, by the bar of the
/// automatic repair, from the account's projects as this machine last saw
/// them (`crate::known_projects`). `None` when nothing may link it by
/// itself. Local files only.
fn plain_match(
    root: &Path,
    home: Option<&Path>,
    decision: &ActiveDecision,
    context: &ActiveContext,
) -> Option<ScoredProject> {
    // A Git checkout's root with nothing of ContextStream in it: a link file
    // that came with the repository, or one of another folder, is left to
    // `contextstream-mcp on`, which the person runs.
    if decision.unverified_link.is_some()
        || !root.join(".git").exists()
        || root.join(".contextstream").join("config.json").exists()
    {
        return None;
    }
    // Throwaway clones and agents' worktrees are never linked by
    // themselves, as the automatic repair never links them; nor is a
    // folder the person pinned.
    if left_alone(root, home, context) {
        return None;
    }
    let account = known_projects::account_of_process()?;
    let projects = known_projects::load(context, &account)?;
    if projects.is_empty() {
        return None;
    }
    let facts = gather_checkout_facts(root, &mappings(context));
    if facts.root != root {
        return None;
    }
    let assessment = assess_known(&facts, &projects, chrono::Utc::now());
    if assessment.status != LinkStatus::Unlinked || !assessment.safe_to_auto_fix() {
        return None;
    }
    assessment.recommended().cloned()
}

/// Link `root` to `target`, the project [`plain_match`] found for it. The
/// folder's decision after, when the link counts ([`counts_as_linked`]).
async fn link_to(
    root: &Path,
    target: &ScoredProject,
    context: &ActiveContext,
) -> Option<ActiveDecision> {
    // The command Claude Code runs when it connects waits while this lasts
    // (`wait_for_linking`), so it connects as the folder is after.
    let _linking = Linking::begin(context, root);
    crate::link::link_unlinked(root, target, "session_start")
        .await
        .ok()?;
    let after = resolve_active_in(root, context);
    if !counts_as_linked(&after, root, target.project_id) {
        return None;
    }
    // The sync bridge keeps the folders that are on: it reads the new link.
    let _ = crate::watch::request_sync_bridge_reload();
    Some(after)
}

/// Whether the folder `root` is on now because of a link to `project_id`
/// that the resolver verified: its own link file, which names this folder,
/// the repository's fingerprint and its remote
/// (`mcp_session::checkout_identity::validate_checkout_binding`). A mapping
/// alone, a parent folder's file or another project's link does not count.
pub fn counts_as_linked(decision: &ActiveDecision, root: &Path, project_id: Uuid) -> bool {
    decision.is_on()
        && decision.reason == ActiveReason::LinkedProject
        && decision.link.as_ref().is_some_and(|link| {
            link.project_id == project_id
                && link.source == LinkSource::LinkFile
                && link.linked_root == root
        })
}

/// At a session start in a folder that is on because it is linked, under
/// the setting `projects`: the first time for the folder, the project rules
/// files of the editors set up here that have no global block, written so
/// that the checkout's `git status` stays as it was
/// (`crate::setup::write_held_back_project_rules_automatically`). Local
/// files only. Returns whether they were seen to now.
pub fn project_rules_once(decision: &ActiveDecision, context: &ActiveContext) -> bool {
    let Some(link) = decision.link.as_ref() else {
        return false;
    };
    if !decision.is_on() || link.source == LinkSource::ParentFolder {
        return false;
    }
    if !matches!(
        context.effective_setting(),
        Ok((ActiveSetting::Projects, _))
    ) {
        return false;
    }
    let root = decision.root.as_path();
    if never_here(root, &Places::of(context)).is_some() {
        return false;
    }
    let mut remembered = read(context);
    let key = digest(root);
    if remembered.rules.contains(&key) {
        return false;
    }
    remember(&mut remembered.rules, key);
    // Remembered first: two session starts together do not both write.
    if !write(context, &remembered) {
        return false;
    }
    if cfg!(test) {
        // A unit test never writes the rules of the editors set up on the
        // machine it runs on.
        return true;
    }
    crate::setup::write_held_back_project_rules_automatically(root, link.workspace_id);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_folder::{ACCOUNT_DATA_FILES, GENERIC_FOLDER_NAMES};
    use mcp_session::active::{ActiveState, ProjectLink};

    fn context(home: &Path) -> ActiveContext {
        ActiveContext {
            env_value: None,
            home: Some(home.to_path_buf()),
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
            Self { _temp: temp, base }
        }

        fn home(&self) -> PathBuf {
            self.base.join("home")
        }

        fn folder(&self, relative: &str) -> PathBuf {
            let path = self.base.join(relative);
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        /// A Git checkout in the home folder (`relative` to it): a folder
        /// the person works in, never a throwaway one. A test's own folder is
        /// in a temporary folder, where every clone is a throwaway one.
        fn checkout_at_home(&self, relative: &str) -> PathBuf {
            let path = self.home().join(relative);
            std::fs::create_dir_all(path.join(".git")).unwrap();
            path
        }

        fn places(&self) -> Places {
            let home = self.home();
            Places {
                temporary: vec![self.folder("system-temp")],
                personal: ["Downloads", "Desktop", "Documents"]
                    .into_iter()
                    .map(|name| {
                        let path = home.join(name);
                        std::fs::create_dir_all(&path).unwrap();
                        path
                    })
                    .collect(),
                home: Some(home),
            }
        }

        fn setting(&self, setting: &str) {
            std::fs::write(
                self.home().join(".contextstream/active.json"),
                serde_json::json!({"version": 1, "active": setting}).to_string(),
            )
            .unwrap();
        }
    }

    fn off_unlinked(root: &Path) -> ActiveDecision {
        ActiveDecision {
            state: ActiveState::Off,
            reason: ActiveReason::SettingProjects,
            root: root.to_path_buf(),
            env_value: None,
            file: None,
            error: None,
            entry: None,
            link: None,
            unverified_link: None,
            setting: Some(ActiveSetting::Projects),
            setting_explicit: true,
            setting_source: None,
            account: None,
        }
    }

    fn linked(root: &Path, project_id: Uuid, source: LinkSource) -> ActiveDecision {
        ActiveDecision {
            state: ActiveState::On,
            reason: ActiveReason::LinkedProject,
            link: Some(ProjectLink {
                project_id,
                workspace_id: Some(Uuid::new_v4()),
                project_name: Some("billing".to_string()),
                source,
                linked_root: root.to_path_buf(),
            }),
            ..off_unlinked(root)
        }
    }

    #[test]
    fn the_home_folder_and_any_folder_holding_account_data_are_never_offered() {
        let machine = Machine::new();
        let places = machine.places();
        assert_eq!(
            never_here(&machine.home(), &places),
            Some(Never::HomeFolder)
        );
        // Another account's home: its `.contextstream` holds account data.
        let other = machine.folder("users/other-person");
        std::fs::create_dir_all(other.join(".contextstream")).unwrap();
        assert_eq!(never_here(&other, &places), None);
        for file in ACCOUNT_DATA_FILES {
            let other = machine.folder(&format!("users/{file}-person"));
            std::fs::create_dir_all(other.join(".contextstream")).unwrap();
            std::fs::write(other.join(".contextstream").join(file), "{}").unwrap();
            assert_eq!(
                never_here(&other, &places),
                Some(Never::HomeFolder),
                "{file}"
            );
        }
        // A repository's own `.contextstream` (its link) is no home.
        let checkout = machine.folder("code/billing");
        std::fs::create_dir_all(checkout.join(".contextstream")).unwrap();
        std::fs::write(checkout.join(".contextstream/config.json"), "{}").unwrap();
        assert_eq!(never_here(&checkout, &places), None);
    }

    #[test]
    fn the_filesystem_root_and_the_folders_above_home_are_never_offered() {
        let machine = Machine::new();
        let places = machine.places();
        assert_eq!(
            never_here(Path::new("/"), &places),
            Some(Never::HoldsHomeFolder)
        );
        assert_eq!(
            never_here(&machine.base, &places),
            Some(Never::HoldsHomeFolder)
        );
        // A folder beside the home is not above it.
        assert_eq!(never_here(&machine.folder("billing"), &places), None);
    }

    #[test]
    fn temporary_folders_themselves_are_never_offered_and_their_projects_may_be() {
        let machine = Machine::new();
        let places = machine.places();
        let temp = machine.base.join("system-temp");
        assert_eq!(never_here(&temp, &places), Some(Never::Temporary));
        assert_eq!(
            never_here(&machine.folder("system-temp/billing"), &places),
            None
        );
        // The machine's own temporary folders, as a session start finds them
        // (with a home folder elsewhere: this test's home is under one).
        let real = Places::of(&context(Path::new("/nonexistent/home/someone")));
        assert_eq!(
            never_here(&canonical(&std::env::temp_dir()), &real),
            Some(Never::Temporary)
        );
    }

    #[test]
    fn downloads_desktop_and_documents_themselves_are_never_offered() {
        let machine = Machine::new();
        let places = machine.places();
        for name in ["Downloads", "Desktop", "Documents"] {
            let folder = machine.home().join(name);
            assert_eq!(never_here(&folder, &places), Some(Never::PersonalFolder));
            let project = folder.join("billing");
            std::fs::create_dir_all(&project).unwrap();
            assert_eq!(never_here(&project, &places), None, "{name}");
        }
        // As a session start finds them, from the home folder alone.
        let real = Places::of(&context(&machine.home()));
        assert_eq!(
            never_here(&machine.home().join("Downloads"), &real),
            Some(Never::PersonalFolder)
        );
    }

    #[test]
    fn names_that_say_nothing_of_a_project_are_never_offered() {
        let machine = Machine::new();
        let places = machine.places();
        for name in [
            "work",
            "tmp",
            "src",
            "Workspace",
            "_scratch_",
            "dev.",
            "my-app/../tmp",
        ] {
            let folder = machine.base.join("code").join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let folder = canonical(&folder);
            assert_eq!(
                never_here(&folder, &places),
                Some(Never::GenericName),
                "{name}"
            );
        }
        assert_eq!(never_here(&machine.folder("code/billing"), &places), None);
    }

    /// ContextCode's `GenericFolderName`, case by case
    /// (`internal/contextstream/generic_folder.go`).
    #[test]
    fn generic_folder_names_are_contextcodes() {
        for name in GENERIC_FOLDER_NAMES {
            assert!(generic_folder_name(name), "{name}");
        }
        for name in [
            "",
            " ",
            ".",
            "/",
            "/tmp",
            "/home/me/work",
            "/home/me/work/",
            "WORK",
            " tmp ",
            "-work-",
            "repo.",
            "a/..",
            "/x/../..",
        ] {
            assert!(generic_folder_name(name), "{name:?}");
        }
        for name in [
            "billing",
            "/home/me/billing",
            "workbench",
            "my-app",
            "contextstream",
            "work/billing",
            "tmp/billing",
        ] {
            assert!(!generic_folder_name(name), "{name:?}");
        }
    }

    #[test]
    fn throwaway_clones_are_judged_by_their_place_in_the_home_folder() {
        let home = Path::new("/home/someone");
        // Outside the home folder: the repair's rule, on the whole path.
        assert!(throwaway_path(
            Path::new("/tmp/cslive_x/billing"),
            Some(home)
        ));
        assert!(throwaway_path(
            Path::new("/var/tmp/run-1/billing"),
            Some(home)
        ));
        assert!(throwaway_path(
            Path::new("/private/tmp/cslive_x/billing"),
            Some(home)
        ));
        assert!(!throwaway_path(Path::new("/srv/code/billing"), Some(home)));
        // In it: the path below it.
        assert!(!throwaway_path(
            Path::new("/home/someone/code/billing"),
            Some(home)
        ));
        assert!(throwaway_path(
            Path::new("/home/someone/tmp/billing/"),
            Some(home)
        ));
        // A home in a temporary folder: its projects are not throwaway ones.
        let sandbox = Path::new("/var/tmp/sandbox-1/home");
        assert!(!throwaway_path(
            Path::new("/var/tmp/sandbox-1/home/code/billing"),
            Some(sandbox)
        ));
        assert!(throwaway_path(
            Path::new("/var/tmp/sandbox-1/other/billing"),
            Some(sandbox)
        ));
        assert!(throwaway_path(Path::new("/tmp/billing"), None));
    }

    #[test]
    fn a_folder_looks_like_a_project_with_git_or_a_manifest() {
        let machine = Machine::new();
        let home = machine.home();
        let plain = machine.folder("notes");
        assert!(!looks_like_a_project(&plain, Some(&home)));
        let checkout = machine.folder("code/billing");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        assert!(looks_like_a_project(&checkout, Some(&home)));
        assert!(looks_like_a_project(
            &machine.folder("code/billing/api"),
            Some(&home)
        ));
        let package = machine.folder("code/site");
        std::fs::write(package.join("package.json"), "{}").unwrap();
        assert!(looks_like_a_project(&package, Some(&home)));
        // A repository of the whole home folder makes no folder below it a
        // project.
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let below = home.join("notes");
        std::fs::create_dir_all(&below).unwrap();
        assert!(!looks_like_a_project(&below, Some(&home)));
    }

    #[tokio::test]
    async fn an_offer_is_made_once_for_a_folder_and_names_no_path() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let checkout = machine.checkout_at_home("acme-secret/billing");
        let input = serde_json::json!({"session_id": "s1", "source": "startup"});
        let decision = off_unlinked(&checkout);
        // No list of the account's projects is kept: nothing to link it to.
        assert_eq!(
            link_at_session_start(&input, Client::ClaudeCode, &decision, &context).await,
            None
        );
        let markers = std::fs::read_dir(machine.home().join(".contextstream/linking"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(markers, 0);
        assert_eq!(
            offer_at_session_start(&input, Client::ClaudeCode, &decision, &context),
            Some(OFFER_LINE.to_string())
        );
        assert_eq!(
            offer_at_session_start(&input, Client::ClaudeCode, &decision, &context),
            None
        );
        let text =
            std::fs::read_to_string(machine.home().join(".contextstream").join(FILE_NAME)).unwrap();
        assert!(
            !text.contains("acme-secret") && !text.contains("billing"),
            "{text}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(machine.home().join(".contextstream").join(FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Another folder is offered once too.
        let other = machine.home().join("acme-secret/site");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("package.json"), "{}").unwrap();
        assert_eq!(
            offer_at_session_start(
                &input,
                Client::ShowsMessages,
                &off_unlinked(&other),
                &context
            ),
            Some(OFFER_LINE.to_string())
        );
    }

    #[test]
    fn no_offer_where_it_cannot_be_said_to_the_person_alone_or_is_not_wanted() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let checkout = machine.checkout_at_home("code/billing");
        let decision = off_unlinked(&checkout);
        let startup = serde_json::json!({"source": "startup"});
        // No place for it, or a compaction.
        assert_eq!(
            offer_at_session_start(&startup, Client::NoPlace, &decision, &context),
            None
        );
        assert_eq!(
            offer_at_session_start(
                &serde_json::json!({"source": "compact"}),
                Client::ClaudeCode,
                &decision,
                &context
            ),
            None
        );
        // Off for another reason than a missing link, or on.
        for reason in [
            ActiveReason::MachineList,
            ActiveReason::RepoFile,
            ActiveReason::Env,
            ActiveReason::ListUnreadable,
        ] {
            let other = ActiveDecision {
                reason,
                ..decision.clone()
            };
            assert_eq!(
                offer_at_session_start(&startup, Client::ClaudeCode, &other, &context),
                None
            );
        }
        let on = ActiveDecision {
            state: ActiveState::On,
            reason: ActiveReason::SettingEverywhere,
            ..decision.clone()
        };
        assert_eq!(
            offer_at_session_start(&startup, Client::ClaudeCode, &on, &context),
            None
        );
        // Not a project.
        let notes = machine.home().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        assert_eq!(
            offer_at_session_start(
                &startup,
                Client::ClaudeCode,
                &off_unlinked(&notes),
                &context
            ),
            None
        );
        // Never here.
        let work = machine.checkout_at_home("code/work");
        assert_eq!(
            offer_at_session_start(&startup, Client::ClaudeCode, &off_unlinked(&work), &context),
            None
        );
        assert!(!machine
            .home()
            .join(".contextstream")
            .join(FILE_NAME)
            .exists());
    }

    #[test]
    fn a_startup_or_a_resume_starts_a_connection() {
        for (input, starts) in [
            (serde_json::json!({"source": "startup"}), true),
            (serde_json::json!({"source": "resume"}), true),
            (serde_json::json!({"source": "clear"}), false),
            (serde_json::json!({"source": "compact"}), false),
            (serde_json::json!({"trigger": "compact"}), false),
            // Antigravity names none.
            (serde_json::json!({"conversationId": "c1"}), true),
        ] {
            assert_eq!(starts_a_connection(&input), starts, "{input}");
        }
    }

    #[tokio::test]
    async fn nothing_is_linked_or_marked_without_a_plain_match_or_at_a_clear() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let checkout = machine.folder("code/billing");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        let decision = off_unlinked(&checkout);
        // No list of the account's projects is kept: nothing matches.
        for source in ["startup", "resume", "clear", "compact"] {
            for client in [Client::ClaudeCode, Client::ShowsMessages, Client::NoPlace] {
                let input = serde_json::json!({"session_id": "s1", "source": source});
                assert_eq!(
                    link_at_session_start(&input, client, &decision, &context).await,
                    None,
                    "{source} {client:?}"
                );
            }
        }
        // Nothing was begun: no marker for the connect-time command to wait
        // on, and no session made quiet.
        let state = machine.home().join(".contextstream");
        assert!(!state.join(LINKING_DIR).exists());
        assert!(!state.join(QUIET_DIR).exists());
        assert!(!quiet_session(
            &context,
            &serde_json::json!({"session_id": "s1"})
        ));
    }

    #[test]
    fn a_quiet_session_is_marked_by_a_digest_of_its_id_until_it_ends() {
        let machine = Machine::new();
        let context = context(&machine.home());
        let codex = serde_json::json!({"session_id": "codex-session"});
        let agy = serde_json::json!({"conversationId": "agy-conversation"});
        let other = serde_json::json!({"session_id": "another-session"});
        assert!(!quiet_session(&context, &codex));
        assert!(keep_quiet(&context, &codex));
        assert!(keep_quiet(&context, &agy));
        assert!(quiet_session(&context, &codex));
        assert!(quiet_session(&context, &agy));
        assert!(!quiet_session(&context, &other));
        // An input that names no session is never quiet.
        assert!(!keep_quiet(&context, &serde_json::json!({"cwd": "/x"})));
        assert!(!quiet_session(&context, &serde_json::json!({})));
        // Named by a digest, for the person alone.
        let dir = machine.home().join(".contextstream").join(QUIET_DIR);
        let marks: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(marks.len(), 2);
        for mark in &marks {
            let name = mark.file_name().unwrap().to_string_lossy().into_owned();
            assert!(!name.contains("codex") && !name.contains("agy"), "{name}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(mark).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }
        // It ends with the session.
        end_quiet_session(&context, &codex);
        assert!(!quiet_session(&context, &codex));
        assert!(quiet_session(&context, &agy));
        // A mark older than a week is left from a session that ended without
        // a word: it counts for nothing, and the next mark takes it away.
        let old = std::time::SystemTime::now() - QUIET_FOR - Duration::from_secs(60);
        let mark = quiet_mark(&context, &agy).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&mark)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!quiet_session(&context, &agy));
        assert!(keep_quiet(&context, &codex));
        assert!(!mark.exists());
    }

    #[test]
    fn offers_off_stops_every_offer() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let mut remembered = read(&context);
        remembered.offers = Some("off".to_string());
        assert!(write(&context, &remembered));
        assert!(offers_are_off(&context));
        let checkout = machine.checkout_at_home("code/billing");
        assert_eq!(
            offer_at_session_start(
                &serde_json::json!({"source": "startup"}),
                Client::ClaudeCode,
                &off_unlinked(&checkout),
                &context
            ),
            None
        );
    }

    /// The offer skips the places the automatic link skips: a clone in a
    /// temporary folder or with a generated name, an agent's worktree, and a
    /// folder the person pinned.
    #[test]
    fn no_offer_where_nothing_links_a_folder_by_itself() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let startup = serde_json::json!({"source": "startup"});
        let offer = |root: &Path| {
            offer_at_session_start(&startup, Client::ClaudeCode, &off_unlinked(root), &context)
        };
        let checkout = |root: PathBuf| {
            std::fs::create_dir_all(root.join(".git")).unwrap();
            root
        };
        // A clone in a temporary folder, outside the home folder and in it.
        let clone = checkout(machine.base.join("tmp/cslive-1/billing"));
        assert!(throwaway_path(&clone, Some(&machine.home())));
        assert_eq!(offer(&clone), None);
        let clone = machine.checkout_at_home("tmp/billing");
        assert_eq!(offer(&clone), None);
        // A clone with a generated name.
        let clone = machine.checkout_at_home("code/billing-20261219");
        assert!(throwaway_path(&clone, Some(&machine.home())));
        assert_eq!(offer(&clone), None);
        // An agent's worktree of a project.
        let worktree = machine
            .home()
            .join("code/ledger/.claude/worktrees/agent-a1b2");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: /nowhere\n").unwrap();
        assert_eq!(offer(&worktree), None);
        // A folder the person pinned.
        let pinned = machine.checkout_at_home("code/invoices");
        std::fs::write(
            machine.home().join(".contextstream/link-pins.json"),
            serde_json::json!({"folders": {
                pinned.to_string_lossy(): "33333333-3333-4333-8333-333333333333"
            }})
            .to_string(),
        )
        .unwrap();
        assert_eq!(offer(&pinned), None);
        // Nothing was remembered for them.
        assert!(!machine
            .home()
            .join(".contextstream")
            .join(FILE_NAME)
            .exists());
        // The project beside them is offered.
        let project = machine.checkout_at_home("code/payments");
        assert_eq!(offer(&project), Some(OFFER_LINE.to_string()));
    }

    /// A project inside Downloads, Desktop or Documents is offered: only the
    /// folders themselves never are.
    #[test]
    fn a_project_in_downloads_desktop_or_documents_is_offered() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let startup = serde_json::json!({"source": "startup"});
        for name in ["Downloads", "Desktop", "Documents"] {
            let folder = machine.home().join(name);
            std::fs::create_dir_all(folder.join(".git")).unwrap();
            assert_eq!(
                offer_at_session_start(
                    &startup,
                    Client::ClaudeCode,
                    &off_unlinked(&folder),
                    &context
                ),
                None,
                "{name}"
            );
            let project = machine.checkout_at_home(&format!("{name}/billing-{name}"));
            assert_eq!(
                offer_at_session_start(
                    &startup,
                    Client::ClaudeCode,
                    &off_unlinked(&project),
                    &context
                ),
                Some(OFFER_LINE.to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn a_worktree_is_offered_with_its_checkout() {
        let machine = Machine::new();
        let main = machine.folder("code/billing");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            main.join(".git/worktrees/feature/HEAD"),
            "ref: refs/heads/feature\n",
        )
        .unwrap();
        std::fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        let worktree = machine.folder("code/billing-feature");
        std::fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git/worktrees/feature").display()
            ),
        )
        .unwrap();
        std::fs::write(
            main.join(".git/worktrees/feature/gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        assert_eq!(offer_key(&worktree), offer_key(&main));
        assert_ne!(offer_key(&worktree), digest(&worktree));
    }

    /// An automatic link counts only when the resolver verified it: the
    /// folder's own link file to that project.
    #[test]
    fn only_a_verified_link_of_the_folder_to_that_project_counts() {
        let root = Path::new("/code/billing");
        let project = Uuid::new_v4();
        assert!(counts_as_linked(
            &linked(root, project, LinkSource::LinkFile),
            root,
            project
        ));
        for source in [
            LinkSource::Mapping,
            LinkSource::ParentFolder,
            LinkSource::Worktree,
        ] {
            assert!(!counts_as_linked(
                &linked(root, project, source),
                root,
                project
            ));
        }
        assert!(!counts_as_linked(
            &linked(root, Uuid::new_v4(), LinkSource::LinkFile),
            root,
            project
        ));
        assert!(!counts_as_linked(
            &linked(Path::new("/code/other"), project, LinkSource::LinkFile),
            root,
            project
        ));
        assert!(!counts_as_linked(&off_unlinked(root), root, project));
        // A link file that does not pass the checks is no link: the folder
        // stays off, with the file named as unverified.
        let unverified = ActiveDecision {
            unverified_link: Some(root.join(".contextstream/config.json")),
            ..off_unlinked(root)
        };
        assert!(!counts_as_linked(&unverified, root, project));
    }

    /// The resolver's own answer for a link file that names the folder but
    /// whose repository fingerprint is not the checkout's: not a link.
    #[test]
    fn a_link_file_the_resolver_does_not_verify_does_not_count() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let root = machine.folder("code/billing");
        std::fs::create_dir_all(root.join(".git/contextstream")).unwrap();
        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
        let project = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
        let fingerprint = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
        let config = |fingerprint: &str| {
            serde_json::json!({
                "workspace_id": "22222222-2222-4222-8222-222222222222",
                "project_id": project.to_string(),
                "project_name": "billing",
                "checkout_root": root,
                "repository_fingerprint": fingerprint,
            })
            .to_string()
        };
        std::fs::write(root.join(".git/contextstream/repository-id"), fingerprint).unwrap();
        std::fs::write(root.join(".contextstream/config.json"), config(fingerprint)).unwrap();
        let verified = resolve_active_in(&root, &context);
        assert!(counts_as_linked(&verified, &root, project), "{verified:?}");

        std::fs::write(
            root.join(".contextstream/config.json"),
            config("git-common-dir-v1:44444444-4444-4444-8444-444444444444"),
        )
        .unwrap();
        let unverified = resolve_active_in(&root, &context);
        assert!(!unverified.is_on(), "{unverified:?}");
        assert!(!counts_as_linked(&unverified, &root, project));
    }

    #[test]
    fn project_rules_are_seen_to_once_for_a_linked_folder_under_projects() {
        let machine = Machine::new();
        let context = context(&machine.home());
        let root = machine.folder("code/billing");
        let decision = linked(&root, Uuid::new_v4(), LinkSource::LinkFile);
        // Under `everywhere` no editor goes without its global block.
        machine.setting("everywhere");
        assert!(!project_rules_once(&decision, &context));
        machine.setting("projects");
        assert!(project_rules_once(&decision, &context));
        assert!(!project_rules_once(&decision, &context));
        // A folder that is off, or linked only through a parent folder.
        let other = machine.folder("code/site");
        assert!(!project_rules_once(&off_unlinked(&other), &context));
        assert!(!project_rules_once(
            &linked(&other, Uuid::new_v4(), LinkSource::ParentFolder),
            &context
        ));
        let text =
            std::fs::read_to_string(machine.home().join(".contextstream").join(FILE_NAME)).unwrap();
        assert!(!text.contains("billing"), "{text}");
    }

    #[test]
    fn the_connect_time_command_waits_while_a_session_start_links() {
        let machine = Machine::new();
        machine.setting("projects");
        let context = context(&machine.home());
        let root = machine.folder("code/billing");
        let decision = off_unlinked(&root);
        // Nothing links it, and nothing would.
        assert!(!wait_for_linking(
            &context,
            &decision,
            Duration::from_millis(50)
        ));
        let linking = Linking::begin(&context, &root).unwrap();
        assert!(linking_now(&context, &root));
        // Named by a digest, never the path.
        let names: Vec<String> = std::fs::read_dir(machine.home().join(".contextstream/linking"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec![digest(&root)]);
        // While the marker lasts, at most the wait.
        let started = std::time::Instant::now();
        assert!(wait_for_linking(
            &context,
            &decision,
            Duration::from_millis(60)
        ));
        assert!(started.elapsed() >= Duration::from_millis(60));
        // Until it goes.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(linking);
        });
        let started = std::time::Instant::now();
        assert!(wait_for_linking(
            &context,
            &decision,
            Duration::from_secs(5)
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        releaser.join().unwrap();
        assert!(!linking_now(&context, &root));
        // Or until the folder is on.
        let linking = Linking::begin(&context, &root).unwrap();
        let list = machine.home().join(".contextstream/active.json");
        let on = serde_json::json!({"version": 1, "active": "projects",
            "folders": [{"path": root, "state": "on"}]});
        let turner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            std::fs::write(list, on.to_string()).unwrap();
        });
        let started = std::time::Instant::now();
        assert!(wait_for_linking(
            &context,
            &decision,
            Duration::from_secs(5)
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        turner.join().unwrap();
        drop(linking);
    }
}
