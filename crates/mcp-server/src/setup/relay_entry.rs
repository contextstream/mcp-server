//! The relay entry: `contextstream-mcp relay` in place of the hosted entry.
//!
//! A client that cannot run a command when it connects cannot tell the hosted
//! gateway which folder its session is in, so a hosted entry is on in every
//! folder. A client that starts a local server in its session's folder
//! ([`FolderSignal`](super::super::clients::FolderSignal): Codex CLI, `agy`)
//! can start `contextstream-mcp relay` there instead (`transport::relay`): it
//! keeps ContextStream off in an off folder and sends everything else to the
//! hosted server with the hosted entry's URL, headers and key.
//!
//! Setup writes the relay in place of the hosted entry for such a client when
//! this machine uses off by folder ([`ActiveContext::uses_off_by_folder`]):
//! the setting in effect is `projects`, or the machine's list turns a folder
//! off. Otherwise the entry is the hosted one, as before. `on`, `off`,
//! `configure --active` and a change of the account's choice bring an entry
//! that is there to the form the machine needs then ([`refresh`]).
//!
//! The relay entry holds what the hosted entry held, so each form is made
//! from the other with nothing lost: the URL in [`URL_ENV`], the headers
//! without the key in [`HEADERS_ENV`] (one JSON object), the key in
//! [`KEY_ENV`] as a local entry passes it (Codex hands a local server only
//! the variables of its entry's `env`), and the managed identity again as
//! variables, which `doctor` reads. A local server's entry (local
//! transport) is left alone: that server has the same gate. A hosted entry
//! whose key is not in the file (a reference, or a variable Codex reads)
//! stays hosted: the relay could not send it.
//!
//! A project's own entry (Antigravity's `.agents/mcp_config.json`) gets the
//! relay too while this machine uses off by folder, since a hosted entry
//! there would reach ContextStream from an off folder: one with no key in it
//! ([`project_json_in_form`]); the relay reads this machine's saved
//! credentials when it starts. A file Git tracks is the team's and keeps its
//! hosted entry: the relay is a program of this machine.

use super::*;
use crate::transport::relay::{COMMAND, HEADERS_ENV, KEY_ENV, URL_ENV};
use mcp_session::active::ActiveContext;
use serde_json::Map;
use std::sync::Mutex;

/// The form an editor's global entry should have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Want {
    Relay,
    Hosted,
    /// Not known (this machine's list cannot be read): an entry keeps its
    /// form, a new one is hosted.
    Keep,
}

/// What a ContextStream entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    Hosted,
    Relay,
    /// A local server, or something setup did not write.
    Other,
}

/// Whether setup registers the relay for `editor`: it tells a local server
/// its session's folder, and its global config is one the relay entry can
/// be written to.
pub(crate) fn supports_relay(editor: &Editor) -> bool {
    editor.folder_signal().is_known()
        && matches!(
            editor.descriptor().dialect,
            ConfigDialect::JsonServers { .. } | ConfigDialect::CodexToml
        )
}

/// The form `editor`'s global entry should have on this machine now.
pub(crate) fn want(editor: &Editor) -> Want {
    if !supports_relay(editor) {
        return Want::Hosted;
    }
    machine_want(editor)
}

#[cfg(not(test))]
fn machine_want(editor: &Editor) -> Want {
    want_in(editor, &ActiveContext::from_process())
}

/// A unit test never reads the list of the machine it runs on: its entries
/// are hosted unless it says otherwise ([`TEST_WANT`]).
#[cfg(test)]
fn machine_want(_editor: &Editor) -> Want {
    TEST_WANT.get().unwrap_or(Want::Hosted)
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WANT: std::cell::Cell<Option<Want>> =
        const { std::cell::Cell::new(None) };
}

fn want_in(editor: &Editor, context: &ActiveContext) -> Want {
    if !supports_relay(editor) {
        return Want::Hosted;
    }
    match context.uses_off_by_folder() {
        Ok(true) => Want::Relay,
        Ok(false) => Want::Hosted,
        Err(_) => Want::Keep,
    }
}

fn relay_wanted(want: Want, was: Form) -> bool {
    match want {
        Want::Relay => true,
        Want::Hosted => false,
        Want::Keep => was == Form::Relay,
    }
}

/// The managed identity, as variables and as the headers that carry it.
const IDENTITY: [(&str, &str); 4] = [
    (ENV_MANAGED_CONFIG_VERSION, HEADER_MANAGED_CONFIG_VERSION),
    (ENV_CLIENT_NAME, HEADER_CLIENT_NAME),
    (ENV_TEACHING_VERSION, HEADER_TEACHING_VERSION),
    (ENV_INSTALLATION_ID, HEADER_INSTALLATION_ID),
];

/// A header that carries a credential: never one of the relay's headers.
fn is_key_header(name: &str) -> bool {
    [
        HEADER_API_KEY,
        "x-api-key",
        "authorization",
        "x-contextstream-jwt",
    ]
    .iter()
    .any(|key| name.eq_ignore_ascii_case(key))
}

/// The key a hosted entry's headers hold in the file itself. `None` for a
/// key held by reference, or none.
fn embedded_key<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> Option<String> {
    for (name, raw) in headers {
        if name.eq_ignore_ascii_case(HEADER_API_KEY) || name.eq_ignore_ascii_case("x-api-key") {
            if is_embedded_api_key_value(raw) {
                return Some(raw.trim().to_string());
            }
        } else if name.eq_ignore_ascii_case("authorization") {
            if let Some(token) = extract_bearer_api_key(raw) {
                return Some(token.trim().to_string());
            }
        }
    }
    None
}

/// What a hosted entry holds.
struct HostedParts {
    url: String,
    /// Every header, the key's included.
    headers: Vec<(String, String)>,
    /// The key in the file itself. `None` for a project's relay, which
    /// holds none.
    key: Option<String>,
}

/// The relay's variables for a hosted entry's URL, headers and key, by name.
fn relay_env(hosted: &HostedParts) -> Vec<(String, String)> {
    let HostedParts { url, headers, key } = hosted;
    let kept: Map<String, Value> = headers
        .iter()
        .filter(|(name, _)| !is_key_header(name))
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();
    let mut env = vec![
        (URL_ENV.to_string(), url.to_string()),
        (HEADERS_ENV.to_string(), Value::Object(kept).to_string()),
    ];
    if let Some(key) = key {
        env.push((KEY_ENV.to_string(), key.to_string()));
    }
    for (env_name, header_name) in IDENTITY {
        if let Some((_, value)) = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(header_name))
        {
            env.push((env_name.to_string(), value.clone()));
        }
    }
    env.sort();
    env
}

/// The hosted entry's URL, headers (key included) and key, from the relay's
/// variables. `None` without a key.
fn hosted_parts_from_env<'a>(
    get: impl Fn(&str) -> Option<&'a str>,
) -> Option<(String, Map<String, Value>, String)> {
    let key = get(KEY_ENV).map(str::trim).filter(|key| !key.is_empty())?;
    let url = get(URL_ENV)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_remote_mcp_url);
    let mut headers: Map<String, Value> = get(HEADERS_ENV)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    headers.retain(|name, value| !is_key_header(name) && value.is_string());
    Some((url, headers, key.to_string()))
}

/// The command and arguments that start the relay.
fn relay_command() -> (String, Vec<String>) {
    // A command must be there when the client starts it, and new enough to
    // know `relay`: the managed copy is put in place first. A unit test never
    // installs one.
    if !cfg!(test) {
        let _ = super::super::hooks::ensure_managed_binary_installed_quiet();
    }
    let (command, mut args) = resolved_command_and_args();
    args.push(COMMAND.to_string());
    (command, args)
}

// ---------------------------------------------------------------------------
// JSON server maps (Antigravity)
// ---------------------------------------------------------------------------

/// Whether a JSON entry is the relay: `relay` run by the ContextStream
/// binary, or by an entry that says setup manages it.
pub(crate) fn json_is_relay(server: &Value) -> bool {
    server
        .get("args")
        .and_then(Value::as_array)
        .and_then(|args| args.last())
        .and_then(Value::as_str)
        == Some(COMMAND)
        && (json_command_uses_contextstream_binary(server)
            || object_has_recognized_managed_version(server.get("env"), ENV_MANAGED_CONFIG_VERSION))
}

pub(crate) fn json_form(server: &Value) -> Form {
    if json_is_relay(server) {
        Form::Relay
    } else if server.get("command").is_none()
        && ["url", "serverUrl", "httpUrl"]
            .iter()
            .any(|field| server.get(*field).is_some())
    {
        Form::Hosted
    } else {
        Form::Other
    }
}

/// A hosted JSON entry's URL and headers, and its key when the file holds
/// it.
fn json_hosted_parts(server: &Value) -> Option<HostedParts> {
    if server.get("command").is_some() {
        return None;
    }
    let url = ["url", "serverUrl", "httpUrl"]
        .iter()
        .find_map(|field| server.get(*field).and_then(Value::as_str))?
        .trim()
        .to_string();
    if url.is_empty() {
        return None;
    }
    let headers: Vec<(String, String)> = server
        .get("headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let key = embedded_key(
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    Some(HostedParts { url, headers, key })
}

/// The relay entry for a hosted JSON entry. `None` when `server` is not a
/// hosted entry with its key in it.
pub(crate) fn json_to_relay(editor: &Editor, server: &Value) -> Option<Value> {
    let hosted = json_hosted_parts(server).filter(|hosted| hosted.key.is_some())?;
    json_relay_from(editor, server, &hosted)
}

/// `server` as the relay that sends what `hosted` holds.
fn json_relay_from(editor: &Editor, server: &Value, hosted: &HostedParts) -> Option<Value> {
    let mut relay = server.as_object()?.clone();
    for field in [
        "type",
        "url",
        "serverUrl",
        "httpUrl",
        "headers",
        "transport",
        "command",
        "args",
        "env",
    ] {
        relay.remove(field);
    }
    let (command, args) = relay_command();
    relay.insert("command".to_string(), json!(command));
    relay.insert("args".to_string(), json!(args));
    relay.insert(
        "env".to_string(),
        Value::Object(
            relay_env(hosted)
                .into_iter()
                .map(|(name, value)| (name, Value::String(value)))
                .collect(),
        ),
    );
    if let Some((field, value)) = editor.descriptor().local_type {
        relay.insert(field.to_string(), json!(value));
    }
    Some(Value::Object(relay))
}

/// The hosted entry a relay JSON entry stands for. `None` when `server` is
/// not the relay.
pub(crate) fn json_to_hosted(editor: &Editor, server: &Value) -> Option<Value> {
    if !json_is_relay(server) {
        return None;
    }
    let env = server.get("env").and_then(Value::as_object)?;
    let (url, mut headers, key) =
        hosted_parts_from_env(|name| env.get(name).and_then(Value::as_str))?;
    headers.insert(HEADER_API_KEY.to_string(), json!(key));
    let mut hosted = server.as_object()?.clone();
    for field in [
        "command",
        "args",
        "env",
        "type",
        "transport",
        "url",
        "serverUrl",
        "httpUrl",
        "headers",
    ] {
        hosted.remove(field);
    }
    if let Some((field, _)) = editor.descriptor().local_type {
        hosted.remove(field);
    }
    hosted.insert("type".to_string(), json!("http"));
    hosted.insert("url".to_string(), json!(url));
    hosted.insert("headers".to_string(), Value::Object(headers));
    Some(shape_remote_server_for_editor(
        editor,
        Value::Object(hosted),
    ))
}

/// `server` in the form `want` asks for (`was`: the form of the entry it
/// replaces). Anything but a hosted or relay entry stays as it is.
pub(super) fn json_in_form(editor: &Editor, server: &mut Value, want: Want, was: Form) {
    let converted = if relay_wanted(want, was) {
        json_to_relay(editor, server)
    } else {
        json_to_hosted(editor, server)
    };
    if let Some(converted) = converted {
        *server = converted;
    }
}

// ---------------------------------------------------------------------------
// Codex config.toml
// ---------------------------------------------------------------------------

fn toml_string_list(item: &Item, key: &str) -> Vec<String> {
    item.as_table_like()
        .and_then(|table| table.get(key))
        .and_then(Item::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn toml_string_table(item: &Item, key: &str) -> Vec<(String, String)> {
    item.as_table_like()
        .and_then(|table| table.get(key))
        .and_then(Item::as_table_like)
        .map(|table| {
            table
                .iter()
                .filter_map(|(name, value)| Some((name.to_string(), value.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a Codex entry is the relay.
pub(crate) fn codex_is_relay(item: &Item) -> bool {
    let Some(command) = toml_item_string(item, "command") else {
        return false;
    };
    let args = toml_string_list(item, "args");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    args.last() == Some(&COMMAND)
        && (command_and_args_use_contextstream_binary(command, &args)
            || toml_nested_string(item, "env", ENV_MANAGED_CONFIG_VERSION)
                .is_some_and(is_recognized_managed_config_version))
}

pub(crate) fn codex_form(item: &Item) -> Form {
    if codex_is_relay(item) {
        Form::Relay
    } else if toml_item_string(item, "command").is_none() && toml_item_string(item, "url").is_some()
    {
        Form::Hosted
    } else {
        Form::Other
    }
}

fn codex_hosted_parts(item: &Item) -> Option<HostedParts> {
    let table = item.as_table_like()?;
    // A key Codex reads from its own environment cannot reach the relay.
    if ["command", "bearer_token_env_var", "env_http_headers"]
        .iter()
        .any(|field| table.contains_key(field))
    {
        return None;
    }
    let url = toml_item_string(item, "url")?.trim().to_string();
    if url.is_empty() {
        return None;
    }
    let mut headers = toml_string_table(item, "http_headers");
    if headers.is_empty() {
        headers = toml_string_table(item, "headers");
    }
    let key = embedded_key(
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )?;
    Some(HostedParts {
        url,
        headers,
        key: Some(key),
    })
}

/// The relay entry for a hosted Codex entry. Every other key of the table
/// (a timeout, `enabled`) stays.
pub(crate) fn codex_to_relay(item: &Item) -> Option<Item> {
    let hosted = codex_hosted_parts(item)?;
    let mut table = item.as_table()?.clone();
    for field in [
        "url",
        "http_headers",
        "headers",
        "bearer_token_env_var",
        "env_http_headers",
        "command",
        "args",
        "env",
    ] {
        table.remove(field);
    }
    let (command, args) = relay_command();
    table.insert("command", toml_edit::value(command));
    table.insert("args", toml_edit::value(toml_edit::Array::from_iter(args)));
    let mut env = Table::new();
    for (name, value) in relay_env(&hosted) {
        env.insert(&name, toml_edit::value(value));
    }
    table.insert("env", Item::Table(env));
    Some(Item::Table(table))
}

/// The hosted entry a relay Codex entry stands for.
pub(crate) fn codex_to_hosted(item: &Item) -> Option<Item> {
    if !codex_is_relay(item) {
        return None;
    }
    let env = toml_string_table(item, "env");
    let (url, headers, key) = hosted_parts_from_env(|name| {
        env.iter()
            .find(|(env_name, _)| env_name == name)
            .map(|(_, value)| value.as_str())
    })?;
    let mut table = item.as_table()?.clone();
    for field in ["command", "args", "env", "url", "http_headers", "headers"] {
        table.remove(field);
    }
    let mut http_headers: std::collections::BTreeMap<String, String> = headers
        .into_iter()
        .filter_map(|(name, value)| Some((name, value.as_str()?.to_string())))
        .collect();
    http_headers.insert("Authorization".to_string(), format!("Bearer {key}"));
    table.insert("url", toml_edit::value(url));
    table.insert(
        "http_headers",
        toml_edit::value(
            http_headers
                .iter()
                .map(|(name, value)| (name.as_str(), toml_edit::Value::from(value.as_str())))
                .collect::<toml_edit::InlineTable>(),
        ),
    );
    Some(Item::Table(table))
}

fn codex_text_form(content: &str, path: &Path) -> Form {
    parse_codex_toml(content, path)
        .ok()
        .and_then(|document| contextstream_toml_item(&document).map(codex_form))
        .unwrap_or(Form::Other)
}

/// `content` with its ContextStream entry converted by `convert`, or `None`
/// when there is nothing to convert.
fn codex_text_converted(
    content: &str,
    path: &Path,
    convert: fn(&Item) -> Option<Item>,
) -> Result<Option<String>> {
    let mut document = parse_codex_toml(content, path)?;
    let Some(converted) = contextstream_toml_item(&document).and_then(convert) else {
        return Ok(None);
    };
    set_contextstream_toml_item(&mut document, converted)?;
    render_codex_toml(&document, content).map(Some)
}

/// `content` with a relay entry as the hosted entry it stands for, for
/// setup's own builders, and the form the entry had.
pub(super) fn codex_text_as_hosted(content: &str, path: &Path) -> Result<(String, Form)> {
    let form = codex_text_form(content, path);
    Ok(
        match codex_text_converted(content, path, codex_to_hosted)? {
            Some(hosted) => (hosted, form),
            None => (content.to_string(), form),
        },
    )
}

/// `content` with its ContextStream entry in the form `want` asks for.
pub(super) fn codex_text_in_form(
    content: &str,
    path: &Path,
    want: Want,
    was: Form,
) -> Result<String> {
    let convert = if relay_wanted(want, was) {
        codex_to_relay
    } else {
        codex_to_hosted
    };
    Ok(codex_text_converted(content, path, convert)?.unwrap_or_else(|| content.to_string()))
}

// ---------------------------------------------------------------------------
// A project's own entry (Antigravity's `.agents/mcp_config.json`)
// ---------------------------------------------------------------------------

/// The relay entry for a project's own config: what `server` (a hosted
/// entry) sends, with no key. `None` when `server` is not a hosted entry.
pub(crate) fn json_to_project_relay(editor: &Editor, server: &Value) -> Option<Value> {
    let mut hosted = json_hosted_parts(server)?;
    hosted.key = None;
    json_relay_from(editor, server, &hosted)
}

/// A project's own entry as setup's builders see it: for a relay entry, the
/// hosted entry it stands for (with no key: a project's relay holds none),
/// else the entry as it is.
pub(crate) fn project_json_as_hosted(editor: &Editor, server: &Value) -> Value {
    if !json_is_relay(server) {
        return server.clone();
    }
    let Some(env) = server.get("env").and_then(Value::as_object) else {
        return server.clone();
    };
    let get = |name: &str| env.get(name).and_then(Value::as_str);
    let url = get(URL_ENV)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_remote_mcp_url);
    let mut headers: Map<String, Value> = get(HEADERS_ENV)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    headers.retain(|name, value| !is_key_header(name) && value.is_string());
    let Some(mut hosted) = server.as_object().cloned() else {
        return server.clone();
    };
    for field in [
        "command",
        "args",
        "env",
        "type",
        "transport",
        "url",
        "serverUrl",
        "httpUrl",
        "headers",
    ] {
        hosted.remove(field);
    }
    if let Some((field, _)) = editor.descriptor().local_type {
        hosted.remove(field);
    }
    hosted.insert("type".to_string(), json!("http"));
    hosted.insert("url".to_string(), json!(url));
    hosted.insert("headers".to_string(), Value::Object(headers));
    shape_remote_server_for_editor(editor, Value::Object(hosted))
}

/// `server`, the entry setup built for a project's own config of `editor`
/// (`was`: the form of the entry it replaces), in the form this machine
/// needs: for a client the relay serves, while this machine uses off by
/// folder, the relay with no key in it. Anything else stays as it is, and
/// so does an entry in a file Git tracks (`tracked`, asked only when the
/// relay would be written): that file is the team's, and the relay is a
/// program of this machine.
pub(crate) fn project_json_in_form(
    editor: &Editor,
    server: &mut Value,
    was: Form,
    tracked: impl FnOnce() -> bool,
) {
    if !supports_relay(editor) || !relay_wanted(want(editor), was) || tracked() {
        return;
    }
    if let Some(relay) = json_to_project_relay(editor, server) {
        *server = relay;
    }
}

/// The form of `editor`'s global ContextStream entry on this machine, when
/// there is one setup manages.
pub(crate) fn global_form(editor: &Editor) -> Option<Form> {
    let path = match editor.descriptor().dialect {
        ConfigDialect::CodexToml => {
            dirs::home_dir().map(|home| home.join(".codex").join("config.toml"))?
        }
        _ => editor.mcp_config_path()?,
    };
    if !path.is_file() {
        return None;
    }
    if editor.descriptor().dialect == ConfigDialect::CodexToml {
        let raw = std::fs::read_to_string(&path).ok()?;
        let document = parse_codex_toml(&raw, &path).ok()?;
        let item = contextstream_toml_item(&document)?;
        return Some(codex_form(item));
    }
    let loaded = safe_edit::read_for_edit(&path, mcp_json_dialect(editor, &path)).ok()?;
    let server = server_map(&loaded.value, &server_map_path(editor))?.get("contextstream")?;
    Some(json_form(server))
}

// ---------------------------------------------------------------------------
// Telling the person
// ---------------------------------------------------------------------------

/// Entries whose form a write changed (hosted to relay, or back), with the
/// form they have now, until a command says so.
static FORM_CHANGES: Mutex<Vec<(Editor, Form)>> = Mutex::new(Vec::new());

/// Note that a write took `editor`'s entry from `was` to `now`.
pub(super) fn note_form_change(editor: &Editor, was: Form, now: Form) {
    let changed = matches!(
        (was, now),
        (Form::Hosted, Form::Relay) | (Form::Relay, Form::Hosted)
    );
    if !changed || safe_edit::is_dry_run() {
        return;
    }
    let mut changes = FORM_CHANGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    changes.retain(|(seen, _)| seen != editor);
    changes.push((*editor, now));
}

/// The one line about the entries writes changed since it was last asked
/// for, taken.
pub(crate) fn take_new_session_line() -> Option<String> {
    let changes = std::mem::take(
        &mut *FORM_CHANGES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    new_session_line(&changes)
}

/// One line that names the clients that need a new session, and why.
pub(crate) fn new_session_line(changes: &[(Editor, Form)]) -> Option<String> {
    let names: Vec<&str> = changes
        .iter()
        .map(|(editor, _)| editor.display_name())
        .collect();
    let names = match names.as_slice() {
        [] => return None,
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    let why = if changes.iter().all(|(_, form)| *form == Form::Relay) {
        "ContextStream there now stays off in the folders that are off on this machine"
    } else if changes.iter().all(|(_, form)| *form == Form::Hosted) {
        "no folder is off on this machine now, so ContextStream there connects to the hosted server directly again"
    } else {
        "ContextStream's entry there changed"
    };
    Some(format!("Start a new {names} session: {why}."))
}

// ---------------------------------------------------------------------------
// Refresh
// ---------------------------------------------------------------------------

/// Bring the global entries setup wrote for the clients the relay serves to
/// the form this machine needs now: after `on`, `off`, `configure --active`,
/// and when this machine starts or stops following the account's choice.
/// Only an entry that is there and is ContextStream's changes; nothing is
/// created. Returns the clients whose entry changed, with its form now.
pub(crate) fn refresh() -> Vec<(Editor, Form)> {
    let context = ActiveContext::from_process();
    let mut changed = Vec::new();
    for editor in Editor::all() {
        if !supports_relay(editor) {
            continue;
        }
        let want = want_in(editor, &context);
        if want == Want::Keep {
            continue;
        }
        let result = match editor.descriptor().dialect {
            ConfigDialect::CodexToml => refresh_codex(want),
            _ => refresh_json(editor, want),
        };
        match result {
            Ok(Some(form)) => changed.push((*editor, form)),
            Ok(None) => {}
            Err(error) => tracing::debug!(
                %error,
                editor = editor.id(),
                "the relay entry could not be brought up to date"
            ),
        }
    }
    changed
}

fn refresh_json(editor: &Editor, want: Want) -> Result<Option<Form>> {
    let Some(path) = editor.mcp_config_path() else {
        return Ok(None);
    };
    if !path.is_file() {
        return Ok(None);
    }
    let loaded = safe_edit::read_for_edit(&path, mcp_json_dialect(editor, &path))?;
    let server_path = server_map_path(editor);
    let Some(server) =
        server_map(&loaded.value, &server_path).and_then(|map| map.get("contextstream"))
    else {
        return Ok(None);
    };
    if !json_like_server_is_contextstream_managed(server) {
        return Ok(None);
    }
    let converted = match want {
        Want::Relay => json_to_relay(editor, server),
        Want::Hosted => json_to_hosted(editor, server),
        Want::Keep => None,
    };
    let Some(converted) = converted else {
        return Ok(None);
    };
    let form = json_form(&converted);
    let mut config = loaded.value.clone();
    insert_contextstream_server(&mut config, &server_path, converted)?;
    commit_mcp_config(editor, &path, &loaded, &config, &[])?;
    Ok(Some(form))
}

fn refresh_codex(want: Want) -> Result<Option<Form>> {
    let Some(path) = dirs::home_dir().map(|home| home.join(".codex").join("config.toml")) else {
        return Ok(None);
    };
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("Could not read Codex config {}", path.display()))?;
    let document = parse_codex_toml(&raw, &path)?;
    if !contextstream_toml_item(&document).is_some_and(toml_item_is_contextstream_managed) {
        return Ok(None);
    }
    let convert = match want {
        Want::Relay => codex_to_relay,
        Want::Hosted => codex_to_hosted,
        Want::Keep => return Ok(None),
    };
    let Some(converted) = codex_text_converted(&raw, &path, convert)? else {
        return Ok(None);
    };
    let form = codex_text_form(&converted, &path);
    safe_edit::write_private_text(&path, &converted, Some(&raw), true)?;
    Ok(Some(form))
}

/// [`refresh`], and the one line for the person when an entry changed.
pub(crate) fn refresh_line() -> Option<String> {
    new_session_line(&refresh())
}

/// [`refresh_line`], printed. For the commands a person runs (`off`,
/// `configure --active`).
pub(crate) fn refresh_and_say() {
    if let Some(line) = refresh_line() {
        println!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosted_json() -> Value {
        json!({
            "serverUrl": "https://mcp.contextstream.io/mcp?default_context_mode=fast",
            "headers": {
                "X-ContextStream-API-Key": "cs_test_key",
                "X-ContextStream-Client": "antigravity",
                "X-ContextStream-Managed-Config-Version": "2",
                "X-ContextStream-Teaching-Version": "t1",
                "X-ContextStream-Installation-Id": "11111111-1111-4111-8111-111111111111",
                "X-ContextStream-Toolset": "complete"
            },
            "disabled": false
        })
    }

    #[test]
    fn a_hosted_json_entry_and_its_relay_make_each_other() {
        let hosted = hosted_json();
        assert_eq!(json_form(&hosted), Form::Hosted);
        let relay = json_to_relay(&Editor::Antigravity, &hosted).expect("relay");
        assert_eq!(json_form(&relay), Form::Relay);
        assert!(json_is_relay(&relay));
        assert_eq!(relay["args"].as_array().unwrap().last().unwrap(), "relay");
        assert_eq!(relay["disabled"], false);
        assert!(relay.get("serverUrl").is_none() && relay.get("headers").is_none());
        let env = relay["env"].as_object().unwrap();
        assert_eq!(env[KEY_ENV], "cs_test_key");
        assert_eq!(
            env[URL_ENV],
            "https://mcp.contextstream.io/mcp?default_context_mode=fast"
        );
        // The identity is there for doctor; the key is not among the headers.
        assert_eq!(env[ENV_CLIENT_NAME], "antigravity");
        assert_eq!(env[ENV_MANAGED_CONFIG_VERSION], "2");
        let headers: Value = serde_json::from_str(env[HEADERS_ENV].as_str().unwrap()).unwrap();
        assert!(headers.get("X-ContextStream-API-Key").is_none());
        assert_eq!(headers["X-ContextStream-Toolset"], "complete");
        assert!(json_like_server_is_contextstream_managed(&relay));

        let back = json_to_hosted(&Editor::Antigravity, &relay).expect("hosted");
        assert_eq!(back, hosted);
        // Nothing to make from the wrong form.
        assert!(json_to_relay(&Editor::Antigravity, &relay).is_none());
        assert!(json_to_hosted(&Editor::Antigravity, &hosted).is_none());
    }

    #[test]
    fn a_hosted_entry_without_its_key_in_it_stays_hosted() {
        let mut by_reference = hosted_json();
        by_reference["headers"]["X-ContextStream-API-Key"] = json!("${env:CONTEXTSTREAM_API_KEY}");
        assert!(json_to_relay(&Editor::Antigravity, &by_reference).is_none());
        let mut entry = by_reference.clone();
        json_in_form(&Editor::Antigravity, &mut entry, Want::Relay, Form::Hosted);
        assert_eq!(entry, by_reference);
    }

    #[test]
    fn keep_keeps_the_form_the_entry_had() {
        let mut entry = hosted_json();
        json_in_form(&Editor::Antigravity, &mut entry, Want::Keep, Form::Relay);
        assert_eq!(json_form(&entry), Form::Relay);
        json_in_form(&Editor::Antigravity, &mut entry, Want::Keep, Form::Hosted);
        assert_eq!(json_form(&entry), Form::Hosted);
    }

    const HOSTED_CODEX: &str = r#"model = "gpt"

# ContextStream MCP Server Configuration
[mcp_servers.contextstream]
url = "https://mcp.contextstream.io/mcp?default_context_mode=fast"
startup_timeout_sec = 20
http_headers = { "Authorization" = "Bearer cs_test_key", "X-ContextStream-Client" = "codex", "X-ContextStream-Managed-Config-Version" = "2", "X-ContextStream-Teaching-Version" = "t1", "X-ContextStream-Installation-Id" = "11111111-1111-4111-8111-111111111111", "X-ContextStream-Toolset" = "complete" }

[mcp_servers.other]
command = "other"
"#;

    #[test]
    fn a_hosted_codex_entry_and_its_relay_make_each_other() {
        let path = Path::new("/nonexistent/.codex/config.toml");
        let relay = codex_text_in_form(HOSTED_CODEX, path, Want::Relay, Form::Hosted).unwrap();
        let document = parse_codex_toml(&relay, path).unwrap();
        let item = contextstream_toml_item(&document).unwrap();
        assert_eq!(codex_form(item), Form::Relay);
        assert!(toml_item_is_contextstream_managed(item));
        assert_eq!(
            toml_nested_string(item, "env", KEY_ENV),
            Some("cs_test_key")
        );
        assert_eq!(
            toml_nested_string(item, "env", ENV_CLIENT_NAME),
            Some("codex")
        );
        assert_eq!(
            toml_item_string(item, "url"),
            None,
            "the relay entry has no url"
        );
        // What else the person put in the table stays; other servers too.
        assert!(relay.contains("startup_timeout_sec = 20"));
        assert!(relay.contains("[mcp_servers.other]"));
        assert!(relay.starts_with("model = \"gpt\"\n\n# ContextStream MCP Server Configuration\n"));
        assert_eq!(
            super::super::embedded_codex_toml_api_keys(item),
            ["cs_test_key"]
        );

        let (hosted, was) = codex_text_as_hosted(&relay, path).unwrap();
        assert_eq!(was, Form::Relay);
        let document = parse_codex_toml(&hosted, path).unwrap();
        let item = contextstream_toml_item(&document).unwrap();
        assert_eq!(codex_form(item), Form::Hosted);
        assert_eq!(
            toml_nested_string(item, "http_headers", "Authorization"),
            Some("Bearer cs_test_key")
        );
        assert_eq!(
            toml_nested_string(item, "http_headers", "X-ContextStream-Toolset"),
            Some("complete")
        );
        assert!(hosted.contains("startup_timeout_sec = 20"));
        // Setup's own hosted builder reads it as it read the hosted entry.
        assert_eq!(codex_contextstream_section_uses_remote(&hosted), Some(true));
    }

    #[test]
    fn a_codex_key_read_from_codexs_environment_stays_hosted() {
        let by_variable = HOSTED_CODEX.replace(
            "startup_timeout_sec = 20",
            "bearer_token_env_var = \"CONTEXTSTREAM_API_KEY\"",
        );
        let path = Path::new("/nonexistent/.codex/config.toml");
        let unchanged = codex_text_in_form(&by_variable, path, Want::Relay, Form::Hosted).unwrap();
        assert_eq!(unchanged, by_variable);
    }

    #[test]
    fn only_clients_known_to_tell_their_folder_get_the_relay() {
        for editor in Editor::all() {
            assert_eq!(
                supports_relay(editor),
                matches!(editor, Editor::Codex | Editor::Antigravity),
                "{}",
                editor.id()
            );
        }
    }

    #[test]
    fn the_relay_is_wanted_where_off_by_folder_is_in_use() {
        let temp = tempfile::tempdir().unwrap();
        let context = ActiveContext {
            env_value: None,
            home: Some(temp.path().to_path_buf()),
        };
        let dir = context.contextstream_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let list = context.active_file_path().unwrap();
        assert_eq!(want_in(&Editor::Codex, &context), Want::Hosted);
        std::fs::write(&list, r#"{"version":1,"active":"projects"}"#).unwrap();
        assert_eq!(want_in(&Editor::Codex, &context), Want::Relay);
        assert_eq!(want_in(&Editor::Antigravity, &context), Want::Relay);
        // A client that does not tell its folder keeps the hosted entry.
        assert_eq!(want_in(&Editor::Cursor, &context), Want::Hosted);
        std::fs::write(&list, "{ not json").unwrap();
        assert_eq!(want_in(&Editor::Codex, &context), Want::Keep);
    }

    #[test]
    fn the_line_names_every_client_that_needs_a_new_session() {
        assert_eq!(new_session_line(&[]), None);
        let codex = Editor::Codex.display_name();
        let antigravity = Editor::Antigravity.display_name();
        assert_eq!(
            new_session_line(&[(Editor::Codex, Form::Relay)]).unwrap(),
            format!(
                "Start a new {codex} session: ContextStream there now stays off in the folders \
                 that are off on this machine."
            )
        );
        let both = new_session_line(&[
            (Editor::Codex, Form::Hosted),
            (Editor::Antigravity, Form::Hosted),
        ])
        .unwrap();
        assert!(
            both.starts_with(&format!(
                "Start a new {codex} and {antigravity} session: no folder is off"
            )),
            "{both}"
        );
    }
}
