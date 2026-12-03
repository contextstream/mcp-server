//! Setup for the clients whose two ContextStream hooks hand a session its
//! context, one when it starts and one with each message: Factory Droid,
//! GitHub Copilot CLI, Gemini CLI, Qwen Code and Kimi Code.
//!
//! Where each client reads its hooks, measured with the client's own binary
//! on 2026-12-03 (Droid 1.26.0, Copilot CLI 1.0.119, Gemini CLI 0.72.0, Qwen
//! Code 0.29.3, Kimi Code 2.9.0):
//!
//! - **Droid**: `hooks` in `~/.factory/settings.json`, in Claude Code's
//!   layout, `timeout` in seconds. An event that `~/.factory/hooks.json`
//!   defines (or `~/.factory/hooks/hooks.json` while there is no
//!   `hooks.json`) replaces the same event in the settings file, so a hook
//!   for that event has to be in that file.
//! - **Qwen Code**: `hooks` in `~/.qwen/settings.json`, the same layout,
//!   `timeout` in seconds. With the 60 second default a hook that hangs
//!   fails the person's message, so the timeout is always written.
//! - **Gemini CLI**: `hooks` in `~/.gemini/settings.json`, the same layout
//!   with `timeout` in milliseconds and the per-message event named
//!   `BeforeAgent`.
//! - **Copilot CLI**: every `*.json` file in `~/.copilot/hooks/`, so the
//!   hooks get a file of their own there. A handler with `exec` and `args`
//!   is started with no shell.
//! - **Kimi Code**: `[[hooks]]` tables in `~/.kimi-code/config.toml` with
//!   only `event`, `matcher`, `command` and `timeout`. One entry with another
//!   key turns every hook off.
//!
//! None of them asks a person to approve a hook from their own settings.
//! Setup and doctor read and write these files and never start the client.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use super::editors::Editor;
use super::hooks::{self, MANAGED_HOOK_ARGUMENT};
use super::safe_edit;
use crate::hook_handlers::host::{HookHost, HostEvent};

type JsonMap = serde_json::Map<String, Value>;

/// Seconds a hook may take before its client gives up on it and goes on
/// without its text. The hook ends itself before that
/// ([`HostEvent::timeout_secs`]).
pub(super) const fn timeout_secs(event: HostEvent) -> u64 {
    event.timeout_secs()
}

/// What doctor reports about a client's hooks.
pub(super) struct HookCheck {
    /// The file setup writes the hooks into.
    pub path: PathBuf,
    /// How many current hooks the client runs, or what is wrong.
    pub outcome: Checked,
}

/// What is wrong with a client's hooks.
#[derive(Debug)]
pub(super) struct HookProblem {
    pub detail: String,
    /// What the person does about it, where running setup again changes
    /// nothing: a switch of the client's, or an entry of the person's own,
    /// that setup leaves alone.
    pub fix: Option<String>,
}

impl From<String> for HookProblem {
    fn from(detail: String) -> Self {
        Self { detail, fix: None }
    }
}

type Checked = std::result::Result<usize, HookProblem>;

fn missing_file() -> HookProblem {
    "hooks file missing".to_string().into()
}

/// The file setup writes `editor`'s hooks into, when it is one of these
/// clients.
pub(super) fn config_path(editor: &Editor) -> Option<PathBuf> {
    path_for(HookHost::for_editor(editor)?)
}

fn path_for(host: HookHost) -> Option<PathBuf> {
    let mcp = host.editor().mcp_config_path()?;
    let dir = mcp.parent()?.to_path_buf();
    Some(match host {
        HookHost::Droid => dir.join("settings.json"),
        // Their MCP servers and their hooks share one settings file.
        HookHost::Qwen | HookHost::Gemini => mcp,
        HookHost::Copilot => dir.join("hooks").join("contextstream.json"),
        HookHost::Kimi => dir.join("config.toml"),
    })
}

fn required_path(host: HookHost) -> Result<PathBuf> {
    path_for(host).ok_or_else(|| {
        anyhow!(
            "Could not determine where {} keeps its hooks",
            host.editor().display_name()
        )
    })
}

/// Install `editor`'s two hooks. `None` when it is not one of these clients.
/// The note is something the person has to know for the hooks to run, and
/// comes only when the install changed a file.
pub(super) fn install(editor: &Editor) -> Option<Result<Option<String>>> {
    let host = HookHost::for_editor(editor)?;
    Some(install_for(host))
}

fn install_for(host: HookHost) -> Result<Option<String>> {
    let path = required_path(host)?;
    let binary = hooks::find_binary_path();
    let changed = match host {
        HookHost::Droid | HookHost::Qwen | HookHost::Gemini => {
            install_in_settings(host, &path, &binary)?
        }
        HookHost::Copilot => install_own_file(host, &path, &binary)?,
        HookHost::Kimi => install_in_toml(host, &path, &binary)?,
    };
    // Something of the person's own that keeps the hooks just written from
    // running is said every time, not only when a file changed.
    if host == HookHost::Kimi {
        if let Some(rejected) = kimi_rejected_key_in(&path) {
            return Ok(Some(format!(
                "{}. To let the hooks run, {}.",
                rejected.detail(host.editor().display_name()),
                rejected.fix(&path)
            )));
        }
    }
    Ok(if changed {
        after_install_note(host).map(str::to_string)
    } else {
        None
    })
}

/// What has to hold on the person's side for the hooks just written to run.
const fn after_install_note(host: HookHost) -> Option<&'static str> {
    match host {
        HookHost::Gemini => Some(
            "Gemini CLI runs hooks only in a folder you have trusted: answer \"Trust folder\" when it asks.",
        ),
        HookHost::Kimi => Some(
            "Kimi Code hands a hook's text to the model from version 2.9.0 on.",
        ),
        HookHost::Copilot => Some(
            "Copilot CLI hands the per-message hook's text to the model from version 1.0.65 on.",
        ),
        HookHost::Droid | HookHost::Qwen => None,
    }
}

/// Remove `editor`'s hooks. `None` when it is not one of these clients.
pub(super) fn uninstall(editor: &Editor) -> Option<Result<()>> {
    let host = HookHost::for_editor(editor)?;
    Some(uninstall_for(host))
}

fn uninstall_for(host: HookHost) -> Result<()> {
    let Some(path) = path_for(host) else {
        return Ok(());
    };
    match host {
        HookHost::Droid | HookHost::Qwen | HookHost::Gemini => uninstall_from_settings(host, &path),
        HookHost::Copilot => uninstall_own_file(&path),
        HookHost::Kimi => uninstall_from_toml(host, &path),
    }
}

/// Whether `editor` runs both hooks in the form this version writes. `None`
/// when it is not one of these clients.
pub(super) fn check(editor: &Editor) -> Option<HookCheck> {
    let host = HookHost::for_editor(editor)?;
    let path = path_for(host)?;
    let outcome = match host {
        HookHost::Droid | HookHost::Qwen | HookHost::Gemini => check_settings(host, &path),
        HookHost::Copilot => check_own_file(host, &path),
        HookHost::Kimi => check_toml(host, &path),
    };
    Some(HookCheck { path, outcome })
}

// ============================================================================
// The handler each client runs
// ============================================================================

/// The name Gemini CLI shows for a hook, and the one a person turns it off
/// by (`hooksConfig.disabled`).
fn gemini_hook_label(event: HostEvent) -> String {
    format!("contextstream-{}", event.shared_hook_name())
}

/// The arguments every one of these hooks runs with.
fn hook_args(host: HookHost, event: HostEvent) -> Vec<String> {
    vec![
        "hook".to_string(),
        host.hook_name(event),
        MANAGED_HOOK_ARGUMENT.to_string(),
    ]
}

/// The program of a handler that is started with no shell.
fn exec_program(binary: &str, windows: bool) -> String {
    if windows {
        super::codex_hooks::normalize_windows_executable_path(binary)
    } else {
        binary.to_string()
    }
}

/// The shell command of a hook.
///
/// Where a POSIX shell runs it, it ends with the guard that answers `{}`
/// when the helper is gone or fails: the shell would otherwise exit with 127
/// and a "No such file" line, and Gemini CLI refuses the person's message
/// for a hook that exits with anything but 0 or 1 and prints text. A person
/// who deleted `~/.contextstream` without running `uninstall` would be shut
/// out of their own client.
fn shell_command(binary: &str, hook_name: &str, windows: bool) -> String {
    let command = hooks::hook_command_for_platform(binary, hook_name, windows);
    if windows {
        command
    } else {
        format!("{command} {}", hooks::QUIET_HOOK_GUARD)
    }
}

/// One JSON hook handler for `host`'s `event`.
///
/// What runs a `command` string differs by client and by system, and so does
/// the form that survives it:
/// - Droid: `/bin/sh -c`, and `cmd.exe /d /s /c` on Windows, where it wraps a
///   command that starts with a quote in one more pair. `args` is refused.
/// - Qwen Code: `bash -c`; on Windows Git Bash, PowerShell or cmd, whichever
///   it finds, which no one string suits. With `args` it starts the program
///   with no shell, so that is the Windows form.
/// - Gemini CLI: `bash -c`; on Windows always PowerShell, where a quoted path
///   is a string until `&` calls it.
/// - Copilot CLI: `exec` and `args` start the program with no shell on every
///   system.
fn json_handler(host: HookHost, event: HostEvent, binary: &str, windows: bool) -> Value {
    let name = host.hook_name(event);
    let secs = timeout_secs(event);
    match host {
        HookHost::Qwen if windows => json!({
            "type": "command",
            "command": exec_program(binary, windows),
            "args": hook_args(host, event),
            "timeout": secs,
        }),
        HookHost::Droid | HookHost::Qwen | HookHost::Kimi => json!({
            "type": "command",
            "command": shell_command(binary, &name, windows),
            "timeout": secs,
        }),
        HookHost::Gemini if windows => json!({
            "name": gemini_hook_label(event),
            "type": "command",
            "command": hooks::cursor_hook_command_for_platform(binary, &name, windows),
            "timeout": secs * 1000,
        }),
        HookHost::Gemini => json!({
            "name": gemini_hook_label(event),
            "type": "command",
            "command": shell_command(binary, &name, windows),
            "timeout": secs * 1000,
        }),
        HookHost::Copilot => json!({
            "type": "command",
            "exec": exec_program(binary, windows),
            "args": hook_args(host, event),
            "timeoutSec": secs,
        }),
    }
}

/// The hook a handler with `exec` and `args` runs, when it is one of ours.
fn exec_key_hook_name(handler: &Value) -> Option<&str> {
    let object = handler.as_object()?;
    if object.get("exec")?.as_str()?.trim().is_empty() {
        return None;
    }
    match object.get("args")?.as_array()?.as_slice() {
        [hook, name, marker]
            if hook.as_str() == Some("hook") && marker.as_str() == Some(MANAGED_HOOK_ARGUMENT) =>
        {
            name.as_str()
        }
        _ => None,
    }
}

/// Whether a handler is ContextStream's, in any form a release wrote.
fn is_ours(handler: &Value) -> bool {
    hooks::is_owned_handler(handler) || exec_key_hook_name(handler).is_some()
}

/// Whether `handler` is the one this version writes for `host`'s `event`,
/// whichever binary it runs.
fn is_current(host: HookHost, event: HostEvent, handler: &Value) -> bool {
    let expected = json_handler(host, event, "contextstream-mcp", cfg!(windows));
    let (Some(expected), Some(found)) = (expected.as_object(), handler.as_object()) else {
        return false;
    };
    if found.len() != expected.len() {
        return false;
    }
    let name = host.hook_name(event);
    expected.iter().all(|(key, want)| {
        let have = found.get(key);
        match key.as_str() {
            // The program of a handler that is started with no shell.
            "exec" => have
                .and_then(Value::as_str)
                .is_some_and(|program| !program.trim().is_empty()),
            "command" if expected.contains_key("args") => have
                .and_then(Value::as_str)
                .is_some_and(|program| !program.trim().is_empty()),
            "command" => {
                have.and_then(Value::as_str)
                    .and_then(hooks::current_managed_hook_name)
                    == Some(name.as_str())
            }
            _ => have == Some(want),
        }
    })
}

// ============================================================================
// Hooks under `hooks` in a settings file (Droid, Qwen Code, Gemini CLI)
// ============================================================================

/// Droid's other hooks files beside its settings: `hooks.json`, and
/// `hooks/hooks.json`, which Droid reads only while there is no `hooks.json`.
/// Each is the hooks object itself, keyed by event.
fn droid_hooks_files(dir: &Path) -> [PathBuf; 2] {
    [dir.join("hooks.json"), dir.join("hooks").join("hooks.json")]
}

/// The one of them Droid reads now.
fn droid_hooks_file(dir: &Path) -> Option<PathBuf> {
    droid_hooks_files(dir)
        .into_iter()
        .find(|path| path.exists())
}

/// A hooks file keyed by event at its top level.
struct EventsFile {
    path: PathBuf,
    loaded: safe_edit::LoadedConfig,
    events: JsonMap,
}

impl EventsFile {
    fn load(path: PathBuf) -> Result<Self> {
        let loaded = safe_edit::read_for_edit(&path, safe_edit::JsonDialect::Strict)?;
        hooks::warn_on_nonstandard_syntax(&loaded, &path);
        let events = loaded.value.as_object().cloned().unwrap_or_default();
        Ok(Self {
            path,
            loaded,
            events,
        })
    }

    /// Write the events back when they changed. The file stays even when it
    /// is left empty: setup never made it.
    fn commit(&self) -> Result<bool> {
        let updated = Value::Object(self.events.clone());
        if updated == self.loaded.value {
            return Ok(false);
        }
        let removed: Vec<&str> = self
            .loaded
            .value
            .as_object()
            .into_iter()
            .flat_map(|root| root.keys())
            .filter(|key| !self.events.contains_key(key.as_str()))
            .map(String::as_str)
            .collect();
        safe_edit::commit_with_removals(&self.path, &self.loaded, &updated, &removed)
    }
}

/// The hooks file that decides, for the events it defines, what `host` runs
/// instead of its settings file.
fn overriding_events_file(host: HookHost, settings: &Path) -> Result<Option<EventsFile>> {
    if host != HookHost::Droid {
        return Ok(None);
    }
    settings
        .parent()
        .and_then(droid_hooks_file)
        .map(EventsFile::load)
        .transpose()
}

fn add_group(events: &mut JsonMap, event: &str, group: Value, path: &Path) -> Result<()> {
    match events.get_mut(event) {
        Some(Value::Array(groups)) => groups.push(group),
        Some(_) => bail!(
            "Refusing to modify {}: hook event \"{event}\" is not an array.",
            path.display()
        ),
        None => {
            events.insert(event.to_string(), Value::Array(vec![group]));
        }
    }
    Ok(())
}

/// The settings document with both hooks in it, each where `host` runs it
/// from: an event the overriding file defines gets its hook there.
fn settings_with_hooks(
    host: HookHost,
    loaded: &safe_edit::LoadedConfig,
    path: &Path,
    mut overriding: Option<(&mut JsonMap, &Path)>,
    binary: &str,
) -> Result<Value> {
    let mut in_settings = hooks::hooks_object_of(loaded, path)?;
    hooks::strip_contextstream_hook_entries(&mut in_settings);
    if let Some((events, _)) = overriding.as_mut() {
        hooks::strip_contextstream_hook_entries(events);
    }

    for event in HostEvent::ALL {
        let name = host.event_name(event);
        // No matcher: every start (new, resumed, cleared) and every message.
        let group = json!({ "hooks": [json_handler(host, event, binary, cfg!(windows))] });
        match overriding.as_mut() {
            Some((events, file)) if events.contains_key(name) => {
                add_group(events, name, group, file)?
            }
            _ => add_group(&mut in_settings, name, group, path)?,
        }
    }

    let mut updated = loaded.value.clone();
    if !in_settings.is_empty() || loaded.value.get("hooks").is_some() {
        updated["hooks"] = Value::Object(in_settings);
    }
    Ok(updated)
}

fn install_in_settings(host: HookHost, path: &Path, binary: &str) -> Result<bool> {
    let loaded = safe_edit::read_for_edit(path, safe_edit::JsonDialect::Strict)?;
    hooks::warn_on_nonstandard_syntax(&loaded, path);
    let mut overriding = overriding_events_file(host, path)?;
    let updated = settings_with_hooks(
        host,
        &loaded,
        path,
        overriding
            .as_mut()
            .map(|file| (&mut file.events, file.path.as_path())),
        binary,
    )?;

    let mut changed = false;
    if let Some(file) = &overriding {
        changed |= file.commit()?;
    }
    if updated != loaded.value {
        changed |= safe_edit::commit(path, &loaded, &updated)?;
    }
    Ok(changed)
}

fn uninstall_from_settings(host: HookHost, path: &Path) -> Result<()> {
    if path.exists() {
        let loaded = safe_edit::read_for_edit(path, safe_edit::JsonDialect::Strict)?;
        // What the install would have written from the file as it was before
        // setup: when that is the file as it is now, the old one goes back
        // byte for byte.
        let overriding = overriding_events_file(host, path)?;
        let binary = hooks::find_binary_path();
        let restored = hooks::try_restore_exact_hook_backup(path, &loaded, |backup| {
            let mut events = overriding.as_ref().map(|file| file.events.clone());
            settings_with_hooks(
                host,
                backup,
                path,
                events
                    .as_mut()
                    .zip(overriding.as_ref().map(|file| file.path.as_path())),
                &binary,
            )
        })?;
        if !restored {
            remove_from_settings(path, &loaded)?;
        }
    }
    if host == HookHost::Droid {
        let binary = hooks::find_binary_path();
        for file in path.parent().map(droid_hooks_files).into_iter().flatten() {
            if file.exists() {
                let mut file = EventsFile::load(file)?;
                // The same proof as for the settings file: the person's file
                // from before setup goes back byte for byte, and its copy
                // goes, when the file is still what setup made of that copy.
                let restored =
                    hooks::try_restore_exact_hook_backup(&file.path, &file.loaded, |backup| {
                        events_file_with_hooks(host, backup, &file.path, &binary)
                    })?;
                if !restored {
                    hooks::strip_contextstream_hook_entries(&mut file.events);
                    file.commit()?;
                }
            }
        }
    }
    Ok(())
}

/// What the install makes of an overriding hooks file: a hook of ours under
/// each event the file defines.
fn events_file_with_hooks(
    host: HookHost,
    loaded: &safe_edit::LoadedConfig,
    path: &Path,
    binary: &str,
) -> Result<Value> {
    let mut events = loaded.value.as_object().cloned().unwrap_or_default();
    hooks::strip_contextstream_hook_entries(&mut events);
    for event in HostEvent::ALL {
        let name = host.event_name(event);
        if events.contains_key(name) {
            let group = json!({ "hooks": [json_handler(host, event, binary, cfg!(windows))] });
            add_group(&mut events, name, group, path)?;
        }
    }
    Ok(Value::Object(events))
}

/// Take only ContextStream's handlers out of a settings file, and the file
/// itself when nothing but them was in it.
fn remove_from_settings(path: &Path, loaded: &safe_edit::LoadedConfig) -> Result<()> {
    let backup_path = safe_edit::backup_path(path)?;
    let backup = safe_edit::read_recovery_for_edit(&backup_path, safe_edit::JsonDialect::Strict)?;
    let backup_is_ours = backup.as_ref().is_some_and(hooks::settings_hold_only_hooks);
    let remove_file_and_backup = |backup: Option<safe_edit::LoadedConfig>| -> Result<()> {
        safe_edit::remove_owned_file_if_unchanged(path, &loaded.raw)?;
        if let Some(backup) = backup.filter(|_| backup_is_ours) {
            safe_edit::remove_owned_file_if_unchanged(&backup_path, &backup.raw)?;
        }
        Ok(())
    };

    if hooks::settings_hold_only_hooks(loaded) && (backup.is_none() || backup_is_ours) {
        return remove_file_and_backup(backup);
    }

    let Some(Value::Object(mut in_settings)) = loaded.value.get("hooks").cloned() else {
        return Ok(());
    };
    if !hooks::contains_owned_hook_command(&Value::Object(in_settings.clone())) {
        return Ok(());
    }
    hooks::strip_contextstream_hook_entries(&mut in_settings);

    let mut updated = loaded.value.clone();
    let mut removed_keys: Vec<&str> = Vec::new();
    let backup_had_hooks = backup
        .as_ref()
        .is_some_and(|backup| !backup_is_ours && backup.value.get("hooks").is_some());
    if in_settings.is_empty() && !backup_had_hooks {
        if let Some(root) = updated.as_object_mut() {
            root.remove("hooks");
            removed_keys.push("hooks");
        }
    } else {
        updated["hooks"] = Value::Object(in_settings);
    }

    if updated.as_object().is_some_and(JsonMap::is_empty) && (backup.is_none() || backup_is_ours) {
        return remove_file_and_backup(backup);
    }
    if updated != loaded.value {
        safe_edit::commit_with_removals(path, loaded, &updated, &removed_keys)?;
    }
    Ok(())
}

/// A JSON file as doctor reads it: `None` when there is none.
fn read_json(path: &Path) -> std::result::Result<Option<Value>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let loaded = safe_edit::read_for_edit(path, safe_edit::JsonDialect::Strict)
        .map_err(|error| format!("{} does not parse: {error}", path.display()))?;
    Ok(Some(loaded.value))
}

/// ContextStream's handlers under `event`, in Claude Code's layout of groups.
fn ours_in_groups<'a>(events: &'a JsonMap, event: &str) -> Vec<&'a Value> {
    events
        .get(event)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| group.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter(|handler| is_ours(handler))
        .collect()
}

/// Why none of `host`'s hooks runs although they are installed, and what
/// the person does about it: the switch is theirs, setup leaves it alone.
fn switched_off(
    host: HookHost,
    path: &Path,
    settings: Option<&Value>,
    overriding: Option<(&Path, &JsonMap)>,
) -> Option<HookProblem> {
    let client = host.editor().display_name();
    let is_true = |value: Option<&Value>| value.and_then(Value::as_bool) == Some(true);
    let off = |key: &str, fix: String| HookProblem {
        detail: format!("{client}'s hooks are switched off (\"{key}\"), so none runs"),
        fix: Some(fix),
    };
    match host {
        HookHost::Droid => {
            let file = if is_true(settings.and_then(|doc| doc.pointer("/hooks/hooksDisabled"))) {
                Some(path)
            } else {
                overriding
                    .filter(|(_, events)| is_true(events.get("hooksDisabled")))
                    .map(|(file, _)| file)
            };
            file.map(|file| {
                off(
                    "hooksDisabled",
                    format!("set \"hooksDisabled\" to false in {}", file.display()),
                )
            })
        }
        HookHost::Qwen => is_true(settings.and_then(|doc| doc.get("disableAllHooks"))).then(|| {
            off(
                "disableAllHooks",
                format!(
                    "take \"disableAllHooks\" out of {}, or set it to false",
                    path.display()
                ),
            )
        }),
        HookHost::Gemini => {
            let config = settings.and_then(|doc| doc.get("hooksConfig"));
            if config
                .and_then(|config| config.get("enabled"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                return Some(off(
                    "hooksConfig.enabled",
                    format!(
                        "set \"hooksConfig.enabled\" to true in {}, or take it out",
                        path.display()
                    ),
                ));
            }
            let disabled: Vec<&str> = config
                .and_then(|config| config.get("disabled"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            HostEvent::ALL
                .into_iter()
                .map(gemini_hook_label)
                .find(|label| disabled.contains(&label.as_str()))
                .map(|label| HookProblem {
                    detail: format!("{label} is switched off in \"hooksConfig.disabled\""),
                    fix: Some(format!(
                        "run /hooks enable {label} in {client}, or take \"{label}\" out of \"hooksConfig.disabled\" in {}",
                        path.display()
                    )),
                })
        }
        HookHost::Copilot | HookHost::Kimi => None,
    }
}

fn check_settings(host: HookHost, path: &Path) -> Checked {
    let client = host.editor().display_name();
    let settings = read_json(path)?;
    let overriding: Option<(PathBuf, JsonMap)> = match host {
        HookHost::Droid => match path.parent().and_then(droid_hooks_file) {
            Some(file) => read_json(&file)?
                .and_then(|value| value.as_object().cloned())
                .map(|events| (file, events)),
            None => None,
        },
        _ => None,
    };
    if settings.is_none() && overriding.is_none() {
        return Err(missing_file());
    }
    if let Some(problem) = switched_off(
        host,
        path,
        settings.as_ref(),
        overriding
            .as_ref()
            .map(|(file, events)| (file.as_path(), events)),
    ) {
        return Err(problem);
    }

    let empty = JsonMap::new();
    let in_settings = settings
        .as_ref()
        .and_then(|doc| doc.get("hooks"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for event in HostEvent::ALL {
        let name = host.event_name(event);
        let ours = match &overriding {
            Some((file, events)) if events.contains_key(name) => {
                let ours = ours_in_groups(events, name);
                if ours.is_empty() && !ours_in_groups(in_settings, name).is_empty() {
                    return Err(format!(
                        "{name}: the hook is in {}, but {} defines {name} and {client} then runs only the hooks in that file",
                        path.display(),
                        file.display()
                    )
                    .into());
                }
                ours
            }
            _ => ours_in_groups(in_settings, name),
        };
        check_one(host, event, &ours)?;
    }
    Ok(HostEvent::ALL.len())
}

/// One event's verdict from the handlers of ours that run for it.
fn check_one(host: HookHost, event: HostEvent, ours: &[&Value]) -> std::result::Result<(), String> {
    let name = host.event_name(event);
    match ours {
        [] => Err(format!("{name}: ContextStream's hook is not installed")),
        [handler] if is_current(host, event, handler) => Ok(()),
        [_] => Err(format!(
            "{name}: the hook is not in the form this version writes"
        )),
        many => Err(format!(
            "{name}: ContextStream's hook is registered {} times",
            many.len()
        )),
    }
}

// ============================================================================
// A hooks file of ContextStream's own (Copilot CLI)
// ============================================================================

fn own_file_document(host: HookHost, binary: &str, windows: bool) -> Value {
    let mut events = JsonMap::new();
    for event in HostEvent::ALL {
        events.insert(
            host.event_name(event).to_string(),
            json!([json_handler(host, event, binary, windows)]),
        );
    }
    json!({ "version": 1, "hooks": events })
}

/// Whether a hooks file holds nothing but ContextStream's handlers, so that
/// replacing or removing it loses nothing of the person's.
fn own_file_is_ours(document: &Value) -> bool {
    let Some(root) = document.as_object() else {
        return false;
    };
    if !root.keys().all(|key| key == "version" || key == "hooks") {
        return false;
    }
    let Some(events) = root.get("hooks").and_then(Value::as_object) else {
        return false;
    };
    !events.is_empty()
        && events.values().all(|handlers| {
            handlers
                .as_array()
                .is_some_and(|handlers| !handlers.is_empty() && handlers.iter().all(is_ours))
        })
}

fn read_own_file(path: &Path) -> Result<Option<(String, Value)>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Could not read {}", path.display()))?;
    let value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    Ok(Some((raw, value)))
}

fn install_own_file(host: HookHost, path: &Path, binary: &str) -> Result<bool> {
    if let Some((_, existing)) = read_own_file(path)? {
        if !own_file_is_ours(&existing) {
            bail!(
                "Refusing to replace {}: it holds hooks ContextStream did not write. Move them to another file in that folder, then re-run.",
                path.display()
            );
        }
    }
    let content = safe_edit::to_pretty(&own_file_document(host, binary, cfg!(windows)))?;
    safe_edit::write_owned_file_if_changed(path, &content)
}

fn uninstall_own_file(path: &Path) -> Result<()> {
    let Some((raw, existing)) = read_own_file(path)? else {
        return Ok(());
    };
    if !own_file_is_ours(&existing) {
        return Ok(());
    }
    safe_edit::remove_owned_file_if_unchanged(path, &raw)?;
    if !safe_edit::is_dry_run() {
        // The folder too, when setup made it and nothing else is in it.
        if let Some(dir) = path.parent() {
            if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none()) {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
    Ok(())
}

fn check_own_file(host: HookHost, path: &Path) -> Checked {
    let Some(document) = read_json(path)? else {
        return Err(missing_file());
    };
    if document.get("disableAllHooks").and_then(Value::as_bool) == Some(true) {
        return Err(HookProblem {
            detail: "the file's hooks are switched off (\"disableAllHooks\")".to_string(),
            fix: Some(format!(
                "take \"disableAllHooks\" out of {}",
                path.display()
            )),
        });
    }
    let empty = JsonMap::new();
    let events = document
        .get("hooks")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for event in HostEvent::ALL {
        let ours: Vec<&Value> = events
            .get(host.event_name(event))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|handler| is_ours(handler))
            .collect();
        check_one(host, event, &ours)?;
    }
    Ok(HostEvent::ALL.len())
}

// ============================================================================
// `[[hooks]]` tables in a TOML config (Kimi Code)
// ============================================================================

/// The keys Kimi Code accepts in a `[[hooks]]` table. Any other key in any
/// entry makes it ignore the whole section, and so run no hook at all.
const KIMI_HOOK_KEYS: [&str; 4] = ["event", "matcher", "command", "timeout"];

fn parse_toml(content: &str, path: &Path) -> Result<toml_edit::DocumentMut> {
    content.parse::<toml_edit::DocumentMut>().map_err(|error| {
        anyhow!(
            "Refusing to modify {}: it is not valid TOML ({error}). Fix the file, then re-run.",
            path.display()
        )
    })
}

fn toml_table_is_ours(table: &toml_edit::Table) -> bool {
    table
        .get("command")
        .and_then(toml_edit::Item::as_str)
        .is_some_and(hooks::is_owned_contextstream_hook_command)
}

/// Take ContextStream's `[[hooks]]` tables out of `document`, and the key
/// with them when none is left. Returns whether any was there.
fn strip_toml_hooks(document: &mut toml_edit::DocumentMut, path: &Path) -> Result<bool> {
    let Some(item) = document.get_mut("hooks") else {
        return Ok(false);
    };
    let Some(tables) = item.as_array_of_tables_mut() else {
        if item
            .as_array()
            .is_some_and(|entries| entries.iter().all(toml_edit::Value::is_inline_table))
        {
            // `hooks = [{ ... }]`: the person's own way to write the list.
            // Setup writes `[[hooks]]` tables only, so none of it is ours.
            return Ok(false);
        }
        bail!(
            "Refusing to modify {}: `hooks` is not a list of `[[hooks]]` tables.",
            path.display()
        );
    };
    let before = tables.len();
    tables.retain(|table| !toml_table_is_ours(table));
    let removed = tables.len() != before;
    if removed && tables.is_empty() {
        document.remove("hooks");
    }
    Ok(removed)
}

/// Whether every line of `content` ends the Windows way.
fn ends_lines_with_crlf(content: &str) -> bool {
    let crlf = content.matches("\r\n").count();
    crlf > 0 && crlf == content.matches('\n').count()
}

/// `output` with the line ends `original` had. The TOML writer ends every
/// line with a bare line feed.
fn with_line_ends_of(original: &str, output: String) -> String {
    if ends_lines_with_crlf(original) {
        output.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        output
    }
}

fn toml_with_hooks(host: HookHost, content: &str, path: &Path, binary: &str) -> Result<String> {
    let mut document = parse_toml(content, path)?;
    strip_toml_hooks(&mut document, path)?;
    let item = document
        .entry("hooks")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
    let Some(tables) = item.as_array_of_tables_mut() else {
        bail!(
            "Refusing to modify {}: `hooks` is written as an inline list. Write its entries as `[[hooks]]` tables, then re-run.",
            path.display()
        );
    };
    for event in HostEvent::ALL {
        let mut table = toml_edit::Table::new();
        table["event"] = toml_edit::value(host.event_name(event));
        table["command"] =
            toml_edit::value(shell_command(binary, &host.hook_name(event), cfg!(windows)));
        table["timeout"] = toml_edit::value(timeout_secs(event) as i64);
        tables.push(table);
    }
    Ok(with_line_ends_of(content, document.to_string()))
}

fn read_text(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    std::fs::read_to_string(path)
        .map(Some)
        .with_context(|| format!("Could not read {}", path.display()))
}

/// Write a TOML config that may hold a model provider's key.
fn write_toml(path: &Path, output: &str, existing: Option<&str>) -> Result<bool> {
    if safe_edit::text_holds_auth_field(path, output)
        || existing.is_some_and(|existing| safe_edit::text_holds_auth_field(path, existing))
    {
        safe_edit::write_private_text(path, output, existing, true)
    } else {
        safe_edit::write_if_unchanged(path, output, existing)
    }
}

fn install_in_toml(host: HookHost, path: &Path, binary: &str) -> Result<bool> {
    let existing = read_text(path)?;
    let output = toml_with_hooks(host, existing.as_deref().unwrap_or(""), path, binary)?;
    if existing.as_deref() == Some(output.as_str()) {
        return Ok(false);
    }
    write_toml(path, &output, existing.as_deref())
}

/// Whether `content` is TOML with a `[[hooks]]` table of ContextStream's.
fn toml_holds_our_hooks(content: &str) -> bool {
    content
        .parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|document| {
            document
                .get("hooks")
                .and_then(toml_edit::Item::as_array_of_tables)
                .map(|tables| tables.iter().any(toml_table_is_ours))
        })
        .unwrap_or(false)
}

fn uninstall_from_toml(host: HookHost, path: &Path) -> Result<()> {
    let Some(content) = read_text(path)? else {
        return Ok(());
    };
    let backup_path = safe_edit::backup_path(path)?;
    let backup = safe_edit::read_recovery_file(&backup_path)?;

    // The copy from before setup goes back byte for byte, and the copy goes,
    // when the file is still exactly what the install makes of that copy:
    // the person changed nothing since. A copy that holds hooks of ours is
    // no state from before setup.
    if let Some(before) = backup.as_deref().filter(|text| !toml_holds_our_hooks(text)) {
        let replayed = toml_with_hooks(host, before, path, &hooks::find_binary_path());
        if replayed.is_ok_and(|replayed| replayed == content)
            && safe_edit::restore_text_first_backup(path, &content, true, before)?
        {
            return Ok(());
        }
    }

    let mut document = parse_toml(&content, path)?;
    if !strip_toml_hooks(&mut document, path)? {
        return Ok(());
    }
    let output = with_line_ends_of(&content, document.to_string());

    // A file with nothing but the hooks in it is one setup made, unless a
    // recovery copy says something else was there before.
    let backup_is_ours = backup.as_deref().is_some_and(|backup| {
        backup
            .parse::<toml_edit::DocumentMut>()
            .ok()
            .is_some_and(|mut document| {
                strip_toml_hooks(&mut document, &backup_path).unwrap_or(false)
                    && document.to_string().trim().is_empty()
            })
    });
    if output.trim().is_empty() && (backup.is_none() || backup_is_ours) {
        safe_edit::remove_owned_file_if_unchanged(path, &content)?;
        if let Some(backup) = backup.filter(|_| backup_is_ours) {
            safe_edit::remove_owned_file_if_unchanged(&backup_path, &backup)?;
        }
        return Ok(());
    }
    write_toml(path, &output, Some(&content)).map(|_| ())
}

/// A `[[hooks]]` entry with a key Kimi Code does not accept. One such entry
/// makes it ignore the whole section and run no hook at all, ContextStream's
/// included. The entry is the person's own: setup leaves it as it is.
struct KimiRejectedKey {
    /// Counted from 0, as Kimi Code names the entry (`hooks[2]`).
    index: usize,
    key: String,
}

impl KimiRejectedKey {
    fn detail(&self, client: &str) -> String {
        format!(
            "[[hooks]] entry {} (`hooks[{}]` to {client}) has the key \"{}\", which {client} does not accept: it then runs no hook at all",
            self.index + 1,
            self.index,
            self.key
        )
    }

    fn fix(&self, path: &Path) -> String {
        format!(
            "take \"{}\" out of that entry in {}: only {} are accepted there",
            self.key,
            path.display(),
            KIMI_HOOK_KEYS.join(", ")
        )
    }
}

fn kimi_rejected_key(tables: &[&toml_edit::Table]) -> Option<KimiRejectedKey> {
    tables.iter().enumerate().find_map(|(index, table)| {
        table
            .iter()
            .find(|(key, _)| !KIMI_HOOK_KEYS.contains(key))
            .map(|(key, _)| KimiRejectedKey {
                index,
                key: key.to_string(),
            })
    })
}

fn kimi_rejected_key_in(path: &Path) -> Option<KimiRejectedKey> {
    let document = std::fs::read_to_string(path)
        .ok()?
        .parse::<toml_edit::DocumentMut>()
        .ok()?;
    let tables: Vec<&toml_edit::Table> = document
        .get("hooks")
        .and_then(toml_edit::Item::as_array_of_tables)?
        .iter()
        .collect();
    kimi_rejected_key(&tables)
}

fn check_toml(host: HookHost, path: &Path) -> Checked {
    let client = host.editor().display_name();
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(missing_file()),
        Err(error) => return Err(format!("unreadable: {error}").into()),
    };
    let document = content
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("does not parse: {error}"))?;
    let tables: Vec<&toml_edit::Table> = document
        .get("hooks")
        .and_then(toml_edit::Item::as_array_of_tables)
        .into_iter()
        .flat_map(|tables| tables.iter())
        .collect();

    // One entry the client does not accept turns every hook off.
    if let Some(rejected) = kimi_rejected_key(&tables) {
        return Err(HookProblem {
            detail: rejected.detail(client),
            fix: Some(rejected.fix(path)),
        });
    }

    for event in HostEvent::ALL {
        let name = host.event_name(event);
        let ours: Vec<&&toml_edit::Table> = tables
            .iter()
            .filter(|table| {
                toml_table_is_ours(table)
                    && table.get("event").and_then(toml_edit::Item::as_str) == Some(name)
            })
            .collect();
        match ours.as_slice() {
            [] => return Err(format!("{name}: ContextStream's hook is not installed").into()),
            [table] => {
                let current = table.len() == 3
                    && table
                        .get("command")
                        .and_then(toml_edit::Item::as_str)
                        .and_then(hooks::current_managed_hook_name)
                        == Some(host.hook_name(event).as_str())
                    && table.get("timeout").and_then(toml_edit::Item::as_integer)
                        == Some(timeout_secs(event) as i64);
                if !current {
                    return Err(
                        format!("{name}: the hook is not in the form this version writes").into(),
                    );
                }
            }
            many => {
                return Err(format!(
                    "{name}: ContextStream's hook is registered {} times",
                    many.len()
                )
                .into())
            }
        }
    }
    Ok(HostEvent::ALL.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BINARY: &str = "/home/u/.contextstream/bin/contextstream-mcp";

    #[test]
    fn every_handler_this_version_writes_is_ours_and_current() {
        for host in [
            HookHost::Droid,
            HookHost::Qwen,
            HookHost::Gemini,
            HookHost::Copilot,
        ] {
            for event in HostEvent::ALL {
                let handler = json_handler(host, event, BINARY, cfg!(windows));
                assert!(is_ours(&handler), "{host:?} {event:?}: {handler}");
                assert!(is_current(host, event, &handler), "{host:?} {event:?}");
                // Another event's handler is not this event's.
                let other = HostEvent::ALL
                    .into_iter()
                    .find(|other| *other != event)
                    .unwrap();
                assert!(!is_current(host, other, &handler), "{host:?} {event:?}");
            }
        }
    }

    #[test]
    fn a_handler_a_person_changed_is_ours_but_not_current() {
        let mut handler = json_handler(HookHost::Droid, HostEvent::Prompt, BINARY, false);
        handler["timeout"] = json!(600);
        assert!(is_ours(&handler));
        assert!(!is_current(HookHost::Droid, HostEvent::Prompt, &handler));

        // Droid refuses `args` outside a plugin: such an entry never runs.
        let mut handler = json_handler(HookHost::Droid, HostEvent::Prompt, BINARY, false);
        handler["args"] = json!([]);
        assert!(!is_current(HookHost::Droid, HostEvent::Prompt, &handler));
    }

    #[test]
    fn each_client_gets_the_timeout_in_its_own_unit() {
        let of = |host, key: &str| {
            json_handler(host, HostEvent::SessionStart, BINARY, false)[key].clone()
        };
        assert_eq!(of(HookHost::Droid, "timeout"), 15);
        assert_eq!(of(HookHost::Qwen, "timeout"), 15);
        // Gemini CLI counts in milliseconds.
        assert_eq!(of(HookHost::Gemini, "timeout"), 15_000);
        assert_eq!(of(HookHost::Copilot, "timeoutSec"), 15);
    }

    #[test]
    fn a_windows_handler_survives_what_runs_it_there() {
        let binary = r"C:\Users\Jane Doe\.contextstream\bin\contextstream-mcp.exe";
        // Qwen Code and Copilot CLI: started with no shell.
        let qwen = json_handler(HookHost::Qwen, HostEvent::Prompt, binary, true);
        assert_eq!(qwen["command"], binary);
        assert_eq!(
            qwen["args"],
            json!(["hook", "qwen-user-prompt-submit", MANAGED_HOOK_ARGUMENT])
        );
        let copilot = json_handler(HookHost::Copilot, HostEvent::Prompt, binary, true);
        assert_eq!(copilot["exec"], binary);
        assert!(copilot.get("command").is_none());
        // Gemini CLI: PowerShell calls a quoted path with `&`.
        let gemini = json_handler(HookHost::Gemini, HostEvent::Prompt, binary, true);
        assert!(
            gemini["command"].as_str().unwrap().starts_with("& '"),
            "{gemini}"
        );
        // Droid: cmd.exe takes the quoted path.
        let droid = json_handler(HookHost::Droid, HostEvent::Prompt, binary, true);
        assert!(
            droid["command"].as_str().unwrap().starts_with('"'),
            "{droid}"
        );
        assert!(droid.get("args").is_none());
    }

    #[test]
    fn a_shell_command_answers_with_nothing_when_the_helper_is_gone() {
        for host in [HookHost::Droid, HookHost::Qwen, HookHost::Gemini] {
            let handler = json_handler(host, HostEvent::Prompt, BINARY, false);
            let command = handler["command"].as_str().unwrap();
            assert!(
                command.ends_with(" 2>/dev/null || echo '{}'"),
                "{host:?}: {command}"
            );
            // Still read as the hook it runs.
            assert_eq!(
                hooks::current_managed_hook_name(command),
                Some(host.hook_name(HostEvent::Prompt).as_str())
            );
        }
        // cmd.exe and PowerShell report a missing program with exit code 1,
        // which no client refuses a message for.
        let droid = json_handler(HookHost::Droid, HostEvent::Prompt, BINARY, true);
        assert!(!droid["command"].as_str().unwrap().contains("/dev/null"));
    }

    #[test]
    fn only_a_file_of_nothing_but_our_handlers_is_ours_to_replace() {
        let ours = own_file_document(HookHost::Copilot, BINARY, false);
        assert!(own_file_is_ours(&ours));

        let mut mixed = ours.clone();
        mixed["hooks"]["sessionStart"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "command", "bash": "echo hello"}));
        assert!(!own_file_is_ours(&mixed));

        let mut switched = ours.clone();
        switched["disableAllHooks"] = json!(true);
        assert!(!own_file_is_ours(&switched));
        assert!(!own_file_is_ours(&json!({"version": 1, "hooks": {}})));
        assert!(!own_file_is_ours(&Value::Null));
    }

    #[test]
    fn the_toml_keeps_what_a_person_wrote_and_takes_only_ours_out() {
        let path = Path::new("config.toml");
        let own = "# my models\ndefault_model = \"k2\"\n\n[[hooks]]\nevent = \"Stop\"\ncommand = \"echo done\"\n";
        let with = toml_with_hooks(HookHost::Kimi, own, path, BINARY).unwrap();
        assert!(with.starts_with(own), "{with}");
        assert_eq!(with.matches("[[hooks]]").count(), 3, "{with}");
        // Only the keys Kimi Code accepts.
        assert!(!with.contains("type ="), "{with}");
        assert!(with.contains("timeout = 15"), "{with}");
        assert!(with.contains("timeout = 10"), "{with}");
        // Again changes nothing.
        assert_eq!(
            toml_with_hooks(HookHost::Kimi, &with, path, BINARY).unwrap(),
            with
        );

        let mut document = parse_toml(&with, path).unwrap();
        assert!(strip_toml_hooks(&mut document, path).unwrap());
        assert_eq!(document.to_string(), own);
    }

    #[test]
    fn a_toml_of_only_our_hooks_is_left_empty() {
        let path = Path::new("config.toml");
        let with = toml_with_hooks(HookHost::Kimi, "", path, BINARY).unwrap();
        let mut document = parse_toml(&with, path).unwrap();
        assert!(strip_toml_hooks(&mut document, path).unwrap());
        assert_eq!(document.to_string().trim(), "");
    }
}
