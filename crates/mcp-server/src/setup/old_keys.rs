//! Old ContextStream keys in editor configs: a new saved key replaces the
//! old one everywhere by itself, and a key known to be old in a folder's
//! project config never blocks ContextStream.
//!
//! - **Claude Code's user entry keeps its key, and its helper sends the saved
//!   one.** Claude Code runs the entry's `headersHelper` on every connect and
//!   every reconnect, and a header the helper prints replaces the entry's own
//!   header of the same name, spelled the same (one spelled otherwise is sent
//!   beside it, both values joined into one the gateway refuses). When the
//!   entry holds the saved key as `X-ContextStream-API-Key`, the line setup
//!   writes ends with [`SEND_SAVED_KEY`], and `hook mcp-headers` prints the
//!   saved key under that name ([`add_saved_key`]): a connect sends a new
//!   saved key even before the entry is rewritten. A helper that fails,
//!   prints nothing, runs past its deadline or is an older copy leaves the
//!   entry's own key to be sent ([`with_helper_sending_saved_key`]).
//! - **A new saved key** ([`saved_key_replaced`]): every config that holds
//!   exactly the old key takes the new one: each editor's user-level file,
//!   Claude Code's per-folder entries, and the project configs of the folders
//!   this machine linked or indexed and of the current one. A file Git tracks
//!   is never written. The old key's digest is kept: a key this machine saved
//!   before is old wherever it is found later.
//! - **A folder's project configs** ([`at_session_start`], [`doctor_checks`],
//!   [`repair`]): every config the editors read in the folder and the folders
//!   above it. A literal key there that is neither the saved key nor
//!   `CONTEXTSTREAM_API_KEY` is old only when this machine saved it before or
//!   the API refused it ([`judge`]): one `GET /auth/me` with that key, on the
//!   API its entry names (only this machine's own), within
//!   [`LOOKUP_TIMEOUT`], the verdict kept by the key's digest (a refusal for
//!   good, an acceptance for a day). No answer changes nothing, and a later
//!   session start asks again. A key the API accepts is left alone, and when
//!   it is another account's the person is told once per folder. An old key
//!   in a config Git does not track takes the saved key. Tracked: the file is
//!   left byte for byte; Claude Code gets a local-scope entry for the folder
//!   (`~/.claude.json`, `projects[<folder>].mcpServers.contextstream`), which
//!   it uses in place of the project's `.mcp.json` without asking, built from
//!   the person's own user entry and never from the repository's
//!   ([`override_entry`]); for another editor the person is told how to take
//!   the old key out of the file. Each of these is said once per file and key.
//! - **The hooks' own API calls** ([`known_old`]): a local server's key in an
//!   editor config's `env` that is known to be old is passed over for the
//!   saved key, so the hooks work in a folder whose old key stays in a file.
//!
//! Keys are compared as they are and kept only as SHA-256 digests
//! (`~/.contextstream/old-keys.json`): no key, nor any part of one, is
//! printed, logged or stored. The only network requests are the `/auth/me`
//! lookups above, each key sent only to its own API.

use super::*;
use crate::setup::credentials;
use crate::setup::doctor::{CheckStatus, SurfaceCheck};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The word a `headersHelper` line ends with when the helper, not the entry,
/// supplies the key: `contextstream-mcp hook mcp-headers --send-saved-key`.
pub(crate) const SEND_SAVED_KEY: &str = "--send-saved-key";

/// How Claude Code names the server it connects to, to the helper.
const SERVER_URL_ENV: &str = "CLAUDE_CODE_MCP_SERVER_URL";

/// The words after a hook's name (`prepare_hook_environment` in `main`),
/// joined by U+001F.
const HOOK_ARGS_ENV: &str = "CONTEXTSTREAM_HOOK_ARGS";

/// The hosted gateway this machine names for its own connections.
const GATEWAY_ENV: &str = "CONTEXTSTREAM_MCP_HTTP_URL";

/// What this module remembers, by digest only.
const STATE_FILE: &str = "old-keys.json";

/// At most this many remembered pairs of each kind; the oldest go first.
const STATE_LIMIT: usize = 500;

/// How many folders, the session's own included, are looked at.
const FOLDER_DEPTH: usize = 24;

/// How often a write of a file another program rewrites (`~/.claude.json`,
/// the state file) is tried again after it found the file changed.
const RETRIES: usize = 4;

/// How long a session start waits for the API to say whether it still
/// accepts the keys it asks about, all of them at once.
const LOOKUP_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long the API's word that it accepts a key is kept, in seconds. A
/// refusal is kept for good: a revoked key does not come back.
const ACCEPTED_FOR: u64 = 24 * 60 * 60;

// ---------------------------------------------------------------------------
// The helper
// ---------------------------------------------------------------------------

/// `hook mcp-headers` run from a line that ends with [`SEND_SAVED_KEY`]: add
/// the saved key's header (`~/.contextstream/credentials.json`) to `body`
/// when Claude Code connects to the gateway the key belongs to
/// ([`gateway_takes_saved_key`]). The header is spelled as setup spells it,
/// so it replaces the entry's own key.
pub(crate) fn add_saved_key(body: &mut Value) {
    let asked = std::env::var(HOOK_ARGS_ENV).is_ok_and(|args| {
        args.split('\u{1f}')
            .any(|word| word.trim() == SEND_SAVED_KEY)
    });
    if !asked {
        return;
    }
    let Ok(url) = std::env::var(SERVER_URL_ENV) else {
        return;
    };
    if !gateway_takes_saved_key(&url) {
        return;
    }
    let Some(key) = saved_key() else {
        return;
    };
    if let Some(fields) = body.as_object_mut() {
        fields.insert(HEADER_API_KEY.to_string(), Value::String(key));
    }
}

/// Whether a connection to `url` may carry the saved key: the hosted gateway
/// when the key belongs to the default API, or the gateway this machine
/// names in `CONTEXTSTREAM_MCP_HTTP_URL`. Never any other server: a
/// project's `.mcp.json` can point any URL at this helper.
pub(crate) fn gateway_takes_saved_key(url: &str) -> bool {
    if is_default_contextstream_remote_url(url) {
        return account_switch::same_api_url(&credentials::configured_api_url(), DEFAULT_API_URL);
    }
    let base = url_base(url);
    !base.is_empty()
        && std::env::var(GATEWAY_ENV)
            .ok()
            .map(|named| url_base(&named))
            .is_some_and(|named| named == base)
}

fn url_base(url: &str) -> String {
    url.trim()
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string()
}

// ---------------------------------------------------------------------------
// Claude Code's user entry
// ---------------------------------------------------------------------------

/// `~/.claude.json` as a write leaves it: its user entry's helper line ends
/// with [`SEND_SAVED_KEY`] exactly when the helper may send the saved key in
/// place of the entry's own ([`helper_may_send_saved_key`]). The entry keeps
/// its key either way, so a helper that fails, prints nothing, runs past its
/// deadline or is an older copy that ignores the word still leaves a key to
/// be sent. `None` when nothing changes.
pub(super) fn with_helper_sending_saved_key(config: &Value) -> Option<Value> {
    let entry = server_map(config, &["mcpServers"])?.get("contextstream")?;
    let updated = user_entry_form(entry, saved_key().as_deref())?;
    let mut config = config.clone();
    *server_map_mut(&mut config, &["mcpServers"])?.get_mut("contextstream")? = updated;
    Some(config)
}

fn user_entry_form(entry: &Value, saved: Option<&str>) -> Option<Value> {
    let line = entry.get(HEADERS_HELPER_FIELD).and_then(Value::as_str)?;
    if !is_managed_headers_helper(line) {
        return None;
    }
    let sends = saved.is_some_and(|saved| helper_may_send_saved_key(entry, saved));
    if helper_line_sends(line) == sends {
        return None;
    }
    let mut entry = entry.clone();
    entry[HEADERS_HELPER_FIELD] = json!(helper_line_with(line, sends));
    Some(entry)
}

/// Whether the helper may print the saved key for `entry`: one that connects
/// over HTTP to a gateway the saved key belongs to
/// ([`gateway_takes_saved_key`]) and holds the saved key, and no other, as
/// `X-ContextStream-API-Key` spelled so. The helper's header then replaces
/// that one. Beside a key held otherwise (another account's, kept on
/// purpose; one held by reference; a bearer token; a header spelled
/// otherwise) it would be sent in its place or joined to it, so the line
/// does not ask for it.
fn helper_may_send_saved_key(entry: &Value, saved: &str) -> bool {
    let Some(headers) = entry.get("headers").and_then(Value::as_object) else {
        return false;
    };
    let spelled_so = headers
        .get(HEADER_API_KEY)
        .and_then(Value::as_str)
        .is_some_and(|key| key.trim() == saved);
    let spelled_otherwise = headers
        .keys()
        .any(|name| name != HEADER_API_KEY && name.eq_ignore_ascii_case(HEADER_API_KEY));
    entry.get("type").and_then(Value::as_str) == Some("http")
        && entry
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(gateway_takes_saved_key)
        && spelled_so
        && !spelled_otherwise
        && json_entry_held_keys(entry)
            .iter()
            .all(|key| key.value.trim() == saved)
}

fn helper_line_sends(line: &str) -> bool {
    line.split_whitespace().any(|word| word == SEND_SAVED_KEY)
}

/// `line` with [`SEND_SAVED_KEY`] at its end, or without it. The lines setup
/// writes hold nothing a shell would need quoted, so words stay words.
fn helper_line_with(line: &str, sends: bool) -> String {
    let mut words: Vec<&str> = line
        .split_whitespace()
        .filter(|word| *word != SEND_SAVED_KEY)
        .collect();
    if sends {
        words.push(SEND_SAVED_KEY);
    }
    words.join(" ")
}

// ---------------------------------------------------------------------------
// A new saved key
// ---------------------------------------------------------------------------

/// What [`saved_key_replaced`] did: paths only.
#[derive(Debug, Default)]
pub(crate) struct Replaced {
    /// Configs that hold the new key in place of the old one now.
    pub rewritten: Vec<PathBuf>,
    /// Configs that hold the old key and that Git tracks: left as they are.
    pub tracked: Vec<PathBuf>,
    /// Configs that could not be rewritten, with why.
    pub failed: Vec<(PathBuf, String)>,
}

impl Replaced {
    fn note(&mut self, path: &Path, outcome: Result<Outcome>) {
        let list = match outcome {
            Ok(Outcome::Rewritten) => &mut self.rewritten,
            Ok(Outcome::Tracked) => &mut self.tracked,
            Ok(Outcome::Unchanged) => return,
            Err(error) => {
                self.failed.push((path.to_path_buf(), error.to_string()));
                return;
            }
        };
        if !list.iter().any(|seen| seen == path) {
            list.push(path.to_path_buf());
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Unchanged,
    Rewritten,
    Tracked,
}

thread_local! {
    /// The configs [`saved_key_replaced`] rewrote on this thread and nobody
    /// has counted yet ([`take_rewritten`]).
    static REWRITTEN: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// The configs a new saved key was written into since this was last asked,
/// for the line that counts them (`refresh_existing_mcp_config_credentials`).
pub(crate) fn take_rewritten() -> Vec<PathBuf> {
    REWRITTEN.with(|paths| std::mem::take(&mut *paths.borrow_mut()))
}

/// The saved key changed from `old` to `new` (`credentials`): every config
/// that holds exactly `old` takes `new`, keeping everything else it holds.
/// An entry that holds `old` is the same credential being replaced, so no
/// account question is asked; an entry that holds any other key is left
/// alone. Covers each editor's user-level file, Claude Code's per-folder
/// entries in `~/.claude.json`, the home folder's `.mcp.json`, and the
/// project configs of the folders in this machine's project registries
/// (`mappings.json`, `indexed-projects.json`) and of the current one. A file
/// Git tracks is never written. The old key's digest is kept: found anywhere
/// later, it is old ([`judge`]). Prints nothing: an MCP server's standard
/// output is its protocol.
pub(crate) fn saved_key_replaced(old: &str, new: &str) -> Replaced {
    let (old, new) = (old.trim(), new.trim());
    let mut done = Replaced::default();
    if old.is_empty() || new.is_empty() || old == new || safe_edit::is_dry_run() {
        return done;
    }
    let (old_digest, new_digest) = (digest(old), digest(new));
    State::update(|state| {
        state.saved_before.retain(|seen| *seen != new_digest);
        remember(&mut state.saved_before, &old_digest);
    });
    let swap = Swap { old, new };
    for editor in Editor::all() {
        match editor.descriptor().dialect {
            ConfigDialect::CodexToml => {
                if let Some(path) = dirs::home_dir().map(|home| home.join(".codex/config.toml")) {
                    done.note(&path, swap.in_codex_file(&path));
                }
            }
            ConfigDialect::VsCodeSettings { key } => {
                if let Some(path) = get_vscode_settings_path() {
                    let form = Form::Json {
                        server_path: vec![key],
                        dialect: safe_edit::JsonDialect::Jsonc,
                    };
                    done.note(&path, swap.in_file(&path, &form, Some(editor)));
                }
            }
            ConfigDialect::JsonServers { .. } | ConfigDialect::Kilo | ConfigDialect::OpenCode => {
                let Some(path) = editor.mcp_config_path() else {
                    continue;
                };
                if is_claude_user_state_file(editor, &path) {
                    done.note(&path, swap.in_claude_user_file(&path));
                    continue;
                }
                let form = Form::Json {
                    server_path: match editor.descriptor().dialect {
                        ConfigDialect::Kilo | ConfigDialect::OpenCode => vec!["mcp"],
                        _ => server_map_path(editor),
                    },
                    dialect: match editor.descriptor().dialect {
                        ConfigDialect::Kilo => safe_edit::JsonDialect::Jsonc,
                        ConfigDialect::OpenCode => safe_edit::JsonDialect::Strict,
                        _ => mcp_json_dialect(editor, &path),
                    },
                };
                done.note(&path, swap.in_file(&path, &form, Some(editor)));
            }
            ConfigDialect::RulesOnly => {}
        }
    }
    let mut folders: Vec<(PathBuf, bool)> = known_project_roots()
        .into_iter()
        .map(|root| (root, false))
        .collect();
    folders.extend(dirs::home_dir().map(|home| (home, true)));
    for (folder, claude_only) in folders {
        for candidate in project_candidates(&folder, claude_only) {
            let outcome = swap.in_file(&candidate.path, &candidate.form, None);
            done.note(&candidate.path, outcome);
        }
    }
    // The flow that saved the key counts the rewritten files in its own line
    // (`take_rewritten`), and a session start or `doctor` in the folder names
    // a tracked one, so these are for a verbose run only. A failure is worth
    // a warning, by file name: no local path is logged at info or above.
    for path in &done.rewritten {
        tracing::debug!(
            file = %path.display(),
            "Replaced the old saved API key in an editor config"
        );
    }
    for path in &done.tracked {
        tracing::debug!(
            file = %path.display(),
            "Left an editor config that Git tracks with the old saved API key"
        );
    }
    for (path, error) in &done.failed {
        tracing::warn!(
            file = %path.file_name().unwrap_or_default().to_string_lossy(),
            %error,
            "Could not replace the old saved API key in an editor config"
        );
    }
    REWRITTEN.with(|paths| paths.borrow_mut().extend(done.rewritten.iter().cloned()));
    done
}

struct Swap<'a> {
    old: &'a str,
    new: &'a str,
}

impl Swap<'_> {
    /// Whether an entry holding `keys` holds the old key and nothing but it
    /// and the new one.
    fn takes(&self, keys: &[String]) -> bool {
        keys.iter().any(|key| key == self.old)
            && keys.iter().all(|key| key == self.old || key == self.new)
    }

    /// One user-level (`editor` given) or project config.
    fn in_file(&self, path: &Path, form: &Form, editor: Option<&Editor>) -> Result<Outcome> {
        if !path.is_file() {
            return Ok(Outcome::Unchanged);
        }
        let Form::Json {
            server_path,
            dialect,
        } = form
        else {
            return self.in_codex_file(path);
        };
        let loaded = safe_edit::read_for_edit(path, *dialect)?;
        let Some(entry) =
            server_map(&loaded.value, server_path).and_then(|servers| servers.get("contextstream"))
        else {
            return Ok(Outcome::Unchanged);
        };
        if !self.takes(&embedded_json_api_keys(entry)) {
            return Ok(Outcome::Unchanged);
        }
        if tracked_by_git(path) {
            return Ok(Outcome::Tracked);
        }
        let mut config = loaded.value.clone();
        let Some(entry) = server_map_mut(&mut config, server_path)
            .and_then(|servers| servers.get_mut("contextstream"))
        else {
            return Ok(Outcome::Unchanged);
        };
        if !refresh_json_entry_embedded_api_key(entry, self.new) {
            return Ok(Outcome::Unchanged);
        }
        let written = match editor {
            Some(editor) => commit_mcp_config(editor, path, &loaded, &config, &[])?,
            None => commit_project_config(path, &loaded, &config)?,
        };
        Ok(if written {
            Outcome::Rewritten
        } else {
            Outcome::Unchanged
        })
    }

    fn in_codex_file(&self, path: &Path) -> Result<Outcome> {
        if !path.is_file() {
            return Ok(Outcome::Unchanged);
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Could not read {}", path.display()))?;
        let mut document = parse_codex_toml(&raw, path)?;
        let Some(item) = contextstream_toml_item(&document) else {
            return Ok(Outcome::Unchanged);
        };
        if !self.takes(&embedded_codex_toml_api_keys(item)) {
            return Ok(Outcome::Unchanged);
        }
        if tracked_by_git(path) {
            return Ok(Outcome::Tracked);
        }
        if !refresh_codex_document_key(&mut document, self.new) {
            return Ok(Outcome::Unchanged);
        }
        let written =
            safe_edit::write_private_text(path, &document.to_string(), Some(&raw), false)?;
        Ok(if written {
            Outcome::Rewritten
        } else {
            Outcome::Unchanged
        })
    }

    /// `~/.claude.json`: the user entry and every folder's entry, in one
    /// write. Claude Code rewrites the file while it runs, so a write that
    /// finds it changed reads it again, a few times.
    fn in_claude_user_file(&self, path: &Path) -> Result<Outcome> {
        if !path.is_file() {
            return Ok(Outcome::Unchanged);
        }
        let mut attempt = 0;
        loop {
            let loaded = safe_edit::read_for_edit(path, safe_edit::JsonDialect::Strict)?;
            let mut config = loaded.value.clone();
            let mut changed = false;
            for entry in claude_entries_mut(&mut config) {
                if self.takes(&embedded_json_api_keys(entry)) {
                    changed |= refresh_json_entry_embedded_api_key(entry, self.new);
                }
            }
            if !changed {
                return Ok(Outcome::Unchanged);
            }
            if attempt == 0 && tracked_by_git(path) {
                return Ok(Outcome::Tracked);
            }
            match commit_mcp_config(&Editor::ClaudeCode, path, &loaded, &config, &[]) {
                Ok(true) => return Ok(Outcome::Rewritten),
                Ok(false) => return Ok(Outcome::Unchanged),
                Err(error) if attempt < RETRIES && changed_meanwhile(&error) => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Put `key` in place of every key the Codex document's ContextStream entry
/// embeds.
fn refresh_codex_document_key(document: &mut DocumentMut, key: &str) -> bool {
    document
        .get_mut("mcp_servers")
        .and_then(Item::as_table_like_mut)
        .and_then(|servers| servers.get_mut("contextstream"))
        .and_then(Item::as_table_like_mut)
        .is_some_and(|entry| refresh_codex_toml_entry_embedded_api_key(entry, key))
}

/// The ContextStream entries of `~/.claude.json`: the user entry, and each
/// folder's local-scope entry (`projects[<folder>].mcpServers`).
fn claude_entries_mut(config: &mut Value) -> Vec<&mut Value> {
    let mut entries = Vec::new();
    let Some(root) = config.as_object_mut() else {
        return entries;
    };
    for (name, value) in root.iter_mut() {
        match name.as_str() {
            "mcpServers" => entries.extend(value.get_mut("contextstream")),
            "projects" => {
                if let Some(projects) = value.as_object_mut() {
                    for project in projects.values_mut() {
                        entries.extend(
                            project
                                .get_mut("mcpServers")
                                .and_then(|servers| servers.get_mut("contextstream")),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    entries
}

/// Whether a write refused because the file changed after it was read.
fn changed_meanwhile(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("changed after ContextStream read it")
        || text.contains("changed while ContextStream was")
}

/// A project config that holds a key: owner-only, no recovery copy (it
/// would hold the key it replaced), and kept out of Git.
fn commit_project_config(
    path: &Path,
    loaded: &safe_edit::LoadedConfig,
    config: &Value,
) -> Result<bool> {
    let written = safe_edit::commit_private(path, loaded, config, &[])?;
    if written {
        keep_project_mcp_config_out_of_git(path, ProjectMcpConfigKind::HoldsKey);
    }
    Ok(written)
}

/// The folders whose project configs this machine wrote: those in its
/// project registries, and the current one (unless it is home or a root)
/// with the linked project it is in.
fn known_project_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut add = |path: &Path| {
        if let Ok(path) = path.canonicalize() {
            if path.is_dir()
                && !crate::setup::doctor::is_home_or_root_dir(&path)
                && !roots.contains(&path)
            {
                roots.push(path);
            }
        }
    };
    let dir = credentials::contextstream_config_dir();
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null)
    };
    for folder in
        crate::link::registry_folders(&read("mappings.json"), &read("indexed-projects.json"))
    {
        add(Path::new(&folder));
    }
    if let Ok(cwd) = std::env::current_dir() {
        add(&cwd);
        if let Some(linked) = crate::setup::doctor::resolve_linked_project_root(Some(cwd.as_path()))
        {
            add(&linked);
        }
    }
    roots
}

// ---------------------------------------------------------------------------
// A folder's project configs
// ---------------------------------------------------------------------------

/// How a config file holds its ContextStream entry.
#[derive(Clone, Debug)]
enum Form {
    Json {
        server_path: Vec<&'static str>,
        dialect: safe_edit::JsonDialect,
    },
    Codex,
}

/// A project config of a folder that an editor reads.
#[derive(Clone, Debug)]
struct Candidate {
    path: PathBuf,
    form: Form,
    /// The editor that reads it.
    which: Editor,
    /// The editor that reads it, by name.
    editor: &'static str,
    /// Claude Code's `.mcp.json`.
    claude: bool,
}

/// The project configs the editors read in `folder` (only Claude Code's
/// `.mcp.json` with `claude_only`: in the home folder the other editors'
/// project paths are their user-level files).
fn project_candidates(folder: &Path, claude_only: bool) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();
    for editor in Editor::all() {
        let claude = matches!(editor, Editor::ClaudeCode);
        if claude_only && !claude {
            continue;
        }
        let Some(path) = editor.project_mcp_config_path(folder) else {
            continue;
        };
        if found.iter().any(|candidate| candidate.path == path) {
            continue;
        }
        found.push(Candidate {
            form: Form::Json {
                server_path: project_server_map_path(editor).to_vec(),
                dialect: mcp_json_dialect(editor, &path),
            },
            path,
            which: *editor,
            editor: editor.display_name(),
            claude,
        });
    }
    if !claude_only {
        found.push(Candidate {
            path: folder.join(".codex").join("config.toml"),
            form: Form::Codex,
            which: Editor::Codex,
            editor: Editor::Codex.display_name(),
            claude: false,
        });
    }
    found
}

/// The folders whose project configs apply in `cwd`: it and the folders
/// above it, up to and not including the home folder or a root, and the
/// home folder's `.mcp.json` (Claude Code reads `.mcp.json` in every folder
/// above the session's). With whether only Claude Code's file is meant.
fn folder_chain(cwd: &Path) -> Vec<(PathBuf, bool)> {
    let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
    let mut chain = Vec::new();
    for dir in cwd.ancestors().take(FOLDER_DEPTH) {
        if home.as_deref() == Some(dir) {
            chain.push((dir.to_path_buf(), true));
            break;
        }
        if dir.parent().is_none() {
            break;
        }
        chain.push((dir.to_path_buf(), false));
    }
    chain
}

/// A ContextStream entry with a literal key in one of a folder's configs.
/// No `Debug`: it holds keys.
struct KeyedConfig {
    candidate: Candidate,
    /// The folder the config belongs to.
    folder: PathBuf,
    /// The keys it holds that are not current. In memory only: they are
    /// compared and asked about, never printed, logged or stored (their
    /// digests are).
    differing: Vec<String>,
    /// Whether it also holds a current key.
    current: bool,
    /// Whether Git tracks the file (asked only when it matters).
    tracked: bool,
    /// Whether the entry starts a local server, its key in its `env`.
    local: bool,
}

impl KeyedConfig {
    fn digests(&self) -> Vec<String> {
        self.differing.iter().map(|key| digest(key)).collect()
    }
}

/// The configs in `cwd` and above it whose ContextStream entry holds a
/// literal key for this machine's API. Git is asked about a file only when
/// it holds a key that is not current, or when `ask_git_for_current`
/// (`doctor`: a current key in a tracked file is a leak too).
fn keyed_configs(cwd: &Path, current: &[String], ask_git_for_current: bool) -> Vec<KeyedConfig> {
    let api_url = credentials::configured_api_url();
    let mut found = Vec::new();
    for (folder, claude_only) in folder_chain(cwd) {
        for candidate in project_candidates(&folder, claude_only) {
            if !candidate.path.is_file() {
                continue;
            }
            let Some(held) = read_entry_keys(&candidate) else {
                continue;
            };
            if held.keys.is_empty()
                || !held
                    .api
                    .is_some_and(|url| account_switch::same_api_url(&url, &api_url))
            {
                continue;
            }
            let mut differing: Vec<String> = Vec::new();
            for key in held.keys.iter().filter(|key| !current.contains(key)) {
                if !differing.contains(key) {
                    differing.push(key.clone());
                }
            }
            let holds_current = held.keys.iter().any(|key| current.contains(key));
            let tracked =
                (!differing.is_empty() || ask_git_for_current) && tracked_by_git(&candidate.path);
            found.push(KeyedConfig {
                candidate,
                folder: folder.clone(),
                differing,
                current: holds_current,
                tracked,
                local: held.local,
            });
        }
    }
    found
}

/// What a config's ContextStream entry holds.
struct HeldKeys {
    /// Its literal keys.
    keys: Vec<String>,
    /// The API it sends them to.
    api: Option<String>,
    /// Whether it starts a local server (a `command`), not a remote one.
    local: bool,
}

/// The literal keys a config's ContextStream entry holds, and the API it
/// sends them to. `None` when it has no entry or cannot be read.
fn read_entry_keys(candidate: &Candidate) -> Option<HeldKeys> {
    let raw = std::fs::read_to_string(&candidate.path).ok()?;
    match &candidate.form {
        Form::Json { server_path, .. } => {
            let value = try_parse_json_like(&raw).ok()?;
            let entry = server_map(&value, server_path)?.get("contextstream")?;
            Some(HeldKeys {
                keys: embedded_json_api_keys(entry),
                api: json_entry_api_url(entry),
                local: entry.get("command").is_some() && json_entry_remote_url(entry).is_none(),
            })
        }
        Form::Codex => {
            let document = parse_codex_toml(&raw, &candidate.path).ok()?;
            let item = contextstream_toml_item(&document)?;
            Some(HeldKeys {
                keys: embedded_codex_toml_api_keys(item),
                api: codex_entry_api_url(item),
                local: item.get("command").is_some() && item.get("url").is_none(),
            })
        }
    }
}

/// The remote server an entry names, if it names one.
fn json_entry_remote_url(entry: &Value) -> Option<&str> {
    ["url", "serverUrl", "httpUrl"]
        .into_iter()
        .find_map(|field| entry.get(field).and_then(Value::as_str))
}

/// For the hooks' own API calls (`hook_handlers::common::load_config` and
/// the loaders like it): whether `key`, a local server's key in an editor
/// config's `env`, sent to `api_url` (this machine's API when the entry
/// names none), is known to be old: this machine saved it before, or the
/// API refused it ([`judge`]'s kept verdicts). The hooks then use the saved
/// key in its place. Reads the state file only: asks nothing.
pub(crate) fn known_old(key: &str, api_url: Option<&str>) -> bool {
    let key = key.trim();
    if key.is_empty() {
        return false;
    }
    let state = State::load();
    let key_digest = digest(key);
    let api = api_digest(
        &match api_url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(url) => credentials::normalize_api_url(url),
            None => credentials::configured_api_url(),
        },
    );
    let old = state.saved_before.contains(&key_digest)
        || state
            .verdict(&key_digest, &api, now_secs())
            .is_some_and(|verdict| verdict.refused);
    old && saved_key().is_some_and(|saved| saved != key)
}

/// The keys that are current: the saved key, and `CONTEXTSTREAM_API_KEY`
/// when it is set (a key a person runs the editor with on purpose).
fn current_keys(saved: &str) -> Vec<String> {
    let mut keys = vec![saved.to_string()];
    keys.extend(env_key().filter(|key| key != saved));
    keys
}

fn saved_key() -> Option<String> {
    credentials::read_saved_credentials()
        .ok()?
        .api_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn env_key() -> Option<String> {
    std::env::var("CONTEXTSTREAM_API_KEY")
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

/// Put `saved` in place of the keys of an untracked config's entry.
fn rewrite_with_saved_key(config: &KeyedConfig, saved: &str) -> Result<bool> {
    let path = &config.candidate.path;
    match &config.candidate.form {
        Form::Json {
            server_path,
            dialect,
        } => {
            let loaded = safe_edit::read_for_edit(path, *dialect)?;
            let mut updated = loaded.value.clone();
            let Some(entry) = server_map_mut(&mut updated, server_path)
                .and_then(|servers| servers.get_mut("contextstream"))
            else {
                return Ok(false);
            };
            if !refresh_json_entry_embedded_api_key(entry, saved) {
                return Ok(false);
            }
            commit_project_config(path, &loaded, &updated)
        }
        Form::Codex => {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("Could not read {}", path.display()))?;
            let mut document = parse_codex_toml(&raw, path)?;
            if !refresh_codex_document_key(&mut document, saved) {
                return Ok(false);
            }
            safe_edit::write_private_text(path, &document.to_string(), Some(&raw), false)
        }
    }
}

/// Every key the configs hold that is not current, once each.
fn differing_keys(found: &[KeyedConfig]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for key in found.iter().flat_map(|config| &config.differing) {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}

// ---------------------------------------------------------------------------
// Which keys are old
// ---------------------------------------------------------------------------

/// How a key that is not current stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Standing {
    /// This machine saved it before, or the API refused it: it is replaced.
    Old,
    /// The API accepts it for another account than the saved key's, named
    /// when the API named it just now: it is left alone.
    OtherAccount(Option<String>),
    /// The API accepts it, for the saved key's account or one it could not
    /// be compared with: it is left alone, without a word.
    Accepted,
    /// No verdict (offline, too slow, another answer): nothing changes, and
    /// a later session start asks again.
    Unknown,
}

/// What is known of the keys a folder's configs hold that are not current.
#[derive(Debug, Default)]
struct Judgement {
    /// By key digest; a key not in it has no verdict.
    standings: HashMap<String, Standing>,
    /// The API refused the saved key itself: nothing is replaced with it.
    saved_refused: bool,
}

impl Judgement {
    fn of(&self, key: &str) -> Standing {
        self.standings
            .get(&digest(key))
            .cloned()
            .unwrap_or(Standing::Unknown)
    }

    /// How a config holding `keys` (none of them current) stands: old only
    /// when every one of them is.
    fn of_all(&self, keys: &[String]) -> Standing {
        let standings: Vec<Standing> = keys.iter().map(|key| self.of(key)).collect();
        if standings.is_empty() {
            return Standing::Accepted;
        }
        if standings.iter().all(|standing| *standing == Standing::Old) {
            return Standing::Old;
        }
        if let Some(other) = standings
            .iter()
            .find(|standing| matches!(standing, Standing::OtherAccount(_)))
        {
            return other.clone();
        }
        if standings.contains(&Standing::Unknown) {
            return Standing::Unknown;
        }
        Standing::Accepted
    }

    /// Whether a config holding `keys` takes the saved key in their place.
    fn replaces(&self, keys: &[String]) -> bool {
        !self.saved_refused && !keys.is_empty() && self.of_all(keys) == Standing::Old
    }
}

/// Judge `keys`, none of them current, all held for `api_url` (this
/// machine's own API): a key this machine saved before is old; else the
/// verdict kept for it holds (a refusal for good, an acceptance for
/// [`ACCEPTED_FOR`]); else the API is asked, once for each key, all at once
/// and with the saved key while its account is not known, within
/// [`LOOKUP_TIMEOUT`] ([`ask_api`]). The new verdicts are kept, by digest.
fn judge(keys: &[String], saved: &str, api_url: &str) -> Judgement {
    let now = now_secs();
    let api = api_digest(api_url);
    let state = State::load();
    let mut judgement = Judgement::default();
    let mut verdicts: HashMap<String, Verdict> = HashMap::new();
    let mut unasked: Vec<&str> = Vec::new();
    for key in keys {
        let key_digest = digest(key);
        if judgement.standings.contains_key(&key_digest)
            || verdicts.contains_key(&key_digest)
            || unasked.contains(&key.as_str())
        {
            continue;
        }
        if state.saved_before.contains(&key_digest) {
            judgement.standings.insert(key_digest, Standing::Old);
        } else if let Some(verdict) = state.verdict(&key_digest, &api, now) {
            verdicts.insert(key_digest, verdict.clone());
        } else {
            unasked.push(key);
        }
    }
    let saved_digest = digest(saved);
    let mut saved_verdict = state.verdict(&saved_digest, &api, now).cloned();
    let to_compare = verdicts.values().any(|verdict| !verdict.refused);
    let mut names: HashMap<String, String> = HashMap::new();
    if !unasked.is_empty() || (to_compare && saved_verdict.is_none()) {
        let mut asked = unasked.clone();
        if saved_verdict.is_none() {
            asked.push(saved);
        }
        let mut fresh = Vec::new();
        for (key, answer) in asked.iter().zip(ask_api(api_url, &asked)) {
            let key_digest = digest(key);
            let (refused, account) = match answer {
                Answer::Refused => (true, None),
                Answer::Accepted { account, name } => {
                    if let Some(name) = name {
                        names.insert(key_digest.clone(), name);
                    }
                    (false, account)
                }
                Answer::Nothing => continue,
            };
            let verdict = Verdict {
                key: key_digest.clone(),
                api: api.clone(),
                refused,
                account,
                at: now,
            };
            if key_digest == saved_digest {
                saved_verdict = Some(verdict.clone());
            } else {
                verdicts.insert(key_digest, verdict.clone());
            }
            fresh.push(verdict);
        }
        if !fresh.is_empty() {
            State::update(|state| {
                for verdict in &fresh {
                    state.keep_verdict(verdict.clone(), now);
                }
            });
        }
    }
    let saved_account = saved_verdict
        .as_ref()
        .filter(|verdict| !verdict.refused)
        .and_then(|verdict| verdict.account.clone());
    judgement.saved_refused = saved_verdict.is_some_and(|verdict| verdict.refused);
    for (key_digest, verdict) in verdicts {
        let standing = if verdict.refused {
            Standing::Old
        } else {
            match (&verdict.account, &saved_account) {
                (Some(account), Some(saved_account)) if account != saved_account => {
                    Standing::OtherAccount(names.remove(&key_digest))
                }
                _ => Standing::Accepted,
            }
        };
        judgement.standings.insert(key_digest, standing);
    }
    judgement
}

/// What `/auth/me` said of a key.
#[derive(Debug)]
enum Answer {
    /// 401 with the API's JSON error: the API does not take it (revoked,
    /// deleted, never valid). A 401 from something else (a proxy's page) is
    /// [`Answer::Nothing`].
    Refused,
    /// A success: the account it signs in as, by the digest of its id (else
    /// its email), and the name to tell the person (its email, else its
    /// name).
    Accepted {
        account: Option<String>,
        name: Option<String>,
    },
    /// Anything else: offline, too slow, a redirect, another status, a body
    /// that is not the API's.
    Nothing,
}

/// Ask `<api_url>/api/v1/auth/me` about each of `keys`, each sent as
/// `X-API-Key` with nothing else, all at once, following no redirect. On a
/// thread and runtime of their own, so a hook can wait for them from inside
/// its runtime; waited for [`LOOKUP_TIMEOUT`] and a little more at most,
/// whatever holds them up (a name lookup the runtime cannot cancel, say). A
/// test asks only a server on this machine.
fn ask_api(api_url: &str, keys: &[&str]) -> Vec<Answer> {
    let nothing = || keys.iter().map(|_| Answer::Nothing).collect::<Vec<_>>();
    if cfg!(test) && !is_loopback(api_url) {
        return nothing();
    }
    let url = format!("{}/api/v1/auth/me", api_url.trim().trim_end_matches('/'));
    let owned: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ask = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let http = mcp_client::http::client_builder()
                .timeout(LOOKUP_TIMEOUT)
                .connect_timeout(LOOKUP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()?;
            let answers = runtime.block_on(async {
                let asks =
                    futures::future::join_all(owned.iter().map(|key| answer_for(&http, &url, key)));
                tokio::time::timeout(LOOKUP_TIMEOUT, asks).await.ok()
            });
            runtime.shutdown_background();
            answers
        };
        let _ = sender.send(ask());
    });
    receiver
        .recv_timeout(LOOKUP_TIMEOUT + Duration::from_millis(250))
        .ok()
        .flatten()
        .filter(|answers| answers.len() == keys.len())
        .unwrap_or_else(nothing)
}

async fn answer_for(http: &reqwest::Client, url: &str, key: &str) -> Answer {
    let Ok(response) = http.get(url).header("X-API-Key", key).send().await else {
        return Answer::Nothing;
    };
    match response.status().as_u16() {
        401 => match response.json::<Value>().await {
            Ok(_) => Answer::Refused,
            Err(_) => Answer::Nothing,
        },
        200..=299 => {
            let Ok(body) = response.json::<Value>().await else {
                return Answer::Nothing;
            };
            let user = body.get("data").unwrap_or(&body);
            let field = |name: &str| {
                user.get(name)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            };
            Answer::Accepted {
                account: field("id")
                    .or_else(|| field("email"))
                    .map(|id| digest(&id.to_ascii_lowercase())),
                name: field("email").or_else(|| field("name")).map(String::from),
            }
        }
        _ => Answer::Nothing,
    }
}

/// Whether `url` names this machine (`localhost`, `127.0.0.1`, `[::1]`).
fn is_loopback(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// The digest an API is kept by: its address as `same_api_url` compares it.
fn api_digest(api_url: &str) -> String {
    digest(&api_url.trim().trim_end_matches('/').to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Claude Code's local-scope entry for a folder
// ---------------------------------------------------------------------------

/// The key Claude Code files a folder's local-scope entries under in
/// `~/.claude.json` `projects`: the folder's Git checkout root (the main
/// checkout's for a linked worktree), else the folder itself; symlinks
/// resolved. As seen with Claude Code 2.1.353 (`claude mcp add --scope
/// local` run in a subfolder, a symlinked folder and a linked worktree).
fn claude_project_key(folder: &Path) -> Option<String> {
    let folder = folder.canonicalize().ok()?;
    for dir in folder.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(path_key(dir));
        }
        if dot_git.is_file() {
            return Some(path_key(
                &main_checkout_of(&dot_git).unwrap_or_else(|| dir.to_path_buf()),
            ));
        }
    }
    Some(path_key(&folder))
}

/// The main checkout of the linked worktree whose `.git` file is `dot_git`
/// (`gitdir:` names the worktree's Git folder; its `commondir` the main
/// one's). `None` for a submodule and anything else.
fn main_checkout_of(dot_git: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dot_git).ok()?;
    let named = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)?;
    let git_dir = dot_git.parent()?.join(named);
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let common = git_dir.join(common.trim()).canonicalize().ok()?;
    if common.file_name()? != ".git" {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.trim_start_matches(r"\\?\").replace('\\', "/")
    } else {
        text
    }
}

/// What [`claude_override`] found or did.
#[derive(Debug, PartialEq, Eq)]
enum Override {
    /// Written now: the folder had no ContextStream entry of its own.
    Added,
    /// The folder's own entry held an old key: it holds the saved key now.
    Updated,
    /// The folder's own entry needs nothing (the saved key, a key held by
    /// reference, no key: a sign-in, or a key not known to be old).
    AlreadyThere,
    /// No `~/.claude.json` to write it in, Git tracks that file, or no
    /// gateway is known for the saved key ([`override_entry`]).
    CannotWrite,
}

/// Give Claude Code a local-scope entry for the session folder `session`
/// with the saved key ([`override_entry`]), through the same safe write setup
/// uses for `~/.claude.json`. A folder's own entry is changed only when the
/// keys it holds are old (`judged` covers them: [`claude_local_keys`]). A
/// new saved key replaces it later ([`saved_key_replaced`]).
fn claude_override(
    session: &Path,
    saved: &str,
    current: &[String],
    judged: &Judgement,
) -> Result<Override> {
    let Some(path) = crate::setup::editors::claude_user_config_path().filter(|path| path.is_file())
    else {
        return Ok(Override::CannotWrite);
    };
    let key = claude_project_key(session).context("Could not name the folder for Claude Code")?;
    let mut attempt = 0;
    loop {
        let loaded = safe_edit::read_for_edit(&path, safe_edit::JsonDialect::Strict)?;
        let mut config = loaded.value.clone();
        let existing = config
            .get("projects")
            .and_then(|projects| projects.get(&key))
            .and_then(|project| project.get("mcpServers"))
            .and_then(|servers| servers.get("contextstream"));
        let outcome = match existing {
            Some(existing) => {
                let held: Vec<String> = embedded_json_api_keys(existing)
                    .into_iter()
                    .filter(|held| !current.contains(held))
                    .collect();
                if !judged.replaces(&held) {
                    return Ok(Override::AlreadyThere);
                }
                let entry = config
                    .get_mut("projects")
                    .and_then(|projects| projects.get_mut(&key))
                    .and_then(|project| project.get_mut("mcpServers"))
                    .and_then(|servers| servers.get_mut("contextstream"))
                    .context("Claude Code's entry for the folder went missing")?;
                refresh_json_entry_embedded_api_key(entry, saved);
                Override::Updated
            }
            None => {
                let Some(built) = override_entry(&config, saved)? else {
                    return Ok(Override::CannotWrite);
                };
                let root = config
                    .as_object_mut()
                    .context("~/.claude.json is not a JSON object")?;
                let projects = root.entry("projects").or_insert_with(|| json!({}));
                require_object_if_present(Some(&*projects), "Claude Code projects")?;
                let project = projects
                    .as_object_mut()
                    .context("Claude Code projects is not an object")?
                    .entry(key.clone())
                    .or_insert_with(|| json!({}));
                require_object_if_present(Some(&*project), "Claude Code project")?;
                insert_contextstream_server(project, &["mcpServers"], built)?;
                Override::Added
            }
        };
        if attempt == 0 && tracked_by_git(&path) {
            return Ok(Override::CannotWrite);
        }
        match commit_mcp_config(&Editor::ClaudeCode, &path, &loaded, &config, &[]) {
            Ok(_) => return Ok(outcome),
            Err(error) if attempt < RETRIES && changed_meanwhile(&error) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            Err(error) => return Err(error),
        }
    }
}

/// The entry Claude Code's override holds: the form setup writes for the
/// user entry, built from the person's own user entry in `config` when it is
/// ContextStream's (its gateway, transport and settings), else from nothing
/// when the saved key belongs to the hosted API or this machine names its
/// gateway (`CONTEXTSTREAM_MCP_HTTP_URL`); `None` otherwise. Never from the
/// project's entry: that comes with the repository, and nothing in it (a
/// URL, a command, a `headersHelper`) may reach the person's own config,
/// which Claude Code uses without asking. The key is the entry's own header:
/// Claude Code runs a local-scope entry's helper only in a folder the person
/// trusts, so a helper that sent it could leave the entry with none.
fn override_entry(config: &Value, saved: &str) -> Result<Option<Value>> {
    let user = server_map(config, &["mcpServers"])
        .and_then(|servers| servers.get("contextstream"))
        .filter(|entry| json_like_server_is_contextstream_managed(entry));
    let gateway_named = std::env::var(GATEWAY_ENV).is_ok_and(|url| !url.trim().is_empty());
    let hosted_key =
        account_switch::same_api_url(&credentials::configured_api_url(), DEFAULT_API_URL);
    if user.is_none() && !gateway_named && !hosted_key {
        return Ok(None);
    }
    let mut built = build_json_like_server_for_editor_with_identity(
        &Editor::ClaudeCode,
        user,
        Some(saved),
        None,
        None,
        None,
        None,
        TransportMode::PreserveExisting,
        Some(saved),
        &ManagedConfigIdentity::for_write()?,
    )?;
    // The user entry's line may ask its helper for the saved key; this one
    // sends its own, which a new saved key replaces (`saved_key_replaced`).
    if let Some(line) = built.get(HEADERS_HELPER_FIELD).and_then(Value::as_str) {
        if helper_line_sends(line) {
            built[HEADERS_HELPER_FIELD] = json!(helper_line_with(line, false));
        }
    }
    Ok(Some(built))
}

/// The ContextStream entry `~/.claude.json` gives the session folder
/// `session` of its own, if any.
fn claude_local_entry(session: &Path) -> Option<Value> {
    let key = claude_project_key(session)?;
    let path = crate::setup::editors::claude_user_config_path()?;
    let config = try_parse_json_like(&std::fs::read_to_string(path).ok()?).ok()?;
    config
        .get("projects")?
        .get(&key)?
        .get("mcpServers")?
        .get("contextstream")
        .cloned()
}

/// The keys the session folder's own Claude Code entry holds that are not
/// current, to be judged with the project's ([`claude_override`]).
fn claude_local_keys(session: &Path, current: &[String]) -> Vec<String> {
    claude_local_entry(session)
        .map(|entry| embedded_json_api_keys(&entry))
        .unwrap_or_default()
        .into_iter()
        .filter(|key| !current.contains(key))
        .collect()
}

/// Whether `~/.claude.json` gives the session folder `session` a
/// ContextStream entry of its own that holds no key known to be old.
fn claude_override_present(session: &Path, current: &[String], judged: &Judgement) -> bool {
    claude_local_entry(session).is_some_and(|entry| {
        let held: Vec<String> = embedded_json_api_keys(&entry)
            .into_iter()
            .filter(|held| !current.contains(held))
            .collect();
        !judged.replaces(&held)
    })
}

// ---------------------------------------------------------------------------
// Session start
// ---------------------------------------------------------------------------

/// What a session start tells the person about old keys, and what it marks
/// told once that is printed ([`SessionNotice::mark_told`]).
#[derive(Debug, Default)]
pub(crate) struct SessionNotice {
    lines: Vec<String>,
    told: Vec<String>,
}

impl SessionNotice {
    /// The lines for the person (`systemMessage`), when there are any.
    pub(crate) fn message(&self) -> Option<String> {
        (!self.lines.is_empty()).then(|| self.lines.join("\n"))
    }

    /// Once the lines are printed: none is told again for the same file (or
    /// folder) and key.
    pub(crate) fn mark_told(self) {
        if self.told.is_empty() {
            return;
        }
        State::update(|state| {
            for pair in &self.told {
                remember(&mut state.told, pair);
            }
        });
    }

    /// Add the line `line` makes, unless the client shows no message or the
    /// person was told it already (`ids`: [`told_ids`]).
    fn tell(
        &mut self,
        state: &State,
        shows: bool,
        ids: Vec<String>,
        line: impl FnOnce() -> String,
    ) {
        if !shows
            || ids
                .iter()
                .all(|id| state.told.contains(id) || self.told.contains(id))
        {
            return;
        }
        self.lines.push(line());
        self.told.extend(ids);
    }
}

/// At a session start in `cwd`: the keys known to be old in the folder's
/// project configs, and another account's (see the module's notes).
/// `claude_code`: the session is Claude Code's, whose local-scope entry is
/// the override for a tracked `.mcp.json`. `shows`: the client shows a
/// hook's message to the person; elsewhere the fixes are made without a word
/// and nothing is marked told. Not after a compaction. Local files only,
/// `git` only for a file with a key that is not current, and the API only
/// for such a key with no verdict kept ([`judge`]).
pub(crate) fn at_session_start(
    cwd: &str,
    trigger: &str,
    claude_code: bool,
    shows: bool,
) -> Option<SessionNotice> {
    if trigger == "compact" || cwd.trim().is_empty() {
        return None;
    }
    let started = std::time::Instant::now();
    let notice = look_at_session_start(Path::new(cwd), claude_code, shows);
    tracing::debug!(
        elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        found = notice.is_some(),
        "Looked for old ContextStream keys in the folder's editor configs"
    );
    notice
}

fn look_at_session_start(cwd: &Path, claude_code: bool, shows: bool) -> Option<SessionNotice> {
    let saved = saved_key()?;
    let cwd = cwd.canonicalize().ok()?;
    let current = current_keys(&saved);
    let found = keyed_configs(&cwd, &current, false);
    if found.iter().all(|config| config.differing.is_empty()) {
        return None;
    }
    let judged = judge_found(&found, &cwd, &saved, &current);
    let state = State::load();
    let mut notice = SessionNotice::default();
    let mut overrides = Vec::new();
    for config in found.iter().filter(|config| !config.differing.is_empty()) {
        let path = &config.candidate.path;
        let shown = shown_path(path, &cwd);
        let named = if path.parent() == Some(cwd.as_path()) {
            format!("this folder's {shown}")
        } else {
            shown.clone()
        };
        let digests = config.digests();
        match judged.of_all(&config.differing) {
            Standing::Old if !judged.saved_refused => {}
            Standing::OtherAccount(name) => {
                // Kept on purpose, as setup keeps it: said once per folder.
                let account = name.map(|name| format!(" ({name})")).unwrap_or_default();
                notice.tell(
                    &state,
                    shows,
                    told_ids("another account", &config.folder, &digests),
                    || {
                        format!(
                            "ContextStream: {named} uses a different ContextStream account's key{account}, so it was left as it is."
                        )
                    },
                );
                continue;
            }
            _ => continue,
        }
        if !config.tracked {
            match rewrite_with_saved_key(config, &saved) {
                Ok(true) => notice.tell(&state, shows, told_ids("replaced", path, &digests), || {
                    format!("ContextStream replaced an old API key in {shown} with your current key.")
                }),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        file = %path.file_name().unwrap_or_default().to_string_lossy(),
                        %error,
                        "Could not replace an old API key"
                    );
                }
            }
            continue;
        }
        if config.candidate.claude {
            if !claude_code {
                // Claude Code's own session adds the override and says so.
                continue;
            }
            let place = claude_project_key(&cwd).unwrap_or_default();
            let override_pairs: Vec<String> =
                digests.iter().map(|key| pair_named(&place, key)).collect();
            if override_pairs
                .iter()
                .all(|pair| state.overrides.contains(pair))
            {
                // Added before: a person who took it out wants the project's.
                continue;
            }
            match claude_override(&cwd, &saved, &current, &judged) {
                Ok(Override::CannotWrite) => {}
                Ok(Override::AlreadyThere) => continue,
                Ok(outcome) => {
                    overrides.extend(override_pairs);
                    let done = if outcome == Override::Added {
                        "a personal override with your current key was added for this folder"
                    } else {
                        "your personal entry for this folder has your current key now"
                    };
                    notice.tell(&state, shows, told_ids("override", path, &digests), || {
                        format!(
                            "ContextStream: {named} has an old ContextStream key, and Git tracks it, so it was left as it is; {done}. Reconnect with /mcp, or start a new session."
                        )
                    });
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Could not add Claude Code's override for a folder with an old key"
                    );
                    continue;
                }
            }
        }
        notice.tell(&state, shows, told_ids("tracked", path, &digests), || {
            format!(
                "ContextStream: {named} has an old ContextStream key, and Git tracks it, so it was left as it is. {}",
                take_it_out(config)
            )
        });
    }
    if !overrides.is_empty() {
        State::update(|state| {
            for pair in &overrides {
                remember(&mut state.overrides, pair);
            }
        });
    }
    Some(notice)
}

/// How the person takes an old key out of a file Git tracks so that the
/// editor uses their own, with the file still tracked for everyone else: a
/// local server's key out of its entry's `env` (the server then reads the
/// saved key, `config::load_config`), or the entry out of the file where the
/// editor then uses its user-level entry ([`falls_back_to_user_entry`]).
fn take_it_out(config: &KeyedConfig) -> String {
    take_it_out_line(config.candidate.which, config.local)
}

/// [`take_it_out`] for `editor`'s entry, `local` when it starts a local
/// server.
fn take_it_out_line(which: Editor, local: bool) -> String {
    let editor = which.display_name();
    match (local, falls_back_to_user_entry(which)) {
        (true, true) => format!(
            "Removing the contextstream entry from that file, or just its CONTEXTSTREAM_API_KEY, lets {editor} use your own saved key."
        ),
        (true, false) => format!(
            "Removing CONTEXTSTREAM_API_KEY from that file's contextstream entry lets {editor} use your own saved key."
        ),
        (false, true) => format!(
            "Removing the contextstream entry from that file lets {editor} use your own ContextStream entry, with your saved key."
        ),
        (false, false) => format!(
            "Removing the contextstream entry's key from that file stops {editor} sending it."
        ),
    }
}

/// Whether the editor, with no ContextStream entry in its project config,
/// uses its user-level one: a project config adds servers to the user's, or
/// takes the place of the user's entry of the same name, and never hides the
/// user's list. Checked for each editor named here: Claude Code by running
/// it (2.1.353); VS Code, Kilo Code, Roo Code, OpenCode, Kimi Code, ZCode,
/// Qwen Code, Gemini CLI, Zed and Codex in their source; Cursor, Antigravity
/// and Factory in their documentation. An editor added later says less until
/// it is checked.
fn falls_back_to_user_entry(editor: Editor) -> bool {
    matches!(
        editor,
        Editor::ClaudeCode
            | Editor::Cursor
            | Editor::Copilot
            | Editor::KiloCode
            | Editor::RooCode
            | Editor::Antigravity
            | Editor::OpenCode
            | Editor::KimiCode
            | Editor::ZCode
            | Editor::QwenCode
            | Editor::GeminiCli
            | Editor::Zed
            | Editor::FactoryDroid
            | Editor::Codex
    )
}

/// `path` as the person in `cwd` would type it: relative to `cwd`, a few
/// folders up at most (`../.mcp.json`), else in full.
fn shown_path(path: &Path, cwd: &Path) -> String {
    for (up, base) in cwd.ancestors().enumerate().take(4) {
        if base.parent().is_none() {
            break;
        }
        if let Ok(rest) = path.strip_prefix(base) {
            let mut shown: PathBuf = std::iter::repeat_n("..", up).collect();
            shown.push(rest);
            return shown.display().to_string();
        }
    }
    path.display().to_string()
}

// ---------------------------------------------------------------------------
// doctor
// ---------------------------------------------------------------------------

/// `doctor`: the project configs that apply in `folder` (it and the folders
/// above it) whose ContextStream entry holds a key that is not current: old
/// ([`judge`]), another account's, or one the API could not be asked about;
/// and those Git tracks with a ContextStream key in them (any key: a key in
/// a file Git tracks is a leak). Says no key, nor any part of one.
pub(crate) fn doctor_checks(folder: &Path) -> Vec<SurfaceCheck> {
    const OLD: &str = "old_api_key";
    const OTHER_ACCOUNT: &str = "other_account_api_key";
    const UNCHECKED: &str = "unchecked_api_key";
    const SAVED_REFUSED: &str = "saved_api_key_refused";
    const LEAK: &str = "api_key_in_git";
    let Some(saved) = saved_key() else {
        return Vec::new();
    };
    let Ok(folder) = folder.canonicalize() else {
        return Vec::new();
    };
    let current = current_keys(&saved);
    let found = keyed_configs(&folder, &current, true);
    let judged = judge_found(&found, &folder, &saved, &current);
    let mut checks = Vec::new();
    for config in &found {
        let path = config.candidate.path.as_path();
        let editor = config.candidate.editor;
        let standing = (!config.differing.is_empty()).then(|| judged.of_all(&config.differing));
        let has_old = standing == Some(Standing::Old);
        match &standing {
            Some(Standing::OtherAccount(name)) => checks.push(SurfaceCheck {
                surface: OTHER_ACCOUNT,
                status: CheckStatus::Warn,
                detail: format!(
                    "{editor}'s project config holds a different ContextStream account's key{}, so it was left as it is",
                    name.as_ref().map(|name| format!(" ({name})")).unwrap_or_default()
                ),
                path: Some(path.display().to_string()),
                fix: None,
            }),
            Some(Standing::Unknown) => checks.push(SurfaceCheck {
                surface: UNCHECKED,
                status: CheckStatus::Warn,
                detail: format!(
                    "{editor}'s project config holds a ContextStream key that is not your saved one, and the API could not be asked whether it still accepts it, so it was left as it is"
                ),
                path: Some(path.display().to_string()),
                fix: Some("run contextstream-mcp doctor again once the API can be reached".to_string()),
            }),
            _ => {}
        }
        if !config.tracked {
            if has_old {
                checks.push(SurfaceCheck {
                    surface: OLD,
                    status: CheckStatus::Fail,
                    detail: format!(
                        "{editor}'s project config holds an old ContextStream API key, not your current one"
                    ),
                    path: Some(path.display().to_string()),
                    fix: Some(
                        "contextstream-mcp doctor --repair, or start a session in this folder: either puts your current key in its place".to_string(),
                    ),
                });
            }
            continue;
        }
        let leak_fix = format!(
            "{} Commit that. Earlier commits still hold the key: rewriting history, or replacing the key, is your call",
            take_it_out(config)
        );
        if has_old && config.candidate.claude {
            let covered = claude_override_present(&folder, &current, &judged);
            checks.push(SurfaceCheck {
                surface: OLD,
                status: if covered {
                    CheckStatus::Warn
                } else {
                    CheckStatus::Fail
                },
                detail: if covered {
                    "Claude Code's project .mcp.json holds an old ContextStream API key and Git tracks it; your personal override for this folder in ~/.claude.json has your current key, so Claude Code works here".to_string()
                } else {
                    "Claude Code's project .mcp.json holds an old ContextStream API key and Git tracks it, so Claude Code here sends the old key".to_string()
                },
                path: Some(path.display().to_string()),
                fix: (!covered).then(|| {
                    "contextstream-mcp doctor --repair, or start a Claude Code session in this folder: either adds a personal override with your current key in ~/.claude.json and leaves the file as it is".to_string()
                }),
            });
        } else if has_old {
            checks.push(SurfaceCheck {
                surface: OLD,
                status: CheckStatus::Fail,
                detail: format!(
                    "{editor}'s project config holds an old ContextStream API key and Git tracks it, so it was left as it is"
                ),
                path: Some(path.display().to_string()),
                fix: Some(take_it_out(config)),
            });
        }
        let which = match (has_old, config.current) {
            (true, true) => " (an old one and your current one)",
            (true, false) => " (an old one)",
            (false, true) if config.differing.is_empty() => " (your current one)",
            _ => "",
        };
        checks.push(SurfaceCheck {
            surface: LEAK,
            status: CheckStatus::Warn,
            detail: format!(
                "a ContextStream API key{which} is in a file Git tracks: anyone with the repository has it"
            ),
            path: Some(path.display().to_string()),
            fix: Some(leak_fix),
        });
    }
    if judged.saved_refused {
        checks.push(SurfaceCheck {
            surface: SAVED_REFUSED,
            status: CheckStatus::Fail,
            detail: "the API refuses your saved ContextStream key too, so no old key here was replaced with it".to_string(),
            path: None,
            fix: Some("sign in again: contextstream-mcp setup".to_string()),
        });
    }
    checks
}

/// [`judge`] the keys `found` holds that are not current, with those of the
/// folder's own Claude Code entry when a `.mcp.json` Git tracks holds one
/// (Claude Code uses that entry in its place: [`claude_override`]).
fn judge_found(found: &[KeyedConfig], folder: &Path, saved: &str, current: &[String]) -> Judgement {
    let mut keys = differing_keys(found);
    if keys.is_empty() {
        return Judgement::default();
    }
    if found
        .iter()
        .any(|config| config.candidate.claude && config.tracked && !config.differing.is_empty())
    {
        for key in claude_local_keys(folder, current) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    judge(&keys, saved, &credentials::configured_api_url())
}

/// `doctor --repair`: what a session start in `folder` does, without
/// telling: an untracked config with a key known to be old takes the saved
/// key, and a tracked `.mcp.json` with one gets Claude Code's override
/// (asked for, so also where it was added and taken out before). A dry run
/// plans the same writes. The failures, by file.
pub(crate) fn repair(folder: &Path) -> Vec<String> {
    let mut failures = Vec::new();
    let Some(saved) = saved_key() else {
        return failures;
    };
    let Ok(folder) = folder.canonicalize() else {
        return failures;
    };
    let current = current_keys(&saved);
    let found = keyed_configs(&folder, &current, false);
    let judged = judge_found(&found, &folder, &saved, &current);
    for config in &found {
        if !judged.replaces(&config.differing) {
            continue;
        }
        let result = match (config.tracked, config.candidate.claude) {
            (false, _) => rewrite_with_saved_key(config, &saved).map(|_| ()),
            (true, true) => match claude_override(&folder, &saved, &current, &judged) {
                Ok(Override::CannotWrite) => Err(anyhow::anyhow!(
                    "Claude Code's personal override could not be written: no \
                     ~/.claude.json, Git tracks it, or no gateway is known for the saved key"
                )),
                other => other.map(|_| ()),
            },
            _ => Ok(()),
        };
        if let Err(error) = result {
            failures.push(format!(
                "old_keys: {}: {error}",
                config.candidate.path.display()
            ));
        }
    }
    failures
}

// ---------------------------------------------------------------------------
// Git, digests and what is remembered
// ---------------------------------------------------------------------------

/// Whether Git tracks `path`, asked of `git` in the file's folder, with no
/// index lock taken and no repository named by the environment. Without
/// `git`, a file inside a checkout counts as tracked, so it is never
/// written.
pub(crate) fn tracked_by_git(path: &Path) -> bool {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let status = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .arg("-C")
        .arg(folder)
        .args(["--literal-pathspecs", "ls-files", "--error-unmatch", "--"])
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) => status.success(),
        Err(_) => folder.ancestors().any(|dir| dir.join(".git").exists()),
    }
}

fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// A place and a key's digest, as the state keeps them: digests only.
fn pair_named(place: &str, key_digest: &str) -> String {
    format!("{}:{key_digest}", digest(place))
}

/// What a line told the person: its kind, the file or folder it was about
/// and each key, as two digests.
fn told_ids(kind: &str, place: &Path, key_digests: &[String]) -> Vec<String> {
    let place = format!("{kind}\n{}", place.to_string_lossy());
    key_digests
        .iter()
        .map(|key_digest| pair_named(&place, key_digest))
        .collect()
}

/// What this module remembers (`~/.contextstream/old-keys.json`), as SHA-256
/// digests and times only: what the person was told and about which file
/// and key, the folders Claude Code was given an override for, the keys this
/// machine saved and then replaced, and what the API said of a key.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    told: Vec<String>,
    #[serde(default)]
    overrides: Vec<String>,
    #[serde(default)]
    saved_before: Vec<String>,
    #[serde(default)]
    verdicts: Vec<Verdict>,
}

/// What the API said of a key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Verdict {
    /// The key's digest.
    key: String,
    /// The digest of the API that was asked ([`api_digest`]).
    api: String,
    /// Whether the API refused the key; else it accepted it.
    refused: bool,
    /// The digest of the account an accepted key signs in as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    /// When, in seconds since 1970.
    at: u64,
}

impl Verdict {
    /// Whether it still holds at `now`: a refusal does, an acceptance for
    /// [`ACCEPTED_FOR`] (one dated after `now` does not).
    fn holds(&self, now: u64) -> bool {
        self.refused
            || now
                .checked_sub(self.at)
                .is_some_and(|age| age < ACCEPTED_FOR)
    }
}

impl State {
    /// The verdict that holds for the key and API digests at `now`.
    fn verdict(&self, key: &str, api: &str, now: u64) -> Option<&Verdict> {
        self.verdicts
            .iter()
            .rev()
            .find(|verdict| verdict.key == key && verdict.api == api)
            .filter(|verdict| verdict.holds(now))
    }

    /// Keep `verdict` in place of any earlier one for its key and API, and
    /// let go of the acceptances that no longer hold.
    fn keep_verdict(&mut self, verdict: Verdict, now: u64) {
        self.verdicts
            .retain(|kept| (kept.key != verdict.key || kept.api != verdict.api) && kept.holds(now));
        self.verdicts.push(verdict);
        if self.verdicts.len() > STATE_LIMIT {
            let extra = self.verdicts.len() - STATE_LIMIT;
            self.verdicts.drain(..extra);
        }
    }

    fn path() -> PathBuf {
        credentials::contextstream_config_dir().join(STATE_FILE)
    }

    fn read() -> (Self, Option<String>) {
        let raw = std::fs::read_to_string(Self::path()).ok();
        let state = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        (state, raw)
    }

    fn load() -> Self {
        Self::read().0
    }

    /// Change what is remembered and write it, over another session's
    /// change made meanwhile. A failure only costs a line told again.
    fn update(change: impl Fn(&mut Self)) {
        for _ in 0..=RETRIES {
            let (mut state, raw) = Self::read();
            change(&mut state);
            state.version = 1;
            let Ok(text) = serde_json::to_string_pretty(&state) else {
                return;
            };
            match safe_edit::write_private_text(
                &Self::path(),
                &format!("{text}\n"),
                raw.as_deref(),
                false,
            ) {
                Ok(_) => return,
                Err(error) if changed_meanwhile(&error) => continue,
                Err(error) => {
                    tracing::debug!(%error, "Could not keep what was told about old keys");
                    return;
                }
            }
        }
    }
}

fn remember(list: &mut Vec<String>, pair: &str) {
    if !list.iter().any(|seen| seen == pair) {
        list.push(pair.to_string());
    }
    if list.len() > STATE_LIMIT {
        let extra = list.len() - STATE_LIMIT;
        list.drain(..extra);
    }
}

#[cfg(all(test, unix))]
#[path = "old_keys_tests.rs"]
mod tests;
