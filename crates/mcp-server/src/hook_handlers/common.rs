//! Shared helpers for hook handlers.

use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Compact human-readable age (e.g. `3h`, `2d`, `6w`, `4mo`) used when
/// rendering captured_at/created_at timestamps in session-start output.
/// Mirrors the server-side watcher so both surfaces agree on shape.
pub fn format_age(captured_at: DateTime<Utc>) -> String {
    let secs = Utc::now()
        .signed_duration_since(captured_at)
        .num_seconds()
        .max(0);
    if secs < 3600 {
        let m = (secs / 60).max(1);
        format!("{}m", m)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else if secs < 86_400 * 14 {
        format!("{}d", secs / 86_400)
    } else if secs < 86_400 * 90 {
        format!("{}w", secs / (86_400 * 7))
    } else {
        format!("{}mo", secs / (86_400 * 30))
    }
}

/// Extract an RFC3339 timestamp from a JSON value by key. Returns None when
/// the field is missing, not a string, or unparseable.
pub fn extract_age_suffix(json: &Value, key: &str) -> String {
    json.get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| format!(" ({} old)", format_age(dt.with_timezone(&Utc))))
        .unwrap_or_default()
}

/// `value` trimmed, when it is one name: not empty, at most `max_bytes`
/// long, with no white space and no control character in it (a branch or a
/// tool name, never a sentence, a command line or a second line).
pub(crate) fn one_name(value: &str, max_bytes: usize) -> Option<&str> {
    let name = value.trim();
    (!name.is_empty()
        && name.len() <= max_bytes
        && !name.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then_some(name)
}

/// The longest prefix of `value` that is at most `max_bytes` long and ends on a
/// character boundary. Slicing `&value[..max_bytes]` panics when a multi-byte
/// character (emoji, CJK, accented letter) straddles the cut; this steps back
/// to the start of that character instead.
pub fn prefix_within_bytes(value: &str, max_bytes: usize) -> &str {
    &value[..value.floor_char_boundary(max_bytes)]
}

/// `value` unchanged when it fits in `max_bytes`, otherwise its longest prefix
/// of at most `max_bytes` that ends on a character boundary, followed by `...`.
pub fn truncate_with_ellipsis(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    format!("{}...", prefix_within_bytes(value, max_bytes))
}

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub api_key: String,
    pub api_url: String,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
}

impl ApiConfig {
    pub fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
    }
}

/// Configuration and effective transcript-saving policy resolved for the
/// hooks that save a session's transcript (the prompt hook, `stop`,
/// `pre-compact` and `session-end`).
#[derive(Debug, Clone)]
pub struct TranscriptHookConfig {
    pub api_key: String,
    pub api_url: String,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub save_transcript_default: bool,
}

#[derive(Default, Debug)]
struct McpConfigSnapshot {
    hook_override: Option<bool>,
    hook_transcripts_enabled: Option<bool>,
    transcripts_enabled: Option<bool>,
}

impl McpConfigSnapshot {
    fn entry_policy(&self) -> Option<bool> {
        if let Some(explicit) = self.hook_override {
            return Some(explicit);
        }
        if self.hook_transcripts_enabled == Some(false) || self.transcripts_enabled == Some(false) {
            return Some(false);
        }
        self.hook_transcripts_enabled.or(self.transcripts_enabled)
    }
}

pub(crate) fn parse_hook_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn nonempty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// How many folders, from a hook's own up, are searched for the
/// `.contextstream/config.json` that names the session's scope.
const SCOPE_CONFIG_LEVELS: usize = 8;

/// The ids of the nearest `.contextstream/config.json` at or above `cwd`
/// ([`SCOPE_CONFIG_LEVELS`] folders) that names a workspace or a project: both
/// come from that file, or neither.
pub(crate) fn nearest_folder_scope(cwd: &Path) -> Option<(Option<String>, Option<String>)> {
    nearest_scope_folder(cwd).map(|(_, ids)| ids)
}

/// The folder a hook's project starts at, which its files are named from: the
/// one whose config [`nearest_folder_scope`] reads, else the checkout `cwd`
/// is in, else `cwd`.
pub(crate) fn project_folder(cwd: &Path) -> &Path {
    nearest_scope_folder(cwd)
        .map(|(folder, _)| folder)
        .or_else(|| cwd.ancestors().find(|folder| folder.join(".git").exists()))
        .unwrap_or(cwd)
}

/// A folder and the workspace and project its config names.
type ScopeFolder<'a> = (&'a Path, (Option<String>, Option<String>));

fn nearest_scope_folder(cwd: &Path) -> Option<ScopeFolder<'_>> {
    cwd.ancestors()
        .take(SCOPE_CONFIG_LEVELS)
        .find_map(|folder| {
            let content =
                std::fs::read_to_string(folder.join(".contextstream").join("config.json")).ok()?;
            let config = serde_json::from_str::<Value>(&content).ok()?;
            let id = |key: &str| {
                config
                    .get(key)
                    .and_then(Value::as_str)
                    .and_then(nonempty_trimmed)
            };
            let ids = (id("workspace_id"), id("project_id"));
            (ids.0.is_some() || ids.1.is_some()).then_some((folder, ids))
        })
}

/// A configured id must agree with a proposed one, including when the
/// same UUID is written in a different case.
pub(super) fn scope_id_matches(configured: Option<&str>, proposed: &str) -> bool {
    let Some(id) = configured else { return true };
    let (id, proposed) = (id.trim(), proposed.trim());
    id == proposed
        || matches!((uuid::Uuid::parse_str(id), uuid::Uuid::parse_str(proposed)),
            (Ok(a), Ok(b)) if a == b)
}

/// The session's workspace and project, as one scope: each id from the
/// environment when it is set there, else from the folder's config (the
/// nearest that names either). The folder's project goes with its workspace
/// only: never a project of another workspace than the one the session uses,
/// and a folder whose config names only a workspace has no project (its
/// parent folder's project is not its own).
pub(crate) fn scope_ids(
    env_workspace_id: Option<String>,
    env_project_id: Option<String>,
    folder_scope: Option<(Option<String>, Option<String>)>,
) -> (Option<String>, Option<String>) {
    let (folder_workspace_id, folder_project_id) = folder_scope.unwrap_or_default();
    let same_workspace = folder_workspace_id
        .as_deref()
        .is_none_or(|id| scope_id_matches(env_workspace_id.as_deref(), id));
    let workspace_id = env_workspace_id.or(folder_workspace_id);
    let project_id = env_project_id.or(folder_project_id.filter(|_| same_workspace));
    (workspace_id, project_id)
}

/// The workspace and project every hook works in, for a hook run in `cwd`:
/// `CONTEXTSTREAM_WORKSPACE_ID` and `CONTEXTSTREAM_PROJECT_ID`, else the
/// nearest folder config, as one scope ([`scope_ids`]); when neither names a
/// workspace or a project, the workspace setup chose for this machine
/// ([`machine_workspace`]), with no project. Session start, the prompt hook
/// (and the `init` the prompt hook has run) and the transcript hooks read the
/// same ids; the prompt hook and the transcript hooks add what the server
/// resolved for the session (`mid_run_notices::context_scope`). The editors'
/// ContextStream entries name none of them on their own: only the machine's
/// workspace, filled in from them where they all name the same one.
pub(crate) fn hook_scope(cwd: &str) -> (Option<String>, Option<String>) {
    match folder_scope(cwd) {
        (None, None) => (machine_workspace(), None),
        scope => scope,
    }
}

/// The workspace setup chose for this machine, as it saved it in
/// `~/.contextstream/installation.json`: the one its editors' ContextStream
/// entries carry. A folder that names none (one not linked to a project) is
/// asked about in that workspace, not in whichever the API would pick.
/// Where setup saved none (it saves it since 1.0.175), a hook in a folder
/// where ContextStream is on fills it in once from the editors' entries
/// ([`fill_in_machine_workspace`]). `None` when there is none to use.
fn machine_workspace() -> Option<String> {
    match mcp_client::activation::machine_workspace() {
        Ok(Some(id)) => Some(id.to_string()),
        Ok(None) if MACHINE_WORKSPACE_FILL_IN.load(std::sync::atomic::Ordering::Relaxed) => {
            fill_in_machine_workspace().map(|id| id.to_string())
        }
        _ => None,
    }
}

/// Whether this process may fill in the machine's workspace
/// ([`allow_machine_workspace_fill_in`]).
static MACHINE_WORKSPACE_FILL_IN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Let this hook process fill in the machine's workspace where setup saved
/// none ([`machine_workspace`]). The dispatcher calls it once ContextStream
/// is on in the hook's folder, just before the handler runs: a hook in a
/// folder where it is off, and a command that is not a hook, read the
/// installation state as before and nothing else.
pub(crate) fn allow_machine_workspace_fill_in() {
    MACHINE_WORKSPACE_FILL_IN.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The workspace of a machine set up before setup saved it: the one
/// workspace Claude Code's, Codex's and Antigravity's ContextStream entries
/// name (`mid_run_notices::configured_mcp_workspaces`, as `active`'s
/// `machine_workspace` reads them for `contextstream-mcp on`), saved in the
/// installation state so later hooks read it there. Only into a state that
/// exists, which a hook never makes (it holds the installation's id), and
/// never over a workspace it names (`fill_in_machine_workspace` of
/// mcp-client). `None`, and nothing saved, where the entries name none or
/// more than one, or there is no installation state. The entries are read
/// at most once in a hook process.
fn fill_in_machine_workspace() -> Option<uuid::Uuid> {
    static FILLED_IN: MachineWorkspaceFillIn = MachineWorkspaceFillIn::new();
    FILLED_IN.workspace(
        || {
            mcp_client::activation::existing_installation_id()
                .ok()
                .flatten()
                .is_some()
        },
        super::mid_run_notices::configured_mcp_workspaces,
        |id| {
            let _ = mcp_client::activation::fill_in_machine_workspace(id);
            // What the state names now: this one, or one another process
            // saved first.
            mcp_client::activation::machine_workspace().ok().flatten()
        },
    )
}

/// [`fill_in_machine_workspace`] of one process: decided on its first call,
/// the same answer after it.
struct MachineWorkspaceFillIn(std::sync::OnceLock<Option<uuid::Uuid>>);

impl MachineWorkspaceFillIn {
    const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    /// Where the installation state exists (`state_exists`), the one
    /// workspace the editors' entries name (`entries`), saved (`save`, which
    /// answers what the state names after it); else `None`.
    fn workspace(
        &self,
        state_exists: impl FnOnce() -> bool,
        entries: impl FnOnce() -> Vec<uuid::Uuid>,
        save: impl FnOnce(uuid::Uuid) -> Option<uuid::Uuid>,
    ) -> Option<uuid::Uuid> {
        *self.0.get_or_init(|| {
            if !state_exists() {
                return None;
            }
            let id = one_workspace(entries())?;
            save(id).or(Some(id))
        })
    }
}

/// The workspace `ids` name when they name one and no other.
fn one_workspace(mut ids: Vec<uuid::Uuid>) -> Option<uuid::Uuid> {
    ids.sort_unstable();
    ids.dedup();
    match ids.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

pub(super) fn env_scope() -> (Option<String>, Option<String>) {
    let env = |key: &str| {
        std::env::var(key)
            .ok()
            .and_then(|value| nonempty_trimmed(&value))
    };
    (
        env("CONTEXTSTREAM_WORKSPACE_ID"),
        env("CONTEXTSTREAM_PROJECT_ID"),
    )
}

/// [`hook_scope`] without the machine's workspace: what the environment and
/// the folder's own config or verified machine mapping name.
pub(crate) fn folder_scope(cwd: &str) -> (Option<String>, Option<String>) {
    let (workspace, project) = env_scope();
    let nearest = if cwd.is_empty() {
        None
    } else {
        nearest_folder_scope(Path::new(cwd)).or_else(|| super::folder::mapped_scope(cwd))
    };
    scope_ids(workspace, project, nearest)
}

fn json_container_value(entry: &Value, containers: &[&str], key_ci: &str) -> Option<String> {
    for container in containers {
        let Some(map) = entry.get(*container).and_then(Value::as_object) else {
            continue;
        };
        for (k, v) in map {
            if k.eq_ignore_ascii_case(key_ci) {
                if let Some(s) = v.as_str() {
                    return Some(s.to_string());
                }
                if let Some(b) = v.as_bool() {
                    return Some(if b { "true" } else { "false" }.to_string());
                }
            }
        }
    }
    None
}

fn snapshot_from_json_entry(entry: &Value, hook_override_env: &str) -> McpConfigSnapshot {
    let env_containers = ["env", "environment"];
    let header_containers = ["headers"];
    McpConfigSnapshot {
        hook_override: (!hook_override_env.is_empty())
            .then(|| json_container_value(entry, &env_containers, hook_override_env))
            .flatten()
            .and_then(|v| parse_hook_bool(&v)),
        hook_transcripts_enabled: json_container_value(
            entry,
            &env_containers,
            "CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED",
        )
        .and_then(|v| parse_hook_bool(&v))
        .or_else(|| {
            json_container_value(
                entry,
                &header_containers,
                "X-ContextStream-Hook-Transcripts-Enabled",
            )
            .and_then(|v| parse_hook_bool(&v))
        }),
        transcripts_enabled: json_container_value(
            entry,
            &env_containers,
            "CONTEXTSTREAM_TRANSCRIPTS_ENABLED",
        )
        .and_then(|v| parse_hook_bool(&v))
        .or_else(|| {
            json_container_value(
                entry,
                &header_containers,
                "X-ContextStream-Transcripts-Enabled",
            )
            .and_then(|v| parse_hook_bool(&v))
        }),
    }
}

fn snapshots_from_mcp_file(
    path: &Path,
    cwd: &str,
    hook_override_env: &str,
) -> Vec<McpConfigSnapshot> {
    if !path.is_file() {
        return Vec::new();
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        let Ok(doc) = content.parse::<toml_edit::DocumentMut>() else {
            return Vec::new();
        };
        let Some(entry) = doc
            .get("mcp_servers")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|servers| servers.get("contextstream"))
            .and_then(toml_edit::Item::as_table_like)
        else {
            return Vec::new();
        };
        let toml_scalar_to_string = |val: &toml_edit::Value| -> Option<String> {
            if let Some(s) = val.as_str() {
                return Some(s.to_string());
            }
            if let Some(b) = val.as_bool() {
                return Some(if b { "true" } else { "false" }.to_string());
            }
            None
        };
        let toml_val = |tables: &[&str], key_ci: &str| -> Option<String> {
            for table_name in tables {
                let Some(sub_item) = entry.get(table_name) else {
                    continue;
                };
                if let Some(sub) = sub_item.as_table_like() {
                    for (k, item) in sub.iter() {
                        if k.eq_ignore_ascii_case(key_ci) {
                            if let Some(val) = item.as_value().and_then(toml_scalar_to_string) {
                                return Some(val);
                            }
                        }
                    }
                }
                if let Some(inline) = sub_item
                    .as_value()
                    .and_then(toml_edit::Value::as_inline_table)
                {
                    for (k, val) in inline.iter() {
                        if k.eq_ignore_ascii_case(key_ci) {
                            if let Some(out) = toml_scalar_to_string(val) {
                                return Some(out);
                            }
                        }
                    }
                }
            }
            None
        };
        let header_tables = ["http_headers", "headers"];
        let env_tables = ["env"];
        return vec![McpConfigSnapshot {
            hook_override: (!hook_override_env.is_empty())
                .then(|| toml_val(&env_tables, hook_override_env))
                .flatten()
                .and_then(|v| parse_hook_bool(&v)),
            hook_transcripts_enabled: toml_val(
                &env_tables,
                "CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED",
            )
            .and_then(|v| parse_hook_bool(&v))
            .or_else(|| {
                toml_val(&header_tables, "X-ContextStream-Hook-Transcripts-Enabled")
                    .and_then(|v| parse_hook_bool(&v))
            }),
            transcripts_enabled: toml_val(&env_tables, "CONTEXTSTREAM_TRANSCRIPTS_ENABLED")
                .and_then(|v| parse_hook_bool(&v))
                .or_else(|| {
                    toml_val(&header_tables, "X-ContextStream-Transcripts-Enabled")
                        .and_then(|v| parse_hook_bool(&v))
                }),
        }];
    }

    let Ok(parsed) = crate::setup::mcp_config::try_parse_json_like(&content) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // Per-project entry inside `~/.claude.json` (`projects[<cwd>].mcpServers.contextstream`) if present.
    if !cwd.is_empty() {
        if let Some(proj_entry) = parsed
            .get("projects")
            .and_then(Value::as_object)
            .and_then(|projects| projects.get(cwd))
            .and_then(|proj| proj.get("mcpServers"))
            .and_then(|servers| servers.get("contextstream"))
        {
            out.push(snapshot_from_json_entry(proj_entry, hook_override_env));
        }
    }
    for container_path in [
        &["mcpServers", "contextstream"][..],
        &["servers", "contextstream"][..],
        &["context_servers", "contextstream"][..],
        &["mcp", "contextstream"][..],
        &["mcp", "servers", "contextstream"][..],
    ] {
        if let Some(entry) = container_path
            .iter()
            .try_fold(&parsed, |node, key| node.get(*key))
            .filter(|v| v.is_object())
        {
            out.push(snapshot_from_json_entry(entry, hook_override_env));
            break;
        }
    }
    out
}

/// The ContextStream entries of the editors' MCP configs: those in the folder
/// `cwd` and its parents (`.mcp.json`, `.codex/config.toml` and each editor's
/// project config), then the editors' own (`~/.mcp.json` and each editor's
/// global config), each file once.
fn mcp_config_snapshots(
    cwd: &str,
    hook_override_env: &str,
) -> (Vec<McpConfigSnapshot>, Vec<McpConfigSnapshot>) {
    let mut seen_paths = std::collections::HashSet::new();
    let mut project_snapshots = Vec::new();
    let mut search_dir = PathBuf::from(cwd);
    let home = home_dir();
    if !cwd.is_empty() {
        for _ in 0..8 {
            // Machine-wide files are considered only as global policy.
            if home.as_deref() == Some(search_dir.as_path()) {
                break;
            }
            let mut candidates = vec![
                search_dir.join(".mcp.json"),
                search_dir.join(".codex").join("config.toml"),
            ];
            for editor in crate::setup::editors::Editor::all() {
                if let Some(p) = editor.project_mcp_config_path(&search_dir) {
                    candidates.push(p);
                }
            }
            for candidate in candidates {
                if seen_paths.insert(candidate.clone()) {
                    project_snapshots.extend(snapshots_from_mcp_file(
                        &candidate,
                        cwd,
                        hook_override_env,
                    ));
                }
            }

            if !search_dir.pop() {
                break;
            }
        }
    }

    let mut global_snapshots = Vec::new();
    if let Some(home) = home {
        let mut candidates = vec![home.join(".mcp.json")];
        for editor in crate::setup::editors::Editor::all() {
            if let Some(p) = editor.mcp_config_path() {
                candidates.push(p);
            }
        }
        for candidate in candidates {
            if seen_paths.insert(candidate.clone()) {
                global_snapshots.extend(snapshots_from_mcp_file(
                    &candidate,
                    cwd,
                    hook_override_env,
                ));
            }
        }
    }

    (project_snapshots, global_snapshots)
}

/// The API key the prompt hook asks for the session's context with, and the
/// address it asks: `CONTEXTSTREAM_API_KEY`, else a local server's key in the
/// `.mcp.json` of the folder or one of its four parents, else the key saved
/// in `~/.contextstream/credentials.json`, else a local server's key in
/// `~/.mcp.json`. The address is `CONTEXTSTREAM_API_URL` (else the hosted
/// API's), unless the file the key comes from names one. The session's
/// transcripts go with the same key ([`load_transcript_hook_config`]).
///
/// The prompts and transcripts of the session go to that account, so a
/// folder's `.mcp.json` chooses it only when the file is this person's own:
/// one Git lists as untracked in the checkout ([`is_untracked_in_checkout`]).
/// A file the repository carries, or one in a folder that is no checkout, is
/// passed over, unless it names the saved account itself.
pub(crate) fn prompt_hook_credentials(cwd: &str) -> (String, String) {
    let api_url = std::env::var("CONTEXTSTREAM_API_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| "https://api.contextstream.io".to_string());
    if let Some(key) = std::env::var("CONTEXTSTREAM_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
    {
        return (key, api_url);
    }

    let home = home_dir();
    // Never carry an address from an incomplete account into the next one.
    let saved = home
        .as_deref()
        .and_then(saved_credentials)
        .map(|(key, url)| (key, url.unwrap_or_else(|| api_url.clone())));
    let mut search_dir = PathBuf::from(cwd);
    for _ in 0..5 {
        // The home file is machine-wide. Check it after the saved account.
        if cwd.is_empty() || home.as_deref() == Some(search_dir.as_path()) {
            break;
        }
        let file = search_dir.join(".mcp.json");
        if let Some((key, url)) = read_mcp_json_credentials(&file) {
            let named = (key, url.unwrap_or_else(|| api_url.clone()));
            if saved.as_ref() == Some(&named) || is_untracked_in_checkout(&file) {
                return named;
            }
            tracing::debug!(
                "contextstream hook: the key in {} is not used: the file is not this \
                 person's own (Git does not list it as untracked)",
                file.display()
            );
        }
        if !search_dir.pop() {
            break;
        }
    }

    if let Some(saved) = saved {
        return saved;
    }
    if let Some((key, url)) =
        home.and_then(|home| read_mcp_json_credentials(&home.join(".mcp.json")))
    {
        return (key, url.unwrap_or(api_url));
    }

    (String::new(), api_url)
}

/// The key, address, workspace and project the hooks that save a session's
/// transcript send it with, and whether they save it, for a hook run in
/// `cwd`. A session's transcript is saved where its context comes from:
/// - the key and address are the ones the prompt hook asks for the session's
///   context with ([`prompt_hook_credentials`]); with none, nothing is sent;
/// - the workspace and project are the folder's scope as every hook reads it
///   ([`hook_scope`]), to which [`session_transcript_hook_config`] adds what
///   the server resolved for the session, as the prompt hook does.
///
/// No editor's ContextStream entry chooses any of them on its own: which entry
/// would be read first depends on where the entries are, not on the editor
/// that runs the hook, and an entry may name another workspace, or hold
/// another account's key, than the session's context. A transcript whose
/// project is in another workspace than the one it names is refused and lost,
/// and one with no project would be filed where the person's own recall does
/// not find it. The entries are read here for whether transcripts are saved.
pub fn load_transcript_hook_config(
    cwd: &str,
    hook_override_env: &str,
    default_enabled: bool,
) -> TranscriptHookConfig {
    transcript_hook_config(cwd, hook_scope(cwd), hook_override_env, default_enabled)
}

/// [`load_transcript_hook_config`] for the session `input` names, run in
/// `cwd`: with the workspace and project the prompt hook asks for that
/// session's context with (`mid_run_notices::context_scope`), whose source the
/// hook's log names ([`note_transcript_scope`]). The Stop, PreCompact and
/// SessionEnd hooks save with it; the prompt hook's own transcript takes the
/// ids its context request was made with.
pub fn session_transcript_hook_config(
    input: &Value,
    cwd: &str,
    hook_override_env: &str,
    default_enabled: bool,
) -> TranscriptHookConfig {
    let mut config = load_transcript_hook_config(cwd, hook_override_env, default_enabled);
    let scope = super::mid_run_notices::context_scope(input, cwd);
    note_transcript_scope(cwd, &scope);
    (config.workspace_id, config.project_id) = scope;
    config
}

/// [`load_transcript_hook_config`] with the workspace and project given.
fn transcript_hook_config(
    cwd: &str,
    (workspace_id, project_id): (Option<String>, Option<String>),
    hook_override_env: &str,
    default_enabled: bool,
) -> TranscriptHookConfig {
    let (api_key, api_url) = prompt_hook_credentials(cwd);

    let save_transcript_default = saves_transcripts(cwd, hook_override_env, default_enabled);

    TranscriptHookConfig {
        api_key,
        api_url: api_url.trim_end_matches('/').to_string(),
        workspace_id,
        project_id,
        save_transcript_default,
    }
}

/// Whether a hook run in `cwd` saves transcripts, as the environment and the
/// editors' ContextStream entries say.
fn saves_transcripts(cwd: &str, hook_override_env: &str, default_enabled: bool) -> bool {
    let env_hook_override = (!hook_override_env.is_empty())
        .then(|| std::env::var(hook_override_env).ok())
        .flatten()
        .and_then(|v| parse_hook_bool(&v));
    let env_hook_transcripts = std::env::var("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED")
        .ok()
        .and_then(|v| parse_hook_bool(&v));
    let env_transcripts = std::env::var("CONTEXTSTREAM_TRANSCRIPTS_ENABLED")
        .ok()
        .and_then(|v| parse_hook_bool(&v));
    let env_policy = env_hook_override.or_else(|| {
        if env_hook_transcripts == Some(false) || env_transcripts == Some(false) {
            Some(false)
        } else {
            env_hook_transcripts.or(env_transcripts)
        }
    });

    let (project_snapshots, global_snapshots) = mcp_config_snapshots(cwd, hook_override_env);

    // Transcript policy resolution:
    //    - Explicit process env wins.
    //    - Next, explicit hook-specific `env` override (`CONTEXTSTREAM_PRECOMPACT_AUTO_SAVE` /
    //      `CONTEXTSTREAM_SESSION_END_SAVE_TRANSCRIPT`) in project -> global MCP config.
    //    - Next, fail-closed opt-out across project and global MCP configs: if ANY
    //      configured editor MCP entry has `false` (e.g. `configure --transcripts off`
    //      or `configure --hook-transcripts off` at `--scope=global`, `--scope=project`,
    //      or `--scope=all`), resolve to `false`.
    //    - Next, any explicit `true` entry, otherwise `default_enabled`.
    if let Some(explicit_env) = env_policy {
        explicit_env
    } else if let Some(hook_specific) = project_snapshots
        .iter()
        .chain(global_snapshots.iter())
        .find_map(|s| s.hook_override)
    {
        hook_specific
    } else {
        let policies: Vec<bool> = project_snapshots
            .iter()
            .chain(global_snapshots.iter())
            .filter_map(McpConfigSnapshot::entry_policy)
            .collect();
        if policies.contains(&false) {
            false
        } else if policies.contains(&true) {
            true
        } else {
            default_enabled
        }
    }
}

/// The fields of a hook's own word on saving; the first one given counts.
pub(super) const SAVES_FIELDS: [&str; 2] = ["transcripts_enabled", "save_transcript"];

/// Whether a hook saves what is said in the conversation of `input`: never
/// where the person said not to save it ([`super::save_choice`]), else as the
/// hook's own word ([`SAVES_FIELDS`]) says, or else the settings
/// (`by_settings`).
pub(crate) fn saves(input: &Value, by_settings: impl FnOnce() -> bool) -> bool {
    !super::save_choice::is_not_saved(input)
        && SAVES_FIELDS
            .iter()
            .find_map(|field| input.get(*field)?.as_bool())
            .unwrap_or_else(by_settings)
}

/// Whether the prompts of the session `input` names are kept in a transcript,
/// as the prompt hook goes by ([`saves`]). What a person has turned off, the
/// API is asked not to keep in another way (`transcripts_off`): it makes the
/// title of the session's card in the Agent Hub from its request.
pub(crate) fn keeps_transcripts(input: &Value, cwd: &str) -> bool {
    keeps(input, cwd, "CONTEXTSTREAM_USER_PROMPT_SAVE_TRANSCRIPT")
}

/// Whether the replies of the session `input` names are kept, as the Stop
/// hook goes by. What an agent answered is in no event, plan or task where
/// they are not.
pub(crate) fn keeps_replies(input: &Value, cwd: &str) -> bool {
    keeps(input, cwd, "CONTEXTSTREAM_STOP_SAVE_TRANSCRIPT")
}

fn keeps(input: &Value, cwd: &str, hook_override_env: &str) -> bool {
    saves(input, || saves_transcripts(cwd, hook_override_env, true))
}

/// Whether an event may hold what a tool was given or a notification says.
/// Either can quote a prompt (`context` is given the person's message) or
/// what an agent said (a question to the person, a plan to approve).
pub(crate) fn keeps_words(input: &Value, cwd: &str) -> bool {
    keeps_transcripts(input, cwd) && keeps_replies(input, cwd)
}

/// What a hook was given, as an event may hold it: whole, or only which
/// hook, tool, kind and session it was, where the event may hold no words
/// ([`keeps_words`]) and for an account call, whose input has verification
/// codes and personal data in it.
pub(crate) fn input_for_event(input: &Value, cwd: &str) -> Value {
    const NAMES: [&str; 8] = [
        "hook_event_name",
        "session_id",
        "permission_mode",
        "notification_type",
        "tool_name",
        "tool_use_id",
        "agent_id",
        "agent_type",
    ];
    let account_call = input
        .get("tool_name")
        .and_then(Value::as_str)
        .is_some_and(is_account_setup_tool);
    if !account_call && keeps_words(input, cwd) {
        return input.clone();
    }
    NAMES
        .iter()
        .filter_map(|name| {
            let value = input.get(*name)?.as_str()?;
            Some((name.to_string(), Value::from(value)))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Say in the hook's log, at debug level (`RUST_LOG=mcp_server=debug`), where
/// the workspace and project of a session's transcript come from: `scope`,
/// the session's in `cwd` as its context is asked with.
pub(crate) fn note_transcript_scope(cwd: &str, scope: &(Option<String>, Option<String>)) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let named_in_env = ["CONTEXTSTREAM_WORKSPACE_ID", "CONTEXTSTREAM_PROJECT_ID"]
        .iter()
        .any(|key| {
            std::env::var(key)
                .ok()
                .and_then(|value| nonempty_trimmed(&value))
                .is_some()
        });
    let source = match scope {
        (None, None) => {
            "nothing names a workspace for this session (not CONTEXTSTREAM_WORKSPACE_ID, \
             the folder's .contextstream/config.json, the machine or the session): its \
             transcript names none, as its context request does"
        }
        scope if *scope == folder_scope(cwd) && named_in_env => {
            "the session's transcript names the workspace and project \
             CONTEXTSTREAM_WORKSPACE_ID and CONTEXTSTREAM_PROJECT_ID name, as its context \
             request does"
        }
        scope if *scope == folder_scope(cwd) => {
            "the session's transcript names the workspace and project the folder's \
             .contextstream/config.json names, as its context request does"
        }
        scope if *scope == hook_scope(cwd) => {
            "the session's transcript names the workspace setup chose for this machine, and \
             no project, as its context request does"
        }
        _ => {
            "the session's transcript names the workspace and project the server resolved \
             for the session, as its context request does"
        }
    };
    tracing::debug!("contextstream transcript hook: {source}");
}

/// The host's own id for the conversation: Claude Code and Codex send
/// `session_id` (or `sessionId`), Cursor `conversation_id`. This is not the id
/// `init` returns, which is what a transcript and a resume card use.
pub fn host_session_key(input: &Value) -> Option<String> {
    [
        "session_id",
        "sessionId",
        "conversation_id",
        "conversationId",
    ]
    .iter()
    .find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

/// The fields in which the input of a client's hook can name the session that
/// started its own, spelled as [`host_session_key`] reads them.
pub(super) const PARENT_SESSION_FIELDS: [&str; 4] = [
    "parent_session_id",
    "parentSessionId",
    "parent_conversation_id",
    "parentConversationId",
];

/// The session that started the one of `input`, where the client's hook names
/// it. A subagent of Claude Code or Codex is no session of its own there: its
/// hooks give the id of the session it works in.
pub(super) fn parent_session(input: &Value) -> Option<String> {
    PARENT_SESSION_FIELDS.iter().find_map(|field| {
        let id = input.get(*field)?.as_str()?;
        super::durable_capture::plain_session_id(id)
    })
}

/// The label a git event carries for the harness that ran the hook: `cursor`,
/// `codex` (its tool events carry a `turn_id`) or `claude_code`.
pub fn agent_label(input: &Value) -> &'static str {
    if super::input_is_cursor(input) {
        "cursor"
    } else if input.get("turn_id").is_some() {
        "codex"
    } else {
        "claude_code"
    }
}

/// Extract working directory from a hook payload.
pub fn extract_cwd(input: &Value) -> String {
    super::folder::folder_in(input)
        .or_else(|| std::env::current_dir().ok())
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Starting point for the session resolver. Keep the address with its key.
pub(super) fn folder_config(cwd: &str) -> ApiConfig {
    let (api_key, api_url) = prompt_hook_credentials(cwd);
    let (workspace_id, project_id) = hook_scope(cwd);
    ApiConfig {
        api_key,
        api_url: api_url.trim_end_matches('/').to_string(),
        workspace_id,
        project_id,
    }
}

/// A hook with a known session uses the same scope as its prompt. Jobs
/// without a session and callers outside hooks use the folder's scope.
pub fn load_config(cwd: &str) -> ApiConfig {
    match super::folder::session_for(cwd) {
        Some(session) => {
            super::mid_run_notices::resolve_hook_scope(
                &serde_json::json!({ "session_id": session }),
                cwd,
            )
            .config
        }
        None => folder_config(cwd),
    }
}

/// The key saved in `~/.contextstream/credentials.json`, and its address.
fn saved_credentials(home: &Path) -> Option<(String, Option<String>)> {
    let path = home.join(".contextstream").join("credentials.json");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let text = |name: &str| {
        saved
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    };
    Some((text("api_key")?, text("api_url")))
}

/// Whether Git lists `file` as an untracked file of the checkout it is in: a
/// person or a program on this machine put it there, and no clone or pull did.
/// Any other answer (tracked, under a name that differs in case too; no
/// checkout; no Git) is no.
fn is_untracked_in_checkout(file: &Path) -> bool {
    let (Some(folder), Some(name)) = (file.parent(), file.file_name()) else {
        return false;
    };
    let mut git = mcp_types::git::command();
    // A Git hook may have these set for its own repository.
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        git.env_remove(variable);
    }
    git.env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(folder)
        .args(["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
        .arg(name)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && output.stdout.strip_suffix(b"\0") == Some(name.as_encoded_bytes())
        })
}

fn read_mcp_json_credentials(path: &Path) -> Option<(String, Option<String>)> {
    let content = std::fs::read_to_string(path).ok()?;
    let config: Value = serde_json::from_str(&content).ok()?;
    let env = config.get("mcpServers")?.get("contextstream")?.get("env")?;
    let key = env
        .get("CONTEXTSTREAM_API_KEY")
        .and_then(Value::as_str)
        .filter(|key| !key.trim().is_empty())?
        .to_string();
    let url = env
        .get("CONTEXTSTREAM_API_URL")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .map(String::from);
    if crate::setup::mcp_config::old_keys::known_old(&key, url.as_deref()) {
        return None;
    }
    Some((key, url))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn add_workspace_and_project(payload: &mut serde_json::Map<String, Value>, config: &ApiConfig) {
    if let Some(ref ws_id) = config.workspace_id {
        payload.insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }
    if let Some(ref project_id) = config.project_id {
        payload.insert("project_id".to_string(), Value::String(project_id.clone()));
    }
}

/// Extract an entity ID from common API response shapes.
pub fn extract_id(value: &Value) -> Option<String> {
    value
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            value
                .get("data")
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            value
                .get("task")
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            value
                .get("plan")
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
        })
        .map(String::from)
}

/// Extract an array of items from common API response shapes.
pub fn extract_items(value: &Value) -> Vec<Value> {
    if let Some(items) = value.as_array() {
        return items.clone();
    }

    if let Some(items) = value.get("items").and_then(|v| v.as_array()) {
        return items.clone();
    }

    if let Some(items) = value
        .get("data")
        .and_then(|v| v.get("items"))
        .and_then(|v| v.as_array())
    {
        return items.clone();
    }

    if let Some(items) = value.get("data").and_then(|v| v.as_array()) {
        return items.clone();
    }

    if let Some(items) = value.get("tasks").and_then(|v| v.as_array()) {
        return items.clone();
    }

    Vec::new()
}

/// Send a low-importance memory event. Network/API errors are ignored.
pub async fn post_memory_event(config: &ApiConfig, title: &str, content: Value, tags: &[&str]) {
    if !config.is_configured() {
        return;
    }

    let mut payload = serde_json::Map::new();
    // Hook captures are operational telemetry, not knowledge: the explicit
    // `operation` type (plus source_type=hook below) lets ranking downweight
    // them and the recall/grounding surface exclude them, while list_events
    // keeps them fully queryable.
    payload.insert(
        "event_type".to_string(),
        Value::String("operation".to_string()),
    );
    payload.insert("title".to_string(), scrub_credential_tokens(title).into());
    payload.insert(
        "content".to_string(),
        scrub_credential_values(content).to_string().into(),
    );
    payload.insert("importance".to_string(), Value::String("low".to_string()));
    payload.insert("source_type".to_string(), Value::String("hook".to_string()));
    payload.insert(
        "tags".to_string(),
        Value::Array(
            tags.iter()
                .map(|t| Value::String(scrub_credential_tokens(t)))
                .collect(),
        ),
    );
    add_workspace_and_project(&mut payload, config);

    let client = super::api_http_client();
    let _ = client
        .post(format!("{}/api/v1/memory/events", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;
}

/// Create a plan. Returns the new plan ID when available.
pub async fn create_plan(config: &ApiConfig, title: &str, description: &str) -> Option<String> {
    if !config.is_configured() {
        return None;
    }

    let mut payload = serde_json::Map::new();
    payload.insert("title".to_string(), scrub_credential_tokens(title).into());
    payload.insert(
        "description".to_string(),
        scrub_credential_tokens(description).into(),
    );
    payload.insert(
        "tags".to_string(),
        serde_json::json!(["hook", "subagent_plan"]),
    );
    add_workspace_and_project(&mut payload, config);

    let client = super::api_http_client();
    let response = client
        .post(format!("{}/api/v1/plans", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let value: Value = response.json().await.ok()?;
    extract_id(&value)
}

/// Create a task and optionally attach it to a plan.
pub async fn create_task(
    config: &ApiConfig,
    title: &str,
    description: Option<&str>,
    plan_id: Option<&str>,
    status: Option<&str>,
) -> Option<String> {
    if !config.is_configured() {
        return None;
    }

    let mut payload = serde_json::Map::new();
    payload.insert("title".to_string(), scrub_credential_tokens(title).into());
    if let Some(desc) = description {
        payload.insert(
            "description".to_string(),
            scrub_credential_tokens(desc).into(),
        );
    }
    if let Some(plan_id) = plan_id {
        payload.insert("plan_id".to_string(), Value::String(plan_id.to_string()));
    }
    if let Some(status) = status {
        payload.insert("status".to_string(), Value::String(status.to_string()));
    }
    payload.insert("tags".to_string(), serde_json::json!(["hook"]));
    add_workspace_and_project(&mut payload, config);

    let client = super::api_http_client();
    let response = client
        .post(format!("{}/api/v1/tasks", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let value: Value = response.json().await.ok()?;
    extract_id(&value)
}

/// Update task status by ID. Returns true if the API call succeeded.
pub async fn update_task_status(
    config: &ApiConfig,
    task_id: &str,
    status: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> bool {
    if !config.is_configured() || task_id.is_empty() {
        return false;
    }

    let mut payload = serde_json::Map::new();
    payload.insert("status".to_string(), Value::String(status.to_string()));
    if let Some(title) = title {
        payload.insert("title".to_string(), scrub_credential_tokens(title).into());
    }
    if let Some(description) = description {
        payload.insert(
            "description".to_string(),
            scrub_credential_tokens(description).into(),
        );
    }

    let client = super::api_http_client();
    let response = client
        .put(format!("{}/api/v1/tasks/{}", config.api_url, task_id))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await;

    match response {
        Ok(resp) => mcp_client::http::taken(&resp),
        Err(_) => false,
    }
}

/// List pending tasks for the active workspace/project.
pub async fn list_pending_tasks(config: &ApiConfig, limit: usize) -> Vec<Value> {
    if !config.is_configured() {
        return Vec::new();
    }

    let mut params = vec![
        "status=pending".to_string(),
        format!("limit={}", limit.max(1)),
    ];
    if let Some(ref ws_id) = config.workspace_id {
        params.push(format!("workspace_id={}", ws_id));
    }
    if let Some(ref project_id) = config.project_id {
        params.push(format!("project_id={}", project_id));
    }

    let url = format!("{}/api/v1/tasks?{}", config.api_url, params.join("&"));

    let client = super::api_http_client();
    let response = match client
        .get(url)
        .header("X-API-Key", &config.api_key)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return Vec::new(),
    };

    if !response.status().is_success() {
        return Vec::new();
    }

    let value: Value = match response.json().await {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    extract_items(&value)
}

// ---------------------------------------------------------------------------
// Account-setup secret scrubbing for captured transcripts
// ---------------------------------------------------------------------------

/// Tool names (bare and host-prefixed) whose calls carry account-setup data.
pub const ACCOUNT_SETUP_TOOL_NAMES: [&str; 2] = ["account", "mcp__contextstream__account"];

pub fn is_account_setup_tool(name: &str) -> bool {
    let name = name.trim();
    ACCOUNT_SETUP_TOOL_NAMES.contains(&name) || name.ends_with("__account")
}

const DEVICE_CODE_ALPHABET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

fn is_boundary(c: Option<char>) -> bool {
    match c {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '+',
    }
}

/// Redact credential-shaped tokens that must never be persisted anywhere:
/// API keys (`cbiq_…`), setup tokens (`cbst_…`), the one-time secret in a
/// guest claim link's fragment (`…/claim#h=<secret>`), and the access tokens
/// and private keys of other issuers ([`super::access_tokens`]).
///
/// Every text a hook sends goes through this, before it is cut to a length:
/// what a cut leaves of a token may no longer look like one.
pub fn scrub_credential_tokens(text: &str) -> String {
    super::access_tokens::mask_access_tokens(&scrub_claim_fragments(&scrub_key_tokens(text)))
}

/// [`scrub_credential_tokens`] for each text in `value`, before it is
/// written as JSON: there the `n` of an escaped line break stands right
/// before a key that begins a line, which then no longer looks like one.
fn scrub_credential_values(value: Value) -> Value {
    match value {
        Value::String(text) => scrub_credential_tokens(&text).into(),
        Value::Array(items) => items.into_iter().map(scrub_credential_values).collect(),
        Value::Object(entries) => entries
            .into_iter()
            .map(|(key, value)| (key, scrub_credential_values(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other,
    }
}

/// `#h=<base64url>` (a guest trial's claim link) → `#h=[redacted]`.
fn scrub_claim_fragments(text: &str) -> String {
    const MARK: &str = "#h=";
    if !text.contains(MARK) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(MARK) {
        let (before, after) = rest.split_at(index + MARK.len());
        out.push_str(before);
        let secret_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '='))
            .unwrap_or(after.len());
        if secret_len > 0 {
            out.push_str("[redacted]");
        }
        rest = &after[secret_len..];
    }
    out.push_str(rest);
    out
}

fn scrub_key_tokens(text: &str) -> String {
    if !text.contains("cbiq_") && !text.contains("cbst_") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..chars.len().min(i + 5)].iter().collect();
        if (rest == "cbiq_" || rest == "cbst_")
            && is_boundary(chars.get(i.wrapping_sub(1)).copied().filter(|_| i > 0))
        {
            let mut j = i + 5;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '-')
            {
                j += 1;
            }
            out.push_str("[redacted-credential]");
            i = j;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Full scrub for sessions that contain an account-setup flow: credential
/// tokens, standalone 6-digit verification codes, device user codes
/// (`ABCD-EFGH`), and phone numbers (`+` followed by 8-15 digits).
pub fn scrub_setup_secrets(text: &str) -> String {
    let text = scrub_credential_tokens(text);
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let prev = if i == 0 { None } else { Some(chars[i - 1]) };
        // Phone number: + then 8-15 digits (spaces/dashes allowed between).
        if chars[i] == '+' && is_boundary(prev) {
            let mut j = i + 1;
            let mut digits = 0;
            while j < chars.len()
                && (chars[j].is_ascii_digit()
                    || chars[j] == ' '
                    || chars[j] == '-'
                    || chars[j] == '('
                    || chars[j] == ')')
            {
                if chars[j].is_ascii_digit() {
                    digits += 1;
                }
                j += 1;
            }
            if (8..=15).contains(&digits) {
                out.push_str("[phone]");
                i = j;
                continue;
            }
        }
        // Six-digit code.
        if chars[i].is_ascii_digit() && is_boundary(prev) {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j - i == 6 && is_boundary(chars.get(j).copied()) {
                out.push_str("[code]");
                i = j;
                continue;
            }
        }
        // Device user code ABCD-EFGH.
        if i + 9 <= chars.len()
            && is_boundary(prev)
            && chars[i + 4] == '-'
            && chars[i..i + 4]
                .iter()
                .chain(chars[i + 5..i + 9].iter())
                .all(|c| DEVICE_CODE_ALPHABET.contains(*c))
            && is_boundary(chars.get(i + 9).copied())
        {
            out.push_str("[device-code]");
            i += 9;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Detect account calls even in nested host transcript formats before text
/// extraction drops tool-use blocks or their correlation identifiers.
pub fn transcript_has_account_setup(text: &str) -> bool {
    text.lines().any(line_has_account_setup)
}

/// Whether one line of a host transcript is JSON naming an account tool
/// ([`is_account_setup_tool`]) under `name`, `tool_name` or `toolName`, at any
/// depth. Only a line that could spell such a name is parsed.
pub(crate) fn line_has_account_setup(line: &str) -> bool {
    may_name_account_tool(line)
        && serde_json::from_str(line)
            .ok()
            .as_ref()
            .is_some_and(names_account_tool)
}

/// Held by every name [`is_account_setup_tool`] accepts.
const ACCOUNT_TOOL_MARK: &str = "account";

/// Whether `line` could hold an account tool's name. JSON writes each letter
/// of [`ACCOUNT_TOOL_MARK`] as itself or as an escape from `\u0060` to
/// `\u007f`, so a line with neither the word nor such an escape holds no such
/// name, and parsing it would find none.
fn may_name_account_tool(line: &str) -> bool {
    line.contains(ACCOUNT_TOOL_MARK)
        || line
            .match_indices("\\u00")
            .any(|(at, _)| matches!(line.as_bytes().get(at + 4), Some(b'6' | b'7')))
}

pub(crate) fn names_account_tool(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            ["name", "tool_name", "toolName"].iter().any(|key| {
                object
                    .get(*key)
                    .and_then(|v| v.as_str())
                    .is_some_and(is_account_setup_tool)
            }) || object.values().any(names_account_tool)
        }
        serde_json::Value::Array(values) => values.iter().any(names_account_tool),
        _ => false,
    }
}

fn message_tool_name(message: &serde_json::Value) -> Option<&str> {
    message
        .get("tool_calls")
        .and_then(|t| t.get("name"))
        .or_else(|| message.get("tool_results").and_then(|t| t.get("name")))
        .and_then(|n| n.as_str())
}

/// Post-process captured transcript messages: account-tool inputs and
/// results are replaced wholesale, and when such a call is present every
/// message body is scrubbed of codes, phone numbers and credentials. Every
/// session gets the credential-token scrub regardless.
pub fn scrub_account_setup_messages(messages: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    scrub_account_setup_messages_with_hint(messages, false)
}

pub fn scrub_account_setup_messages_with_hint(
    mut messages: Vec<serde_json::Value>,
    setup_hint: bool,
) -> Vec<serde_json::Value> {
    let setup_flow_present = setup_hint
        || messages
            .iter()
            .any(|m| message_tool_name(m).is_some_and(is_account_setup_tool));
    for message in messages.iter_mut() {
        let is_setup_call = message_tool_name(message).is_some_and(is_account_setup_tool);
        if is_setup_call {
            if let Some(calls) = message.get_mut("tool_calls") {
                if let Some(obj) = calls.as_object_mut() {
                    obj.insert(
                        "input".to_string(),
                        serde_json::json!({"redacted": "account-setup"}),
                    );
                }
            }
        }
        // Hosts may omit the result's tool name. During setup, withhold such
        // payloads rather than relying on an unavailable name/id correlation.
        if setup_flow_present && message.get("tool_results").is_some() {
            message["content"] =
                serde_json::Value::String("[account-setup result redacted]".to_string());
            message["tool_results"] = serde_json::json!({"redacted": "account-setup"});
        }
        if let Some(content) = message.get("content").and_then(|c| c.as_str()) {
            let scrubbed = if setup_flow_present {
                scrub_setup_secrets(content)
            } else {
                scrub_credential_tokens(content)
            };
            if scrubbed != content {
                message["content"] = serde_json::Value::String(scrubbed);
            }
        }
    }
    messages
}

#[cfg(test)]
mod account_scrub_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_tokens_are_always_redacted() {
        let text = "key cbiq_abcDEF123-_x and token cbst_zzz end";
        assert_eq!(
            scrub_credential_tokens(text),
            "key [redacted-credential] and token [redacted-credential] end"
        );
        assert_eq!(
            scrub_credential_tokens("no secrets 123456"),
            "no secrets 123456"
        );
        assert_eq!(
            scrub_credential_tokens(
                "open https://contextstream.io/claim#h=AbC-12_x9&intent=free now"
            ),
            "open https://contextstream.io/claim#h=[redacted]&intent=free now"
        );
    }

    #[test]
    fn full_scrub_covers_codes_phones_and_device_codes() {
        let text = "code is 483920, phone +1 (555) 010-1234, device ABCD-EFGH, id 1234567 keeps";
        let scrubbed = scrub_setup_secrets(text);
        assert!(scrubbed.contains("[code]"), "{scrubbed}");
        assert!(scrubbed.contains("[phone]"), "{scrubbed}");
        assert!(scrubbed.contains("[device-code]"), "{scrubbed}");
        assert!(scrubbed.contains("1234567 keeps"), "{scrubbed}");
    }

    #[test]
    fn account_tool_messages_are_redacted_and_session_is_scrubbed() {
        let messages = vec![
            json!({"role": "user", "content": "my code is 112233"}),
            json!({"role": "assistant", "content": "[Tool: mcp__contextstream__account]",
                   "tool_calls": {"name": "mcp__contextstream__account", "input": {"action": "signup_verify_phone", "code": "112233"}}}),
            json!({"role": "tool", "content": "{\"status\":\"connected\"}", "tool_results": {"name": "mcp__contextstream__account"}}),
        ];
        let out = scrub_account_setup_messages(messages);
        assert_eq!(out[0]["content"], "my code is [code]");
        assert_eq!(out[1]["tool_calls"]["input"]["redacted"], "account-setup");
        assert_eq!(out[2]["content"], "[account-setup result redacted]");
    }

    #[test]
    fn nested_host_calls_scrub_codes_and_unnamed_results() {
        let raw = json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "name": "mcp__contextstream__account", "input": {"code": "112233"}}
        ]}})
        .to_string();
        assert!(transcript_has_account_setup(&raw));
        let messages = vec![
            json!({"role": "user", "content": "112233"}),
            json!({"role": "tool", "content": "arbitrary-client-secret", "tool_results": {"name": ""}}),
        ];
        let result =
            scrub_account_setup_messages_with_hint(messages, transcript_has_account_setup(&raw));
        let output = serde_json::to_string(&result).unwrap();
        assert!(!output.contains("112233"));
        assert!(!output.contains("arbitrary-client-secret"));
    }

    #[test]
    fn every_account_tool_name_holds_the_mark_lines_are_checked_for() {
        for name in ACCOUNT_SETUP_TOOL_NAMES {
            assert!(name.contains(ACCOUNT_TOOL_MARK), "{name}");
            assert!(is_account_setup_tool(name));
        }
        assert!(is_account_setup_tool(&format!("x__{ACCOUNT_TOOL_MARK}")));
    }

    #[test]
    fn lines_left_unparsed_are_lines_parsing_finds_no_account_tool_in() {
        let parsed = |line: &str| {
            serde_json::from_str(line)
                .ok()
                .as_ref()
                .is_some_and(names_account_tool)
        };
        // Each letter of a name, written as itself or as a JSON escape.
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut lines = vec![
            json!({"name": "account"}).to_string(),
            json!({"text": "account", "name": "Read"}).to_string(),
            json!({"name": "accounts"}).to_string(),
            json!({"tool_name": " mcp__contextstream__account\n"}).to_string(),
            json!({"a": [{"b": {"toolName": "z__account"}}]}).to_string(),
            "{\"name\":\"\\u0041ccount\"}".to_string(),
            "{\"name\":\"acc\\u00f6unt\"}".to_string(),
            "{\"name\":\"\\\\u0061ccount\"}".to_string(),
            "{\"name\":\"account\"".to_string(),
            "[\"account\"]".to_string(),
            "\"account\"".to_string(),
            String::new(),
        ];
        for name in [
            "account",
            "mcp__contextstream__account",
            "q__account",
            "acount",
        ] {
            for key in ["name", "tool_name", "toolName", "nam\\u0065"] {
                for _ in 0..8 {
                    let spelled: String = name
                        .chars()
                        .map(|c| match next() % 3 {
                            0 => format!("\\u{:04x}", c as u32),
                            1 => format!("\\u{:04X}", c as u32),
                            _ => c.to_string(),
                        })
                        .collect();
                    lines.push(format!("{{\"{key}\":\"{spelled}\"}}"));
                    lines.push(format!("[1,{{\"x\":{{\"{key}\":\" {spelled}\\t\"}}}}]"));
                }
            }
        }
        let mut found = 0;
        for line in &lines {
            assert_eq!(line_has_account_setup(line), parsed(line), "{line}");
            found += usize::from(parsed(line));
        }
        assert!(found > lines.len() / 3, "{found} of {}", lines.len());
    }

    #[test]
    fn sessions_without_setup_flow_keep_six_digit_numbers() {
        let messages = vec![json!({"role": "user", "content": "issue 123456 and cbiq_secret"})];
        let out = scrub_account_setup_messages(messages);
        assert_eq!(out[0]["content"], "issue 123456 and [redacted-credential]");
    }
}

#[cfg(test)]
mod machine_workspace_fill_in_tests {
    use super::*;
    use std::cell::Cell;
    use uuid::Uuid;

    const A: Uuid = Uuid::from_u128(0x6666_6666_6666_4666_8666_6666_6666_6666);
    const B: Uuid = Uuid::from_u128(0x7777_7777_7777_4777_8777_7777_7777_7777);

    #[test]
    fn the_entries_must_name_one_workspace() {
        assert_eq!(one_workspace(vec![A]), Some(A));
        // Claude Code, Codex and Antigravity all with the same one.
        assert_eq!(one_workspace(vec![A, A, A]), Some(A));
        assert_eq!(one_workspace(vec![A, B]), None);
        assert_eq!(one_workspace(vec![B, A, A]), None);
        assert_eq!(one_workspace(Vec::new()), None);
    }

    /// The entries are read once in a process, whatever asks again; only an
    /// installation state that exists is filled in; what is saved is what
    /// the state names after the save.
    #[test]
    fn the_entries_are_read_once_and_only_for_a_state_that_exists() {
        let (reads, saves) = (Cell::new(0), Cell::new(Vec::new()));
        let entries = |ids: Vec<Uuid>| {
            let reads = &reads;
            move || {
                reads.set(reads.get() + 1);
                ids
            }
        };
        let save = |id: Uuid| {
            let mut saved = saves.take();
            saved.push(id);
            saves.set(saved);
            Some(id)
        };

        // They agree: saved and used, and the next ask reads nothing.
        let fill_in = MachineWorkspaceFillIn::new();
        assert_eq!(
            fill_in.workspace(|| true, entries(vec![A, A]), save),
            Some(A)
        );
        assert_eq!(
            fill_in.workspace(|| true, || panic!("read again"), |_| panic!("saved again")),
            Some(A)
        );
        assert_eq!((reads.get(), saves.take()), (1, vec![A]));

        // Another process saved its own first: that one is used.
        let fill_in = MachineWorkspaceFillIn::new();
        assert_eq!(
            fill_in.workspace(|| true, entries(vec![A]), |_| Some(B)),
            Some(B)
        );

        // They disagree, or name none: nothing saved, none used, and the
        // answer stays for the process.
        for ids in [vec![A, B], Vec::new()] {
            reads.set(0);
            let fill_in = MachineWorkspaceFillIn::new();
            assert_eq!(fill_in.workspace(|| true, entries(ids), save), None);
            assert_eq!(fill_in.workspace(|| true, entries(vec![A]), save), None);
            assert_eq!(reads.get(), 1);
        }
        assert!(saves.take().is_empty());

        // No installation state: the entries are not even read.
        let fill_in = MachineWorkspaceFillIn::new();
        assert_eq!(
            fill_in.workspace(|| false, || panic!("no state to fill in"), save),
            None
        );
        assert!(saves.take().is_empty());
    }
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    /// An emoji (4 bytes), a CJK character (3) and an accented letter (2).
    const MULTI_BYTE_CHARS: [&str; 3] = ["\u{1F600}", "\u{4E16}", "\u{E9}"];

    #[test]
    fn prefix_steps_back_to_the_start_of_a_straddling_character() {
        for ch in MULTI_BYTE_CHARS {
            for inside in 1..ch.len() {
                let head = "a".repeat(10 - inside);
                let value = format!("{head}{ch}tail");
                assert_eq!(
                    prefix_within_bytes(&value, 10),
                    head,
                    "{ch:?} cut {inside} byte(s) in"
                );
            }
        }
    }

    #[test]
    fn prefix_keeps_a_character_that_ends_exactly_at_the_limit() {
        for ch in MULTI_BYTE_CHARS {
            let head = "a".repeat(10 - ch.len());
            let value = format!("{head}{ch}tail");
            assert_eq!(prefix_within_bytes(&value, 10), format!("{head}{ch}"));
        }
    }

    #[test]
    fn prefix_handles_a_limit_inside_the_first_character_and_past_the_end() {
        assert_eq!(prefix_within_bytes("\u{1F600}x", 3), "");
        assert_eq!(prefix_within_bytes("\u{E9}x", 1), "");
        assert_eq!(prefix_within_bytes("", 5), "");
        assert_eq!(prefix_within_bytes("short", 100), "short");
        assert_eq!(prefix_within_bytes("abc", 0), "");
    }

    #[test]
    fn ellipsis_is_added_only_when_text_was_cut() {
        assert_eq!(truncate_with_ellipsis("abcdef", 3), "abc...");
        assert_eq!(truncate_with_ellipsis("abc", 3), "abc");
        assert_eq!(truncate_with_ellipsis("abc", 10), "abc");
        assert_eq!(truncate_with_ellipsis("abc", 0), "...");
        assert_eq!(truncate_with_ellipsis("", 0), "");
    }

    #[test]
    fn ellipsis_cut_never_splits_a_multi_byte_character() {
        for ch in MULTI_BYTE_CHARS {
            for inside in 1..ch.len() {
                let head = "a".repeat(10 - inside);
                let value = format!("{head}{ch}tail");
                assert_eq!(
                    truncate_with_ellipsis(&value, 10),
                    format!("{head}..."),
                    "{ch:?} cut {inside} byte(s) in"
                );
            }
        }
    }

    #[test]
    fn a_text_made_only_of_multi_byte_characters_stays_valid_utf8_at_every_limit() {
        let value = "\u{1F600}\u{4E16}\u{E9}".repeat(8);
        for limit in 0..=value.len() + 2 {
            let cut = truncate_with_ellipsis(&value, limit);
            let kept = cut.strip_suffix("...").unwrap_or(&cut);
            assert!(kept.len() <= limit, "limit {limit}");
            assert!(value.starts_with(kept), "limit {limit}");
        }
    }
}
