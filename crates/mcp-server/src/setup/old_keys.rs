//! Old ContextStream keys in editor configs: a new saved key replaces the
//! old one everywhere by itself, and an old key in a folder's project config
//! never blocks ContextStream.
//!
//! - **Claude Code's user entry holds no key.** Claude Code runs the entry's
//!   `headersHelper` on every connect and every reconnect, and a header the
//!   helper prints replaces the entry's own header of the same name, spelled
//!   the same (one spelled otherwise is sent beside it, both values joined
//!   into one the gateway refuses). The line setup writes in the user entry
//!   ends with [`SEND_SAVED_KEY`], so `hook mcp-headers` prints the saved key
//!   ([`add_saved_key`]) and the next connect sends a new key with nothing
//!   rewritten ([`with_helper_sending_saved_key`]).
//! - **A new saved key** ([`saved_key_replaced`]): every config that holds
//!   exactly the old key takes the new one: each editor's user-level file,
//!   Claude Code's per-folder entries, and the project configs of the folders
//!   this machine linked or indexed and of the current one. A file Git tracks
//!   is never written.
//! - **A folder's project configs** ([`at_session_start`], [`doctor_checks`],
//!   [`repair`]): every config the editors read in the folder and the folders
//!   above it. An entry whose literal key is neither the saved key nor
//!   `CONTEXTSTREAM_API_KEY` holds an old key. Not tracked by Git: it takes
//!   the saved key. Tracked: the file is left byte for byte; Claude Code gets
//!   a local-scope entry for the folder (`~/.claude.json`,
//!   `projects[<folder>].mcpServers.contextstream`), which it uses in place of
//!   the project's `.mcp.json` without asking, built from the person's own
//!   user entry and never from the repository's ([`override_entry`]); for
//!   another editor the person is told the command that fixes it, once.
//!
//! Keys are compared as they are and kept only as SHA-256 digests
//! (`~/.contextstream/old-keys.json`): no key, nor any part of one, is
//! printed, logged or stored. Nothing here makes a network request.

use super::*;
use crate::setup::credentials;
use crate::setup::doctor::{CheckStatus, SurfaceCheck};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::process::{Command, Stdio};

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

// ---------------------------------------------------------------------------
// The helper
// ---------------------------------------------------------------------------

/// `hook mcp-headers` run from a line that ends with [`SEND_SAVED_KEY`]: add
/// the saved key's header to `body` when Claude Code connects to the gateway
/// the key belongs to ([`gateway_takes_saved_key`]). The header is spelled as
/// setup spells it, so it replaces an entry's own.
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
    let Some(key) = credentials::get_api_key()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
    else {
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

/// `~/.claude.json` as a write leaves it, its user entry in the form setup
/// writes now: an entry at the hosted gateway, whose helper is the managed
/// binary and which holds the saved key and nothing else, holds no key of
/// its own, and its helper line ends with [`SEND_SAVED_KEY`]. An entry that
/// holds another key (one `account_switch` kept, a key held by reference)
/// keeps it, and its line loses the word, so the helper never replaces that
/// key. `None` when nothing changes.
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
    let held = json_entry_held_keys(entry);
    if held.is_empty() {
        return None;
    }
    let sends = helper_line_sends(line);
    let Some(saved) = saved.filter(|saved| held.iter().all(|key| key.value.trim() == *saved))
    else {
        // Another key: the entry's own, and the helper must not replace it.
        let mut entry = entry.clone();
        entry[HEADERS_HELPER_FIELD] = json!(helper_line_with(line, false));
        return sends.then_some(entry);
    };
    let hosted_here = entry.get("type").and_then(Value::as_str) == Some("http")
        && entry
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(is_default_contextstream_remote_url)
        && account_switch::same_api_url(&credentials::configured_api_url(), DEFAULT_API_URL);
    if !hosted_here
        || env_key().is_some_and(|env| env != saved)
        || !helper_runs_managed_binary(line)
    {
        return None;
    }
    let mut entry = entry.clone();
    entry
        .get_mut("headers")
        .and_then(Value::as_object_mut)?
        .retain(|name, value| {
            !value
                .as_str()
                .is_some_and(|raw| header_holds_key(name, raw, saved))
        });
    if !json_entry_held_keys(&entry).is_empty() {
        return None;
    }
    entry[HEADERS_HELPER_FIELD] = json!(helper_line_with(line, true));
    Some(entry)
}

/// Whether the helper line runs the managed binary, and that copy knows
/// [`SEND_SAVED_KEY`]. A bare command name could find an older copy on the
/// PATH, which would send no key.
fn helper_runs_managed_binary(line: &str) -> bool {
    let managed = super::super::hooks::managed_binary_path();
    let expected = headers_helper_line(&managed.to_string_lossy(), cfg!(windows));
    helper_line_with(line, false) == expected
        && !expected.starts_with("contextstream-mcp ")
        && managed.is_file()
        && managed_copy_sends_saved_key(&managed)
}

/// Whether the managed copy is this binary, or reports this release or a
/// newer one. An older copy would print no key, and the entry would connect
/// with none; asked only when an entry is about to lose its own key.
fn managed_copy_sends_saved_key(managed: &Path) -> bool {
    let canonical = managed.canonicalize().ok();
    let running_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok());
    if canonical.is_some() && running_exe == canonical {
        return true;
    }
    let Some(running) = release(mcp_types::config::VERSION) else {
        return false;
    };
    let mut busy = 0;
    let output = loop {
        match Command::new(managed)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Err(error) if text_file_busy(&error) && busy < 20 => {
                busy += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            other => break other,
        }
    };
    output
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| release(&String::from_utf8_lossy(&output.stdout)))
        .is_some_and(|reported| reported >= running)
}

/// The `major.minor.patch` release a version line names.
fn release(text: &str) -> Option<(u64, u64, u64)> {
    text.split_whitespace().find_map(|token| {
        let mut parts = token.trim_start_matches('v').split('.');
        let release = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        parts.next().is_none().then_some(release)
    })
}

/// A program file another process still holds open for writing.
fn text_file_busy(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// Whether the header `name: raw` carries `key`.
fn header_holds_key(name: &str, raw: &str, key: &str) -> bool {
    if name.eq_ignore_ascii_case(HEADER_API_KEY) || name.eq_ignore_ascii_case("x-api-key") {
        return raw.trim() == key;
    }
    name.eq_ignore_ascii_case("authorization") && extract_bearer_api_key(raw) == Some(key)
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
/// Git tracks is never written. Prints nothing: an MCP server's standard
/// output is its protocol.
pub(crate) fn saved_key_replaced(old: &str, new: &str) -> Replaced {
    let (old, new) = (old.trim(), new.trim());
    let mut done = Replaced::default();
    if old.is_empty() || new.is_empty() || old == new || safe_edit::is_dry_run() {
        return done;
    }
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
            editor: editor.display_name(),
            claude,
        });
    }
    if !claude_only {
        found.push(Candidate {
            path: folder.join(".codex").join("config.toml"),
            form: Form::Codex,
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
#[derive(Clone, Debug)]
struct KeyedConfig {
    candidate: Candidate,
    /// The folder the config belongs to.
    folder: PathBuf,
    /// Digests of the keys it holds that are not current (old keys).
    old: Vec<String>,
    /// Whether it also holds a current key.
    current: bool,
    /// Whether Git tracks the file (asked only when it matters).
    tracked: bool,
}

/// The configs in `cwd` and above it whose ContextStream entry holds a
/// literal key for this machine's API. Git is asked about a file only when
/// it holds an old key, or when `ask_git_for_current` (`doctor`: a current
/// key in a tracked file is a leak too).
fn keyed_configs(cwd: &Path, current: &[String], ask_git_for_current: bool) -> Vec<KeyedConfig> {
    let api_url = credentials::configured_api_url();
    let mut found = Vec::new();
    for (folder, claude_only) in folder_chain(cwd) {
        for candidate in project_candidates(&folder, claude_only) {
            if !candidate.path.is_file() {
                continue;
            }
            let Some((keys, entry_api)) = read_entry_keys(&candidate) else {
                continue;
            };
            if keys.is_empty()
                || !entry_api.is_some_and(|url| account_switch::same_api_url(&url, &api_url))
            {
                continue;
            }
            let old: Vec<String> = keys
                .iter()
                .filter(|key| !current.contains(key))
                .map(|key| digest(key))
                .collect();
            let holds_current = keys.iter().any(|key| current.contains(key));
            let tracked =
                (!old.is_empty() || ask_git_for_current) && tracked_by_git(&candidate.path);
            found.push(KeyedConfig {
                candidate,
                folder: folder.clone(),
                old,
                current: holds_current,
                tracked,
            });
        }
    }
    found
}

/// The literal keys a config's ContextStream entry holds, and the API it
/// sends them to. `None` when it has no entry or cannot be read.
fn read_entry_keys(candidate: &Candidate) -> Option<(Vec<String>, Option<String>)> {
    let raw = std::fs::read_to_string(&candidate.path).ok()?;
    match &candidate.form {
        Form::Json { server_path, .. } => {
            let value = try_parse_json_like(&raw).ok()?;
            let entry = server_map(&value, server_path)?.get("contextstream")?;
            Some((embedded_json_api_keys(entry), json_entry_api_url(entry)))
        }
        Form::Codex => {
            let document = parse_codex_toml(&raw, &candidate.path).ok()?;
            let item = contextstream_toml_item(&document)?;
            Some((
                embedded_codex_toml_api_keys(item),
                codex_entry_api_url(item),
            ))
        }
    }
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
    /// reference, or no key: a sign-in).
    AlreadyThere,
    /// No `~/.claude.json` to write it in, Git tracks that file, or no
    /// gateway is known for the saved key ([`override_entry`]).
    CannotWrite,
}

/// Give Claude Code a local-scope entry for the session folder `session`
/// with the saved key ([`override_entry`]), through the same safe write setup
/// uses for `~/.claude.json`. A new saved key replaces it later
/// ([`saved_key_replaced`]).
fn claude_override(session: &Path, saved: &str, current: &[String]) -> Result<Override> {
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
                let keys = embedded_json_api_keys(existing);
                if keys.iter().all(|held| current.contains(held)) {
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
    // The user entry's line may ask its helper for the key; this one holds it.
    if let Some(line) = built.get(HEADERS_HELPER_FIELD).and_then(Value::as_str) {
        if helper_line_sends(line) {
            built[HEADERS_HELPER_FIELD] = json!(helper_line_with(line, false));
        }
    }
    Ok(Some(built))
}

/// Whether `~/.claude.json` gives the session folder `session` a
/// ContextStream entry of its own that holds a current key or no key.
fn claude_override_present(session: &Path, current: &[String]) -> bool {
    let Some(key) = claude_project_key(session) else {
        return false;
    };
    crate::setup::editors::claude_user_config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|raw| try_parse_json_like(&raw).ok())
        .and_then(|config| {
            config
                .get("projects")?
                .get(&key)?
                .get("mcpServers")?
                .get("contextstream")
                .map(|entry| {
                    embedded_json_api_keys(entry)
                        .iter()
                        .all(|held| current.contains(held))
                })
        })
        .unwrap_or(false)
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

    /// Once the lines are printed: they are not told again for the same
    /// folder and key.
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
}

/// At a session start in `cwd`: the old keys in the folder's project configs
/// (see the module's notes). `claude_code`: the session is Claude Code's,
/// whose local-scope entry is the override for a tracked `.mcp.json`.
/// `shows`: the client shows a hook's message to the person; elsewhere the
/// fixes are made without a word and nothing is marked told. Not after a
/// compaction. Local files only, and `git` only for a file with an old key.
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
    if found.iter().all(|config| config.old.is_empty()) {
        return None;
    }
    let state = State::load();
    let mut notice = SessionNotice::default();
    let mut overrides = Vec::new();
    for config in found.iter().filter(|config| !config.old.is_empty()) {
        let shown = shown_path(&config.candidate.path, &cwd);
        let told_pairs: Vec<String> = config
            .old
            .iter()
            .map(|key| pair(&config.folder, key))
            .collect();
        let already_told = told_pairs.iter().all(|pair| state.told.contains(pair));
        if !config.tracked {
            match rewrite_with_saved_key(config, &saved) {
                Ok(true) if shows => notice.lines.push(format!(
                    "ContextStream replaced an old API key in {shown} with your current key."
                )),
                Ok(_) => {}
                Err(error) => {
                    let path = &config.candidate.path;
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
            let override_pairs: Vec<String> = config
                .old
                .iter()
                .map(|key| pair_named(&place, key))
                .collect();
            if override_pairs
                .iter()
                .all(|pair| state.overrides.contains(pair))
            {
                // Added before: a person who took it out wants the project's.
                continue;
            }
            match claude_override(&cwd, &saved, &current) {
                Ok(Override::CannotWrite) => {}
                Ok(outcome) => {
                    overrides.extend(override_pairs);
                    if shows && !already_told && outcome != Override::AlreadyThere {
                        let named = if config.candidate.path.parent() == Some(cwd.as_path()) {
                            format!("this folder's {shown}")
                        } else {
                            shown.clone()
                        };
                        let done = if outcome == Override::Added {
                            "a personal override with your current key was added for this folder"
                        } else {
                            "your personal entry for this folder has your current key now"
                        };
                        notice.lines.push(format!(
                            "ContextStream: {named} has an old ContextStream key, and Git tracks it, so it was left as it is; {done}. Reconnect with /mcp, or start a new session."
                        ));
                        notice.told.extend(told_pairs);
                    }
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
        if shows && !already_told {
            notice.lines.push(format!(
                "ContextStream: {shown} has an old ContextStream key, and Git tracks it, so it was left as it is and {editor} there still sends the old key. To fix it, run `git rm --cached {shown}` and commit that; the next session here then writes your current key.",
                editor = config.candidate.editor,
            ));
            notice.told.extend(told_pairs);
        }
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
/// above it) whose ContextStream entry holds an old key, and those Git
/// tracks with a ContextStream key in them (old or current: a key in a file
/// Git tracks is a leak). Says no key, nor any part of one.
pub(crate) fn doctor_checks(folder: &Path) -> Vec<SurfaceCheck> {
    const OLD: &str = "old_api_key";
    const LEAK: &str = "api_key_in_git";
    let Some(saved) = saved_key() else {
        return Vec::new();
    };
    let Ok(folder) = folder.canonicalize() else {
        return Vec::new();
    };
    let current = current_keys(&saved);
    let mut checks = Vec::new();
    for config in keyed_configs(&folder, &current, true) {
        let path = config.candidate.path.as_path();
        let editor = config.candidate.editor;
        let has_old = !config.old.is_empty();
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
            "take the key out of Git: run `git rm --cached {}` in this folder and commit that (ContextStream then keeps the file out of Git and writes your current key in it). Earlier commits still hold the key: rewriting history, or replacing the key, is your call",
            shown_path(path, &folder)
        );
        if has_old && config.candidate.claude {
            let covered = claude_override_present(&folder, &current);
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
                fix: Some(leak_fix.clone()),
            });
        }
        checks.push(SurfaceCheck {
            surface: LEAK,
            status: CheckStatus::Warn,
            detail: format!(
                "a ContextStream API key ({}) is in a file Git tracks: anyone with the repository has it",
                match (has_old, config.current) {
                    (true, true) => "an old one and your current one",
                    (true, false) => "an old one",
                    _ => "your current one",
                }
            ),
            path: Some(path.display().to_string()),
            fix: Some(leak_fix),
        });
    }
    checks
}

/// `doctor --repair`: what a session start in `folder` does, without
/// telling: an untracked config takes the saved key, and a tracked
/// `.mcp.json` gets Claude Code's override (asked for, so also where it was
/// added and taken out before). A dry run plans the same writes. The
/// failures, by file.
pub(crate) fn repair(folder: &Path) -> Vec<String> {
    let mut failures = Vec::new();
    let Some(saved) = saved_key() else {
        return failures;
    };
    let Ok(folder) = folder.canonicalize() else {
        return failures;
    };
    let current = current_keys(&saved);
    for config in keyed_configs(&folder, &current, false) {
        if config.old.is_empty() {
            continue;
        }
        let result = match (config.tracked, config.candidate.claude) {
            (false, _) => rewrite_with_saved_key(&config, &saved).map(|_| ()),
            (true, true) => match claude_override(&folder, &saved, &current) {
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

/// A folder and a key's digest, as the state keeps them: digests only.
fn pair(folder: &Path, key_digest: &str) -> String {
    pair_named(&folder.to_string_lossy(), key_digest)
}

fn pair_named(place: &str, key_digest: &str) -> String {
    format!("{}:{key_digest}", digest(place))
}

/// What this module remembers (`~/.contextstream/old-keys.json`): the
/// folders and old keys the person was told about, and the folders Claude
/// Code was given an override for, each as two SHA-256 digests.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    told: Vec<String>,
    #[serde(default)]
    overrides: Vec<String>,
}

impl State {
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
