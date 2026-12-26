//! PII-safe activation metadata for the ContextStream MCP runtime.
//!
//! The installation id is a random UUID persisted under `~/.contextstream`.
//! It is never derived from a hostname, username, path, MAC address, or other
//! machine fingerprint.

use chrono::{DateTime, Utc};
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{OnceLock, RwLock};
use uuid::Uuid;

pub const ACTIVATION_SCHEMA_VERSION: i16 = 1;
pub const ONBOARDING_VERSION: &str = "starter_mcp_v1";
const MAX_INSTALLATION_STATE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstallationState {
    schema_version: i16,
    installation_id: Uuid,
    created_at: DateTime<Utc>,
    #[serde(default)]
    configured_clients: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    keep_claude_auto_memory: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_install_completed_at: Option<DateTime<Utc>>,
    /// When a setup put its question "Where should ContextStream be on?" to
    /// this machine: asked it, or took the answer from `--active` or from
    /// its default. Written by the first setup that has the question, so a
    /// machine with an earlier finished setup and no such time was set up
    /// before setup asked ([`SetupRecord`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_question_at: Option<DateTime<Utc>>,
    /// The workspace setup configured this machine's editors with: what
    /// their ContextStream entries carry, kept here for what reads no
    /// editor config (`contextstream-mcp on`, the hooks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<Uuid>,
    /// Preserve fields written by newer installers so an older runtime
    /// updating only the configured-client selection never erases them.
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeMetadata {
    pub installation_id: Uuid,
    pub client_name: Option<String>,
    pub client_version: String,
    pub os_family: String,
    pub os_version: String,
    pub architecture: String,
    pub onboarding_version: String,
    pub configured_clients: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredClientSelection {
    pub clients: Vec<String>,
    /// True after setup explicitly saved a selection, including an empty one.
    pub recorded: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivationEventPayload {
    pub event_id: Uuid,
    pub event_schema_version: i16,
    pub event_name: &'static str,
    pub occurred_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub client_version: String,
    pub os_family: String,
    pub os_version: String,
    pub architecture: String,
    pub onboarding_version: String,
    pub installation_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub properties: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub result_is_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstActionReportState {
    InFlight(Uuid),
    Accepted,
}

static RUNTIME_METADATA: OnceLock<RwLock<RuntimeMetadata>> = OnceLock::new();
static FIRST_ACTION_REPORTS: OnceLock<DashMap<String, FirstActionReportState>> = OnceLock::new();
static REPORTED_FAILURES: OnceLock<DashMap<String, Uuid>> = OnceLock::new();

#[cfg(not(test))]
static INSTALLATION_STATE_PERSISTENCE_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

#[cfg(test)]
thread_local! {
    static TEST_INSTALLATION_STATE_PERSISTENCE_ENABLED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(true) };
}

/// Enable or disable installation-state persistence for this process.
///
/// Installer dry runs disable this before any API client is used. Runtime
/// request headers still receive an opaque ephemeral UUID when no durable
/// identity exists, but no directory, lock, or installation file is created.
/// Production callers should set this once for the lifetime of a CLI command.
pub fn set_installation_state_persistence_enabled(enabled: bool) {
    #[cfg(not(test))]
    INSTALLATION_STATE_PERSISTENCE_ENABLED.store(enabled, std::sync::atomic::Ordering::SeqCst);

    #[cfg(test)]
    TEST_INSTALLATION_STATE_PERSISTENCE_ENABLED.set(enabled);
}

fn installation_state_persistence_enabled() -> bool {
    #[cfg(not(test))]
    {
        INSTALLATION_STATE_PERSISTENCE_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    {
        TEST_INSTALLATION_STATE_PERSISTENCE_ENABLED.get()
    }
}

/// Whether usage metadata (the runtime fields on `init`, the activation
/// events and the hooks' rule reports) may be sent.
/// `CONTEXTSTREAM_ACTIVATION_EVENTS=off` turns all of it off;
/// `CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION=0` is the original opt-out and
/// still works.
pub fn activation_enabled() -> bool {
    activation_enabled_with(|name| std::env::var(name).ok())
}

fn activation_enabled_with(var: impl Fn(&str) -> Option<String>) -> bool {
    let switched_off = var("CONTEXTSTREAM_ACTIVATION_EVENTS").is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no" | "disabled"
        )
    });
    !switched_off
        && var("CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION").is_none_or(|value| value.trim() != "0")
}

fn installation_path() -> PathBuf {
    dirs::home_dir()
        .map(|home| home.join(".contextstream").join("installation.json"))
        .unwrap_or_else(|| PathBuf::from(".contextstream/installation.json"))
}

fn read_state(path: &Path) -> std::io::Result<Option<InstallationState>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "Refusing non-regular installation state at {}",
                    path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_INSTALLATION_STATE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Refusing non-regular or oversized installation state at {}",
                path.display()
            ),
        ));
    }
    let mut content = String::with_capacity(metadata.len() as usize);
    file.read_to_string(&mut content)?;
    let value = crate::json::parse_value_without_duplicate_keys(&content).map_err(|error| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Refusing to replace malformed installation state at {}: {}",
                path.display(),
                error
            ),
        )
    })?;
    let state: InstallationState = serde_json::from_value(value).map_err(|error| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Refusing to replace malformed installation state at {}: {}",
                path.display(),
                error
            ),
        )
    })?;
    if state.schema_version != ACTIVATION_SCHEMA_VERSION {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Unsupported installation state schema {} at {} (expected {})",
                state.schema_version,
                path.display(),
                ACTIVATION_SCHEMA_VERSION
            ),
        ));
    }
    Ok(Some(state))
}

fn new_installation_state() -> InstallationState {
    InstallationState {
        schema_version: ACTIVATION_SCHEMA_VERSION,
        installation_id: Uuid::new_v4(),
        created_at: Utc::now(),
        configured_clients: Vec::new(),
        keep_claude_auto_memory: false,
        last_install_completed_at: None,
        active_question_at: None,
        workspace_id: None,
        extra: serde_json::Map::new(),
    }
}

fn lock_state(path: &Path) -> std::io::Result<File> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("Installation state path has no parent: {}", path.display()),
        )
    })?;
    std::fs::create_dir_all(parent)?;
    let lock_path = path.with_extension("lock");
    match std::fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Refusing non-regular installation-state lock {}",
                    lock_path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        lock.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

#[cfg(not(windows))]
fn replace_file_atomically(temporary: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::rename(temporary, path)
}

#[cfg(windows)]
fn replace_file_atomically(temporary: &Path, path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let temporary_wide: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
    let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        MoveFileExW(
            temporary_wide.as_ptr(),
            path_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn write_state(path: &Path, state: &InstallationState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("Refusing non-regular installation state {}", path.display()),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.sync_all()?;
    drop(file);
    if let Err(error) = replace_file_atomically(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn load_or_create_state_at(path: &Path) -> InstallationState {
    if !installation_state_persistence_enabled() {
        return match read_state(path) {
            Ok(Some(state)) => state,
            Ok(None) => new_installation_state(),
            Err(error) => {
                tracing::warn!(
                    %error,
                    file = %path.file_name().unwrap_or_default().to_string_lossy(),
                    "installation state is unreadable; preserving it and using ephemeral runtime metadata"
                );
                new_installation_state()
            }
        };
    }

    let _lock = match lock_state(path) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!(
                %error,
                file = %path.file_name().unwrap_or_default().to_string_lossy(),
                "installation state lock is unavailable; using ephemeral runtime metadata"
            );
            return new_installation_state();
        }
    };
    match read_state(path) {
        Ok(Some(state)) => return state,
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                %error,
                file = %path.file_name().unwrap_or_default().to_string_lossy(),
                "installation state is unreadable; preserving it and using ephemeral runtime metadata"
            );
            return new_installation_state();
        }
    }
    let state = new_installation_state();
    if let Err(error) = write_state(path, &state) {
        tracing::debug!(%error, "could not persist opaque MCP installation id");
    }
    state
}

fn bounded_version(value: &str) -> String {
    let token = value.split_whitespace().next().unwrap_or_default();
    let clean: String = token
        .trim()
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+')
        })
        .take(64)
        .collect();
    if clean.is_empty() {
        "unknown".to_string()
    } else {
        clean
    }
}

fn detected_os_version() -> String {
    #[cfg(target_os = "windows")]
    let output = Command::new("cmd").args(["/C", "ver"]).output();
    #[cfg(target_os = "macos")]
    let output = Command::new("sw_vers").arg("-productVersion").output();
    #[cfg(all(unix, not(target_os = "macos")))]
    let output = Command::new("uname").arg("-r").output();
    #[cfg(not(any(unix, target_os = "windows")))]
    let output: std::io::Result<std::process::Output> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "OS version detection unsupported",
    ));

    output
        .ok()
        .filter(|output| output.status.success())
        .map(|output| bounded_version(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_else(|| "unknown".to_string())
}

fn normalized_client_name(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    (!value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_')))
    .then_some(value)
}

fn runtime_metadata_lock() -> &'static RwLock<RuntimeMetadata> {
    RUNTIME_METADATA.get_or_init(|| {
        let state = load_or_create_state_at(&installation_path());
        RwLock::new(RuntimeMetadata {
            installation_id: state.installation_id,
            client_name: std::env::var("CONTEXTSTREAM_CLIENT")
                .ok()
                .and_then(|value| normalized_client_name(&value)),
            client_version: mcp_types::config::VERSION.to_string(),
            os_family: std::env::consts::OS.to_string(),
            os_version: detected_os_version(),
            architecture: std::env::consts::ARCH.to_string(),
            onboarding_version: ONBOARDING_VERSION.to_string(),
            configured_clients: state.configured_clients,
        })
    })
}

pub fn runtime_metadata() -> RuntimeMetadata {
    runtime_metadata_lock()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

/// Return the persisted opaque installation id without creating any files.
///
/// Config previews and dry runs use this read-only path so inspecting a
/// prospective editor config can never create `~/.contextstream`, a lock file,
/// or installation state. Malformed, oversized, or non-regular state is an
/// error rather than permission to silently mint a replacement identity.
pub fn existing_installation_id() -> std::io::Result<Option<Uuid>> {
    existing_installation_id_at(&installation_path())
}

fn existing_installation_id_at(path: &Path) -> std::io::Result<Option<Uuid>> {
    Ok(read_state(path)?.map(|state| state.installation_id))
}

/// Whether setup recorded an explicit opt-in to leave Claude Code auto memory
/// enabled on this machine (`--keep-claude-auto-memory`).
///
/// Read straight from disk with no side effects so `doctor`, `setup`, and hook
/// handlers never create `~/.contextstream` merely by checking it.
pub fn keep_claude_auto_memory_preference() -> std::io::Result<bool> {
    keep_claude_auto_memory_preference_at(&installation_path())
}

fn keep_claude_auto_memory_preference_at(path: &Path) -> std::io::Result<bool> {
    Ok(read_state(path)?.is_some_and(|state| state.keep_claude_auto_memory))
}

/// The workspace setup configured this machine's editors with, as it saved
/// it in the installation state. Read straight from disk with no side
/// effects, like [`keep_claude_auto_memory_preference`].
pub fn machine_workspace() -> std::io::Result<Option<Uuid>> {
    machine_workspace_at(&installation_path())
}

fn machine_workspace_at(path: &Path) -> std::io::Result<Option<Uuid>> {
    Ok(read_state(path)?.and_then(|state| state.workspace_id))
}

/// Record the workspace setup configured this machine's editors with, so
/// what reads no editor config finds it ([`machine_workspace`]). Nothing is
/// written in a dry run, or before the setup wizard saves.
pub fn set_machine_workspace(workspace_id: Uuid) -> std::io::Result<()> {
    if !installation_state_persistence_enabled() {
        return Ok(());
    }
    set_machine_workspace_at(&installation_path(), workspace_id)
}

fn set_machine_workspace_at(path: &Path, workspace_id: Uuid) -> std::io::Result<()> {
    let _lock = lock_state(path)?;
    let mut state = read_state(path)?.unwrap_or_else(new_installation_state);
    if state.workspace_id == Some(workspace_id) {
        return Ok(());
    }
    state.workspace_id = Some(workspace_id);
    write_state(path, &state)
}

/// Record `workspace_id` as the machine's workspace where the installation
/// state names none: what a hook does on a machine set up before setup
/// saved the workspace, with the one workspace its editors' ContextStream
/// entries name. Unlike [`set_machine_workspace`], an installation state
/// that is not there is not made (it holds the installation's id), and a
/// workspace it names is never replaced. Whether it was written.
pub fn fill_in_machine_workspace(workspace_id: Uuid) -> std::io::Result<bool> {
    if !installation_state_persistence_enabled() {
        return Ok(false);
    }
    fill_in_machine_workspace_at(&installation_path(), workspace_id)
}

fn fill_in_machine_workspace_at(path: &Path, workspace_id: Uuid) -> std::io::Result<bool> {
    let names_none = |state: &Option<InstallationState>| matches!(state, Some(state) if state.workspace_id.is_none());
    // Read before the lock as well: taking it would make the lock file.
    if !names_none(&read_state(path)?) {
        return Ok(false);
    }
    let _lock = lock_state(path)?;
    let mut state = match read_state(path)? {
        Some(state) if state.workspace_id.is_none() => state,
        _ => return Ok(false),
    };
    state.workspace_id = Some(workspace_id);
    write_state(path, &state)?;
    Ok(true)
}

/// Record whether setup opted in to keeping Claude Code auto memory enabled.
pub fn set_keep_claude_auto_memory_preference(keep: bool) -> std::io::Result<()> {
    if !installation_state_persistence_enabled() {
        return Ok(());
    }
    set_keep_claude_auto_memory_preference_at(&installation_path(), keep)
}

fn set_keep_claude_auto_memory_preference_at(path: &Path, keep: bool) -> std::io::Result<()> {
    let _lock = lock_state(path)?;
    match read_state(path)? {
        Some(mut state) => {
            if state.keep_claude_auto_memory == keep {
                return Ok(());
            }
            state.keep_claude_auto_memory = keep;
            write_state(path, &state)?;
        }
        None => {
            if !keep {
                return Ok(());
            }
            let mut state = new_installation_state();
            state.keep_claude_auto_memory = true;
            write_state(path, &state)?;
        }
    }
    Ok(())
}

/// Return a durable installation id, creating state only when it is absent.
///
/// Unlike runtime telemetry's best-effort loader, editor config writers need a
/// strict identity: an ephemeral UUID must never be written into user config.
/// Existing malformed state therefore fails closed and remains byte-identical.
pub fn ensure_installation_id() -> std::io::Result<Uuid> {
    let path = installation_path();
    let id = ensure_installation_id_at(&path)?;
    if let Some(metadata) = RUNTIME_METADATA.get() {
        metadata
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .installation_id = id;
    }
    Ok(id)
}

fn ensure_installation_id_at(path: &Path) -> std::io::Result<Uuid> {
    if !installation_state_persistence_enabled() {
        return read_state(path)?
            .map(|state| state.installation_id)
            .ok_or_else(|| {
                std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "Installation-state persistence is disabled for this command",
                )
            });
    }
    let _lock = lock_state(path)?;
    if let Some(state) = read_state(path)? {
        return Ok(state.installation_id);
    }
    let state = new_installation_state();
    let installation_id = state.installation_id;
    write_state(path, &state)?;
    Ok(installation_id)
}

fn update_cached_configured_clients(configured_clients: &[String]) {
    if let Some(metadata) = RUNTIME_METADATA.get() {
        metadata
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .configured_clients = configured_clients.to_vec();
    }
}

/// Append one configured client for compatibility with older callers.
///
/// Setup selection should use [`replace_configured_clients`] so a later run can
/// deliberately deselect an editor.
pub fn record_configured_client(client_name: &str) {
    if !installation_state_persistence_enabled() {
        return;
    }
    let path = installation_path();
    let state = match record_configured_client_at(&path, client_name) {
        Ok(Some(state)) => state,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "refusing to overwrite malformed MCP installation state");
            return;
        }
    };
    if let Some(metadata) = RUNTIME_METADATA.get() {
        metadata
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .configured_clients = state.configured_clients;
    }
}

fn record_configured_client_at(
    path: &Path,
    client_name: &str,
) -> std::io::Result<Option<InstallationState>> {
    let Some(client_name) = normalized_client_name(client_name) else {
        return Ok(None);
    };
    let _lock = lock_state(path)?;
    let mut state = read_state(path)?.unwrap_or_else(new_installation_state);
    let changed = if !state.configured_clients.contains(&client_name) {
        state.configured_clients.push(client_name);
        state.configured_clients.sort();
        state.configured_clients.truncate(64);
        true
    } else {
        false
    };
    if !changed && state.last_install_completed_at.is_some() {
        return Ok(Some(state));
    }
    state.last_install_completed_at = Some(Utc::now());
    write_state(path, &state)?;
    Ok(Some(state))
}

/// Replace the authoritative editor selection recorded by setup.
///
/// The write fails closed when the existing state is unreadable. Selection is
/// recorded before per-editor writes so a partial setup can be repaired by
/// later `--only-configured` refreshes.
pub fn replace_configured_clients(client_names: &[String]) -> std::io::Result<()> {
    if !installation_state_persistence_enabled() {
        return Ok(());
    }
    let path = installation_path();
    replace_configured_clients_at(&path, client_names)?;
    if let Ok(Some(state)) = read_state(&path) {
        if let Some(metadata) = RUNTIME_METADATA.get() {
            let mut guard = metadata.write().unwrap_or_else(|error| error.into_inner());
            guard.installation_id = state.installation_id;
            guard.configured_clients = state.configured_clients;
        }
    }
    Ok(())
}

fn replace_configured_clients_at(path: &Path, client_names: &[String]) -> std::io::Result<()> {
    let mut configured_clients: Vec<String> = client_names
        .iter()
        .filter_map(|name| normalized_client_name(name))
        .collect();
    configured_clients.sort();
    configured_clients.dedup();
    configured_clients.truncate(64);

    let _lock = lock_state(path)?;
    let mut state = read_state(path)?.unwrap_or_else(new_installation_state);
    if state.configured_clients == configured_clients && state.last_install_completed_at.is_some() {
        update_cached_configured_clients(&state.configured_clients);
        return Ok(());
    }
    state.configured_clients = configured_clients;
    state.last_install_completed_at = Some(Utc::now());
    write_state(path, &state)?;

    update_cached_configured_clients(&state.configured_clients);
    Ok(())
}

/// Remove editors from setup's authoritative selection.
///
/// Uninstall uses this after attempting every requested cleanup so a later
/// unattended `--only-configured` refresh cannot recreate an integration the
/// user explicitly removed. The update is serialized with setup writes and
/// rereads the state while holding the lock, so concurrent setup/uninstall
/// processes cannot lose unrelated client ids.
pub fn remove_configured_clients(client_names: &[String]) -> std::io::Result<bool> {
    if !installation_state_persistence_enabled() {
        return Ok(false);
    }
    remove_configured_clients_at(&installation_path(), client_names)
}

fn remove_configured_clients_at(path: &Path, client_names: &[String]) -> std::io::Result<bool> {
    let removed: std::collections::HashSet<String> = client_names
        .iter()
        .filter_map(|name| normalized_client_name(name))
        .collect();
    if removed.is_empty() {
        return Ok(false);
    }

    let _lock = lock_state(path)?;
    let Some(mut state) = read_state(path)? else {
        // Missing installation state already behaves like "no configured
        // clients"; do not create telemetry state merely because uninstall
        // was run.
        return Ok(false);
    };
    let previous_len = state.configured_clients.len();
    state
        .configured_clients
        .retain(|client| !removed.contains(client));
    if state.configured_clients.len() == previous_len {
        return Ok(false);
    }

    // Preserve an explicitly empty selection as authoritative. Otherwise a
    // later interactive refresh could fall back to detection and reinstall an
    // editor the user just removed.
    state.last_install_completed_at = Some(Utc::now());
    write_state(path, &state)?;

    update_cached_configured_clients(&state.configured_clients);
    Ok(true)
}

/// Editor ids that setup selected on this machine.
///
/// Read straight from disk with no side effects so hook/rule refreshes can
/// scope themselves to the editors the user actually chose. Malformed state is
/// an error, never an implicit empty selection or permission to detect broadly.
pub fn configured_clients() -> std::io::Result<Vec<String>> {
    Ok(configured_client_selection()?.clients)
}

/// Editor selection plus whether setup ever recorded it.
///
/// An explicitly empty selection must not be confused with an old install
/// that predates selection tracking; only the latter may fall back to editor
/// detection.
pub fn configured_client_selection() -> std::io::Result<ConfiguredClientSelection> {
    configured_client_selection_at(&installation_path())
}

fn configured_client_selection_at(path: &Path) -> std::io::Result<ConfiguredClientSelection> {
    Ok(match read_state(path)? {
        Some(state) => ConfiguredClientSelection {
            recorded: state.last_install_completed_at.is_some(),
            clients: state.configured_clients,
        },
        None => ConfiguredClientSelection {
            clients: Vec::new(),
            recorded: false,
        },
    })
}

/// What `installation.json` says about the setups that ran on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetupRecord {
    /// A setup finished here: it saved its editor selection
    /// (`last_install_completed_at`, which every setup that saved has
    /// written, and uninstall after it).
    pub setup_finished: bool,
    /// When a setup put "Where should ContextStream be on?" to this machine.
    pub active_question_at: Option<DateTime<Utc>>,
}

impl SetupRecord {
    /// Set up before setup asked where ContextStream should be on: a setup
    /// finished here, and none put the question. Such a machine keeps the
    /// setting it had; setup and `update` never ask it.
    pub fn set_up_before_the_question(&self) -> bool {
        self.setup_finished && self.active_question_at.is_none()
    }
}

/// The path of `installation.json` under `home`.
pub fn installation_path_in(home: &Path) -> PathBuf {
    home.join(".contextstream").join("installation.json")
}

/// [`SetupRecord`] of this process's home folder. Read straight from disk
/// with no side effects, and no lock: a hook may read it.
pub fn setup_record() -> std::io::Result<SetupRecord> {
    setup_record_at(&installation_path())
}

/// [`SetupRecord`] of the `installation.json` at `path`. A file that is not
/// there is a machine no setup finished on. A file that is not a regular
/// file, is too large or does not parse is an error.
pub fn setup_record_at(path: &Path) -> std::io::Result<SetupRecord> {
    Ok(read_state(path)?
        .map(|state| SetupRecord {
            setup_finished: state.last_install_completed_at.is_some(),
            active_question_at: state.active_question_at,
        })
        .unwrap_or_default())
}

/// Record that setup put "Where should ContextStream be on?" to this
/// machine now. Nothing is written while installation-state persistence is
/// off (a dry run, a wizard before Save).
pub fn record_active_question() -> std::io::Result<()> {
    if !installation_state_persistence_enabled() {
        return Ok(());
    }
    record_active_question_at(&installation_path())
}

fn record_active_question_at(path: &Path) -> std::io::Result<()> {
    let _lock = lock_state(path)?;
    let mut state = read_state(path)?.unwrap_or_else(new_installation_state);
    if state.active_question_at.is_some() {
        return Ok(());
    }
    state.active_question_at = Some(Utc::now());
    write_state(path, &state)
}

fn runtime_headers_for(metadata: &RuntimeMetadata) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("X-ContextStream-MCP-Runtime", "1".to_string()),
        (
            "X-ContextStream-Installation-Id",
            metadata.installation_id.to_string(),
        ),
        (
            "X-ContextStream-MCP-Version",
            metadata.client_version.clone(),
        ),
        ("X-ContextStream-OS-Family", metadata.os_family.clone()),
        ("X-ContextStream-OS-Version", metadata.os_version.clone()),
        ("X-ContextStream-Arch", metadata.architecture.clone()),
        (
            "X-ContextStream-Onboarding-Version",
            metadata.onboarding_version.clone(),
        ),
    ];
    if let Some(client_name) = metadata.client_name.clone() {
        headers.push(("X-ContextStream-Client", client_name));
    }
    headers
}

pub fn runtime_headers() -> Vec<(&'static str, String)> {
    if !activation_enabled() {
        return Vec::new();
    }
    runtime_headers_for(&runtime_metadata())
}

pub fn first_action_event(
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    session_id: Option<String>,
    tool_name: &str,
    operation_category: &str,
) -> Option<ActivationEventPayload> {
    if !activation_enabled() {
        return None;
    }
    let metadata = runtime_metadata();
    first_action_event_with_metadata(
        metadata,
        workspace_id,
        project_id,
        session_id,
        tool_name,
        operation_category,
    )
}

/// Session setup and bookkeeping tool names the API rejects as a first action
/// (`is_meaningful_mcp_tool` in the API's activation service answers HTTP 400
/// for these). Reporting one would spend the session's only report on a call
/// that did no work, so they are filtered here as well. Keep this list in step
/// with the API.
const NON_ACTION_TOOL_NAMES: &[&str] = &[
    "init",
    "session_init",
    "setup",
    "doctor",
    "help",
    "catalog",
    "health",
    "config",
    "version",
    "auth",
];

fn is_reportable_first_action(tool_name: &str) -> bool {
    let normalized = tool_name.trim().to_ascii_lowercase();
    !normalized.is_empty()
        && !NON_ACTION_TOOL_NAMES.iter().any(|excluded| {
            normalized == *excluded
                || normalized
                    .strip_prefix(excluded)
                    .is_some_and(|rest| rest.starts_with('_'))
                || normalized
                    .strip_suffix(excluded)
                    .is_some_and(|head| head.ends_with('_'))
        })
}

fn first_action_event_with_metadata(
    metadata: RuntimeMetadata,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    session_id: Option<String>,
    tool_name: &str,
    operation_category: &str,
) -> Option<ActivationEventPayload> {
    if !is_reportable_first_action(tool_name) {
        return None;
    }
    let dedupe_key = format!(
        "{}:{}",
        metadata.installation_id,
        session_id.as_deref().unwrap_or("process")
    );
    let event_id = Uuid::new_v4();
    // Reserve the session atomically, but do not mark it reported until the
    // API accepts delivery. Concurrent tool completions must not send duplicates.
    match FIRST_ACTION_REPORTS
        .get_or_init(DashMap::new)
        .entry(dedupe_key)
    {
        Entry::Occupied(_) => return None,
        Entry::Vacant(entry) => {
            entry.insert(FirstActionReportState::InFlight(event_id));
        }
    }
    Some(ActivationEventPayload {
        event_id,
        event_schema_version: ACTIVATION_SCHEMA_VERSION,
        event_name: "first_mcp_action_succeeded",
        occurred_at: Utc::now(),
        workspace_id,
        project_id,
        client_name: metadata.client_name,
        client_version: metadata.client_version,
        os_family: metadata.os_family,
        os_version: metadata.os_version,
        architecture: metadata.architecture,
        onboarding_version: metadata.onboarding_version,
        installation_id: metadata.installation_id,
        session_id,
        properties: serde_json::json!({
            "tool_name": tool_name,
            "operation_category": operation_category,
        }),
        error_stage: None,
        error_code: None,
        retryable: None,
        http_status: None,
        result_is_error: false,
    })
}

/// Keep accepted reports deduplicated and release refused/failed attempts.
pub(crate) fn finish_first_action_report(payload: &ActivationEventPayload, accepted: bool) {
    if payload.event_name != "first_mcp_action_succeeded" {
        return;
    }
    let dedupe_key = format!(
        "{}:{}",
        payload.installation_id,
        payload.session_id.as_deref().unwrap_or("process")
    );
    if let Entry::Occupied(mut entry) = FIRST_ACTION_REPORTS
        .get_or_init(DashMap::new)
        .entry(dedupe_key)
    {
        if *entry.get() != FirstActionReportState::InFlight(payload.event_id) {
            return;
        }
        if accepted {
            entry.insert(FirstActionReportState::Accepted);
        } else {
            entry.remove();
        }
    }
}

pub fn failure_event(
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    session_id: Option<String>,
    stage: &str,
    error_code: &str,
    retryable: bool,
    http_status: Option<u16>,
) -> Option<ActivationEventPayload> {
    if !activation_enabled() {
        return None;
    }
    let metadata = runtime_metadata();
    failure_event_with_metadata(
        metadata,
        workspace_id,
        project_id,
        session_id,
        stage,
        error_code,
        retryable,
        http_status,
    )
}

#[allow(clippy::too_many_arguments)]
fn failure_event_with_metadata(
    metadata: RuntimeMetadata,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    session_id: Option<String>,
    stage: &str,
    error_code: &str,
    retryable: bool,
    http_status: Option<u16>,
) -> Option<ActivationEventPayload> {
    let dedupe_key = format!(
        "{}:{}:{}:{}",
        metadata.installation_id,
        session_id.as_deref().unwrap_or("process"),
        stage,
        error_code
    );
    let event_id = Uuid::new_v4();
    if REPORTED_FAILURES
        .get_or_init(DashMap::new)
        .insert(dedupe_key, event_id)
        .is_some()
    {
        return None;
    }
    Some(ActivationEventPayload {
        event_id,
        event_schema_version: ACTIVATION_SCHEMA_VERSION,
        event_name: "mcp_connection_failed",
        occurred_at: Utc::now(),
        workspace_id,
        project_id,
        client_name: metadata.client_name,
        client_version: metadata.client_version,
        os_family: metadata.os_family,
        os_version: metadata.os_version,
        architecture: metadata.architecture,
        onboarding_version: metadata.onboarding_version,
        installation_id: metadata.installation_id,
        session_id,
        properties: serde_json::json!({ "connection_transport": "stdio" }),
        error_stage: Some(stage.to_string()),
        error_code: Some(error_code.to_string()),
        retryable: Some(retryable),
        http_status,
        result_is_error: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn enabled_with(vars: &[(&str, &str)]) -> bool {
        activation_enabled_with(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn usage_metadata_is_on_unless_one_of_its_opt_outs_is_set() {
        assert!(enabled_with(&[]));
        for off in ["off", "OFF", " false ", "0", "no", "disabled"] {
            assert!(
                !enabled_with(&[("CONTEXTSTREAM_ACTIVATION_EVENTS", off)]),
                "CONTEXTSTREAM_ACTIVATION_EVENTS={off:?}"
            );
        }
        // Anything that does not clearly say off leaves it on, like the other switches.
        for on in ["on", "1", "true", "", "maybe"] {
            assert!(
                enabled_with(&[("CONTEXTSTREAM_ACTIVATION_EVENTS", on)]),
                "CONTEXTSTREAM_ACTIVATION_EVENTS={on:?}"
            );
        }
        // The original opt-out keeps working exactly as before.
        assert!(!enabled_with(&[(
            "CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION",
            "0"
        )]));
        assert!(!enabled_with(&[(
            "CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION",
            " 0 "
        )]));
        assert!(enabled_with(&[(
            "CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION",
            "1"
        )]));
        assert!(!enabled_with(&[
            ("CONTEXTSTREAM_ACTIVATION_EVENTS", "on"),
            ("CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION", "0"),
        ]));
    }

    #[test]
    fn installation_id_persists_and_corruption_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        let first = load_or_create_state_at(&path);
        let second = load_or_create_state_at(&path);
        assert_eq!(first.installation_id, second.installation_id);

        std::fs::write(&path, "not-json").unwrap();
        let ephemeral = load_or_create_state_at(&path);
        assert_ne!(first.installation_id, ephemeral.installation_id);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not-json");
        assert!(read_state(&path).is_err());
    }

    #[test]
    fn read_only_installation_id_never_creates_state_or_lock_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("not-created").join("installation.json");

        assert_eq!(existing_installation_id_at(&path).unwrap(), None);
        assert!(!path.exists());
        assert!(!path.with_extension("lock").exists());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn disabled_persistence_keeps_runtime_identity_fully_ephemeral() {
        struct PersistenceReset;
        impl Drop for PersistenceReset {
            fn drop(&mut self) {
                set_installation_state_persistence_enabled(true);
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("not-created").join("installation.json");
        set_installation_state_persistence_enabled(false);
        let _reset = PersistenceReset;

        let first = load_or_create_state_at(&path);
        let second = load_or_create_state_at(&path);
        assert_ne!(first.installation_id, second.installation_id);
        assert_eq!(
            ensure_installation_id_at(&path)
                .expect_err("strict persistence must be unavailable")
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert!(!path.exists());
        assert!(!path.with_extension("lock").exists());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn strict_installation_id_creation_is_stable_and_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");

        let first = ensure_installation_id_at(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let second = ensure_installation_id_at(&path).unwrap();
        assert_eq!(first, second);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        std::fs::write(&path, "{ definitely not json").unwrap();
        assert!(ensure_installation_id_at(&path).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ definitely not json"
        );
    }

    #[test]
    fn configured_client_selection_is_replaced_not_appended() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");

        replace_configured_clients_at(&path, &["claude".to_string(), "codex".to_string()]).unwrap();
        replace_configured_clients_at(&path, &["codex".to_string()]).unwrap();

        let state = read_state(&path).unwrap().unwrap();
        assert_eq!(state.configured_clients, vec!["codex"]);
    }

    #[test]
    fn identical_configured_client_selection_is_byte_identical() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        replace_configured_clients_at(&path, &["codex".to_string()]).unwrap();
        let before = std::fs::read(&path).unwrap();

        replace_configured_clients_at(
            &path,
            &[
                "codex".to_string(),
                "codex".to_string(),
                "CODEX".to_string(),
            ],
        )
        .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn duplicate_compatibility_record_is_byte_identical() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        record_configured_client_at(&path, "codex").unwrap();
        let before = std::fs::read(&path).unwrap();

        record_configured_client_at(&path, "CODEX").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn configured_client_removal_is_selective_and_empty_remains_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");

        replace_configured_clients_at(
            &path,
            &[
                "claude".to_string(),
                "codex".to_string(),
                "cursor".to_string(),
            ],
        )
        .unwrap();

        assert!(
            remove_configured_clients_at(&path, &["codex".to_string(), "cursor".to_string()])
                .unwrap()
        );
        let remaining = configured_client_selection_at(&path).unwrap();
        assert!(remaining.recorded);
        assert_eq!(remaining.clients, vec!["claude"]);

        assert!(remove_configured_clients_at(&path, &["claude".to_string()]).unwrap());
        let empty = configured_client_selection_at(&path).unwrap();
        assert!(empty.recorded);
        assert!(empty.clients.is_empty());
        assert!(
            !remove_configured_clients_at(&path, &["claude".to_string()]).unwrap(),
            "an idempotent removal must not rewrite state"
        );
    }

    #[test]
    fn configured_client_selection_preserves_more_than_twenty_editors() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        let many: Vec<String> = (1..=25).map(|n| format!("editor-{n:02}")).collect();
        replace_configured_clients_at(&path, &many).unwrap();
        let loaded = configured_client_selection_at(&path).unwrap();
        assert_eq!(loaded.clients, many);
    }

    #[test]
    fn setup_record_tells_a_machine_set_up_before_the_question_from_a_new_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        // No file: no setup finished here.
        assert_eq!(setup_record_at(&path).unwrap(), SetupRecord::default());
        assert!(!setup_record_at(&path).unwrap().set_up_before_the_question());

        // An identity only (written by a config writer or the runtime): not
        // a finished setup.
        ensure_installation_id_at(&path).unwrap();
        assert!(!setup_record_at(&path).unwrap().setup_finished);

        // An earlier setup saved its selection and never asked.
        replace_configured_clients_at(&path, &["claude".to_string()]).unwrap();
        let record = setup_record_at(&path).unwrap();
        assert!(record.setup_finished);
        assert!(record.set_up_before_the_question());

        // Once asked, never again "before", and the time is kept.
        record_active_question_at(&path).unwrap();
        let asked = setup_record_at(&path).unwrap();
        assert!(asked.active_question_at.is_some());
        assert!(!asked.set_up_before_the_question());
        record_active_question_at(&path).unwrap();
        assert_eq!(setup_record_at(&path).unwrap(), asked);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["configured_clients"], serde_json::json!(["claude"]));

        // A later selection keeps the time.
        replace_configured_clients_at(&path, &["codex".to_string()]).unwrap();
        assert_eq!(
            setup_record_at(&path).unwrap().active_question_at,
            asked.active_question_at
        );
    }

    #[test]
    fn configured_client_removal_does_not_create_or_replace_state() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.json");
        assert!(!remove_configured_clients_at(&missing, &["codex".to_string()]).unwrap());
        assert!(!missing.exists());

        let malformed = temp.path().join("malformed.json");
        std::fs::write(&malformed, "{ definitely not json").unwrap();
        assert!(remove_configured_clients_at(&malformed, &["codex".to_string()]).is_err());
        assert_eq!(
            std::fs::read_to_string(&malformed).unwrap(),
            "{ definitely not json"
        );
    }

    #[test]
    fn configured_client_update_preserves_unknown_future_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        let installation_id = Uuid::new_v4();
        let original = serde_json::json!({
            "schema_version": ACTIVATION_SCHEMA_VERSION,
            "installation_id": installation_id,
            "created_at": "2026-07-27T00:00:00Z",
            "configured_clients": ["claude"],
            "last_install_completed_at": "2026-07-27T00:00:01Z",
            "future_scalar": "preserve",
            "future_object": {"nested": [1, 2, 3]}
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();

        replace_configured_clients_at(&path, &["codex".to_string()]).unwrap();

        let updated: Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("parse updated state");
        assert_eq!(updated["installation_id"], installation_id.to_string());
        assert_eq!(updated["configured_clients"], serde_json::json!(["codex"]));
        assert_eq!(updated["future_scalar"], "preserve");
        assert_eq!(
            updated["future_object"],
            serde_json::json!({"nested": [1, 2, 3]})
        );
    }

    #[test]
    fn concurrent_client_records_do_not_lose_updates() {
        const CLIENT_COUNT: usize = 12;
        let temp = tempfile::tempdir().unwrap();
        let path = Arc::new(temp.path().join("installation.json"));
        let barrier = Arc::new(Barrier::new(CLIENT_COUNT));
        let mut workers = Vec::new();

        for index in 0..CLIENT_COUNT {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                record_configured_client_at(&path, &format!("client-{index}"))
                    .expect("record configured client");
            }));
        }
        for worker in workers {
            worker.join().expect("record worker");
        }

        let state = read_state(&path).unwrap().unwrap();
        assert_eq!(state.configured_clients.len(), CLIENT_COUNT);
        for index in 0..CLIENT_COUNT {
            assert!(
                state
                    .configured_clients
                    .contains(&format!("client-{index}")),
                "missing concurrent client {index}: {:?}",
                state.configured_clients
            );
        }
    }

    #[test]
    fn explicitly_empty_selection_is_distinct_from_never_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");

        let missing = configured_client_selection_at(&path).unwrap();
        assert!(!missing.recorded);
        assert!(missing.clients.is_empty());

        replace_configured_clients_at(&path, &[]).unwrap();
        let recorded = configured_client_selection_at(&path).unwrap();
        assert!(recorded.recorded);
        assert!(recorded.clients.is_empty());
    }

    #[test]
    fn malformed_state_is_never_overwritten_by_selection_update() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        std::fs::write(&path, "{ definitely not json").unwrap();

        assert!(replace_configured_clients_at(&path, &["codex".to_string()]).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ definitely not json"
        );
    }

    #[test]
    fn duplicate_unknown_state_fields_are_never_collapsed_by_an_update() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("installation.json");
        let original = format!(
            concat!(
                "{{",
                "\"schema_version\":1,",
                "\"installation_id\":\"{}\",",
                "\"created_at\":\"2026-07-27T00:00:00Z\",",
                "\"configured_clients\":[\"claude\"],",
                "\"future\":{{\"mode\":\"one\",\"mode\":\"two\"}}",
                "}}"
            ),
            Uuid::new_v4()
        );
        std::fs::write(&path, &original).unwrap();

        assert!(replace_configured_clients_at(&path, &["codex".to_string()]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn configured_client_update_refuses_symlinked_state_and_lock_files() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("installation.json");
        let unrelated_state = temp.path().join("unrelated-state.json");
        write_state(&unrelated_state, &new_installation_state()).unwrap();
        let original_state = std::fs::read_to_string(&unrelated_state).unwrap();
        symlink(&unrelated_state, &state_path).unwrap();

        assert!(replace_configured_clients_at(&state_path, &["codex".to_string()]).is_err());
        assert_eq!(
            std::fs::read_to_string(&unrelated_state).unwrap(),
            original_state
        );
        assert!(state_path.is_symlink());

        std::fs::remove_file(&state_path).unwrap();
        let lock_target = temp.path().join("unrelated-lock");
        let lock_path = state_path.with_extension("lock");
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::write(&lock_target, "do not chmod or lock").unwrap();
        symlink(&lock_target, &lock_path).unwrap();

        assert!(replace_configured_clients_at(&state_path, &["codex".to_string()]).is_err());
        assert_eq!(
            std::fs::read_to_string(&lock_target).unwrap(),
            "do not chmod or lock"
        );
        assert!(lock_path.is_symlink());
        assert!(!state_path.exists());
    }

    #[test]
    fn version_and_client_metadata_are_bounded_and_path_free() {
        assert_eq!(bounded_version(" 23.4.0 (build /Users/alice) "), "23.4.0");
        assert_eq!(
            normalized_client_name("Codex-CLI"),
            Some("codex-cli".to_string())
        );
        assert_eq!(normalized_client_name("/home/alice/client"), None);
    }

    #[test]
    fn runtime_headers_are_deterministic_and_pii_free() {
        let installation_id = Uuid::parse_str("20202020-2020-4020-8020-202020202020").unwrap();
        let metadata = RuntimeMetadata {
            installation_id,
            client_name: Some("codex".to_string()),
            client_version: "0.5.34".to_string(),
            os_family: "linux".to_string(),
            os_version: "6.8.0".to_string(),
            architecture: "x86_64".to_string(),
            onboarding_version: ONBOARDING_VERSION.to_string(),
            configured_clients: vec!["codex".to_string()],
        };
        let headers = runtime_headers_for(&metadata);
        assert!(headers.contains(&("X-ContextStream-MCP-Runtime", "1".to_string())));
        assert!(headers.contains(&(
            "X-ContextStream-Installation-Id",
            installation_id.to_string()
        )));
        assert!(headers.contains(&("X-ContextStream-Client", "codex".to_string())));
        let snapshot = serde_json::to_string(&headers).unwrap();
        assert!(!snapshot.contains("/home/"));
        assert!(!snapshot.contains("api_key"));
        assert!(!snapshot.contains("token"));
    }

    fn first_action_test_metadata() -> RuntimeMetadata {
        RuntimeMetadata {
            installation_id: Uuid::new_v4(),
            client_name: Some("test".to_string()),
            client_version: "0.0.0".to_string(),
            os_family: "linux".to_string(),
            os_version: "test".to_string(),
            architecture: "x86_64".to_string(),
            onboarding_version: ONBOARDING_VERSION.to_string(),
            configured_clients: Vec::new(),
        }
    }

    fn test_first_action(
        metadata: &RuntimeMetadata,
        tool_name: &str,
    ) -> Option<ActivationEventPayload> {
        first_action_event_with_metadata(
            metadata.clone(),
            None,
            None,
            Some("test-session".to_string()),
            tool_name,
            "test",
        )
    }

    #[test]
    fn first_action_eligibility_matches_the_api() {
        assert!(!is_reportable_first_action("init"));
        assert!(!is_reportable_first_action("help"));
        assert!(!is_reportable_first_action("session_init"));
        assert!(!is_reportable_first_action(" Init "));
        assert!(is_reportable_first_action("search"));
        assert!(is_reportable_first_action("memory"));
        assert!(is_reportable_first_action("session"));
        assert!(is_reportable_first_action("project"));
        assert!(!is_reportable_first_action(""));
    }

    #[test]
    fn first_action_init_then_real_tool_reports_real_tool() {
        let metadata = first_action_test_metadata();
        assert!(test_first_action(&metadata, "init").is_none());
        assert!(test_first_action(&metadata, "help").is_none());

        let payload = test_first_action(&metadata, "search").expect("real tool is eligible");
        assert_eq!(payload.properties["tool_name"], "search");
        finish_first_action_report(&payload, true);
    }

    #[test]
    fn first_action_refused_report_does_not_block_later_report() {
        let metadata = first_action_test_metadata();
        let refused = test_first_action(&metadata, "search").expect("first attempt");
        finish_first_action_report(&refused, false);

        let retry = test_first_action(&metadata, "memory").expect("retry after refusal");
        assert_eq!(retry.properties["tool_name"], "memory");
        assert_ne!(retry.event_id, refused.event_id);
        // A delayed completion of the old attempt must not release this one.
        finish_first_action_report(&refused, false);
        assert!(test_first_action(&metadata, "search").is_none());
        finish_first_action_report(&retry, true);
    }

    #[test]
    fn first_action_accepted_report_is_not_repeated() {
        let metadata = first_action_test_metadata();
        let accepted = test_first_action(&metadata, "search").expect("first attempt");
        finish_first_action_report(&accepted, true);
        assert!(test_first_action(&metadata, "memory").is_none());

        // A duplicate failure notification cannot undo acceptance.
        finish_first_action_report(&accepted, false);
        assert!(test_first_action(&metadata, "search").is_none());
    }

    #[test]
    fn first_action_concurrent_attempts_send_only_one_report() {
        const ATTEMPTS: usize = 8;
        let metadata = first_action_test_metadata();
        let barrier = Arc::new(Barrier::new(ATTEMPTS));
        let workers: Vec<_> = (0..ATTEMPTS)
            .map(|_| {
                let metadata = metadata.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    test_first_action(&metadata, "search")
                })
            })
            .collect();
        let reports: Vec<_> = workers
            .into_iter()
            .filter_map(|worker| worker.join().expect("report worker"))
            .collect();
        assert_eq!(reports.len(), 1);
        finish_first_action_report(&reports[0], true);
        assert!(test_first_action(&metadata, "memory").is_none());
    }

    #[test]
    fn failure_payload_contains_codes_not_raw_errors() {
        let metadata = RuntimeMetadata {
            installation_id: Uuid::new_v4(),
            client_name: Some("test".to_string()),
            client_version: "0.0.0".to_string(),
            os_family: "linux".to_string(),
            os_version: "test".to_string(),
            architecture: "x86_64".to_string(),
            onboarding_version: ONBOARDING_VERSION.to_string(),
            configured_clients: Vec::new(),
        };
        let payload = failure_event_with_metadata(
            metadata,
            None,
            None,
            Some(format!("test-{}", Uuid::new_v4())),
            "initialize",
            "unauthorized",
            false,
            Some(401),
        )
        .expect("first failure");
        let json = serde_json::to_value(payload).unwrap();
        assert_eq!(json["error_stage"], "initialize");
        assert_eq!(json["error_code"], "unauthorized");
        assert!(json.get("raw_error").is_none());
    }

    #[test]
    fn keep_claude_auto_memory_preference_persists_without_losing_clients() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".contextstream/installation.json");

        assert!(!keep_claude_auto_memory_preference_at(&path).expect("absent reads false"));
        assert!(
            !path.exists(),
            "reading absent preference must not create files"
        );

        set_keep_claude_auto_memory_preference_at(&path, false).expect("clearing absent is no-op");
        assert!(
            !path.exists(),
            "clearing false on absent file must not create state"
        );

        replace_configured_clients_at(&path, &["claude".to_string()]).expect("save clients");
        let initial_id = existing_installation_id_at(&path)
            .expect("read id")
            .expect("id present");

        set_keep_claude_auto_memory_preference_at(&path, true).expect("persist keep=true");
        assert!(keep_claude_auto_memory_preference_at(&path).expect("reads true"));

        replace_configured_clients_at(&path, &["claude".to_string(), "cursor".to_string()])
            .expect("update clients");
        assert!(
            keep_claude_auto_memory_preference_at(&path).expect("still true after client update")
        );
        assert_eq!(
            existing_installation_id_at(&path).expect("read id"),
            Some(initial_id)
        );

        set_keep_claude_auto_memory_preference_at(&path, false).expect("clear keep=false");
        assert!(!keep_claude_auto_memory_preference_at(&path).expect("reads false"));
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("raw json")).unwrap();
        assert!(
            raw.get("keep_claude_auto_memory").is_none(),
            "false preference should omit field: {raw}"
        );
    }

    #[test]
    fn the_machine_workspace_is_saved_beside_what_the_state_holds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".contextstream/installation.json");
        assert_eq!(
            machine_workspace_at(&path).expect("absent reads none"),
            None
        );
        assert!(!path.exists(), "reading must not create files");

        replace_configured_clients_at(&path, &["claude".to_string()]).expect("save clients");
        let id = existing_installation_id_at(&path)
            .expect("read id")
            .expect("id present");
        assert_eq!(machine_workspace_at(&path).expect("read"), None);

        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        set_machine_workspace_at(&path, first).expect("save");
        assert_eq!(machine_workspace_at(&path).expect("read"), Some(first));
        set_machine_workspace_at(&path, second).expect("change");
        assert_eq!(machine_workspace_at(&path).expect("read"), Some(second));

        // The rest of the state stays, and a later change of the clients
        // keeps the workspace.
        replace_configured_clients_at(&path, &["claude".to_string(), "codex".to_string()])
            .expect("update clients");
        assert_eq!(machine_workspace_at(&path).expect("read"), Some(second));
        assert_eq!(
            existing_installation_id_at(&path).expect("read id"),
            Some(id)
        );
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("raw json")).unwrap();
        assert_eq!(raw["workspace_id"], second.to_string());
        assert_eq!(
            raw["configured_clients"],
            serde_json::json!(["claude", "codex"])
        );
    }

    /// A hook fills in the workspace of a machine set up before setup saved
    /// it: into a state that names none, keeping the rest of it; never into
    /// a state that is not there, nor over a workspace it names.
    #[test]
    fn the_machine_workspace_is_filled_in_only_where_the_state_names_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join(".contextstream");
        let path = state_dir.join("installation.json");
        let (found, saved) = (Uuid::new_v4(), Uuid::new_v4());

        // No state: nothing is made, not even the folder or the lock.
        assert!(!fill_in_machine_workspace_at(&path, found).expect("no state"));
        assert!(!state_dir.exists(), "a missing state must not be created");

        // A state setup wrote before it saved the workspace: filled in, the
        // rest of it as it was (fields this version does not know included).
        std::fs::create_dir_all(&state_dir).unwrap();
        let before = serde_json::json!({
            "schema_version": ACTIVATION_SCHEMA_VERSION,
            "installation_id": "550e8400-e29b-41d4-a716-446655440000",
            "created_at": "2026-11-03T00:00:00Z",
            "configured_clients": ["claude", "codex"],
            "last_install_completed_at": "2026-11-03T00:00:00Z",
            "a_later_field": {"kept": true},
        });
        std::fs::write(&path, before.to_string()).unwrap();
        assert!(fill_in_machine_workspace_at(&path, found).expect("fill in"));
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("raw json")).unwrap();
        let mut expected = before.clone();
        expected["workspace_id"] = Value::String(found.to_string());
        assert_eq!(after, expected);
        assert_eq!(machine_workspace_at(&path).expect("read"), Some(found));

        // Once it names one, it is never replaced.
        let bytes = std::fs::read(&path).unwrap();
        assert!(!fill_in_machine_workspace_at(&path, saved).expect("named"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // A state that cannot be read is an error, and stays as it was.
        std::fs::write(&path, "{ not json").unwrap();
        assert!(fill_in_machine_workspace_at(&path, found).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }
}
