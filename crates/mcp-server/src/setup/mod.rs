//! Setup wizard for ContextStream MCP server.
//!
//! Provides an interactive setup experience for onboarding users:
//! - Authentication (browser login or API key paste)
//! - Editor detection and configuration
//! - Workspace and project setup
//! - AI rules generation

pub mod account_learning;
pub mod account_switch;
mod antigravity_plugin;
pub mod clients;

/// `export-antigravity-plugin`: the files of the public Antigravity plugin
/// repository, generated from the code setup uses for its own plugin.
pub fn export_antigravity_plugin(out: Option<&std::path::Path>, json: bool) -> anyhow::Result<()> {
    antigravity_plugin::export(out, json)
}
pub mod codex_hooks;
mod context_hooks;
mod credentials;
pub mod doctor;
pub mod editors;
pub mod git_hooks;
mod hooks;
pub mod local_memory_import;
pub(crate) mod mcp_config;
mod pending_connection;
pub mod profile;
mod project_git;
mod prompts;
mod remote_checks;
mod rules;
pub mod safe_edit;
mod team_guidance;
pub mod ui;
mod watch_service;
pub mod where_on;
mod wizard;
mod wizard_config;

pub use credentials::*;
pub use hooks::install_binary;
pub use hooks::install_binary_bytes;
pub use hooks::install_binary_bytes_checked;
pub use hooks::managed_binary_path;
pub use hooks::MANAGED_HOOK_ARGUMENT;
pub use pending_connection::*;
pub use prompts::*;
pub(crate) use rules::AutomaticProjectRules;
#[cfg(test)]
pub(crate) use rules::RemovedProjectRules;
pub use watch_service::{
    register_managed_sync_bridge, sync_bridge_registration_status, unregister_managed_sync_bridge,
    SyncBridgeActivationState, SyncBridgeRegistrationState, SyncBridgeServiceRegistration,
};
pub use wizard_config::*;

pub use mcp_config::generate_all_configs_json;
pub use mcp_config::generate_config_json;
pub use rules::install_canonical_rules_hash;

use anyhow::{Context, Result};
use console::style;
use mcp_client::{ContextParams, ContextStreamClient, IngestLocalParams, IngestProgressEvent};
use mcp_types::{
    build_harness_teaching, Config, HarnessTeachingContract, HarnessTeachingDelivery,
    HARNESS_TEACHING_VERSION,
};
use serde::Serialize;
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tracing::warn;

/// Activity marks in the ContextCode style (see [`ui::Mark`]), carrying the
/// trailing space the old emoji constants had so existing format strings
/// keep their alignment, and the CLI's two-space margin so status lines line
/// up with the reports around them (#253).
struct MarkPrefix(ui::Mark);

impl std::fmt::Display for MarkPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{} ", ui::GUTTER, ui::ui().mark(self.0))
    }
}

static CHECK: MarkPrefix = MarkPrefix(ui::Mark::Ok);
static CROSS: MarkPrefix = MarkPrefix(ui::Mark::Fail);
static PLANNED: MarkPrefix = MarkPrefix(ui::Mark::Pending);

/// The status line for one change: `✓ <done>` once it is written, and
/// `○ <planned>` under `--dry-run`, which writes nothing (#249).
fn change_line(done: impl std::fmt::Display, planned: impl std::fmt::Display) -> String {
    if safe_edit::is_dry_run() {
        format!("{PLANNED} {planned}")
    } else {
        format!("{CHECK} {done}")
    }
}

/// Set while setup's final hook refresh runs: setup already reported what it
/// configured, so the refresh prints only problems.
static QUIET_HOOK_REFRESH: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Progress notes from `update-hooks`, silenced during setup's own refresh.
macro_rules! refresh_note {
    ($($arg:tt)*) => {
        if !QUIET_HOOK_REFRESH.load(std::sync::atomic::Ordering::Relaxed) && !ui::is_quiet() {
            eprintln!($($arg)*);
        }
    };
}

/// A progress or confirmation line on stderr, silenced by `-q` / `--quiet`
/// ("errors only", #255). Failures keep using `eprintln!`.
macro_rules! note {
    ($($arg:tt)*) => {
        if !ui::is_quiet() {
            eprintln!($($arg)*);
        }
    };
}

/// Truthful terminal/API outcome for a setup invocation.
///
/// Setup can prove that configuration files are healthy, but it cannot prove
/// that an editor has reloaded them or completed an MCP handshake. Runtime
/// connection is therefore never inferred from installer completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SetupCompletionState {
    DryRunPreview,
    NoClientConfigured,
    RulesOnlyReady,
    RepairRequired,
    AccountOnly,
    ProjectRequired,
    IndexRequired,
    RestartRequired,
}

impl SetupCompletionState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::DryRunPreview => "dry_run_preview",
            Self::NoClientConfigured => "no_client_configured",
            Self::RulesOnlyReady => "rules_only_ready",
            Self::RepairRequired => "repair_required",
            Self::AccountOnly => "account_only",
            Self::ProjectRequired => "project_required",
            Self::IndexRequired => "index_required",
            Self::RestartRequired => "restart_required",
        }
    }
}

/// Privacy-bounded evidence behind a setup outcome. No local paths, hostnames,
/// credentials, or free-form errors are included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SetupCompletionEvidence {
    pub state: SetupCompletionState,
    pub configured_editor_count: usize,
    pub mcp_editor_count: usize,
    pub project_path_selected: bool,
    pub project_selected: bool,
    pub binding_established: bool,
    pub index_started: bool,
    pub awaiting_first_files: bool,
    pub doctor_healthy: bool,
    pub account_only_requested: bool,
    pub runtime_connected: bool,
}

pub(crate) fn setup_completion_evidence(
    configured_editor_count: usize,
    mcp_editor_count: usize,
    project_path_selected: bool,
    project_selected: bool,
    binding_established: bool,
    index_started: bool,
    awaiting_first_files: bool,
    doctor_healthy: bool,
    account_only_requested: bool,
    dry_run: bool,
) -> SetupCompletionEvidence {
    let state = if dry_run {
        SetupCompletionState::DryRunPreview
    } else if configured_editor_count == 0 {
        SetupCompletionState::NoClientConfigured
    } else if !doctor_healthy {
        SetupCompletionState::RepairRequired
    } else if mcp_editor_count == 0 {
        SetupCompletionState::RulesOnlyReady
    } else if account_only_requested {
        SetupCompletionState::AccountOnly
    } else if !project_path_selected || !project_selected || !binding_established {
        SetupCompletionState::ProjectRequired
    } else if !index_started && !awaiting_first_files {
        SetupCompletionState::IndexRequired
    } else {
        SetupCompletionState::RestartRequired
    };

    SetupCompletionEvidence {
        state,
        configured_editor_count,
        mcp_editor_count,
        project_path_selected,
        project_selected,
        binding_established,
        index_started,
        awaiting_first_files,
        doctor_healthy,
        account_only_requested,
        // Only a server-observed editor handshake may set this true. Setup
        // never fabricates that evidence from files it just wrote.
        runtime_connected: false,
    }
}

pub(crate) const fn first_value_prompt() -> &'static str {
    "Use ContextStream to summarize this repository, cite the files you relied on, and tell me one active decision or risk that should affect my next change."
}

/// Content-capable setup may trust a project only when the API positively
/// attests the exact workspace relationship. A missing workspace is
/// ambiguity, not permission to persist a local upload binding.
pub fn project_workspace_is_verified(
    actual_workspace_id: Option<uuid::Uuid>,
    expected_workspace_id: uuid::Uuid,
) -> bool {
    matches!(
        classify_project_workspace(actual_workspace_id, expected_workspace_id),
        WorkspaceOwnershipEvidence::Attested
    )
}

/// What the project payload told us about workspace ownership.
///
/// The distinction that matters is *contradicted* vs *unattested*. A project
/// that names a different workspace is a hard refusal — no second opinion can
/// override it. A project that names no workspace at all is merely silence,
/// and silence is resolvable by asking a different question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOwnershipEvidence {
    /// The payload named exactly the expected workspace.
    Attested,
    /// The payload named a different workspace.
    Contradicted,
    /// The payload carried no workspace at all.
    Unattested,
}

pub fn classify_project_workspace(
    actual_workspace_id: Option<uuid::Uuid>,
    expected_workspace_id: uuid::Uuid,
) -> WorkspaceOwnershipEvidence {
    match actual_workspace_id {
        Some(actual) if actual == expected_workspace_id => WorkspaceOwnershipEvidence::Attested,
        Some(_) => WorkspaceOwnershipEvidence::Contradicted,
        None => WorkspaceOwnershipEvidence::Unattested,
    }
}

/// Pages the workspace-scoped project listing looking for `project_id`.
///
/// The server applies `workspace_id` as a real filter, so presence in this
/// listing is a positive attestation of membership — not a weaker substitute
/// for one. Any transport failure propagates: the caller must fail closed.
async fn project_appears_in_workspace_listing(
    client: &ContextStreamClient,
    project_id: uuid::Uuid,
    workspace_id: uuid::Uuid,
) -> Result<bool> {
    const PAGE_SIZE: i64 = 100;
    // Bounded so a paginating server that never shrinks a page cannot spin
    // here forever. 50 pages is far past any real workspace.
    const MAX_PAGES: i64 = 50;

    for page in 1..=MAX_PAGES {
        let items = client
            .list_projects(Some(workspace_id), Some(page), Some(PAGE_SIZE))
            .await?;
        if items.iter().any(|project| project.id == project_id) {
            return Ok(true);
        }
        // Stop on an empty page rather than on a short one. The server clamps
        // page_size to its own maximum, so a "short" page is not evidence of
        // the last page — treating it as one would silently miss projects and
        // refuse a legitimate binding.
        if items.is_empty() {
            return Ok(false);
        }
    }

    anyhow::bail!(
        "Workspace {} lists more than {} projects; ownership of project {} could not be confirmed",
        workspace_id,
        PAGE_SIZE * MAX_PAGES,
        project_id
    )
}

/// Prove that `project_id` belongs to `expected_workspace_id`, or fail.
///
/// Ownership is confirmed from the project payload when it carries the field,
/// and otherwise from the workspace-scoped listing. Both are positive
/// attestations from the server; neither trusts local state. This deliberately
/// does not treat a missing `workspace_id` as proof of anything — it only
/// stops treating it as *disproof*, which is what made the check unsatisfiable
/// against an API that never serialized the field (MCP v0.5.47–v0.5.59).
pub async fn require_project_workspace_ownership(
    client: &ContextStreamClient,
    project_id: uuid::Uuid,
    project_workspace_id: Option<uuid::Uuid>,
    expected_workspace_id: uuid::Uuid,
) -> Result<()> {
    match classify_project_workspace(project_workspace_id, expected_workspace_id) {
        WorkspaceOwnershipEvidence::Attested => Ok(()),
        WorkspaceOwnershipEvidence::Contradicted => anyhow::bail!(
            "Project {} belongs to workspace {}, not {}",
            project_id,
            project_workspace_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            expected_workspace_id
        ),
        WorkspaceOwnershipEvidence::Unattested => {
            // The project payload omitted ownership. Ask the server the
            // question it does answer: which projects are in this workspace?
            let listed =
                project_appears_in_workspace_listing(client, project_id, expected_workspace_id)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "Could not confirm that project {} belongs to workspace {}: {}",
                            project_id,
                            expected_workspace_id,
                            error
                        )
                    })?;
            if listed {
                Ok(())
            } else {
                anyhow::bail!(
                    "Project {} is not listed in workspace {}",
                    project_id,
                    expected_workspace_id
                )
            }
        }
    }
}

/// Establish the machine-local checkout identity only from an explicit setup
/// flow and only after an uncached API ownership check. Git checkouts retain
/// their common-directory identity; explicitly selected non-Git folders get a
/// folder-local identity so the managed bridge can sync the first files that
/// appear without setup silently creating a Git repository.
pub(crate) async fn establish_validated_setup_binding(
    client: &ContextStreamClient,
    folder: &Path,
    workspace: &WorkspaceInfo,
    project: Option<&ProjectInfo>,
) -> Result<bool> {
    let workspace_id = uuid::Uuid::parse_str(&workspace.id)
        .map_err(|_| anyhow::anyhow!("Invalid selected workspace ID: {}", workspace.id))?;
    let project_id = project
        .map(|project| uuid::Uuid::parse_str(&project.id))
        .transpose()
        .map_err(|_| anyhow::anyhow!("Invalid selected project ID"))?;
    if let Some(project_id) = project_id {
        let current = client.get_project_fresh(project_id).await?;
        require_project_workspace_ownership(client, project_id, current.workspace_id, workspace_id)
            .await
            .map_err(|error| anyhow::anyhow!("{}; no checkout binding was established", error))?;
    }

    if safe_edit::is_dry_run() {
        // The editor-specific workspace config writer already records the
        // checkout config diff. Do not invoke mcp-session here: explicit
        // binding also mints an opaque fingerprint and updates the machine
        // mapping registry, neither of which may happen in a dry run.
        return Ok(true);
    }

    match mcp_session::auto_init::establish_folder_binding(
        folder.to_string_lossy().as_ref(),
        workspace_id,
        &workspace.name,
        project_id,
        project.map(|project| project.name.as_str()),
    )
    .await
    {
        Ok(_) => Ok(true),
        Err(error) => Err(anyhow::anyhow!(
            "Could not establish trusted checkout identity: {}",
            error
        )),
    }
}

/// Sanitize an indexing error string before showing it to the end user.
///
/// Removes internal infrastructure details — host:port pairs, internal
/// IPv4/IPv6 addresses, Rust transport-error type names, gRPC metadata
/// noise — and collapses to a short, actionable message. Operators
/// debugging the same incident in tracing logs still see the full
/// detail; the user just sees that something upstream is down and what
/// to do about it.
fn sanitize_index_error<E: std::fmt::Display>(error: E) -> String {
    let raw = error.to_string();

    // Common signals → user-friendly mappings, in priority order. The
    // first match wins so we don't double-classify.
    let lower = raw.to_lowercase();
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("elapsed")
        || lower.contains("(504)")
        || lower.contains("connect error")
        || lower.contains("transport error")
        || lower.contains("connection refused")
    {
        return "indexing service is temporarily unreachable; keep hosted MCP configured, \
                then retry with `project(action=\"index\")` and verify the exact checkout \
                with `project(action=\"index_status\")`"
            .to_string();
    }
    if lower.contains("(429)") || lower.contains("rate limit") {
        return "indexing rate-limited; please retry in a moment".to_string();
    }
    if lower.contains("(401)") || lower.contains("unauthorized") {
        return "auth expired; re-authenticate with `contextstream-mcp setup`".to_string();
    }
    if lower.contains("(403)") {
        return "permission denied for this workspace/project — check that the \
                resolved scope matches the project you intend to index"
            .to_string();
    }

    // Generic scrub for anything else: drop URLs, host:port pairs, IP
    // addresses, and a few well-known Rust internal identifiers, then
    // collapse whitespace so the result reads as one tidy line.
    let stripped = strip_internal_infra(&raw);
    if stripped.trim().is_empty() {
        "indexing failed; keep hosted MCP configured, retry with \
         `project(action=\"index\")`, then verify with `project(action=\"index_status\")`"
            .to_string()
    } else {
        stripped
    }
}

fn strip_internal_infra(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        // Drop anything that looks like a URL, host:port, IPv4, or
        // gRPC metadata block. Keep ordinary words.
        let trimmed = word.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ':' | ';' | '"'));
        let lower = trimmed.to_ascii_lowercase();
        let drop = lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("grpc://")
            || lower.contains("metadatamap")
            || lower.contains("tonic::")
            || lower.contains("hyper::")
            || lower.contains("connecterror")
            || is_ip_or_host_port(trimmed);
        if !drop {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    // Collapse repeated punctuation that's left after dropping fields
    // like "Failed to connect to <url>:" — that trailing colon looks
    // weird without the URL.
    out.replace(": :", ":")
        .replace("()", "")
        .replace("  ", " ")
        .trim_end_matches([':', '.', ',', ' '])
        .to_string()
}

fn is_ip_or_host_port(value: &str) -> bool {
    // Quick check: contains ":" with digits on both sides, OR looks like
    // an IPv4 (four dot-separated digit groups), OR ends in a port suffix.
    let stripped = value.trim_end_matches('/').trim_start_matches('/');
    let mut octets = 0;
    let mut has_only_ip_chars = true;
    for ch in stripped.chars() {
        if ch == '.' {
            octets += 1;
        } else if !ch.is_ascii_digit() && ch != ':' {
            has_only_ip_chars = false;
            break;
        }
    }
    if has_only_ip_chars && octets >= 3 && stripped.contains('.') {
        return true;
    }
    if let Some(idx) = stripped.rfind(':') {
        let port = &stripped[idx + 1..];
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}
const ENV_SETUP_TRANSPORT: &str = "CONTEXTSTREAM_SETUP_TRANSPORT";
const ENV_ALLOW_LOCAL_MCP: &str = "CONTEXTSTREAM_ALLOW_LOCAL_MCP";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupIndexChoice {
    Foreground,
    Background,
    Skip,
}

fn info_label() -> String {
    format!("{}{} ", ui::GUTTER, ui::ui().mark(ui::Mark::Info))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupTransportPreference {
    HostedRemote,
    LocalBinary,
}

impl SetupTransportPreference {
    fn as_marker_value(self) -> &'static str {
        match self {
            SetupTransportPreference::HostedRemote => "remote",
            SetupTransportPreference::LocalBinary => "local",
        }
    }
}

fn parse_setup_transport_preference(value: &str) -> Option<SetupTransportPreference> {
    match value.trim().to_ascii_lowercase().as_str() {
        "remote" | "hosted" | "hosted-remote" => Some(SetupTransportPreference::HostedRemote),
        "local" | "binary" | "local-binary" => Some(SetupTransportPreference::LocalBinary),
        _ => None,
    }
}

fn local_mcp_override_allowed_from_env_value(value: Option<&str>) -> bool {
    matches!(
        value.map(|value| value.trim().to_ascii_lowercase()),
        Some(value) if matches!(value.as_str(), "1" | "true" | "yes" | "allow" | "recovery")
    )
}

pub fn local_mcp_override_allowed() -> bool {
    local_mcp_override_allowed_from_env_value(std::env::var(ENV_ALLOW_LOCAL_MCP).ok().as_deref())
}

/// Local-mode MCP config generation is allowed when EITHER of these consent
/// signals is present:
///
/// 1. `CONTEXTSTREAM_ALLOW_LOCAL_MCP` env var is set to a truthy value (the
///    one-shot/recovery override — works without persistent setup state).
/// 2. The persisted transport-mode marker (`~/.contextstream/setup-transport-mode`)
///    is `local` (the persistent opt-in written by the setup wizard or by an
///    explicit `update-configs` flow).
///
/// Treating the marker as a valid consent signal removes the friction where
/// agents iterating in a configured local-mode environment (e.g. `cstest`)
/// would otherwise have to remember to export the env var on every shell.
pub fn local_mcp_allowed() -> bool {
    local_mcp_override_allowed()
        || matches!(
            read_setup_transport_marker(),
            Some(SetupTransportPreference::LocalBinary)
        )
}

fn take_preselected_setup_transport_preference() -> Option<SetupTransportPreference> {
    static PRESELECTED: OnceLock<Mutex<Option<SetupTransportPreference>>> = OnceLock::new();

    let slot = PRESELECTED.get_or_init(|| {
        Mutex::new(
            std::env::var(ENV_SETUP_TRANSPORT)
                .ok()
                .and_then(|value| parse_setup_transport_preference(&value)),
        )
    });

    slot.lock().ok()?.take()
}

pub fn setup_transport_marker_path() -> PathBuf {
    contextstream_config_dir().join("setup-transport-mode")
}

pub fn write_setup_transport_marker(mode: SetupTransportPreference) -> Result<()> {
    let path = setup_transport_marker_path();
    // This is wholly generated state, not a user-authored config. Match the
    // shell installer's trailing newline and avoid accumulating recovery
    // sidecars for a two-value marker.
    safe_edit::write_owned_file_if_changed(&path, &format!("{}\n", mode.as_marker_value()))?;
    let backup = safe_edit::backup_path(&path)?;
    if let Some(existing) = safe_edit::read_recovery_file(&backup)? {
        safe_edit::remove_owned_file_if_unchanged(&backup, &existing)?;
    }
    Ok(())
}

/// Read the persisted transport-mode marker, if any.
///
/// Returns `None` when the marker file does not exist or contains an
/// unrecognized value. Setup writes this file when the user chooses local vs
/// remote transport; `update_configs` consults it to keep editor MCP configs
/// aligned with the user's stated preference.
pub fn read_setup_transport_marker() -> Option<SetupTransportPreference> {
    read_setup_transport_marker_result().ok().flatten()
}

/// Read the transport marker without conflating missing state with malformed
/// or unreadable state. Config-refresh commands use this form so damage to the
/// marker cannot silently switch a user's editors from local to remote mode.
pub fn read_setup_transport_marker_result() -> Result<Option<SetupTransportPreference>> {
    let path = setup_transport_marker_path();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Could not read transport marker {}", path.display()))
        }
    };
    parse_setup_transport_preference(&raw)
        .map(Some)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid transport marker at {}; expected 'remote' or 'local'. Refusing to rewrite editor configs.",
                path.display()
            )
        })
}

/// Tell the operator an explicitly requested editor is discontinued upstream.
/// The request is still honored so existing installs remain maintainable.
pub(crate) fn warn_deprecated_editors(requested: &[editors::Editor]) {
    for editor in requested.iter().filter(|editor| editor.is_deprecated()) {
        let hint = editor
            .deprecation_successor()
            .map(|successor| {
                format!(
                    "discontinued upstream; consider {}",
                    successor.display_name()
                )
            })
            .unwrap_or_else(|| "discontinued upstream".to_string());
        ui::say(ui::Mark::Warn, editor.display_name(), Some(&hint));
    }
}

/// Resolve which editors a non-interactive hook refresh may touch.
///
/// Hooks are written into shared, hand-maintained config files, so a refresh
/// must never reach an editor the user did not opt into:
///
/// 1. an explicit `--editors` list always wins;
/// 2. otherwise the editors setup actually configured on this machine;
/// 3. detection only as a last resort, when setup has never recorded a choice
///    (pre-existing installs upgrading into this behavior).
///
/// Returns the editors plus the provenance label used in operator output.
///
/// `only_configured` suppresses the detection fallback entirely — unattended
/// refreshes from install scripts use it so they can only ever *refresh* an
/// existing choice, never make one.
fn resolve_hook_refresh_editors(
    explicit: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<(Vec<editors::Editor>, &'static str)> {
    // Explicit scope is fully self-contained and must not be blocked by stale
    // or malformed historical installation state.
    if let Some(explicit) = explicit {
        return Ok((dedupe_editors(explicit.iter().copied()), "requested"));
    }
    let selection = mcp_client::activation::configured_client_selection()
        .context("Could not read the saved editor selection")?;
    Ok(resolve_hook_refresh_editors_from(
        explicit,
        only_configured,
        &selection.clients,
        selection.recorded,
        editors::detect_installed_editors,
    ))
}

/// Resolve which editors `setup` should configure when `--editors` is omitted.
///
/// An explicit `--editors` list always wins (`"requested"`). Otherwise, a
/// non-empty selection previously saved in `installation.json` is preserved
/// (`"configured by setup"`) so re-running `setup` never silently drops
/// configured harnesses that lack fresh filesystem auto-detection markers or
/// enrolls editors the user previously opted out of. Fresh installs (and global
/// uninstalls that cleared `configured_clients`) fall back to auto-detection.
pub(super) fn resolve_setup_editors(
    explicit: Option<&[editors::Editor]>,
) -> Result<(Vec<editors::Editor>, &'static str)> {
    if let Some(requested) = explicit {
        warn_deprecated_editors(requested);
        return Ok((dedupe_editors(requested.iter().copied()), "requested"));
    }
    let selection = mcp_client::activation::configured_client_selection()
        .context("Could not read the saved editor selection")?;
    Ok(resolve_setup_editors_from(
        explicit,
        &selection.clients,
        editors::detect_installed_editors_for_setup,
    ))
}

fn resolve_setup_editors_from(
    explicit: Option<&[editors::Editor]>,
    configured_ids: &[String],
    detect: impl FnOnce() -> Vec<editors::Editor>,
) -> (Vec<editors::Editor>, &'static str) {
    if let Some(requested) = explicit {
        return (dedupe_editors(requested.iter().copied()), "requested");
    }

    let configured = dedupe_editors(
        configured_ids
            .iter()
            .filter_map(|id| editors::Editor::from_id(id)),
    );
    if !configured.is_empty() {
        return (configured, "configured by setup");
    }

    (dedupe_editors(detect()), "detected")
}

/// Pure core of [`resolve_hook_refresh_editors`], with the machine-state reads
/// injected so the precedence rules are testable.
fn resolve_hook_refresh_editors_from(
    explicit: Option<&[editors::Editor]>,
    only_configured: bool,
    configured_ids: &[String],
    selection_recorded: bool,
    detect: impl FnOnce() -> Vec<editors::Editor>,
) -> (Vec<editors::Editor>, &'static str) {
    if let Some(list) = explicit {
        return (dedupe_editors(list.iter().copied()), "requested");
    }

    let configured = dedupe_editors(
        configured_ids
            .iter()
            .filter_map(|id| editors::Editor::from_id(id)),
    );

    if selection_recorded || !configured.is_empty() {
        return (configured, "configured by setup");
    }

    if only_configured {
        return (Vec::new(), "configured by setup");
    }

    (dedupe_editors(detect()), "detected")
}

fn dedupe_editors(editors: impl IntoIterator<Item = editors::Editor>) -> Vec<editors::Editor> {
    let mut seen = HashSet::new();
    editors
        .into_iter()
        .filter(|editor| seen.insert(*editor))
        .collect()
}

fn validate_editor_scope(scope: &str, operation: &str) -> Result<()> {
    if matches!(scope, "global" | "project" | "all") {
        Ok(())
    } else {
        anyhow::bail!(
            "Unknown scope '{}' for {}. Supported values: global, project, all.",
            scope,
            operation
        )
    }
}

/// Remove ContextStream from the targeted editors: hooks, MCP config entries,
/// and rules files.
///
/// Deliberately surgical rather than "delete the files we know about" — every
/// one of these files can contain user content we never wrote, so each removal
/// path strips only the ContextStream-owned parts and leaves the rest.
pub async fn uninstall(
    scope: &str,
    only: Option<&[editors::Editor]>,
    include_git_hooks: bool,
    all_git_hooks: bool,
) -> Result<()> {
    validate_editor_scope(scope, "uninstall")?;
    let include_global = matches!(scope, "global" | "all");
    let include_project = matches!(scope, "project" | "all");

    let cwd = std::env::current_dir().ok();
    let mut failures = Vec::new();
    let mut selection_read_failed = false;

    // For removal, detection is the right fallback: we want to find and clean
    // every editor we may have touched, including ones a stale selection
    // record no longer mentions.
    let targets = match only {
        Some(list) => dedupe_editors(list.iter().copied()),
        None => {
            let configured = match mcp_client::activation::configured_clients() {
                Ok(configured) => configured,
                Err(error) => {
                    // Installation state is not an editor config and must not
                    // prevent us from attempting surgical cleanup everywhere
                    // detection can still prove relevant. Preserve the state
                    // unchanged and return a failure after cleanup.
                    warn!("Could not read the saved editor selection: {}", error);
                    failures.push(format!("saved editor selection: {error}"));
                    selection_read_failed = true;
                    Vec::new()
                }
            };
            dedupe_editors(
                configured
                    .iter()
                    .filter_map(|id| editors::Editor::from_id(id))
                    .chain(editors::detect_installed_editors()),
            )
        }
    };

    if targets.is_empty() {
        note!("No editors to clean up.");
    } else {
        note!(
            "{} Removing ContextStream from {} editor(s): {}",
            info_label(),
            targets.len(),
            selected_editors_summary(&targets)
        );
    }

    for editor in &targets {
        let mut processed: Vec<&str> = Vec::new();

        if include_global {
            match hooks::uninstall_hooks(editor) {
                Ok(()) => {
                    if editor.installs_hooks() {
                        processed.push("hooks");
                    }
                }
                Err(e) => {
                    warn!(
                        "Could not remove hooks for {}: {}",
                        editor.display_name(),
                        e
                    );
                    failures.push(format!("{} hooks: {e}", editor.display_name()));
                }
            }

            match mcp_config::remove_contextstream_from_mcp_config(editor) {
                Ok(()) => processed.push("global MCP config"),
                Err(e) => {
                    warn!(
                        "Could not remove global MCP config for {}: {}",
                        editor.display_name(),
                        e
                    );
                    failures.push(format!("{} global MCP config: {e}", editor.display_name()));
                }
            }

            match rules::remove_contextstream_from_rules(editor, None) {
                Ok(true) => processed.push("global rules"),
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        "Could not remove global rules for {}: {}",
                        editor.display_name(),
                        e
                    );
                    failures.push(format!("{} global rules: {e}", editor.display_name()));
                }
            }
        }

        if include_project {
            if let Some(ref project_path) = cwd {
                match mcp_config::remove_contextstream_from_project_mcp_config(editor, project_path)
                {
                    Ok(true) => processed.push("project MCP config"),
                    Ok(false) => {}
                    Err(e) => {
                        warn!(
                            "Could not remove project MCP config for {}: {}",
                            editor.display_name(),
                            e
                        );
                        failures.push(format!("{} project MCP config: {e}", editor.display_name()));
                    }
                }

                match rules::remove_contextstream_from_rules(editor, Some(project_path)) {
                    Ok(true) => processed.push("project rules"),
                    Ok(false) => {}
                    Err(e) => {
                        warn!(
                            "Could not remove project rules for {}: {}",
                            editor.display_name(),
                            e
                        );
                        failures.push(format!("{} project rules: {e}", editor.display_name()));
                    }
                }
            }
        }

        if processed.is_empty() {
            println!("  {} {} (nothing to remove)", CHECK, editor.display_name());
        } else {
            println!(
                "  {} {} — checked {}",
                CHECK,
                style(editor.display_name()).bold(),
                processed.join(", ")
            );
        }
    }

    // Readiness is evidence, not authorization, and it must never outlive an
    // explicit uninstall for the targeted harnesses. Remove it even when an
    // individual editor cleanup failed: retaining a positive readiness claim
    // after the user asked us to uninstall would be the less trustworthy
    // outcome. Project-only removals conservatively demote the harness too;
    // the next successful config/rules/runtime observation can re-establish
    // the applicable stages.
    if !targets.is_empty() && crate::readiness_evidence_writes_enabled() {
        let target_harnesses: Vec<_> = targets.iter().map(editors::Editor::harness_id).collect();
        if safe_edit::is_dry_run() {
            match mcp_client::harness_readiness::read_harness_readiness() {
                Ok(Some(ledger))
                    if mcp_client::harness_readiness::has_evidence_for(
                        &ledger,
                        &target_harnesses,
                    ) =>
                {
                    safe_edit::record_external_change(
                        &mcp_client::harness_readiness::harness_readiness_path(),
                        safe_edit::ChangeAction::Modify,
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("Could not inspect harness readiness evidence: {}", error);
                    failures.push(format!("harness readiness evidence: {error}"));
                }
            }
        } else if let Err(error) =
            mcp_client::harness_readiness::remove_harnesses(&target_harnesses)
        {
            warn!("Could not remove harness readiness evidence: {}", error);
            failures.push(format!("harness readiness evidence: {error}"));
        }
    }

    // Global uninstall is also a durable de-enrolment. Without this update,
    // a later detached `--only-configured` refresh would recreate the MCP
    // config and hooks that uninstall just removed. Perform it after all file
    // cleanup attempts, but even when one of those attempts failed: preserving
    // the user's intent is safer than letting an unattended process reinstall.
    if include_global && !targets.is_empty() && !selection_read_failed {
        let target_ids: Vec<String> = targets
            .iter()
            .map(|editor| editor.id().to_string())
            .collect();
        if safe_edit::is_dry_run() {
            match mcp_client::activation::configured_client_selection() {
                Ok(selection)
                    if selection
                        .clients
                        .iter()
                        .any(|client| target_ids.contains(client)) =>
                {
                    let path = dirs::home_dir()
                        .map(|home| home.join(".contextstream").join("installation.json"))
                        .unwrap_or_else(|| {
                            PathBuf::from(".contextstream").join("installation.json")
                        });
                    safe_edit::record_external_change(&path, safe_edit::ChangeAction::Modify);
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("Could not read the saved editor selection: {}", error);
                    failures.push(format!("saved editor selection: {error}"));
                }
            }
        } else {
            if let Err(error) = mcp_client::activation::remove_configured_clients(&target_ids) {
                warn!("Could not update the saved editor selection: {}", error);
                failures.push(format!("saved editor selection: {error}"));
            }
            if targets.contains(&editors::Editor::ClaudeCode) {
                if let Err(error) =
                    mcp_client::activation::set_keep_claude_auto_memory_preference(false)
                {
                    warn!("Could not clear Claude auto-memory preference: {}", error);
                }
            }
        }
    }

    // Remove machine startup registration only when this global uninstall
    // leaves no configured harnesses. A scoped uninstall must never break
    // content freshness for another editor that still uses hosted MCP.
    if include_global && !targets.is_empty() && !selection_read_failed {
        let target_ids: HashSet<&str> = targets.iter().map(editors::Editor::id).collect();
        let remaining_clients = match mcp_client::activation::configured_clients() {
            Ok(configured) if safe_edit::is_dry_run() => Some(
                configured
                    .into_iter()
                    .filter(|client| !target_ids.contains(client.as_str()))
                    .collect::<Vec<_>>(),
            ),
            Ok(configured) => Some(configured),
            Err(error) => {
                warn!(
                    "Could not verify remaining editor selection before sync bridge cleanup: {}",
                    error
                );
                failures.push(format!("sync bridge editor selection: {error}"));
                None
            }
        };
        if remaining_clients.as_ref().is_some_and(Vec::is_empty) {
            match unregister_managed_sync_bridge() {
                Ok(registration) if registration.changed => {
                    println!("  {} hosted sync bridge startup registration", CHECK);
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(
                        "Could not remove hosted sync bridge registration: {}",
                        error
                    );
                    failures.push(format!("hosted sync bridge registration: {error}"));
                }
            }
            match crate::watch::request_sync_bridge_stop() {
                Ok(true) => {
                    println!("  {} hosted sync bridge process stop requested", CHECK);
                }
                Ok(false) => {}
                Err(error) => {
                    warn!("Could not stop the hosted sync bridge process: {}", error);
                    failures.push(format!("hosted sync bridge process: {error}"));
                }
            }
        }
    }

    if include_git_hooks {
        if let Some(ref project_path) = cwd {
            if let Some(repo_root) = git_hooks::resolve_repo_root(project_path) {
                match git_hooks::uninstall_git_hooks(&repo_root) {
                    Ok(()) => println!("  {} managed git hooks", CHECK),
                    Err(e) => {
                        warn!("Could not remove git hooks: {}", e);
                        failures.push(format!("managed git hooks: {e}"));
                    }
                }
            }
        }
    }

    if all_git_hooks {
        for repo in known_repos_with_managed_git_hooks(cwd.as_deref()) {
            match git_hooks::uninstall_git_hooks(&repo) {
                Ok(()) => println!("  {} managed git hooks in {}", CHECK, repo.display()),
                Err(e) => {
                    warn!(
                        path_chars = repo.as_os_str().len(),
                        error = %e,
                        "Could not remove managed git hooks from a repository"
                    );
                    failures.push(format!("managed git hooks in {}: {e}", repo.display()));
                }
            }
        }
    }

    if !safe_edit::is_dry_run() {
        // Git hooks live in each repository, not in an editor, so removing the
        // editors does not remove them: say where they remain (#308).
        let remaining = known_repos_with_managed_git_hooks(cwd.as_deref());
        if !remaining.is_empty() {
            println!();
            println!("  {}", style(git_hooks_remain_message(&remaining)).yellow());
        }
        // The plugin people install from GitHub is theirs: uninstall takes out
        // the rules and hooks setup owns and leaves the rest, so say how to
        // remove it.
        if include_global
            && targets.contains(&editors::Editor::Antigravity)
            && antigravity_plugin::installed_from_repository()
        {
            println!();
            println!(
                "  {}",
                style(
                    "The ContextStream plugin you installed from GitHub is still in \
                     ~/.gemini/config/plugins/contextstream. Remove it with \
                     `agy plugin uninstall contextstream`."
                )
                .dim()
            );
        }
        // Only when there is something left: the sign-in's credentials file. The
        // directory alone proves nothing, since uninstall itself may create it
        // (its installation lock) on a machine that never signed in.
        if dirs::home_dir().is_some_and(|home| {
            home.join(".contextstream")
                .join("credentials.json")
                .is_file()
        }) {
            println!();
            println!(
                "  {}",
                style(
                    "Credentials in ~/.contextstream were left in place. \
                     Delete that directory to remove them too."
                )
                .dim()
            );
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} uninstall operation(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

/// The repositories among `folders` that still carry ContextStream's managed
/// git hooks, each once, in the order found.
fn repos_with_managed_git_hooks(folders: &[String]) -> Vec<PathBuf> {
    let mut repos: Vec<PathBuf> = Vec::new();
    for folder in folders {
        let Some(root) = git_hooks::resolve_repo_root(Path::new(folder)) else {
            continue;
        };
        if repos.contains(&root) {
            continue;
        }
        if git_hooks::managed_hooks_status(&root).is_some_and(|status| !status.installed.is_empty())
        {
            repos.push(root);
        }
    }
    repos
}

/// Repositories this machine has set up, from its project registries and the
/// current directory, that still carry the managed git hooks.
fn known_repos_with_managed_git_hooks(cwd: Option<&Path>) -> Vec<PathBuf> {
    let dir = dirs::home_dir().map(|home| home.join(".contextstream"));
    let read = |name: &str| {
        dir.as_ref()
            .and_then(|dir| std::fs::read_to_string(dir.join(name)).ok())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .unwrap_or(serde_json::Value::Null)
    };
    let mut folders =
        crate::link::registry_folders(&read("mappings.json"), &read("indexed-projects.json"));
    if let Some(cwd) = cwd {
        folders.push(cwd.to_string_lossy().to_string());
    }
    repos_with_managed_git_hooks(&folders)
}

fn git_hooks_remain_message(repos: &[PathBuf]) -> String {
    const SHOWN: usize = 5;
    let mut listed: Vec<String> = repos
        .iter()
        .take(SHOWN)
        .map(|repo| repo.display().to_string())
        .collect();
    if repos.len() > SHOWN {
        listed.push(format!("and {} more", repos.len() - SHOWN));
    }
    format!(
        "Git capture hooks remain in {} repositor{}: {}. They are per repository, so \
         removing the editors leaves them. Remove them all with \
         `contextstream-mcp uninstall --all-git-hooks`, or one with \
         `contextstream-mcp git-hooks --uninstall --path <repo>`.",
        repos.len(),
        if repos.len() == 1 { "y" } else { "ies" },
        listed.join(", ")
    )
}

/// Print everything a dry run planned, then clear the recording.
///
/// Answers "what will this actually touch?" without touching anything — the
/// question users otherwise resolve by installing into a throwaway editor
/// profile and diffing by hand.
pub fn report_dry_run() {
    let changes = safe_edit::take_planned_changes();

    println!();
    println!(
        "{} {}",
        style("DRY RUN").yellow().bold(),
        style("no files were modified").dim()
    );
    println!();

    if changes.is_empty() {
        println!("  {}", style("Nothing to change.").dim());
        println!();
        return;
    }

    let mut created = 0usize;
    let mut modified = 0usize;
    let mut unchanged = 0usize;
    let mut deleted = 0usize;

    for change in &changes {
        match change.action {
            safe_edit::ChangeAction::Create => created += 1,
            safe_edit::ChangeAction::Modify => modified += 1,
            safe_edit::ChangeAction::Unchanged => unchanged += 1,
            safe_edit::ChangeAction::Delete => deleted += 1,
        }

        let marker = match change.action {
            safe_edit::ChangeAction::Create => style("+ create  ").green(),
            safe_edit::ChangeAction::Modify => style("~ modify  ").yellow(),
            safe_edit::ChangeAction::Unchanged => style("= unchanged").dim(),
            safe_edit::ChangeAction::Delete => style("- delete  ").red(),
        };
        println!("  {} {}", marker, change.path.display());

        if !change.summary.is_empty() {
            for line in change.summary.lines() {
                println!("  {}", style(line).dim());
            }
        }
    }

    println!();
    let unique_paths = changes
        .iter()
        .map(|change| change.path.as_path())
        .collect::<HashSet<_>>()
        .len();
    println!(
        "  {} planned operation(s) across {} path(s): {} create, {} modify, {} delete, {} unchanged",
        changes.len(),
        unique_paths,
        created,
        modified,
        deleted,
        unchanged
    );
    println!("  {}", style("Re-run without --dry-run to apply.").cyan());
    println!();
}

/// Message shown when scoping resolves to no editors at all.
fn no_target_editors_message(only_configured: bool) -> String {
    if only_configured {
        format!(
            "{} No editors configured by setup yet; leaving editor configs untouched. \
             Run `contextstream-mcp setup` to choose editors.",
            info_label()
        )
    } else {
        "No supported editors were found on this machine. Install one, or name one with \
         --editors <id> (`contextstream-mcp clients` lists the ids)."
            .to_string()
    }
}

fn editor_needs_managed_helper(editor: &editors::Editor) -> bool {
    editor.has_mcp_transport() || editor.installs_hooks()
}

fn targets_need_managed_helper(targets: &[editors::Editor]) -> bool {
    targets.iter().any(editor_needs_managed_helper)
}

fn targets_need_hosted_sync_bridge(targets: &[editors::Editor], hosted_transport: bool) -> bool {
    hosted_transport && targets.iter().any(editors::Editor::has_mcp_transport)
}

/// Non-interactive hook update for the editors setup configured.
///
/// Called by setup scripts (setup.sh/setup-beta.sh/setup.ps1/setup-beta.ps1) as:
/// `contextstream-mcp update-hooks --scope=global`
pub async fn update_hooks(scope: &str, only: Option<&[editors::Editor]>) -> Result<()> {
    update_hooks_scoped(scope, only, false).await
}

/// Setup's closing hook refresh: the same idempotent validation as
/// `update-hooks --only-configured`, printing only problems.
pub async fn refresh_hooks_after_setup() -> Result<()> {
    QUIET_HOOK_REFRESH.store(true, std::sync::atomic::Ordering::Relaxed);
    let result = update_hooks_scoped("global", None, true).await;
    QUIET_HOOK_REFRESH.store(false, std::sync::atomic::Ordering::Relaxed);
    result
}

/// Non-interactive hook update, scoped to the editors the user opted into.
pub async fn update_hooks_scoped(
    scope: &str,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    validate_editor_scope(scope, "update-hooks")?;
    if matches!(scope, "project" | "all") {
        refresh_note!(
            "{} update-hooks currently installs global hook files only; project scope is ignored.",
            info_label()
        );
    }

    let (targets, provenance) = resolve_hook_refresh_editors(only, only_configured)?;
    if targets.is_empty() {
        refresh_note!("{}", no_target_editors_message(only_configured));
        return Ok(());
    }
    let mut failures = Vec::new();
    let hook_target_count = targets
        .iter()
        .filter(|editor| editor.installs_hooks())
        .count();

    let hosted_transport = !matches!(
        read_setup_transport_marker_result()?,
        Some(SetupTransportPreference::LocalBinary)
    );
    let helper_ready = if targets_need_managed_helper(&targets) {
        // Setup's own closing refresh already reported the helper.
        let ensure_helper: fn() -> Result<PathBuf> =
            if QUIET_HOOK_REFRESH.load(std::sync::atomic::Ordering::Relaxed) {
                hooks::ensure_managed_binary_installed_quiet
            } else {
                hooks::ensure_managed_binary_installed
            };
        match ensure_helper() {
            Ok(_) => true,
            Err(error) => {
                eprintln!(
                    "{} Could not install the managed helper; hook files were left untouched: {}",
                    CROSS, error
                );
                failures.push(format!("managed helper binary: {error}"));
                false
            }
        }
    } else {
        true
    };
    refresh_note!(
        "{} Updating hooks for {} editor(s) ({}): {}",
        info_label(),
        targets.len(),
        provenance,
        selected_editors_summary(&targets)
    );
    let mut updated_count = 0;
    for editor in &targets {
        if !editor.installs_hooks() {
            if matches!(editor, editors::Editor::KiloCode) {
                refresh_note!(
                    "{} {} does not support filesystem hooks; skipping.",
                    info_label(),
                    editor.display_name()
                );
            }
            continue; // Skip editors without hook support
        }
        if !helper_ready {
            continue;
        }

        // Each installer removes only exact managed entries in memory and
        // commits once. Avoiding an uninstall/install pair preserves the
        // original recovery backup and makes refreshes true no-ops.
        let registered_before = hooks::registered_hooks_text(editor);
        match hooks::install_hooks_with_note(editor, None) {
            Ok(note) => {
                let name = editor.display_name();
                refresh_note!(
                    "{}",
                    change_line(
                        format!("Hooks updated for {name}"),
                        format!("Hooks would be updated for {name}"),
                    )
                );
                // A refresh that rewrote what the editor reads says so: an
                // install from an earlier version gets registrations it
                // lacked (1.0.77 left live progress's tools out of one).
                if registered_before.is_some()
                    && hooks::registered_hooks_text(editor) != registered_before
                {
                    refresh_note!(
                        "{}    {}",
                        ui::GUTTER,
                        ui::ui().faint(
                            "Hook registrations changed: sessions started from now on use them."
                        )
                    );
                }
                if let Some(guidance) = note {
                    refresh_note!("{}    {}", ui::GUTTER, ui::ui().faint(&guidance));
                }
                updated_count += 1;
            }
            Err(e) => {
                eprintln!(
                    "{} Could not update hooks for {}: {}",
                    CROSS,
                    editor.display_name(),
                    e
                );
                failures.push(format!("{} hooks: {e}", editor.display_name()));
            }
        }
    }

    if updated_count == 0 && hook_target_count == 0 {
        refresh_note!("No editors with hook support found.");
    }

    // Hosted MCP remains the editor transport. The managed helper is a
    // machine-local sync bridge only: register it for login/restart recovery,
    // then launch the singleton immediately as a best-effort fast path.
    if targets_need_hosted_sync_bridge(&targets, hosted_transport)
        && helper_ready
        && crate::watch::watch_enabled()
    {
        match register_managed_sync_bridge() {
            Ok(registration) => {
                refresh_note!(
                    "{}",
                    change_line(
                        format!("Hosted sync bridge registration: {}", registration.platform),
                        format!(
                            "Hosted sync bridge registration would be written: {}",
                            registration.platform
                        ),
                    )
                );
                if !safe_edit::is_dry_run() {
                    crate::watch::spawn_watch_helper();
                }
            }
            Err(error) => {
                eprintln!(
                    "{} Could not register the hosted sync bridge: {}",
                    CROSS, error
                );
                failures.push(format!("hosted sync bridge: {error}"));
            }
        }
    }

    if helper_ready {
        // update-hooks is a global-only command. Repairing a project MCP file
        // here would make an unattended hook refresh mutate whichever
        // directory happened to launch it.
        match mcp_config::repair_deleted_binary_path_configs(&targets, None) {
            Ok(repaired) if repaired > 0 => {
                let paths = if repaired == 1 { "path" } else { "paths" };
                refresh_note!(
                    "{}",
                    change_line(
                        format!("Repaired {repaired} stale local MCP config {paths}"),
                        format!("{repaired} stale local MCP config {paths} would be repaired"),
                    )
                );
            }
            Ok(_) => {}
            Err(e) => {
                warn!(
                    "Could not repair stale local MCP config paths during hook refresh: {}",
                    e
                );
                failures.push(format!("stale local MCP config repair: {e}"));
            }
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} hook refresh operation(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

pub async fn ensure_authenticated_api_key() -> Result<String> {
    if let Some(existing_api_key) = get_api_key_result()? {
        let client = ContextStreamClient::new(setup_client_config(&existing_api_key));

        if client.me().await.is_ok() {
            return Ok(existing_api_key);
        }

        warning("Saved ContextStream credentials are no longer valid. Please authenticate again.");
    }

    let (api_key, user_email) = authenticate().await?;
    println!(
        "{}{} Authenticated as {}",
        CHECK,
        style("Success!").green(),
        style(&user_email).cyan()
    );
    write_saved_credentials(&api_key, None)?;
    println!(
        "{} Credentials saved to {}",
        CHECK,
        style(credentials_file_path().display()).dim()
    );

    Ok(api_key)
}

/// Non-interactive MCP config update for all detected editors.
///
/// Called by setup scripts after binary install/update as:
/// `contextstream-mcp update-configs --scope=global`
pub async fn update_configs(scope: &str) -> Result<()> {
    update_configs_scoped(scope, None, false).await
}

/// The saved API key, read before `configure` replaces it, so the rotation
/// refresh can tell the credential being rotated from another account's key.
pub fn saved_api_key_before_rotation() -> Option<String> {
    read_saved_credentials()
        .ok()?
        .api_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

/// Refresh pre-authenticated API keys in existing global and active-project
/// editor MCP configs after credential rotation (`configure --api-key-stdin`
/// or interactive `configure`). Never creates missing MCP configs or adds an
/// embedded key where none existed.
///
/// `replaced_key` is the saved key the rotation replaced (see
/// [`saved_api_key_before_rotation`]): entries holding exactly it are the same
/// credential and take `api_key` without a question, even when the API now
/// refuses the old key. Entries holding any other key go through the
/// account-switch check.
pub fn refresh_existing_mcp_config_credentials(api_key: &str, replaced_key: Option<&str>) -> usize {
    let mut project_roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(canonical_cwd) = cwd.canonicalize() {
            if !doctor::is_home_or_root_dir(&canonical_cwd) {
                project_roots.push(canonical_cwd.clone());
            }
            if let Some(linked_root) = doctor::resolve_linked_project_root(Some(&canonical_cwd)) {
                if !project_roots.contains(&linked_root) {
                    project_roots.push(linked_root);
                }
            }
        }
    }

    let mut updated_paths = HashSet::new();
    for (path, outcome) in mcp_config::refresh_embedded_api_key_in_existing_configs(
        api_key,
        replaced_key,
        &project_roots,
    ) {
        match outcome {
            Ok(true) => {
                let dedupe_key = path.canonicalize().unwrap_or(path);
                updated_paths.insert(dedupe_key);
            }
            Ok(false) => {}
            Err(error) => {
                warn!(
                    file = %path.file_name().unwrap_or_default().to_string_lossy(),
                    %error,
                    "Could not refresh the API key in an editor config"
                );
                eprintln!(
                    "Warning: could not refresh API key in {}: {}",
                    path.display(),
                    error
                );
            }
        }
    }
    // Saving the new key already put it in the configs that held the old one.
    for path in mcp_config::old_keys::take_rewritten() {
        updated_paths.insert(path.canonicalize().unwrap_or(path));
    }
    updated_paths.len()
}

/// Non-interactive MCP-config refresh, scoped to the editors the user chose.
pub async fn update_configs_scoped(
    scope: &str,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    update_configs_scoped_with_interactivity(
        scope,
        only,
        only_configured,
        std::io::stdin().is_terminal(),
        false,
    )
    .await
}

/// Doctor repair is deliberately non-interactive: a diagnostic/repair command
/// must never pause on a project picker after the caller already supplied its
/// editor and surface scope.
pub(super) async fn update_configs_scoped_noninteractive(
    scope: &str,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    update_configs_scoped_with_interactivity(scope, only, only_configured, false, true).await
}

async fn update_configs_scoped_with_interactivity(
    scope: &str,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
    interactive: bool,
    require_credentials: bool,
) -> Result<()> {
    validate_editor_scope(scope, "update-configs")?;
    let (detected, provenance) = resolve_hook_refresh_editors(only, only_configured)?;
    if detected.is_empty() {
        note!("{}", no_target_editors_message(only_configured));
        return Ok(());
    }

    let api_key = match get_api_key_result()? {
        Some(key) => key,
        None => {
            if require_credentials {
                anyhow::bail!(
                    "No API key found. Run 'contextstream-mcp setup' first; no MCP configs were changed."
                );
            }
            eprintln!("No API key found. Run 'contextstream-mcp setup' first.");
            return Ok(());
        }
    };

    // A local config is unusable without the managed helper. Prove that the
    // helper can be installed before resolving or writing any project/editor
    // configuration so a copy failure cannot leave newly broken MCP entries.
    let use_local_transport = matches!(
        read_setup_transport_marker_result()?,
        Some(SetupTransportPreference::LocalBinary)
    );
    let has_mcp_targets = detected.iter().any(editors::Editor::has_mcp_transport);
    if use_local_transport && has_mcp_targets {
        hooks::ensure_managed_binary_installed()
            .context("Could not install the managed helper; no MCP configs were changed")?;
    }

    let include_project = scope == "project" || scope == "all";
    let cwd = if include_project {
        Some(
            std::env::current_dir()
                .context("Could not resolve the project directory; no MCP configs were changed")?,
        )
    } else {
        None
    };
    let local_config = match cwd.as_ref() {
        Some(project_path) => read_project_config(project_path)?,
        None => None,
    };
    let workspace_id = local_config
        .as_ref()
        .and_then(|cfg| cfg.workspace_id.clone());
    let workspace_name = local_config
        .as_ref()
        .and_then(|cfg| cfg.workspace_name.clone());
    let mut project_id = local_config.as_ref().and_then(|cfg| cfg.project_id.clone());

    let client = ContextStreamClient::new(setup_client_config(&api_key));

    if (scope == "project" || scope == "all") && cwd.is_some() {
        if let Some(project_path) = cwd.as_ref() {
            let workspace = workspace_id.as_ref().map(|id| WorkspaceInfo {
                id: id.clone(),
                name: workspace_name
                    .clone()
                    .unwrap_or_else(|| "Current workspace".to_string()),
            });
            let resolved_project = select_project_for_current_directory(
                &client,
                project_path,
                workspace.as_ref(),
                interactive,
                interactive,
                false,
            )
            .await?;

            if let Some(project) = resolved_project {
                project_id = Some(project.id);
            } else if workspace.is_some() {
                project_id = None;
            }

            // Keep local project link aligned with whichever project will be written
            // into editor MCP configs. This prevents stale project_id reuse.
            if let (Some(ws_id), Some(ws_name)) =
                (workspace_id.as_deref(), workspace_name.as_deref())
            {
                let project_name = project_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("project");
                mcp_config::write_workspace_config(
                    project_path,
                    ws_id,
                    ws_name,
                    Some(project_name),
                    project_id.as_deref(),
                )
                .context(
                    "Could not update the local workspace config; no editor configs were changed",
                )?;
            }
        }
    }

    let workspace_id_ref = workspace_id.as_deref();
    let project_id_ref = project_id.as_deref();

    let mut failures = Vec::new();
    note!(
        "{} Updating MCP configs for {} editor(s) ({}): {}",
        info_label(),
        detected.len(),
        provenance,
        selected_editors_summary(&detected)
    );

    // Honor the persisted transport-mode marker so users who set up local
    // transport via the wizard keep getting local-binary configs on every
    // subsequent `update-configs`. Default (no marker, or marker=remote) is
    // hosted-remote, matching prior behavior.
    let transport_label = if use_local_transport {
        "Local binary"
    } else {
        "Hosted remote"
    };

    for editor in &detected {
        if !editor.has_mcp_transport() {
            note!(
                "{} {} is rules-only; no MCP config or sync bridge is required.",
                info_label(),
                editor.display_name()
            );
            continue;
        }

        // Update global MCP config
        if scope == "global" || scope == "all" {
            let write_result = if use_local_transport {
                mcp_config::write_mcp_config_force_local(
                    editor,
                    &api_key,
                    workspace_id_ref,
                    // Global editor configuration is workspace-scoped. A
                    // project id belongs only in the project-local config.
                    None,
                    None,
                    None,
                )
            } else {
                mcp_config::write_mcp_config_force_remote_with_auth(
                    editor,
                    &api_key,
                    workspace_id_ref,
                    None,
                    None,
                    None,
                    Some(&api_key),
                )
            };
            match write_result {
                Ok(()) => {
                    save_machine_workspace(workspace_id_ref);
                    // Some clients' config files cannot reach the hosted
                    // server (Claude Desktop launches local servers only).
                    let local_only =
                        !use_local_transport && !mcp_config::editor_supports_remote_mcp(editor);
                    let label = if local_only {
                        "Local binary"
                    } else {
                        transport_label
                    };
                    let name = editor.display_name();
                    note!(
                        "{}",
                        change_line(
                            format!("{label} MCP config updated for {name}"),
                            format!("{label} MCP config would be updated for {name}"),
                        )
                    );
                    if local_only {
                        note!(
                            "{} {} only launches local servers from its config file. {}",
                            info_label(),
                            editor.display_name(),
                            editor.activation_reload_instruction()
                        );
                    }
                }
                Err(e) => {
                    warn!(
                        "Could not update MCP config for {}: {}",
                        editor.display_name(),
                        e
                    );
                    failures.push(format!("{} global MCP config: {e}", editor.display_name()));
                }
            }
        }

        // Update project-level MCP config
        if include_project && editor.supports_project_mcp_config() {
            if let Some(project_path) = cwd.as_ref() {
                let project_write_result = if use_local_transport {
                    mcp_config::write_project_mcp_config_force_local(
                        editor,
                        project_path,
                        &api_key,
                        workspace_id_ref,
                        project_id_ref,
                        None,
                        None,
                    )
                } else {
                    mcp_config::write_project_mcp_config_force_remote_with_auth(
                        editor,
                        project_path,
                        &api_key,
                        workspace_id_ref,
                        project_id_ref,
                        None,
                        None,
                        Some(&api_key),
                    )
                };
                match project_write_result {
                    // Not created: the project signs in as another account,
                    // and the warning above says how to create it on purpose.
                    Ok(false) => {}
                    Ok(true) => {
                        let label = transport_label.to_lowercase();
                        let name = editor.display_name();
                        note!(
                            "{}",
                            change_line(
                                format!("Project {label} MCP config updated for {name}"),
                                format!("Project {label} MCP config would be updated for {name}"),
                            )
                        );
                        if let Ok(Some(ignored_entry)) =
                            mcp_config::protect_non_git_secret_project_config(
                                editor,
                                project_path,
                                use_local_transport,
                                &api_key,
                                (!use_local_transport).then_some(api_key.as_str()),
                            )
                        {
                            if !safe_edit::is_dry_run() {
                                eprintln!(
                                    "  {} Non-git folder: added {} to .gitignore so a future `git init` will not stage your API key",
                                    style("⚠").yellow(),
                                    ignored_entry
                                );
                            }
                        }
                        if matches!(editor, editors::Editor::Codex) {
                            if let Err(error) = mcp_config::ensure_codex_project_trust(project_path)
                            {
                                failures.push(format!("Codex project trust: {error}"));
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "Could not update project MCP config for {}: {}",
                            editor.display_name(),
                            e
                        );
                        failures.push(format!("{} project MCP config: {e}", editor.display_name()));
                    }
                }
            }
        }
    }

    if let Some(line) = mcp_config::relay::take_new_session_line() {
        note!("{} {line}", info_label());
    }

    if !use_local_transport && has_mcp_targets && crate::watch::watch_enabled() {
        // The sync bridge's helper is a precondition here, not news: the hook
        // refresh that runs alongside (doctor --repair) reports it once.
        match hooks::ensure_managed_binary_installed_quiet()
            .and_then(|_| register_managed_sync_bridge().map(|_| ()))
        {
            Ok(()) => {
                if !safe_edit::is_dry_run() {
                    crate::watch::spawn_watch_helper();
                }
            }
            Err(error) => failures.push(format!("hosted sync bridge: {error}")),
        }
    }

    // Updating editor configuration is not authorization to read and upload a
    // checkout. Indexing remains an explicit setup/index action where checkout
    // identity and current API ownership can be proven immediately beforehand.

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} MCP config refresh operation(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

/// Update default transcript settings in MCP config env for detected editors.
///
/// Setup discloses the enabled defaults and this command lets users change
/// them explicitly through `contextstream-mcp configure`.
pub async fn update_transcript_defaults(
    scope: &str,
    transcripts_enabled: Option<bool>,
    hook_transcripts_enabled: Option<bool>,
) -> Result<()> {
    update_transcript_defaults_scoped(
        scope,
        transcripts_enabled,
        hook_transcripts_enabled,
        None,
        false,
    )
    .await
}

/// Update transcript defaults with the same explicit > configured > detected
/// editor precedence as every other config refresh command.
pub async fn update_transcript_defaults_scoped(
    scope: &str,
    transcripts_enabled: Option<bool>,
    hook_transcripts_enabled: Option<bool>,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    if transcripts_enabled.is_none() && hook_transcripts_enabled.is_none() {
        return Ok(());
    }
    validate_editor_scope(scope, "transcript-default update")?;
    let (detected, _) = resolve_hook_refresh_editors(only, only_configured)?;
    if detected.is_empty() {
        note!("{}", no_target_editors_message(only_configured));
        return Ok(());
    }

    let api_key = match get_api_key_result()? {
        Some(key) => key,
        None => {
            eprintln!("No API key found. Run 'contextstream-mcp setup' first.");
            return Ok(());
        }
    };

    let include_project = scope == "project" || scope == "all";
    let cwd = if include_project {
        Some(std::env::current_dir().context(
            "Could not resolve the project directory; transcript defaults were not changed",
        )?)
    } else {
        None
    };
    let local_config = match cwd.as_ref() {
        Some(project_path) => read_project_config(project_path)?,
        None => None,
    };
    let workspace_id = local_config
        .as_ref()
        .and_then(|cfg| cfg.workspace_id.clone());
    let project_id = local_config.as_ref().and_then(|cfg| cfg.project_id.clone());

    let workspace_id_ref = workspace_id.as_deref();
    let project_id_ref = project_id.as_deref();

    let mut updates = 0usize;
    let mut failures = Vec::new();

    for editor in &detected {
        if scope == "global" || scope == "all" {
            match mcp_config::write_mcp_config_with_overrides(
                editor,
                &api_key,
                workspace_id_ref,
                // Changing transcript defaults must not pin every global
                // editor session to whichever project happens to be cwd.
                None,
                transcripts_enabled,
                hook_transcripts_enabled,
            ) {
                Ok(()) => {
                    updates += 1;
                    save_machine_workspace(workspace_id_ref);
                    let name = editor.display_name();
                    note!(
                        "{}",
                        change_line(
                            format!("Transcript defaults updated for {name}"),
                            format!("Transcript defaults would be updated for {name}")
                        )
                    );
                }
                Err(e) => {
                    warn!(
                        "Could not update transcript defaults for {}: {}",
                        editor.display_name(),
                        e
                    );
                    failures.push(format!(
                        "{} global transcript defaults: {e}",
                        editor.display_name()
                    ));
                }
            }
        }

        if include_project && editor.supports_project_mcp_config() {
            if let Some(project_path) = cwd.as_ref() {
                match mcp_config::write_project_mcp_config_with_overrides(
                    editor,
                    project_path,
                    &api_key,
                    workspace_id_ref,
                    project_id_ref,
                    transcripts_enabled,
                    hook_transcripts_enabled,
                ) {
                    Ok(false) => {}
                    Ok(true) => {
                        updates += 1;
                        let name = editor.display_name();
                        note!(
                            "{}",
                            change_line(
                                format!("Project transcript defaults updated for {name}"),
                                format!("Project transcript defaults would be updated for {name}")
                            )
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Could not update project transcript defaults for {}: {}",
                            editor.display_name(),
                            e
                        );
                        failures.push(format!(
                            "{} project transcript defaults: {e}",
                            editor.display_name()
                        ));
                    }
                }
            }
        }
    }

    if updates == 0 {
        eprintln!("No MCP config targets were updated for scope '{}'.", scope);
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} transcript-default update operation(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

/// Migrate detected editor MCP configs to hosted remote transport.
///
/// The local thin-client helper is installed separately for local indexing and
/// ingest flows. Regular update flows call this so hosted remote remains the
/// normal MCP transport after binary updates.
pub async fn migrate_remote(scope: &str) -> Result<()> {
    migrate_remote_scoped(scope, None, false).await
}

/// Hosted-remote migration, scoped to the editors the user chose.
pub async fn migrate_remote_scoped(
    scope: &str,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    validate_editor_scope(scope, "migrate-remote")?;
    let (detected, provenance) = resolve_hook_refresh_editors(only, only_configured)?;
    if detected.is_empty() {
        note!("{}", no_target_editors_message(only_configured));
        return Ok(());
    }

    let include_project = scope == "project" || scope == "all";
    let cwd = if include_project {
        Some(std::env::current_dir().context(
            "Could not resolve the project directory; hosted migration changed no configs",
        )?)
    } else {
        None
    };
    let local_config = match cwd.as_ref() {
        Some(project_path) => read_project_config(project_path)?,
        None => None,
    };
    let workspace_id = local_config
        .as_ref()
        .and_then(|cfg| cfg.workspace_id.clone());
    let project_id = local_config.as_ref().and_then(|cfg| cfg.project_id.clone());

    let workspace_id_ref = workspace_id.as_deref();
    let project_id_ref = project_id.as_deref();
    note!(
        "{} Migrating {} editor(s) ({}): {}",
        info_label(),
        detected.len(),
        provenance,
        selected_editors_summary(&detected)
    );

    let api_key = match get_api_key_result()? {
        Some(key) => key,
        None => {
            eprintln!("No API key found. Run 'contextstream-mcp setup' first.");
            return Ok(());
        }
    };
    let mut migrated = 0usize;
    let mut failures = Vec::new();

    for editor in &detected {
        if scope == "global" || scope == "all" {
            // Keep global editor configs workspace-scoped. Project scoping belongs
            // in project-level MCP configs, otherwise a single migration run from
            // one repo pins every global config to that project.
            match mcp_config::migrate_mcp_config(
                editor,
                &api_key,
                workspace_id_ref,
                None,
                None,
                None,
            ) {
                Ok(()) => {
                    migrated += 1;
                    save_machine_workspace(workspace_id_ref);
                    let name = editor.display_name();
                    note!(
                        "{}",
                        change_line(
                            format!("Hosted remote MCP configured for {name}"),
                            format!("Hosted remote MCP would be configured for {name}")
                        )
                    );
                }
                Err(e) => {
                    warn!(
                        "Could not migrate MCP config for {} to hosted remote: {}",
                        editor.display_name(),
                        e
                    );
                    failures.push(format!("{} global migration: {e}", editor.display_name()));
                }
            }
        }

        if include_project && editor.supports_project_mcp_config() {
            if let Some(project_path) = cwd.as_ref() {
                match mcp_config::migrate_project_mcp_config(
                    editor,
                    project_path,
                    &api_key,
                    workspace_id_ref,
                    project_id_ref,
                    None,
                    None,
                ) {
                    Ok(false) => {}
                    Ok(true) => {
                        migrated += 1;
                        let name = editor.display_name();
                        note!(
                            "{}",
                            change_line(
                                format!("Project MCP migrated to hosted remote for {name}"),
                                format!(
                                    "Project MCP would be migrated to hosted remote for {name}"
                                )
                            )
                        );
                        if matches!(editor, editors::Editor::Codex) {
                            if let Err(error) = mcp_config::ensure_codex_project_trust(project_path)
                            {
                                failures.push(format!("Codex project trust: {error}"));
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "Could not migrate project MCP config for {} to hosted remote: {}",
                            editor.display_name(),
                            e
                        );
                        failures.push(format!("{} project migration: {e}", editor.display_name()));
                    }
                }
            }
        }
    }

    if migrated == 0 {
        eprintln!("No MCP configs were migrated for scope '{}'.", scope);
    }
    if let Some(line) = mcp_config::relay::take_new_session_line() {
        note!("{} {line}", info_label());
    }

    if scope == "global" || scope == "all" {
        if let Err(e) = update_hooks_scoped("global", Some(&detected), true).await {
            warn!(
                "Could not refresh hooks after hosted remote migration: {}",
                e
            );
            failures.push(format!("post-migration hook refresh: {e}"));
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} hosted migration operation(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

/// Non-interactive rules update for all detected editors.
///
/// Called as: `contextstream-mcp update-rules --scope=all`
pub async fn update_rules(
    scope: &str,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
) -> Result<()> {
    update_rules_scoped(scope, workspace_id, workspace_name, None, false).await
}

/// Whether the global rules file Claude Code reads holds the ContextStream
/// block: its sessions then carry the workflow already, and the hooks do not
/// say it again.
pub(crate) fn claude_code_rules_are_loaded() -> bool {
    !rules::project_header_lacks_global_rules(&editors::Editor::ClaudeCode)
}

/// The same for a Codex session in `folder`: whether the global rules file
/// Codex reads in every session (`AGENTS.md`, or a non-empty
/// `AGENTS.override.md`, in `$CODEX_HOME` or `~/.codex`) holds the block, or
/// the `AGENTS.md` it reads in that folder does. Under the setting
/// `projects` Codex has no global block, and its rules are the project's.
pub(crate) fn codex_rules_are_loaded(folder: &Path) -> bool {
    editor_rules_are_loaded(&editors::Editor::Codex, folder)
}

/// The same for any editor's session in `folder`: whether the global rules
/// file it reads in every session holds the block, or a project rules file
/// it reads in that folder does ([`rules::project_rules_hold_block_in`]).
pub(crate) fn editor_rules_are_loaded(editor: &editors::Editor, folder: &Path) -> bool {
    !rules::project_header_lacks_global_rules(editor)
        || rules::project_rules_hold_block_in(editor, folder)
}

/// Whether `editor`'s global rules open with the condition that they apply
/// only where a ContextStream hook has spoken, so its session-start hook
/// must print the sign ([`rules::start_line_is_dependable`]).
pub(crate) fn global_rules_wait_for_a_hook(editor: &editors::Editor) -> bool {
    rules::start_line_is_dependable(editor)
}

/// Non-interactive rules update, scoped to the editors the user chose.
///
/// Rules files (`CLAUDE.md`, `.cursorrules`, ...) are injected into every
/// session of the editor that reads them, so creating one for an editor the
/// user never selected is at least as intrusive as installing hooks.
pub async fn update_rules_scoped(
    scope: &str,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    let cwd = std::env::current_dir()?;
    update_rules_scoped_in(
        &cwd,
        scope,
        workspace_id,
        workspace_name,
        only,
        only_configured,
    )
    .await
}

/// What `contextstream-mcp on` does for the rules of the folder it turned on
/// (`root`, the checkout root the decision is made for): write the project's
/// own rules files for the editors set up on this machine, exactly as
/// `update-rules --scope project --only-configured` run in `root` does.
///
/// Under the setting `projects` this is where the rules live for an editor
/// that gets no global block ([`rules::global_rules_held_back`]). Nothing is
/// written while the folder is still off, or for the home folder.
pub async fn write_project_rules_for(root: &Path) -> Result<()> {
    update_rules_scoped_in(root, "project", None, None, None, true).await
}

/// What `contextstream-mcp off` does for the rules of the folder it turned
/// off (`root`): take ContextStream's managed block out of every editor's
/// project rules files there, leaving the person's own text exactly as it
/// was ([`rules::remove_project_rules`]). Returns the files changed or
/// removed. The home folder and the filesystem root hold no project rules.
pub fn remove_project_rules_for(root: &Path) -> Result<Vec<PathBuf>> {
    if !setup_path_is_project_candidate(root) {
        return Ok(Vec::new());
    }
    rules::remove_project_rules(root)
}

/// The project's rules files for the editors that have no global block under
/// the machine's setting ([`rules::global_rules_held_back`]), among the
/// editors set up on this machine, and for no other, in a folder that became
/// on: by itself (`crate::first_session`), or by `contextstream-mcp on`
/// after it put back what `off` took out. An editor that keeps its global
/// block already has its rules, an editor the person does not use needs
/// none, and turning a folder on must not add files to a checkout that
/// nothing needs: under `everywhere` this writes nothing. Written so that
/// the checkout's `git status --porcelain` stays exactly as it was
/// ([`rules::write_project_rules_automatically`]): an editor whose project
/// rules file Git tracks (or cannot say about) is skipped, and each new file
/// is listed in the checkout's `.git/info/exclude`. An editor whose project
/// file holds the block already is left as it is. Local files only, and
/// silent: the workspace is the folder's link (`workspace_id`, and the name
/// its config keeps). Returns what was done for each editor.
pub(crate) fn write_held_back_project_rules_automatically(
    root: &Path,
    workspace_id: Option<uuid::Uuid>,
) -> Vec<(editors::Editor, rules::AutomaticProjectRules)> {
    if !setup_path_is_project_candidate(root) || !mcp_session::active::resolve_active(root).is_on()
    {
        return Vec::new();
    }
    let Ok((configured, _)) = resolve_hook_refresh_editors(None, true) else {
        return Vec::new();
    };
    let config = read_project_config(root).ok().flatten().unwrap_or_default();
    let workspace_id = config
        .workspace_id
        .or_else(|| workspace_id.map(|id| id.to_string()));
    let workspace_name = config.workspace_name;
    let project_name = config.project_name.or_else(|| {
        root.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    configured
        .into_iter()
        .filter(rules::global_rules_held_back)
        .filter(|editor| editor.rules_path(Some(root)).is_some())
        .filter(|editor| !rules::project_rules_hold_block_in(editor, root))
        .filter_map(|editor| {
            let (form, _) = rules::project_rules_decision_after(&editor, false);
            rules::write_project_rules_automatically(
                &editor,
                root,
                workspace_id.as_deref(),
                workspace_name.as_deref(),
                project_name.as_deref(),
                form,
            )
            .ok()
            .map(|done| (editor, done))
        })
        .collect()
}

/// Why a rules file of `root` was left as it is when the folder was turned
/// on ([`AutomaticProjectRules::Skipped`]), in words.
pub(crate) fn why_rules_left(root: &Path, file: &Path) -> &'static str {
    match rules::git_tracking(root, file) {
        rules::GitTracking::Tracked => "Git tracks it, so it is the whole team's",
        rules::GitTracking::Unknown => {
            "Git could not say whether it tracks it, so it may be the whole team's"
        }
        rules::GitTracking::Untracked => {
            "it could not be kept out of Git, or it is a file of your own"
        }
    }
}

/// What `contextstream-mcp off` did with a folder's rules files.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProjectRulesRemoval {
    /// Files the managed block was taken out of, or that were removed.
    pub removed: Vec<PathBuf>,
    /// Files that keep their block because Git tracks them.
    pub left_tracked: Vec<PathBuf>,
    /// Files that keep their block because Git could not say whether it
    /// tracks them ([`rules::GitTracking::Unknown`]).
    pub left_unknown: Vec<PathBuf>,
    /// Every file changed, with its text before and after: what `on` puts
    /// back.
    pub(crate) changes: Vec<rules::RemovedProjectRules>,
}

/// [`remove_project_rules_for`] for one person's `off`: a rules file Git
/// tracks is the whole team's, so it is left exactly as it is and named in
/// `left_tracked`. Turning ContextStream off on one machine must not leave a
/// change in the checkout that removes the rules for everyone once committed.
/// A file in a checkout whose Git cannot say whether it tracks it (Git is
/// missing, refuses the repository, or cannot read its index) may be the
/// team's too: it is left the same way and named in `left_unknown`.
pub fn remove_local_project_rules_for(root: &Path) -> Result<ProjectRulesRemoval> {
    let mut removal = ProjectRulesRemoval::default();
    if !setup_path_is_project_candidate(root) {
        return Ok(removal);
    }
    let (mut left_tracked, mut left_unknown) = (Vec::new(), Vec::new());
    let changes = rules::remove_project_rules_recording(root, &mut |file| {
        let left: &mut Vec<PathBuf> = match rules::git_tracking(root, file) {
            rules::GitTracking::Untracked => return false,
            rules::GitTracking::Tracked => &mut left_tracked,
            rules::GitTracking::Unknown => &mut left_unknown,
        };
        if !left.iter().any(|left| left == file) {
            left.push(file.to_path_buf());
        }
        true
    })?;
    removal.removed = changes
        .iter()
        .filter(|change| !change.backup)
        .map(|change| change.path.clone())
        .collect();
    removal.changes = changes;
    removal.left_tracked = left_tracked;
    removal.left_unknown = left_unknown;
    Ok(removal)
}

/// [`update_rules_scoped`] for the project folder `cwd`.
async fn update_rules_scoped_in(
    cwd: &Path,
    scope: &str,
    workspace_id: Option<&str>,
    workspace_name: Option<&str>,
    only: Option<&[editors::Editor]>,
    only_configured: bool,
) -> Result<()> {
    validate_editor_scope(scope, "update-rules")?;
    let cwd = cwd.to_path_buf();
    let project_name = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");
    let include_global = scope == "global" || scope == "all";
    // HOME and the filesystem root are no project: Claude Code reads a
    // CLAUDE.md there in every session below it, and HOME's
    // `.claude/CLAUDE.md` is the global rules file itself.
    let project_folder = setup_path_is_project_candidate(&cwd);
    if (scope == "project" || scope == "all") && !project_folder {
        note!(
            "Project rules: skipped. {} is not a project folder (your home folder or the filesystem root); rules written there would reach every session below it. Run `contextstream-mcp update-rules --scope=project` inside a project.",
            cwd.display()
        );
    }
    // A folder where ContextStream is off gets no project rules: `off` took
    // them out, and `on` writes them again.
    let folder_off = (scope == "project" || scope == "all")
        && project_folder
        && !mcp_session::active::resolve_active(&cwd).is_on();
    if folder_off {
        note!(
            "Project rules: skipped. ContextStream is off in {} (`contextstream-mcp where` says why; `contextstream-mcp on` turns it on and writes them).",
            cwd.display()
        );
    }
    let include_project = (scope == "project" || scope == "all") && project_folder && !folder_off;

    // Rules are injected into every session of an editor. Existing file paths
    // are not proof of current selection or ContextStream ownership, so never
    // broaden the resolved target set merely because CLAUDE.md/.cursorrules
    // happens to exist.
    let (targets, _) = resolve_hook_refresh_editors(only, only_configured)?;
    let editors_to_update = targets;

    if editors_to_update.is_empty() {
        note!("{}", no_target_editors_message(only_configured));
        return Ok(());
    }

    // Workspace identity precedence:
    //   1. Explicit CLI arg (--workspace-id / --workspace-name)
    //   2. Local `.contextstream/config.json`
    //   3. Resolved from the API (so the rule header shows a real UUID + name
    //      instead of the null UUID when neither 1 nor 2 is available)
    //   4. Inferred from existing rule-file headers (offline fallback)
    // Only project rules carry a workspace identity (global rules are
    // workspace-neutral), so a global-only refresh needs none and skips the API
    // lookup entirely.
    let (ws_id, ws_name): (Option<String>, Option<String>) = if !include_project {
        (None, None)
    } else if workspace_id.is_some() {
        (
            workspace_id.map(String::from),
            workspace_name.map(String::from),
        )
    } else if let Some(config) = read_project_config(&cwd)? {
        (config.workspace_id, config.workspace_name)
    } else {
        // Try API-driven resolution first, then fall back to header-sniffing.
        let api_resolved = match get_api_key_result()? {
            Some(key) => {
                let client = ContextStreamClient::new(setup_client_config(&key));
                resolve_workspace_from_api(&client, &cwd).await
            }
            None => None,
        };
        match api_resolved {
            Some(ws) => (Some(ws.id), Some(ws.name)),
            None => rules::infer_workspace_identity_from_existing_rules(
                &editors_to_update,
                Some(&cwd),
                include_global,
                include_project,
            ),
        }
    };

    let ws_id_ref = ws_id.as_deref();
    let ws_name_ref = ws_name.as_deref();

    let mut failures = Vec::new();
    for editor in &editors_to_update {
        let mut updated = Vec::new();

        // Update global rules, where this machine keeps them.
        if scope == "global" || scope == "all" {
            // Repair hooks a release wrote in a form the editor cannot run
            // (or registered twice); files without our hooks stay untouched.
            if editor.installs_hooks() {
                match hooks::repair_stale_managed_hooks(editor) {
                    Ok(true) => updated.push("hooks repaired"),
                    Ok(false) => {}
                    Err(e) => {
                        warn!("hooks for {}: {}", editor.display_name(), e);
                        failures.push(format!("{} hooks: {e}", editor.display_name()));
                    }
                }
            }
            if rules::global_rules_held_back(editor) {
                // The setting `projects`: this editor's rules live in the
                // rules file of each project that is on.
                match rules::hold_back_global_rules(editor) {
                    Ok(true) => updated.push("global rules removed"),
                    Ok(false) => {}
                    Err(e) => {
                        warn!("global rules for {}: {}", editor.display_name(), e);
                        failures.push(format!("{} global rules: {e}", editor.display_name()));
                    }
                }
                if editor.rules_path(None).is_some() {
                    note!("{}", rules::global_rules_held_back_line(editor));
                }
            } else if let Some(kept) = rules::global_rules_left_without_block(editor) {
                note!("{}", rules::global_rules_kept_line(editor, &kept));
            } else {
                match rules::write_editor_rules(editor) {
                    Ok(()) => updated.push("global rules"),
                    Err(e) => {
                        if !e.to_string().contains("Could not determine rules path") {
                            warn!("global rules for {}: {}", editor.display_name(), e);
                            failures.push(format!("{} global rules: {e}", editor.display_name()));
                        }
                    }
                }
            }
        }

        // Update project rules (some clients, e.g. Claude Desktop, have none)
        let mut project_note = None;
        let mut moved_note = None;
        if include_project && editor.rules_path(Some(&cwd)).is_some() {
            // The global rules above are written first, so the form sees them.
            let (form, reason) =
                rules::project_rules_decision_after(editor, updated.contains(&"global rules"));
            let retired = rules::retired_project_rules_files(editor, &cwd);
            match rules::write_project_rules_as(
                editor,
                &cwd,
                ws_id_ref,
                ws_name_ref,
                Some(project_name),
                form,
            ) {
                Ok(()) => {
                    updated.push("project rules");
                    project_note = reason.describe(editor, form);
                    moved_note = rules::retired_project_rules_line(editor, &cwd, &retired);
                }
                Err(e) => {
                    warn!("project rules for {}: {}", editor.display_name(), e);
                    failures.push(format!("{} project rules: {e}", editor.display_name()));
                }
            }
        }

        if !updated.is_empty() {
            let line = format!("{} ({})", editor.display_name(), updated.join(", "));
            note!(
                "{}",
                change_line(&line, format_args!("{line} would be updated"))
            );
        }
        if let Some(project_note) = project_note {
            note!("  {project_note}");
        }
        if let Some(moved_note) = moved_note {
            note!("  {moved_note}");
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} rules refresh operation(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

pub fn prompt_setup_transport_preference(
    _editors_to_configure: &[editors::Editor],
) -> Result<SetupTransportPreference> {
    if let Some(preselected) = take_preselected_setup_transport_preference() {
        if matches!(preselected, SetupTransportPreference::LocalBinary)
            && !local_mcp_override_allowed()
        {
            ui::say(
                ui::Mark::Warn,
                "Ignoring the local connection override",
                Some(&format!(
                    "local mode needs {}=1 with {}=local and is only for recovery or development",
                    ENV_ALLOW_LOCAL_MCP, ENV_SETUP_TRANSPORT
                )),
            );
        } else {
            // The hosted connection is the default and needs no mention.
            if matches!(preselected, SetupTransportPreference::LocalBinary) {
                ui::say(
                    ui::Mark::Warn,
                    "Using the local binary connection",
                    Some("recovery mode, requested by the installer environment"),
                );
            }
            return Ok(preselected);
        }
    }

    Ok(SetupTransportPreference::HostedRemote)
}

fn selected_editors_summary(editors_to_configure: &[editors::Editor]) -> String {
    if editors_to_configure.is_empty() {
        "None selected".to_string()
    } else {
        editors_to_configure
            .iter()
            .map(|editor| editor.display_name())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub fn persist_setup_editor_selection(editors_to_configure: &[editors::Editor]) -> Result<()> {
    // Before the record changes: an editor set up earlier keeps its rules
    // where they are (`rules::global_rules_left_without_block`).
    rules::note_selection_before_setup();
    if safe_edit::is_dry_run() {
        return Ok(());
    }
    let selected: Vec<String> = editors_to_configure
        .iter()
        .map(|editor| editor.id().to_string())
        .collect();
    mcp_client::activation::replace_configured_clients(&selected)
        .context("Could not save the selected editors; no editor files were changed")
}

fn setup_index_choices() -> [&'static str; 3] {
    [
        "In the background · finish now, search fills in as it builds (recommended)",
        "Now · wait here until the first index finishes",
        "Skip for now · index later from your editor",
    ]
}

fn prompt_setup_index_choice(cwd: &std::path::Path) -> Result<SetupIndexChoice> {
    let choices = setup_index_choices();
    let choice = prompts::select(
        &format!("When should {} be indexed?", wizard::display_path(cwd)),
        &choices,
    )?;

    Ok(match choice {
        0 => SetupIndexChoice::Background,
        1 => SetupIndexChoice::Foreground,
        _ => SetupIndexChoice::Skip,
    })
}

fn print_empty_project_ready() {
    if safe_edit::is_dry_run() {
        let detail = if crate::watch::watch_enabled() {
            "it's empty for now; files are indexed as you add them"
        } else {
            "add files, then ask your agent to run project(action=\"index\")"
        };
        ui::say(ui::Mark::Info, "Would link empty project", Some(detail));
        return;
    }
    if crate::watch::watch_enabled() {
        ui::say(
            ui::Mark::Ok,
            "Project ready",
            Some("it's empty for now; files are indexed as you add them"),
        );
    } else {
        ui::say(
            ui::Mark::Ok,
            "Project ready",
            Some("add files, then ask your agent to run project(action=\"index\")"),
        );
    }
}

fn setup_path_has_project_content_files(project_path: &Path, include_media: bool) -> bool {
    walkdir::WalkDir::new(project_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(setup_should_scan_entry)
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry.file_type().is_file()
                && setup_is_project_content_file(entry.path(), project_path, include_media)
        })
}

/// Whether setup may treat `path` as an explicitly scoped project folder.
///
/// Scope safety is deliberately independent of current contents: a normal
/// empty directory is a valid new project and begins syncing when files are
/// added. HOME and filesystem roots remain forbidden even if they contain
/// source files. This check must run before any project-scoped write.
pub fn setup_path_is_project_candidate(path: &Path) -> bool {
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    if !canonical.is_dir() || canonical.parent().is_none() {
        return false;
    }
    let is_home = dirs::home_dir().is_some_and(|home| {
        home.canonicalize()
            .ok()
            .is_some_and(|home| home == canonical)
    });
    !is_home
}

fn canonical_setup_project_path(path: &Path, cwd: &Path) -> Result<PathBuf> {
    let display = path.display().to_string();
    let expanded = if display == "~" {
        dirs::home_dir().ok_or_else(|| {
            anyhow::anyhow!("Could not resolve '~' because this account has no home directory")
        })?
    } else if let Some(relative) = display
        .strip_prefix("~/")
        .or_else(|| display.strip_prefix("~\\"))
    {
        dirs::home_dir()
            .ok_or_else(|| {
                anyhow::anyhow!("Could not resolve '~' because this account has no home directory")
            })?
            .join(relative)
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let canonical = expanded.canonicalize().with_context(|| {
        format!(
            "Project folder {} does not exist or cannot be read",
            expanded.display()
        )
    })?;
    if !canonical.is_dir() {
        anyhow::bail!(
            "Project path {} is not a directory; choose the checkout root",
            canonical.display()
        );
    }
    if !setup_path_is_project_candidate(&canonical) {
        anyhow::bail!(
            "Project path {} is not a safe project folder. HOME and filesystem roots cannot be \
             linked or indexed by setup; ordinary empty folders are allowed",
            canonical.display()
        );
    }
    Ok(canonical)
}

/// Resolve the only directory that project-scoped setup may mutate or index.
///
/// An explicit path is validated strictly. Without one, a safe current
/// directory is accepted; an unsafe current directory yields a truthful
/// partial setup rather than silently scanning a parent or HOME. Empty normal
/// directories are valid project bootstrap targets.
pub(crate) fn resolve_setup_project_path(
    cwd: &Path,
    explicit: Option<&Path>,
    account_only: bool,
) -> Result<Option<PathBuf>> {
    if account_only {
        if explicit.is_some() {
            anyhow::bail!("--account-only cannot be combined with --project-path");
        }
        return Ok(None);
    }
    if let Some(path) = explicit {
        return canonical_setup_project_path(path, cwd).map(Some);
    }
    // A folder of a person's files (Downloads, Desktop, Documents, the
    // temporary folder itself, a folder holding the home folder) is never
    // taken for the project by itself: an installer is often run there.
    // `--project-path` still links one.
    if setup_path_is_project_candidate(cwd) && !where_on::broad_folder(cwd) {
        return cwd
            .canonicalize()
            .context("Could not resolve the current project directory")
            .map(Some);
    }
    Ok(None)
}

fn setup_should_scan_entry(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return true;
    }

    let name = entry.file_name().to_string_lossy();
    !matches!(
        name.as_ref(),
        ".git"
            | ".contextstream"
            | ".claude"
            | ".cursor"
            | ".windsurf"
            | ".github"
            | ".vscode"
            | ".idea"
            | ".clinerules"
            | ".roo"
            | ".kilo"
            | ".kilocode"
            | ".aider"
            | ".antigravity"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | "vendor"
            | "__pycache__"
    )
}

fn setup_is_project_content_file(
    file_path: &Path,
    project_path: &Path,
    include_media: bool,
) -> bool {
    let relative_path = file_path
        .strip_prefix(project_path)
        .unwrap_or(file_path)
        .to_string_lossy()
        .replace('\\', "/");
    let file_name = file_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();

    if file_name.starts_with('.') || relative_path.starts_with('.') {
        return false;
    }

    if matches!(
        relative_path.as_str(),
        "AGENTS.md"
            | "CLAUDE.md"
            | "GEMINI.md"
            | "WARP.md"
            | "opencode.json"
            | "opencode.yaml"
            | "opencode.yml"
            | "contextstream.json"
    ) {
        return false;
    }

    if !include_media && setup_is_media_file(file_name) {
        return false;
    }

    true
}

fn setup_is_media_file(file_name: &str) -> bool {
    let Some(extension) = Path::new(file_name)
        .extension()
        .and_then(|extension| extension.to_str())
    else {
        return false;
    };

    matches!(
        extension.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "avif"
            | "svg"
            | "mp3"
            | "wav"
            | "flac"
            | "m4a"
            | "aac"
            | "ogg"
            | "mp4"
            | "mov"
            | "webm"
            | "mkv"
            | "avi"
            | "pdf"
    )
}

/// Run the interactive setup wizard.
pub async fn run_setup_wizard() -> Result<()> {
    run_setup_wizard_with_mode(false).await
}

/// Entry point for `setup [--yes]`.
pub async fn run_setup_wizard_with_mode(non_interactive: bool) -> Result<()> {
    run_setup_wizard_with_editors(non_interactive, None).await
}

/// Setup wizard, optionally pinned to an explicit editor list.
pub async fn run_setup_wizard_with_editors(
    non_interactive: bool,
    only: Option<&[editors::Editor]>,
) -> Result<()> {
    run_setup_wizard_with_options(non_interactive, only, None, false, None).await
}

/// Setup wizard with explicit project/account-only scope. `workspace_id`
/// only applies to the non-interactive path, where nothing can prompt.
pub async fn run_setup_wizard_with_options(
    non_interactive: bool,
    only: Option<&[editors::Editor]>,
    project_path: Option<&Path>,
    account_only: bool,
    workspace_id: Option<&str>,
) -> Result<()> {
    run_setup_with_learning_choice(
        non_interactive,
        only,
        project_path,
        account_only,
        workspace_id,
        None,
    )
    .await
    .map(|_| ())
}

/// Explicit learning choices are handled once by the caller after setup saves.
/// A cancelled wizard returns false so the caller performs no follow-up action.
/// Set by `setup --keep-claude-auto-memory`.
static KEEP_CLAUDE_AUTO_MEMORY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Keep Claude Code auto memory on during this setup run instead of the
/// default of turning it off.
pub fn set_keep_claude_auto_memory(keep: bool) {
    KEEP_CLAUDE_AUTO_MEMORY.store(keep, std::sync::atomic::Ordering::SeqCst);
}

/// Whether this invocation explicitly passed `--keep-claude-auto-memory` or
/// `CONTEXTSTREAM_KEEP_CLAUDE_AUTO_MEMORY=1|true`.
pub(crate) fn explicit_keep_claude_auto_memory_requested() -> bool {
    KEEP_CLAUDE_AUTO_MEMORY.load(std::sync::atomic::Ordering::SeqCst)
        || std::env::var("CONTEXTSTREAM_KEEP_CLAUDE_AUTO_MEMORY")
            .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"))
            .unwrap_or(false)
}

/// Whether setup leaves Claude Code auto memory alone: the
/// `--keep-claude-auto-memory` flag, `CONTEXTSTREAM_KEEP_CLAUDE_AUTO_MEMORY`,
/// or an opt-in persisted in `~/.contextstream/installation.json`.
pub(crate) fn keep_claude_auto_memory() -> bool {
    explicit_keep_claude_auto_memory_requested()
        || mcp_client::activation::keep_claude_auto_memory_preference().unwrap_or(false)
}

/// What a `setup --dry-run` preview folds into Claude Code's settings for
/// setup's auto memory default.
pub(crate) fn setup_dry_run_auto_memory() -> hooks::DryRunAutoMemory {
    if safe_edit::is_dry_run() && !keep_claude_auto_memory() {
        hooks::DryRunAutoMemory::DefaultOff
    } else {
        hooks::DryRunAutoMemory::Leave
    }
}

/// Setup default: when Claude Code is configured and its settings do not say
/// otherwise, turn its auto memory off. While it is on, Claude Code's system
/// prompt saves "remember" requests and preferences to local files that
/// ContextStream, other machines and Codex never see. An explicit
/// `autoMemoryEnabled: true` is the person's choice and stays. Respects
/// `--keep-claude-auto-memory` (persisting the preference in
/// `~/.contextstream/installation.json`) and dry-run, and never prompts.
pub(crate) fn apply_claude_auto_memory_default(editors: &[editors::Editor]) {
    if explicit_keep_claude_auto_memory_requested() {
        if !safe_edit::is_dry_run() {
            if let Err(error) = mcp_client::activation::set_keep_claude_auto_memory_preference(true)
            {
                tracing::warn!(%error, "could not persist keep_claude_auto_memory preference");
            }
        }
        return;
    }
    if keep_claude_auto_memory() || !editors.contains(&editors::Editor::ClaudeCode) {
        return;
    }
    if safe_edit::is_dry_run() {
        match hooks::claude_auto_memory_setting() {
            Some(hooks::ClaudeAutoMemory::Off) => {}
            Some(hooks::ClaudeAutoMemory::On) => print_claude_auto_memory_kept_on(),
            _ => ui::say(
                ui::Mark::Info,
                "Would turn Claude auto memory off",
                Some(&format!(
                    "autoMemoryEnabled: false in {}",
                    hooks::claude_code_settings_display()
                )),
            ),
        }
        return;
    }
    match hooks::default_claude_auto_memory_off() {
        Ok(hooks::AutoMemoryDefault::TurnedOff) => print_claude_auto_memory_turned_off(),
        Ok(hooks::AutoMemoryDefault::KeptExplicitOn) => print_claude_auto_memory_kept_on(),
        Ok(hooks::AutoMemoryDefault::AlreadyOff) => {}
        Err(error) => ui::say(
            ui::Mark::Warn,
            "Claude auto memory is still on",
            Some(&error.to_string()),
        ),
    }
}

/// Say that setup wrote `autoMemoryEnabled: false`, what that stops, how to
/// bring local memories over, and how to keep auto memory on instead.
pub(crate) fn print_claude_auto_memory_turned_off() {
    let settings = hooks::claude_code_settings_display();
    ui::say(
        ui::Mark::Ok,
        "Claude auto memory off",
        Some(&format!("set autoMemoryEnabled: false in {settings}")),
    );
    let ui = ui::ui();
    let (files, projects) = hooks::count_claude_auto_memory_files();
    let stops = if files == 0 {
        "Claude Code stops saving memories to local files".to_string()
    } else {
        format!(
            "Claude Code stops loading its {files} local memory file{} ({projects} project{})",
            if files == 1 { "" } else { "s" },
            if projects == 1 { "" } else { "s" }
        )
    };
    println!(
        "{}    {}",
        ui::GUTTER,
        ui.faint(&format!(
            "{stops}; memories and preferences go to ContextStream instead."
        ))
    );
    if files > 0 {
        println!(
            "{}    {}",
            ui::GUTTER,
            ui.faint("Bring them over: contextstream-mcp import-local-memory")
        );
    }
    println!(
        "{}    {}",
        ui::GUTTER,
        ui.faint(&format!(
            "Undo: set \"autoMemoryEnabled\": true in {settings}; setup and doctor --repair keep an explicit true. Skip this step on later setups: --keep-claude-auto-memory."
        ))
    );
}

/// Say that an explicit `autoMemoryEnabled: true` was kept, and how
/// ContextStream's hook treats Claude's local memory writes meanwhile.
pub(crate) fn print_claude_auto_memory_kept_on() {
    ui::say(
        ui::Mark::Info,
        "Claude auto memory kept on",
        Some(&format!(
            "you set autoMemoryEnabled: true in {}",
            hooks::claude_code_settings_display()
        )),
    );
    println!(
        "{}    {}",
        ui::GUTTER,
        ui::ui().faint(
            "Claude Code keeps loading its local memories; ContextStream's hook still sends new memory writes to ContextStream. To let Claude write local memories too: setup --keep-claude-auto-memory."
        )
    );
}

pub async fn run_setup_with_learning_choice(
    non_interactive: bool,
    only: Option<&[editors::Editor]>,
    project_path: Option<&Path>,
    account_only: bool,
    workspace_id: Option<&str>,
    learning_choice: Option<bool>,
) -> Result<bool> {
    run_setup_with_project_overrides(
        non_interactive,
        only,
        project_path,
        account_only,
        workspace_id,
        None,
        None,
        learning_choice,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_setup_with_project_overrides(
    non_interactive: bool,
    only: Option<&[editors::Editor]>,
    project_path: Option<&Path>,
    account_only: bool,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    project_name: Option<&str>,
    learning_choice: Option<bool>,
) -> Result<bool> {
    run_setup_with_remote_checks(
        non_interactive,
        only,
        project_path,
        account_only,
        workspace_id,
        project_id,
        project_name,
        learning_choice,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_setup_with_remote_checks(
    non_interactive: bool,
    only: Option<&[editors::Editor]>,
    project_path: Option<&Path>,
    account_only: bool,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    project_name: Option<&str>,
    learning_choice: Option<bool>,
    remote_checks: Option<bool>,
) -> Result<bool> {
    if non_interactive {
        run_setup_noninteractive(
            only,
            project_path,
            account_only,
            workspace_id,
            project_id,
            project_name,
            learning_choice,
            remote_checks,
        )
        .await
    } else {
        wizard::run(
            only,
            project_path,
            account_only,
            learning_choice,
            remote_checks,
        )
        .await
    }
}

/// Fully non-interactive setup (`setup --yes`): saved credentials, detected
/// editors, hosted remote transport, background indexing, no media. Fails
/// fast with guidance when credentials are missing/invalid or the workspace
/// is ambiguous — it never guesses across workspaces.
/// When `setup --yes`, plain or with flags that already match, is re-run inside a
/// checkout that is already configured, linked, indexed, and passing all
/// setup-managed doctor checks, emit a concise confirmation and return `true`
/// without mutating files or spawning background indexing.
///
/// Bootstrap scripts pass the same `--editors`, `--workspace-id`,
/// `--project-path`, `--project-id` and `--project-name` every time, so those
/// count as unchanged when each one names what is already saved; any that
/// differs falls through to the full setup, which applies it.
async fn try_short_circuit_healthy_noninteractive_setup(
    requested_editors: Option<&[editors::Editor]>,
    explicit_project_path: Option<&Path>,
    explicit_workspace_id: Option<&str>,
    explicit_project_id: Option<uuid::Uuid>,
    explicit_project_name: Option<&str>,
) -> Result<bool> {
    struct RestorePersistence(bool);
    impl Drop for RestorePersistence {
        fn drop(&mut self) {
            mcp_client::activation::set_installation_state_persistence_enabled(self.0);
        }
    }

    if safe_edit::is_dry_run() || explicit_keep_claude_auto_memory_requested() {
        return Ok(false);
    }

    let restore_to = !safe_edit::is_dry_run();
    mcp_client::activation::set_installation_state_persistence_enabled(false);
    let _restore = RestorePersistence(restore_to);

    let Ok(saved_creds) = read_saved_credentials() else {
        return Ok(false);
    };
    let Some(saved_key) = saved_creds
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    else {
        return Ok(false);
    };
    let Ok(Some(effective_key)) = get_api_key_result() else {
        return Ok(false);
    };
    if effective_key.trim() != saved_key {
        return Ok(false);
    }

    let config = setup_client_config(&effective_key);
    let default_url = mcp_types::config::DEFAULT_API_URL.trim_end_matches('/');
    let saved_effective_url = saved_creds
        .api_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .map(normalize_api_url)
        .unwrap_or_else(|| default_url.to_string());
    if normalize_api_url(&config.api_url) != saved_effective_url {
        return Ok(false);
    }

    let Ok(selection) = mcp_client::activation::configured_client_selection() else {
        return Ok(false);
    };
    if !selection.recorded || selection.clients.is_empty() {
        return Ok(false);
    }
    let saved_editors = dedupe_editors(
        selection
            .clients
            .iter()
            .filter_map(|id| editors::Editor::from_id(id)),
    );
    if saved_editors.is_empty() || saved_editors.len() != selection.clients.len() {
        return Ok(false);
    }
    if let Some(requested) = requested_editors {
        let requested: HashSet<editors::Editor> = requested.iter().copied().collect();
        let saved: HashSet<editors::Editor> = saved_editors.iter().copied().collect();
        if requested != saved {
            return Ok(false);
        }
    }
    if !matches!(
        read_setup_transport_marker_result(),
        Ok(Some(SetupTransportPreference::HostedRemote))
    ) {
        return Ok(false);
    }

    let cwd = std::env::current_dir()?;
    let Some(project_path) = resolve_setup_project_path(&cwd, explicit_project_path, false)? else {
        return Ok(false);
    };
    let Ok(Some(local_cfg)) = read_project_config(&project_path) else {
        return Ok(false);
    };
    let (Some(ws_id_str), Some(proj_id_str)) = (
        local_cfg.workspace_id.as_deref(),
        local_cfg.project_id.as_deref(),
    ) else {
        return Ok(false);
    };
    let (Ok(ws_uuid), Ok(proj_uuid)) = (
        uuid::Uuid::parse_str(ws_id_str),
        uuid::Uuid::parse_str(proj_id_str),
    ) else {
        return Ok(false);
    };
    if explicit_workspace_id
        .is_some_and(|requested| uuid::Uuid::parse_str(requested.trim()).ok() != Some(ws_uuid))
        || explicit_project_id.is_some_and(|requested| requested != proj_uuid)
    {
        return Ok(false);
    }

    if setup_path_has_project_content_files(&project_path, false)
        && !ContextStreamClient::local_project_index_is_current(
            &project_path.to_string_lossy(),
            proj_uuid,
        )
    {
        return Ok(false);
    }

    let client = ContextStreamClient::new(config);
    let Ok(Ok(user)) = tokio::time::timeout(std::time::Duration::from_secs(10), client.me()).await
    else {
        return Ok(false);
    };
    let Ok(project) = client.get_project_fresh(proj_uuid).await else {
        return Ok(false);
    };
    if require_project_workspace_ownership(&client, proj_uuid, project.workspace_id, ws_uuid)
        .await
        .is_err()
    {
        return Ok(false);
    }
    if explicit_project_name.is_some_and(|requested| requested.trim() != project.name.trim()) {
        return Ok(false);
    }
    if !linked_project_name_matches_checkout(
        &project.name,
        local_cfg.project_name.as_deref(),
        local_cfg.checkout_root.as_deref(),
        &project_path,
    ) {
        return Ok(false);
    }
    let Ok(checkout_repo_id) = checkout_repository_identity(&project_path) else {
        return Ok(false);
    };
    if !linked_project_repository_is_compatible(&project, checkout_repo_id.as_ref()) {
        return Ok(false);
    }

    let report = doctor::build_report(Some(&project_path), &saved_editors).await;
    let all_healthy = report.installation.status == doctor::CheckStatus::Pass
        && report.credentials.status == doctor::CheckStatus::Pass
        && report
            .project_link
            .as_ref()
            .is_some_and(|check| check.status == doctor::CheckStatus::Pass)
        && report.git_hooks.as_ref().is_none_or(|check| {
            matches!(
                check.status,
                doctor::CheckStatus::Pass | doctor::CheckStatus::Skipped
            )
        })
        && report.editors.iter().all(|editor| {
            editor.checks.iter().all(|check| {
                matches!(check.surface, "readiness_local" | "readiness_remote")
                    || (check.status != doctor::CheckStatus::Fail
                        && !(check.status == doctor::CheckStatus::Warn && check.fix.is_some()))
            })
        });
    if !all_healthy {
        return Ok(false);
    }

    let workspace_label = local_cfg
        .workspace_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(ws_id_str);
    ui::say(
        ui::Mark::Ok,
        "ContextStream is already set up and healthy",
        Some(&format!(
            "{} · {} / {} · {}",
            user.email,
            workspace_label,
            project.name,
            selected_editors_summary(&saved_editors)
        )),
    );
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn run_setup_noninteractive(
    only: Option<&[editors::Editor]>,
    explicit_project_path: Option<&Path>,
    account_only: bool,
    explicit_workspace_id: Option<&str>,
    explicit_project_id: Option<&str>,
    explicit_project_name: Option<&str>,
    explicit_learning_choice: Option<bool>,
    remote_checks: Option<bool>,
) -> Result<bool> {
    let parsed_project_id = match explicit_project_id {
        Some(raw) => {
            let trimmed = raw.trim();
            Some(uuid::Uuid::parse_str(trimmed).map_err(|_| {
                anyhow::anyhow!("--project-id must be a project UUID, got {trimmed:?}.")
            })?)
        }
        None => None,
    };
    let normalized_project_name = match explicit_project_name {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                anyhow::bail!("--project-name cannot be empty.");
            }
            Some(trimmed)
        }
        None => None,
    };

    if !account_only
        && explicit_learning_choice.is_none()
        && remote_checks.is_none()
        && where_on::given_answer_holds()
        && try_short_circuit_healthy_noninteractive_setup(
            only,
            explicit_project_path,
            explicit_workspace_id,
            parsed_project_id,
            normalized_project_name,
        )
        .await?
    {
        return Ok(false);
    }

    // The key comes first: without one the banner announced an unattended
    // setup that then stopped on the next line (#379). `--guest` starts a
    // guest trial when there is no key yet.
    let api_key = match get_api_key_result()? {
        Some(key) => key,
        None if guest_requested() => authenticate_guest()
            .await
            .map(|(key, _)| key)
            .map_err(|error| {
                anyhow::anyhow!(
                    "{error}\n\nTo sign in instead, run `contextstream-mcp setup` in a terminal and \
                     continue in your browser, or set CONTEXTSTREAM_API_KEY."
                )
            })?,
        None => anyhow::bail!(
            "--yes requires an API key. Set CONTEXTSTREAM_API_KEY, save one with \
             `contextstream-mcp configure --api-key-stdin`, add --guest to try ContextStream as a \
             guest, or run `contextstream-mcp setup` interactively once."
        ),
    };

    print_welcome_banner();
    print_data_collection_disclosure(true);
    ui::say(
        ui::Mark::Info,
        "Unattended setup",
        Some("saved sign-in · detected editors · background index"),
    );

    let config = setup_client_config(&api_key);
    let api_url = config.api_url.clone();
    let client = ContextStreamClient::new(config);
    let user = tokio::time::timeout(std::time::Duration::from_secs(10), client.me())
        .await
        .map_err(|_| {
            anyhow::anyhow!("Credential validation timed out; check connectivity and re-run.")
        })?
        .map_err(|e| unattended_key_check_failure(&e, &api_url))?;
    let credentials_saved = persist_setup_credentials(&api_key, &api_url)?;
    // The account's choice of where ContextStream is on, before any rules
    // are written: a machine that has not chosen follows it.
    if !safe_edit::is_dry_run() {
        crate::active_account::refresh().await;
    }
    // Where ContextStream is on: `--active`, else on a machine no setup
    // finished on the account's choice, else "Only in my projects". Decided
    // before this run records its editor selection.
    let where_on_plan = where_on::Plan::for_process(
        mcp_session::active::ActiveContext::from_process()
            .account_choice()
            .map(|account| account.active),
    );
    let account = account_display(&user.email);
    if credentials_saved && !safe_edit::is_dry_run() {
        ui::say(
            ui::Mark::Ok,
            "Signed in",
            Some(&format!(
                "{} · saved to {}",
                account,
                wizard::display_path(&credentials_file_path())
            )),
        );
    } else {
        ui::say(ui::Mark::Ok, "Signed in", Some(&account));
    }
    let learning_hint = if explicit_learning_choice.is_some() {
        account_learning::SummaryLearningHint::None
    } else {
        account_learning::fetch_consent_state(
            &client,
            Some(&user.id.to_string()),
            Some(&user.email),
        )
        .await
        .summary_hint()
    };

    // An explicit --editors list wins; otherwise preserve any previously saved
    // setup selection before falling back to filesystem detection.
    let (editors_to_configure, editor_provenance) = resolve_setup_editors(only)?;
    let cwd = std::env::current_dir()?;
    let project_path = resolve_setup_project_path(&cwd, explicit_project_path, account_only)?;
    if (parsed_project_id.is_some() || normalized_project_name.is_some()) && project_path.is_none()
    {
        anyhow::bail!(
            "--project-id and --project-name require a project folder; run inside a project directory or pass --project-path <PATH>."
        );
    }

    if editors_to_configure.is_empty() {
        remote_checks::scripted(
            &client,
            project_path.as_deref(),
            explicit_workspace_id,
            remote_checks,
        )
        .await;
        where_on::apply(&where_on_plan).await;
        persist_setup_editor_selection(&editors_to_configure)?;
        ui::say(
            ui::Mark::Warn,
            "No editors selected or detected",
            Some("nothing was configured"),
        );
        let report = doctor::build_report(None, &editors_to_configure).await;
        doctor::print_setup_health_report(&report);
        let outcome = setup_completion_evidence(
            0,
            0,
            project_path.is_some(),
            false,
            false,
            false,
            false,
            !report.has_setup_failures(),
            account_only,
            safe_edit::is_dry_run(),
        );
        print_setup_outcome(
            &account,
            false,
            &editors_to_configure,
            None,
            project_path.as_deref(),
            &outcome,
            learning_hint,
        );
        return Ok(true);
    }
    ui::say(
        ui::Mark::Ok,
        "Editors",
        Some(&format!(
            "{} · {}",
            selected_editors_summary(&editors_to_configure),
            editor_provenance
        )),
    );

    let transport_preference = prompt_setup_transport_preference(&editors_to_configure)?;
    let workspace_lookup_path = project_path.as_deref().unwrap_or(cwd.as_path());
    let prefetched_project_workspace_id = if explicit_workspace_id.is_none() {
        match parsed_project_id {
            Some(project_uuid) => {
                let project = client.get_project_fresh(project_uuid).await.map_err(|e| {
                    anyhow::anyhow!(
                        "Project {project_uuid} (from --project-id) is not available to this account: {e}"
                    )
                })?;
                project.workspace_id
            }
            None => None,
        }
    } else {
        None
    };
    let workspace = if let Some(proj_ws_id) = prefetched_project_workspace_id {
        Some(resolve_requested_workspace(&client, &proj_ws_id.to_string(), "--project-id").await?)
    } else {
        resolve_workspace_noninteractive(
            &client,
            workspace_lookup_path,
            explicit_workspace_id,
            account_only,
        )
        .await?
    };
    let project_resolution = if let Some(project_path) = project_path.as_deref() {
        resolve_setup_project_for_current_directory_with_overrides(
            &client,
            project_path,
            workspace.as_ref(),
            false,
            true,
            true,
            explicit_project_id,
            normalized_project_name,
            true,
        )
        .await?
    } else {
        if !account_only {
            ui::say(
                ui::Mark::Warn,
                "No safe project folder",
                Some("editors are set up; link a project later with --project-path"),
            );
        }
        SetupProjectResolution::None
    };
    let selected_project = project_resolution.selected_project().cloned();
    let configured_project_path =
        project_resolution.configured_project_path(project_path.as_deref());

    remote_checks::scripted(
        &client,
        configured_project_path,
        workspace.as_ref().map(|ws| ws.id.as_str()),
        remote_checks,
    )
    .await;

    // This machine's answer first: the rules and the relay entries the
    // editors get below follow it.
    where_on::apply(&where_on_plan).await;
    // Record the selected editors and transport only after workspace/project
    // preflight succeeds so an aborted `--yes` run never leaves
    // `installation.json` claiming unconfigured editors. Recording before the
    // per-editor loop still keeps partial setups repairable with the same
    // selection and transport.
    persist_setup_editor_selection(&editors_to_configure)?;
    write_setup_transport_marker(transport_preference)?;

    let preauth_remote_configs =
        matches!(transport_preference, SetupTransportPreference::HostedRemote)
            && editors_to_configure
                .iter()
                .any(mcp_config::editor_supports_remote_mcp);

    let _dry_run_auto_memory_guard =
        hooks::setup_dry_run_auto_memory_off_guard(setup_dry_run_auto_memory());
    for editor in &editors_to_configure {
        configure_editor_with_workspace_and_project_name(
            &client,
            editor,
            &api_key,
            workspace.as_ref(),
            selected_project.as_ref().map(|p| p.id.as_str()),
            project_resolution.planned_project_name(),
            configured_project_path,
            transport_preference,
            preauth_remote_configs,
        )
        .await?;
    }
    drop(_dry_run_auto_memory_guard);
    apply_claude_auto_memory_default(&editors_to_configure);
    let binding_established = if let Some(project_path) = configured_project_path {
        if let Some(ref workspace) = workspace {
            establish_validated_setup_binding(
                &client,
                project_path,
                workspace,
                selected_project.as_ref(),
            )
            .await?
        } else {
            false
        }
    } else {
        false
    };

    if binding_established {
        ask_sync_bridge_to_reload();
        if let Some(repo_root) = configured_project_path.and_then(git_hooks::resolve_repo_root) {
            let root_str = repo_root.to_string_lossy().to_string();
            if !crate::hook_handlers::git_common::capture_disabled(&root_str) {
                if let Err(e) = git_hooks::install_git_hooks(&repo_root) {
                    warning(&format!("Could not install git hooks: {}", e));
                }
            }
        }
    }
    project_git::print_project_git_summary(configured_project_path, &editors_to_configure);

    let (index_started, awaiting_first_files) =
        if let Some(project_path) = configured_project_path.filter(|_| binding_established) {
            if !setup_path_has_project_content_files(project_path, false) {
                spawn_warmup(&client, workspace.as_ref().map(|w| &w.id));
                print_empty_project_ready();
                (false, true)
            } else {
                let bg_project_id = selected_project
                    .as_ref()
                    .and_then(|project| uuid::Uuid::parse_str(&project.id).ok());
                spawn_background_index(
                    client.clone(),
                    project_path.to_path_buf(),
                    workspace.as_ref().map(|w| w.id.clone()),
                    bg_project_id,
                    false,
                );
                (true, false)
            }
        } else {
            spawn_warmup(&client, workspace.as_ref().map(|w| &w.id));
            (false, false)
        };

    let doctor_healthy = if safe_edit::is_dry_run() {
        true
    } else {
        let report = doctor::build_report(configured_project_path, &editors_to_configure).await;
        doctor::print_setup_health_report(&report);
        !report.has_setup_failures()
    };
    let outcome = setup_completion_evidence(
        editors_to_configure.len(),
        editors_to_configure
            .iter()
            .filter(|editor| editor.has_mcp_transport())
            .count(),
        project_path.is_some(),
        selected_project.is_some(),
        binding_established,
        index_started,
        awaiting_first_files,
        doctor_healthy,
        account_only,
        safe_edit::is_dry_run(),
    );
    print_setup_outcome(
        &account,
        false,
        &editors_to_configure,
        workspace.as_ref(),
        project_path.as_deref(),
        &outcome,
        learning_hint,
    );
    Ok(true)
}

/// Resolve the workspace for `--yes` without prompting: an explicit
/// `--workspace-id` wins, then the folder's existing link, then the
/// `CONTEXTSTREAM_WORKSPACE_ID` default, then a single account workspace, then
/// auto-create the default. The environment default ranks below the folder
/// link so an ambient variable can never silently relink a folder. Multiple
/// workspaces with none of those is ambiguous — fail with the choices rather
/// than silently picking one.
async fn resolve_workspace_noninteractive(
    client: &ContextStreamClient,
    cwd: &std::path::Path,
    explicit_workspace_id: Option<&str>,
    account_only: bool,
) -> Result<Option<WorkspaceInfo>> {
    if let Some(id) = explicit_workspace_id {
        return resolve_requested_workspace(client, id, "--workspace-id")
            .await
            .map(Some);
    }

    let previous = if account_only {
        None
    } else {
        read_project_config(cwd)?
    };
    let workspaces = client.list_all_workspaces().await?;

    if let Some(prev_id) = previous.and_then(|cfg| cfg.workspace_id) {
        if let Some(ws) = workspaces.iter().find(|w| w.id.to_string() == prev_id) {
            return Ok(Some(WorkspaceInfo {
                id: ws.id.to_string(),
                name: ws.name.clone(),
            }));
        }
    }

    if !account_only {
        if let Some(sibling_ws_id) = sibling_checkout_workspace_id(cwd, &workspaces) {
            if let Some(ws) = workspaces.iter().find(|w| w.id == sibling_ws_id) {
                return Ok(Some(WorkspaceInfo {
                    id: ws.id.to_string(),
                    name: ws.name.clone(),
                }));
            }
        }
    }

    if let Some(id) = std::env::var(WORKSPACE_ID_ENV)
        .ok()
        .filter(|id| !id.trim().is_empty())
    {
        return resolve_requested_workspace(client, &id, WORKSPACE_ID_ENV)
            .await
            .map(Some);
    }

    if account_only {
        return Ok(match workspaces.as_slice() {
            [only] => Some(WorkspaceInfo {
                id: only.id.to_string(),
                name: only.name.clone(),
            }),
            _ => None,
        });
    }

    match workspaces.len() {
        0 => {
            if safe_edit::is_dry_run() {
                anyhow::bail!(
                    "Dry-run refused to create the missing server-side workspace. \
                     Create or select a workspace first, then re-run the preview."
                );
            }
            let workspace = client.create_workspace("My Workspace", None).await?;
            println!(
                "{} Created workspace {}",
                CHECK,
                style(&workspace.name).cyan()
            );
            Ok(Some(WorkspaceInfo {
                id: workspace.id.to_string(),
                name: workspace.name,
            }))
        }
        1 => Ok(Some(WorkspaceInfo {
            id: workspaces[0].id.to_string(),
            name: workspaces[0].name.clone(),
        })),
        _ => Err(anyhow::anyhow!(ambiguous_workspace_message(
            workspaces
                .iter()
                .map(|w| (w.id.to_string(), w.name.as_str()))
        ))),
    }
}

const WORKSPACE_ID_ENV: &str = "CONTEXTSTREAM_WORKSPACE_ID";

/// Validate a caller-named workspace against the account instead of trusting
/// it: a typo or a workspace the key cannot reach must fail before any editor
/// config embeds it.
async fn resolve_requested_workspace(
    client: &ContextStreamClient,
    id: &str,
    source: &str,
) -> Result<WorkspaceInfo> {
    let id = id.trim();
    let workspace_id = uuid::Uuid::parse_str(id)
        .map_err(|_| anyhow::anyhow!("{source} must be a workspace UUID, got {id:?}."))?;
    let workspace = client.get_workspace(workspace_id).await.map_err(|e| {
        anyhow::anyhow!(
            "Workspace {workspace_id} (from {source}) is not available to this account: {e}"
        )
    })?;
    println!(
        "{} Using workspace {} (from {})",
        CHECK,
        style(&workspace.name).cyan(),
        source
    );
    Ok(WorkspaceInfo {
        id: workspace.id.to_string(),
        name: workspace.name,
    })
}

fn ambiguous_workspace_message<'a>(
    workspaces: impl ExactSizeIterator<Item = (String, &'a str)>,
) -> String {
    let mut message = format!(
        "--yes needs an unambiguous workspace, but your account has {}:\n",
        workspaces.len()
    );
    for (id, name) in workspaces {
        message.push_str(&format!("  {id}  {name}\n"));
    }
    message.push_str(&format!(
        "Re-run with --workspace-id <UUID> (or set {WORKSPACE_ID_ENV}), or run \
         `contextstream-mcp setup` interactively once from this folder to link it; \
         later --yes runs will reuse that link."
    ));
    message
}

fn print_welcome_banner() {
    let ui = ui::ui();
    let title = ui.paint("CONTEXTSTREAM SETUP", Some(ui::Tok::AccentInk), true);
    let version = format!("v{}", mcp_types::config::VERSION);
    let inner = ui.card_width().saturating_sub(ui::GUTTER.len() + 6);
    let gap = inner
        .saturating_sub(console::measure_text_width(&title) + version.len())
        .max(2);
    let rows = vec![
        format!("{title}{}{}", " ".repeat(gap), ui.faint(&version)),
        String::new(),
        ui.strong("Give your agents memory of this project."),
        ui.muted("Sign in, confirm one review screen, and you're done."),
    ];
    println!();
    println!("{}", ui.card(&rows));
}

fn disclosure_env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "enabled" => Some(true),
            "0" | "false" | "no" | "off" | "disabled" => Some(false),
            _ => None,
        })
        .unwrap_or(default)
}

/// Tell a running sync bridge about the checkout setup just mapped. A bridge
/// started while the hooks were installed does not know the checkout yet and
/// would only find it on its next re-enumeration, two minutes later, so edits
/// made in the meantime went unsynced (#306). A no-op when no bridge is running.
pub(super) fn ask_sync_bridge_to_reload() {
    if safe_edit::is_dry_run() {
        return;
    }
    let _ = crate::watch::request_sync_bridge_reload();
}

fn data_collection_points(non_interactive: bool) -> [String; 8] {
    let transcripts = disclosure_env_bool("CONTEXTSTREAM_TRANSCRIPTS_ENABLED", true);
    let hook_transcripts = disclosure_env_bool("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED", true);
    let git_capture = crate::config::git_capture_default_enabled();
    let usage_metadata = mcp_client::activation::activation_enabled();
    let coordination_notices = crate::hook_handlers::mid_run_notices::mid_run_notices_enabled();
    let index_behavior = if non_interactive {
        "starts in the background after a validated project binding"
    } else {
        "starts only after you save the review screen"
    };

    [
        "Deep project learning is optional and starts off. Only you can consent in Account → Privacy. Plain setup --yes preserves your choice. Use --account-learning on to open consent, or configure --account-learning off to withdraw.".to_string(),
        format!("Transcript exchange saving default: {transcripts}. Change with `contextstream-mcp configure --transcripts on|off`."),
        format!("Hook transcript saving default: {hook_transcripts}. Change with `contextstream-mcp configure --hook-transcripts on|off`."),
        format!("Project indexing {index_behavior}; matched source files are sent to your ContextStream workspace, with the checkout's credential-free repository identity, branch, commit SHA and time, whether the tree is dirty, and a random machine ID (no hostname or local path). Exclude files with gitignore-style rules in `.contextstream/ignore` (patterns relative to the project root) or a `.contextignore`; a file you exclude after it was indexed is de-indexed on the next index, or de-index everything with `delete(action=\"project.purge\")`."),
        "Editor lifecycle hooks are installed for selected supported editors. Disable with `CONTEXTSTREAM_HOOK_ENABLED=false` or remove them with the setup/uninstall flow.".to_string(),
        format!("Local Git capture default: {git_capture}. Managed hooks send event type, commit SHA/time, branch/ref names, aggregate line/file counts, a 256-character redacted commit subject, an opaque checkout ID, and a credential-free canonical remote. Absolute paths, commit bodies, and author name/email are not sent. Disable with `CONTEXTSTREAM_GIT_CAPTURE=off` or `.contextstream/config.json` `git_capture.enabled=false`."),
        format!("Usage metadata default: {usage_metadata}. Requests to ContextStream carry a random installation ID (kept in `~/.contextstream/installation.json`), the client name and version, OS family and version, and CPU architecture; `init` adds the editors setup configured. Two small events add workspace, project and session IDs: a session's first successful tool call (tool name and category) and a connection failure (stage, error code, HTTP status). Where hooks are installed, they also report which ContextStream rule they applied to a tool call and whether it was kept, with the tool's name and, for ContextStream's own tools, the action called. This metadata carries no file contents, queries, other tool arguments or paths. Disable with `CONTEXTSTREAM_ACTIVATION_EVENTS=off`."),
        format!("Coordination notices default: {coordination_notices}. While a session makes tool calls, at most every 35 seconds a background request sends the session ID, workspace and project, the folder path, the agent name, and once a 500-character task summary, and picks up notices from other agents. Disable with `CONTEXTSTREAM_MID_RUN_NOTICES=0`."),
    ]
}

#[cfg(test)]
fn data_collection_disclosure(non_interactive: bool) -> String {
    let mut disclosure = "Data handling before setup changes anything:".to_string();
    for point in data_collection_points(non_interactive) {
        disclosure.push_str("\n  • ");
        disclosure.push_str(&point);
    }
    disclosure
}

/// The data-handling notice, shown before setup changes anything. The
/// facts are complete; they are set as muted fine print so they inform
/// without crowding the flow.
fn print_data_collection_disclosure(non_interactive: bool) {
    let ui = ui::ui();
    let width = ui.card_width().saturating_sub(ui::GUTTER.len() + 2);
    println!();
    println!("{}{}", ui::GUTTER, ui.kicker("Data and privacy"));
    for point in data_collection_points(non_interactive) {
        for (index, line) in ui::wrap(&point, width).into_iter().enumerate() {
            let bullet = if index == 0 {
                ui.faint("·")
            } else {
                " ".to_string()
            };
            println!("{}{bullet} {}", ui::GUTTER, ui.muted(&line));
        }
    }
}

fn setup_teaching_contracts(editors: &[editors::Editor]) -> Vec<HarnessTeachingContract> {
    editors
        .iter()
        .map(|editor| {
            build_harness_teaching(
                Some(editor.harness_id()),
                HarnessTeachingDelivery::HelpWorkflow,
            )
        })
        .collect()
}

fn editors_match_managed_selection(editors: &[editors::Editor]) -> bool {
    let Ok(selection) = mcp_client::activation::configured_client_selection() else {
        return false;
    };
    if !selection.recorded {
        return true;
    }
    let mut current: Vec<String> = editors
        .iter()
        .map(|editor| editor.id().to_string())
        .collect();
    current.sort();
    current.dedup();
    selection.clients == current
}

pub(super) fn format_setup_repair_command(
    editors: &[editors::Editor],
    binding_established: bool,
    project_path: Option<&Path>,
    managed_selection: bool,
) -> String {
    let mut cmd = String::from("contextstream-mcp doctor --repair");
    let unconfirmed_existing_project_config = !binding_established
        && project_path.is_some_and(|path| wizard_config::project_config_path(path).exists());
    if unconfirmed_existing_project_config {
        cmd.push_str(" --scope global");
    }
    if !managed_selection && !editors.is_empty() {
        let ids = editors
            .iter()
            .map(editors::Editor::id)
            .collect::<Vec<_>>()
            .join(",");
        cmd.push_str(&format!(" --editors {ids}"));
    }
    cmd
}

/// Fast bounded local scan of a linked project folder so `setup` prints tangible
/// repo proof (source file count + detected languages + MachineStream readiness)
/// before the developer even restarts their editor.
pub(crate) fn local_repo_snapshot(root: &Path) -> Option<String> {
    if !root.is_dir() {
        return None;
    }
    const MAX_ENTRIES: usize = 2000;
    const SKIP_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        "target-ws",
        "dist",
        "build",
        ".next",
        "vendor",
        "__pycache__",
        ".venv",
        "venv",
        ".cargo",
    ];
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    let mut source_files = 0usize;
    let mut truncated = false;
    let mut langs: Vec<&'static str> = Vec::new();
    let mut push_lang = |name: &'static str| {
        if !langs.contains(&name) {
            langs.push(name);
        }
    };

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                truncated = true;
                break;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !SKIP_DIRS.contains(&name.as_ref()) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if let Some(fname) = path.file_name().and_then(|s| s.to_str()) {
                match fname {
                    "Cargo.toml" => push_lang("Rust"),
                    "package.json" | "tsconfig.json" => push_lang("TypeScript/JS"),
                    "pyproject.toml" | "requirements.txt" => push_lang("Python"),
                    "go.mod" => push_lang("Go"),
                    "pom.xml" | "build.gradle" | "build.gradle.kts" => push_lang("Java/Kotlin"),
                    "Gemfile" => push_lang("Ruby"),
                    "composer.json" => push_lang("PHP"),
                    "CMakeLists.txt" => push_lang("C/C++"),
                    "mix.exs" => push_lang("Elixir"),
                    "pubspec.yaml" => push_lang("Dart"),
                    "Package.swift" => push_lang("Swift"),
                    "build.zig" => push_lang("Zig"),
                    _ => {}
                }
            }
            if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                match ext {
                    "rs" => {
                        source_files += 1;
                        push_lang("Rust");
                    }
                    "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
                        source_files += 1;
                        push_lang("TypeScript/JS");
                    }
                    "py" => {
                        source_files += 1;
                        push_lang("Python");
                    }
                    "go" => {
                        source_files += 1;
                        push_lang("Go");
                    }
                    "java" | "kt" => {
                        source_files += 1;
                        push_lang("Java/Kotlin");
                    }
                    "cs" | "fs" => {
                        source_files += 1;
                        push_lang(".NET");
                    }
                    "rb" => {
                        source_files += 1;
                        push_lang("Ruby");
                    }
                    "php" => {
                        source_files += 1;
                        push_lang("PHP");
                    }
                    "c" | "cc" | "cpp" | "h" | "hpp" => {
                        source_files += 1;
                        push_lang("C/C++");
                    }
                    "swift" => {
                        source_files += 1;
                        push_lang("Swift");
                    }
                    "ex" | "exs" => {
                        source_files += 1;
                        push_lang("Elixir");
                    }
                    "dart" => {
                        source_files += 1;
                        push_lang("Dart");
                    }
                    "zig" => {
                        source_files += 1;
                        push_lang("Zig");
                    }
                    _ => {}
                }
            }
        }
        if truncated {
            break;
        }
    }

    if source_files == 0 && langs.is_empty() {
        return None;
    }
    let count_label = if source_files == 0 {
        None
    } else if truncated {
        Some(format!("{source_files}+ source files"))
    } else if source_files == 1 {
        Some("1 source file".to_string())
    } else {
        Some(format!("{source_files} source files"))
    };
    let lang_label = if langs.is_empty() {
        None
    } else {
        let shown: Vec<&str> = langs.iter().take(4).copied().collect();
        Some(format!(
            "{} detected · MachineStream ready (83 free min/mo)",
            shown.join(", ")
        ))
    };
    match (count_label, lang_label) {
        (Some(c), Some(l)) => Some(format!("{c} · {l}")),
        (Some(c), None) => Some(c),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    }
}

/// Where ContextStream is on, in the closing summary: on in the folder
/// setup ran for or not, where else, and the command that turns it on in
/// another folder.
fn print_where_on_lines(project_path: Option<&Path>) {
    let Some(folder) = project_path
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    else {
        return;
    };
    let ui = ui::ui();
    let width = ui.card_width().saturating_sub(ui::GUTTER.len());
    let context = mcp_session::active::ActiveContext::from_process();
    for line in crate::active::setup_summary_lines(&context, &folder) {
        for row in ui::wrap(&line, width) {
            println!("{}{}", ui::GUTTER, row);
        }
    }
    println!();
}

fn print_setup_outcome(
    email: &str,
    team_capable: bool,
    editors: &[editors::Editor],
    workspace: Option<&WorkspaceInfo>,
    project_path: Option<&Path>,
    outcome: &SetupCompletionEvidence,
    learning_hint: account_learning::SummaryLearningHint,
) {
    let ui = ui::ui();
    let teaching_contracts = setup_teaching_contracts(editors);
    debug_assert!(teaching_contracts
        .iter()
        .all(|contract| contract.teaching_version == HARNESS_TEACHING_VERSION));
    let editor_ids = editors
        .iter()
        .map(editors::Editor::id)
        .collect::<Vec<_>>()
        .join(",");
    let resume_project = project_path
        .map(|path| format!("{path:?}"))
        .unwrap_or_else(|| "/path/to/project".to_string());

    let (badge, title) = match outcome.state {
        SetupCompletionState::RestartRequired => ("ready", "ContextStream is set up"),
        SetupCompletionState::DryRunPreview => {
            ("preview", "Preview finished · nothing was changed")
        }
        SetupCompletionState::NoClientConfigured => ("paused", "Choose an editor to finish setup"),
        SetupCompletionState::RulesOnlyReady => {
            ("rules", "Rules updated · these editors can't run MCP")
        }
        SetupCompletionState::RepairRequired => ("repair", "Some editor settings need a repair"),
        SetupCompletionState::AccountOnly => ("saved", "Account and editors are set up"),
        SetupCompletionState::ProjectRequired => {
            ("almost", "Editors are set up · link a project to finish")
        }
        SetupCompletionState::IndexRequired => {
            ("almost", "Project linked · indexing hasn't started")
        }
    };

    let mut account = email.to_string();
    if team_capable {
        account.push_str(&ui.faint(" · team"));
    }
    let mut rows = vec![
        format!("{}  {}", ui.badge(badge), ui.strong(title)),
        String::new(),
        ui.row("Account", &account),
    ];
    if !editors.is_empty() {
        rows.push(ui.row("Editors", &selected_editors_summary(editors)));
    }
    if let Some(workspace) = workspace {
        rows.push(ui.row("Workspace", &workspace.name));
    }
    if outcome.binding_established {
        let folder = project_path
            .map(wizard::display_path)
            .unwrap_or_else(|| "linked checkout".to_string());
        let status = if matches!(outcome.state, SetupCompletionState::DryRunPreview) {
            match (
                outcome.project_selected,
                outcome.index_started,
                outcome.awaiting_first_files,
            ) {
                (false, true, _) => "would create, link & index",
                (false, false, true) => "would create & link · empty for now",
                (false, false, false) => "would create & link",
                (true, true, _) => "would link & index",
                (true, false, true) => "would link · empty for now",
                (true, false, false) => "would link",
            }
        } else if outcome.index_started {
            "indexing"
        } else if outcome.awaiting_first_files {
            "empty · indexed as files appear"
        } else {
            "not indexed yet"
        };
        rows.push(ui.row(
            "Project",
            &format!("{} {}", ui.path(&folder), ui.faint(&format!("· {status}"))),
        ));
        if let Some(snapshot) = project_path.and_then(local_repo_snapshot) {
            rows.push(ui.row("Repo proof", &snapshot));
        }
    } else if !outcome.account_only_requested {
        rows.push(ui.row("Project", &ui.muted("Not linked")));
    }
    if !outcome.doctor_healthy {
        rows.push(ui.row("Checks", &ui.error("some checks failed · see below")));
    }
    println!();
    println!("{}", ui.card(&rows));
    println!();
    if !matches!(outcome.state, SetupCompletionState::DryRunPreview) {
        print_where_on_lines(project_path);
    }

    let step = |number: usize, text: &str| {
        println!(
            "{}{} {}",
            ui::GUTTER,
            ui.paint(&format!("{number:02}"), Some(ui::Tok::Accent), true),
            text
        );
    };
    let detail = |text: &str| println!("{}   {}", ui::GUTTER, text);
    // Long guidance wraps under its step instead of running off the card.
    let wrap_width = ui.card_width().saturating_sub(ui::GUTTER.len() + 3);
    let wrapped = |text: &str, style: &dyn Fn(&str) -> String| {
        for line in ui::wrap(text, wrap_width) {
            detail(&style(&line));
        }
    };
    let editor_detail = |editor: &editors::Editor| {
        let name = editor.display_name();
        let text = format!("{name} {}", editor.activation_reload_instruction());
        for (index, line) in ui::wrap(&text, wrap_width).into_iter().enumerate() {
            match line.strip_prefix(name).filter(|_| index == 0) {
                Some(rest) => detail(&format!("{}{}", ui.strong(name), ui.muted(rest))),
                None => detail(&ui.muted(&line)),
            }
        }
    };
    println!("{}{}", ui::GUTTER, ui.kicker("Next"));

    match outcome.state {
        SetupCompletionState::DryRunPreview => {
            step(
                1,
                &format!(
                    "Run the same command without {} to apply it.",
                    ui.path("--dry-run")
                ),
            );
        }
        SetupCompletionState::NoClientConfigured => {
            step(1, "Pick an editor and the project folder to connect:");
            detail(&ui.path(
                "contextstream-mcp setup --editors <editor-id> --project-path /path/to/project",
            ));
        }
        SetupCompletionState::RulesOnlyReady => {
            for editor in editors {
                editor_detail(editor);
            }
            step(
                1,
                "Add an editor that supports MCP to use ContextStream tools:",
            );
            detail(&ui.path(
                "contextstream-mcp setup --editors <editor-id> --project-path /path/to/project",
            ));
        }
        SetupCompletionState::RepairRequired => {
            let repair_cmd = format_setup_repair_command(
                editors,
                outcome.binding_established,
                project_path,
                editors_match_managed_selection(editors),
            );
            step(1, "Repair the editor settings setup manages:");
            detail(&ui.path(&repair_cmd));
        }
        SetupCompletionState::AccountOnly => {
            step(1, "When you're ready, link a project:");
            detail(&ui.path(&format!(
                "contextstream-mcp setup --project-path /path/to/project --editors {editor_ids}"
            )));
        }
        SetupCompletionState::ProjectRequired => {
            step(1, "Link the checkout ContextStream should learn:");
            detail(&ui.path(&format!(
                "contextstream-mcp setup --project-path {resume_project} --editors {editor_ids}"
            )));
            detail(&ui.faint("Nothing outside that folder is indexed."));
        }
        SetupCompletionState::IndexRequired => {
            step(
                1,
                &format!(
                    "Restart your editor, then ask it to run {}.",
                    ui.path("project(action=\"index\")")
                ),
            );
            detail(&ui.faint(&format!(
                "Or re-run setup --project-path {resume_project} and choose when to index."
            )));
        }
        SetupCompletionState::RestartRequired => {
            let mcp_editors: Vec<_> = editors
                .iter()
                .filter(|editor| editor.has_mcp_transport())
                .collect();
            if let [editor] = mcp_editors.as_slice() {
                step(
                    1,
                    &format!("Restart {} so it connects.", editor.display_name()),
                );
                wrapped(editor.activation_reload_instruction(), &|line| {
                    ui.muted(line)
                });
            } else {
                step(1, "Restart your editors so they connect:");
                for editor in &mcp_editors {
                    editor_detail(editor);
                }
            }
            let mut next = 2;
            if outcome.awaiting_first_files {
                if crate::watch::watch_enabled() {
                    step(next, "Add your first file · it's indexed automatically.");
                } else {
                    step(
                        next,
                        &format!(
                            "Add your first file, then ask your agent to run {}.",
                            ui.path("project(action=\"index\")")
                        ),
                    );
                }
                next += 1;
            }
            step(next, "Then ask your agent:");
            wrapped(&format!("\"{}\"", first_value_prompt()), &|line| {
                ui.accent(line)
            });
            let doctor_cmd = if editors_match_managed_selection(editors) {
                "contextstream-mcp doctor".to_string()
            } else {
                format!("contextstream-mcp doctor --scope all --editors {editor_ids}")
            };
            println!();
            println!(
                "{}{}",
                ui::GUTTER,
                ui.faint(&format!("Check the connection anytime · {doctor_cmd}"))
            );
            if team_capable {
                println!();
                team_guidance::print_team_success_next_steps();
            }
        }
    }
    match learning_hint {
        account_learning::SummaryLearningHint::On => {
            println!("{}{}", ui::GUTTER, ui.faint("Deep project learning: on"));
        }
        account_learning::SummaryLearningHint::Available => {
            println!(
                "{}{}",
                ui::GUTTER,
                ui.faint(&format!(
                    "Deep project learning is optional · turn on anytime: {}",
                    account_learning::ENABLE_COMMAND
                ))
            );
        }
        account_learning::SummaryLearningHint::None => {}
    }
    println!();
}

/// Authenticate via browser login, API key paste, or inline signup, offering
/// to keep working saved credentials first (used by `configure`).
pub async fn authenticate() -> Result<(String, String)> {
    if let Ok(creds) = read_saved_credentials() {
        if let Some(api_key) = creds.api_key {
            ui::say(
                ui::Mark::Info,
                "Saved sign-in found",
                Some(&mask_api_key(&api_key)),
            );
            if prompts::confirm("Keep using it?", true)? {
                let client = ContextStreamClient::new(setup_client_config(&api_key));
                let check = ui::spin(
                    "Checking your saved sign-in",
                    tokio::time::timeout(std::time::Duration::from_secs(10), client.me()),
                )
                .await;
                match check {
                    Ok(Ok(user)) => {
                        ui::say(ui::Mark::Ok, "Signed in", Some(&user.email));
                        return Ok((api_key, user.email));
                    }
                    Ok(Err(e)) => ui::say(
                        ui::Mark::Warn,
                        "Your saved sign-in no longer works",
                        Some(&e.to_string()),
                    ),
                    Err(_) => ui::say(
                        ui::Mark::Warn,
                        "Couldn't check your saved sign-in",
                        Some("continuing with a new sign-in"),
                    ),
                }
            }
        }
    }

    authenticate_fresh(inline_signup_available().await).await
}

/// Whether the server offers inline email + SMS signup (bounded wait).
async fn inline_signup_available() -> bool {
    tokio::time::timeout(
        std::time::Duration::from_secs(6),
        mcp_client::auth::fetch_signup_config(),
    )
    .await
    .ok()
    .and_then(|result| result.ok())
    .map(|config| config.inline_signup_available)
    .unwrap_or(false)
}

/// What setup shows instead of a guest's internal address.
pub const GUEST_TRIAL_DISPLAY: &str = "Guest trial";

static GUEST_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `setup --guest`: start a guest trial when no sign-in is saved yet.
pub fn set_guest_requested(requested: bool) {
    GUEST_REQUESTED.store(requested, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn guest_requested() -> bool {
    GUEST_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// The account to show for `email`: a guest trial is shown as such, never by
/// its internal address.
pub(crate) fn account_display(email: &str) -> String {
    if crate::guest_trial::read_guest().is_some() || email.ends_with("@contextstream.local") {
        GUEST_TRIAL_DISPLAY.to_string()
    } else {
        email.to_string()
    }
}

/// Start a guest trial from setup: about a second, no browser. Saves the
/// trial's key and session itself and returns `(api_key, "Guest trial")`.
/// On failure the error says why in plain words.
pub(crate) async fn authenticate_guest() -> Result<(String, String)> {
    use crate::guest_trial::{format_credits, GuestSource};
    let api = configured_api_url();
    let started = ui::spin(
        "Starting your guest trial",
        crate::guest_trial::start(&api, GuestSource::Installer),
    )
    .await;
    let guest = started.map_err(|failure| anyhow::anyhow!(failure.message))?;
    let api_key = read_saved_credentials()?
        .api_key
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("The guest trial started, but its sign-in was not saved.")
        })?;
    let credits = guest
        .allowance
        .map(|a| format!("{} free credits", format_credits(a)))
        .unwrap_or_else(|| "free trial credits".to_string());
    ui::say(
        ui::Mark::Ok,
        "Guest trial ready",
        Some(&format!("{credits} · full tool set · no sign-up")),
    );
    let free = guest
        .free_monthly_credits
        .map(|c| format!(" with {} credits a month", format_credits(c)))
        .unwrap_or_default();
    println!(
        "{}{}",
        ui::GUTTER,
        ui::ui().faint(&format!(
            "Your work is kept when you create a free account{free}. Run `contextstream-mcp upgrade` anytime."
        ))
    );
    Ok((api_key, GUEST_TRIAL_DISPLAY.to_string()))
}

/// Sign in without reusing saved credentials. A guest trial is offered first;
/// if it cannot start, the reason is shown and the other routes remain.
async fn authenticate_fresh(inline_signup_available: bool) -> Result<(String, String)> {
    require_terminal_to_sign_in()?;
    const GUEST: &str = "Try it now as a guest (no sign-up)";
    const BROWSER: &str = "Continue in your browser";
    const API_KEY: &str = "Paste an API key";
    const EMAIL: &str = "Create an account with email and phone";
    let mut offer_guest = true;
    loop {
        let mut choices = Vec::new();
        if offer_guest {
            choices.push(GUEST);
        }
        choices.extend([BROWSER, API_KEY]);
        if inline_signup_available {
            choices.push(EMAIL);
        }
        let picked = choices[prompts::select("How do you want to sign in?", &choices)?];
        match picked {
            GUEST => match authenticate_guest().await {
                Ok(signed_in) => return Ok(signed_in),
                Err(error) => {
                    ui::say(
                        ui::Mark::Warn,
                        "The guest trial didn't start",
                        Some(&error.to_string()),
                    );
                    offer_guest = false;
                }
            },
            BROWSER => return authenticate_browser().await,
            API_KEY => return authenticate_api_key().await,
            _ => return authenticate_email_signup().await,
        }
    }
}

/// `contextstream-mcp upgrade [--pro]`: print (and open) the one-click link
/// that turns this computer's guest trial into an account, keeping everything.
pub async fn run_upgrade(pro: bool) -> Result<()> {
    use crate::guest_trial::{create_upgrade_link, Intent, UpgradeOutcome};
    let intent = if pro { Intent::Pro } else { Intent::Free };
    let api = configured_api_url();
    let outcome = ui::spin(
        "Making your upgrade link",
        create_upgrade_link(&api, intent),
    )
    .await;
    match outcome {
        UpgradeOutcome::Link(link) => {
            let ui = ui::ui();
            let opened = std::env::var_os("CONTEXTSTREAM_NO_BROWSER").is_none_or(|v| v.is_empty())
                && std::env::var_os("CI").is_none()
                && open::that(&link.url).is_ok();
            let plan = if pro { "Pro" } else { "a free account" };
            let rows = vec![
                ui.kicker(&format!("Keep your trial work as {plan}")),
                String::new(),
                ui.row("Link", &ui.path(&link.url)),
                String::new(),
                ui.muted(&format!(
                    "{}It works once and expires in {} minutes. Your workspace, project, memory and \
                     decisions stay as they are, and your editor keeps working with nothing to \
                     reinstall or reconnect.",
                    if opened { "Your browser opened this page. " } else { "Open the link to continue. " },
                    (link.expires_in / 60).max(1)
                )),
            ];
            println!();
            println!("{}", ui.card(&rows));
            Ok(())
        }
        UpgradeOutcome::AlreadyAccount => {
            ui::say(
                ui::Mark::Ok,
                "This trial is already an account",
                Some("everything was kept; nothing to reconnect"),
            );
            Ok(())
        }
        UpgradeOutcome::NoGuest => {
            ui::say(
                ui::Mark::Info,
                "No guest trial on this computer",
                Some("plans and billing: https://contextstream.io/pricing"),
            );
            Ok(())
        }
        UpgradeOutcome::SessionExpired => anyhow::bail!(
            "The trial's sign-in session has expired, so an upgrade link can't be made right now. \
             The trial keeps working and nothing was lost."
        ),
        UpgradeOutcome::Failed => anyhow::bail!(
            "The upgrade link couldn't be made right now (ContextStream didn't answer). Nothing was \
             lost; try `contextstream-mcp upgrade` again in a moment."
        ),
    }
}

fn signup_error_parts(error: &anyhow::Error) -> (String, String) {
    match error.downcast_ref::<mcp_client::auth::SignupApiError>() {
        Some(api) => (api.code.clone(), api.message.clone()),
        None => ("error".to_string(), error.to_string()),
    }
}

fn signup_error_is_fatal(code: &str) -> bool {
    matches!(
        code,
        "verification_locked"
            | "signup_attempt_expired"
            | "account_exists"
            | "account_exists_unverified"
            | "NOT_CONFIGURED"
    )
}

/// Create a new account inline: email code, then the phone with the SMS
/// consent notice and an explicit yes, then the SMS code. The server mints
/// the API key; the wizard's caller saves it like any other credential.
async fn authenticate_email_signup() -> Result<(String, String)> {
    use mcp_client::auth as signup;

    println!();
    println!(
        "{}{}",
        ui::GUTTER,
        ui::ui().heading("Create your ContextStream account")
    );
    let email = loop {
        let entered = prompts::input("Email address:", None)?;
        let trimmed = entered.trim().to_lowercase();
        if trimmed.contains('@') && trimmed.len() >= 5 {
            break trimmed;
        }
        println!("{} Enter a valid email address", CROSS);
    };
    let full_name = prompts::input("Your name (optional):", Some(""))?;
    let full_name = {
        let trimmed = full_name.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };

    let started = signup::start_email_signup(
        &email,
        full_name.as_deref(),
        crate::account_tool::client_metadata(),
    )
    .await
    .map_err(|error| {
        let (code, message) = signup_error_parts(&error);
        if code == "account_exists" || code == "account_exists_unverified" {
            anyhow::anyhow!("{message} Choose \"Continue in your browser\" instead.")
        } else {
            anyhow::anyhow!("Could not start the signup: {message}")
        }
    })?;
    let mut pending = PendingConnection::new(
        started.attempt_id.clone(),
        started.client_secret.clone(),
        started.email.clone(),
    );
    write_pending_connection(&pending)?;
    println!(
        "{} We emailed a 6-digit code to {}.",
        CHECK,
        style(&started.email).cyan()
    );

    loop {
        let entered = prompts::input("Email code (or 'r' to resend):", None)?;
        let entered = entered.trim().to_string();
        if entered.eq_ignore_ascii_case("r") {
            match signup::resend_signup_email(&pending.attempt_id, &pending.client_secret).await {
                Ok(_) => println!("{} A new code was sent.", CHECK),
                Err(error) => println!("{} {}", CROSS, signup_error_parts(&error).1),
            }
            continue;
        }
        match signup::verify_signup_email(&pending.attempt_id, &pending.client_secret, &entered)
            .await
        {
            Ok(_) => break,
            Err(error) => {
                let (code, message) = signup_error_parts(&error);
                println!("{} {}", CROSS, message);
                if signup_error_is_fatal(&code) {
                    let _ = clear_pending_connection();
                    anyhow::bail!(
                        "Signup cancelled. Re-run `contextstream-mcp setup` to try again."
                    );
                }
            }
        }
    }
    pending.stage = PendingStage::EmailVerified;
    write_pending_connection(&pending)?;
    println!("{} Email verified.", CHECK);

    let consent = loop {
        let phone = prompts::input(
            "Mobile number (international format, e.g. +1 555 123 4567):",
            None,
        )?;
        match signup::request_sms_consent(&pending.attempt_id, &pending.client_secret, phone.trim())
            .await
        {
            Ok(consent) => break consent,
            Err(error) => {
                let (code, message) = signup_error_parts(&error);
                println!("{} {}", CROSS, message);
                if signup_error_is_fatal(&code) {
                    let _ = clear_pending_connection();
                    anyhow::bail!(
                        "Signup cancelled. Re-run `contextstream-mcp setup` to try again."
                    );
                }
            }
        }
    };
    pending.stage = PendingStage::ConsentPending;
    pending.phone_last4 = Some(consent.phone_last4.clone());
    pending.consent_token = Some(consent.consent_token.clone());
    write_pending_connection(&pending)?;

    println!();
    println!("{}", consent.consent_text);
    println!();
    if !prompts::confirm(
        &format!(
            "Do you agree to receive a one-time verification text at the number ending in {}?",
            consent.phone_last4
        ),
        false,
    )? {
        let _ = signup::cancel_signup(&pending.attempt_id, &pending.client_secret).await;
        let _ = clear_pending_connection();
        anyhow::bail!("No text was sent. You can choose \"Continue in your browser\" instead.");
    }
    let sent = signup::add_signup_phone(
        &pending.attempt_id,
        &pending.client_secret,
        &consent.consent_token,
        "wizard",
        Some("yes"),
    )
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "Could not send the verification text: {}",
            signup_error_parts(&error).1
        )
    })?;
    pending.stage = PendingStage::SmsSent;
    write_pending_connection(&pending)?;
    println!(
        "{} Code texted to the number ending in {}.",
        CHECK, sent.phone_last4
    );

    let complete = loop {
        let entered = prompts::input("SMS code (or 'r' to resend):", None)?;
        let entered = entered.trim().to_string();
        if entered.eq_ignore_ascii_case("r") {
            match signup::resend_signup_sms(&pending.attempt_id, &pending.client_secret).await {
                Ok(_) => println!("{} A new code was sent.", CHECK),
                Err(error) => println!("{} {}", CROSS, signup_error_parts(&error).1),
            }
            continue;
        }
        match signup::verify_signup_phone(&pending.attempt_id, &pending.client_secret, &entered)
            .await
        {
            Ok(complete) => break complete,
            Err(error) => {
                let (code, message) = signup_error_parts(&error);
                println!("{} {}", CROSS, message);
                if signup_error_is_fatal(&code) {
                    let _ = clear_pending_connection();
                    anyhow::bail!(
                        "Signup cancelled. Re-run `contextstream-mcp setup` to try again."
                    );
                }
            }
        }
    };
    pending.mark_finalized();
    write_pending_connection(&pending)?;

    // Persist before acknowledging: a crash or failed write must leave redelivery available.
    save_and_ack_signup(&pending, &complete).await?;
    let _ = clear_pending_connection();
    println!(
        "{} Account created for {}. We emailed you a link to set a password for the web dashboard.",
        CHECK,
        style(&complete.email).cyan()
    );
    Ok((complete.api_key.secret, complete.email))
}

/// Authenticate via browser (device flow).
async fn authenticate_browser() -> Result<(String, String)> {
    use mcp_client::auth::{poll_device_login, start_device_login};

    let ui = ui::ui();
    let device_response = ui::spin("Starting browser sign-in", start_device_login()).await?;
    let opened = open::that(&device_response.verification_uri).is_ok();
    let rows = vec![
        ui.kicker("Confirm in your browser"),
        String::new(),
        ui.row(
            "Code",
            &ui.paint(&device_response.user_code, Some(ui::Tok::Accent), true),
        ),
        ui.row("Link", &ui.path(&device_response.verification_uri)),
        String::new(),
        ui.muted(if opened {
            "Your browser opened this page. Check that the code matches, then approve."
        } else {
            "Open the link, check that the code matches, then approve."
        }),
    ];
    println!();
    println!("{}", ui.card(&rows));

    // Poll for completion, but never hang setup forever on an abandoned
    // browser tab — bail with guidance after 5 minutes.
    const DEVICE_LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
    let token = match ui::spin(
        "Waiting for you to approve",
        tokio::time::timeout(
            DEVICE_LOGIN_TIMEOUT,
            poll_device_login(&device_response.device_code, device_response.interval),
        ),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            return Err(anyhow::anyhow!(
                "Browser sign-in timed out after 5 minutes. Re-run `contextstream-mcp setup` \
                 and approve in the browser, or choose \"Paste an API key\" instead."
            ));
        }
    };

    // Exchange the browser session for a persistent API key.
    let client = ContextStreamClient::new(Config {
        api_url: setup_client_config("").api_url,
        jwt: Some(token.access_token.clone()),
        ..Default::default()
    });
    ui::spin("Finishing sign-in", async {
        let user = client.me().await?;
        let api_key = client.create_api_key("ContextStream CLI").await?;
        Ok::<_, anyhow::Error>((api_key, user.email))
    })
    .await
}

/// Authenticate via pasted API key.
async fn authenticate_api_key() -> Result<(String, String)> {
    ui::say(
        ui::Mark::Info,
        "Create or copy a key",
        Some("https://contextstream.io/settings/api-keys"),
    );

    loop {
        let api_key = prompts::password("Paste your API key")?;
        let api_key = api_key.trim().to_string();

        if api_key.is_empty() {
            ui::say(ui::Mark::Fail, "The key can't be empty", None);
            continue;
        }

        let client = ContextStreamClient::new(setup_client_config(&api_key));

        match ui::spin("Checking the key", client.me()).await {
            Ok(user) => {
                return Ok((api_key, user.email));
            }
            Err(e) => {
                ui::say(ui::Mark::Fail, "That key didn't work", Some(&e.to_string()));
                if !prompts::confirm("Try again?", true)? {
                    return Err(anyhow::anyhow!("Authentication cancelled"));
                }
            }
        }
    }
}

/// Configure a single editor with workspace information.
#[allow(clippy::too_many_arguments)]
/// Say which project files setup kept out of Git and which are safe to
/// commit, once every editor is configured.
pub fn print_project_git_summary(project_path: Option<&Path>, editors: &[editors::Editor]) {
    project_git::print_project_git_summary(project_path, editors);
}

/// Keep the workspace a global ContextStream entry was written with where
/// what reads no editor config finds it (`contextstream-mcp on`, the hooks):
/// `~/.contextstream/installation.json`. An entry written without one keeps
/// the workspace it had, and so does the saved one.
fn save_machine_workspace(workspace_id: Option<&str>) {
    let Some(id) = workspace_id.and_then(|id| uuid::Uuid::parse_str(id.trim()).ok()) else {
        return;
    };
    if let Err(error) = mcp_client::activation::set_machine_workspace(id) {
        warn!("Could not save this machine's workspace in installation.json: {error}");
    }
}

pub async fn configure_editor_with_workspace(
    client: &ContextStreamClient,
    editor: &editors::Editor,
    api_key: &str,
    workspace: Option<&WorkspaceInfo>,
    project_id: Option<&str>,
    project_path: Option<&Path>,
    transport_preference: SetupTransportPreference,
    preauth_remote_configs: bool,
) -> Result<()> {
    configure_editor_with_workspace_and_project_name(
        client,
        editor,
        api_key,
        workspace,
        project_id,
        None,
        project_path,
        transport_preference,
        preauth_remote_configs,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn configure_editor_with_workspace_and_project_name(
    client: &ContextStreamClient,
    editor: &editors::Editor,
    api_key: &str,
    workspace: Option<&WorkspaceInfo>,
    project_id: Option<&str>,
    planned_project_name: Option<&str>,
    project_path: Option<&Path>,
    transport_preference: SetupTransportPreference,
    preauth_remote_configs: bool,
) -> Result<()> {
    let mut mcp_targets = Vec::new();
    let mut rules_targets = Vec::new();
    let mut saved_items = Vec::new();
    let mut issues = Vec::new();

    if project_path.is_none() && project_id.is_some() {
        anyhow::bail!(
            "Internal setup scope mismatch: a project id was supplied while project writes were disabled"
        );
    }
    let folder_project_name = project_path
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    let selected_project = match project_id.filter(|_| project_path.is_some()) {
        Some(raw_id) => {
            let id = uuid::Uuid::parse_str(raw_id)
                .map_err(|_| anyhow::anyhow!("Invalid selected project ID: {}", raw_id))?;
            Some(client.get_project_fresh(id).await?)
        }
        None => None,
    };
    if let (Some(ws), Some(project)) = (workspace, selected_project.as_ref()) {
        let workspace_id = uuid::Uuid::parse_str(&ws.id)
            .map_err(|_| anyhow::anyhow!("Invalid selected workspace ID: {}", ws.id))?;
        require_project_workspace_ownership(client, project.id, project.workspace_id, workspace_id)
            .await?;
    }

    // Local MCP configs depend on this executable, so a failed copy is a
    // precondition failure and must precede every config write. Hosted configs
    // remain useful without hooks; in that case continue the independent
    // writes, skip hook mutation, and return a precise partial-failure error.
    let helper_ready = if editor_needs_managed_helper(editor) {
        match hooks::ensure_managed_binary_installed_quiet() {
            Ok(_) => true,
            Err(e) if matches!(transport_preference, SetupTransportPreference::LocalBinary) => {
                return Err(e).with_context(|| {
                    format!(
                        "Could not install the managed helper before configuring {}; no editor configs were changed",
                        editor.display_name()
                    )
                });
            }
            Err(e) => {
                warn!(
                    "Could not install the managed sync helper before configuring {}: {}",
                    editor.display_name(),
                    e
                );
                issues.push(format!("hosted sync helper: {}", e));
                false
            }
        }
    } else {
        true
    };

    let project_name = selected_project
        .as_ref()
        .map(|project| project.name.as_str())
        .or_else(|| {
            planned_project_name
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(folder_project_name);

    let workspace_id = workspace.map(|w| w.id.as_str());
    let workspace_name = workspace.map(|w| w.name.as_str());
    let remote_auth_api_key =
        matches!(transport_preference, SetupTransportPreference::HostedRemote)
            .then_some(api_key)
            .filter(|_| preauth_remote_configs);

    // Generate global MCP config only for integrations that actually expose
    // MCP. Rules-only integrations must not install a helper, register a
    // bridge, or claim that an MCP config was written.
    if editor.has_mcp_transport() {
        let global_config_result = match transport_preference {
            SetupTransportPreference::HostedRemote => {
                mcp_config::write_mcp_config_force_remote_with_auth(
                    editor,
                    api_key,
                    workspace_id,
                    None,
                    None,
                    None,
                    remote_auth_api_key,
                )
            }
            SetupTransportPreference::LocalBinary => mcp_config::write_mcp_config_force_local(
                editor,
                api_key,
                workspace_id,
                None,
                None,
                None,
            ),
        };

        match global_config_result {
            Ok(()) => {
                mcp_targets.push("global");
                save_machine_workspace(workspace_id);
                if let Some(line) = mcp_config::relay::take_new_session_line() {
                    note!("{} {line}", info_label());
                }
            }
            Err(e) => {
                issues.push(format!("MCP global config: {}", e));
            }
        }
    }

    // Project trust is project-scoped even though Codex stores it in the
    // global TOML file.
    if let Some(project_path) = project_path.filter(|_| matches!(editor, editors::Editor::Codex)) {
        if let Err(e) = mcp_config::ensure_codex_project_trust(project_path) {
            warn!("Could not add project trust for Codex: {}", e);
            issues.push(format!("Codex project trust: {}", e));
        }
    }

    // Generate project-level MCP config (if supported by this editor)
    let mut wrote_project_mcp = false;
    if let Some(project_path) = project_path.filter(|_| editor.supports_project_mcp_config()) {
        let project_config_result = match transport_preference {
            SetupTransportPreference::HostedRemote => {
                mcp_config::write_project_mcp_config_force_remote_with_auth(
                    editor,
                    project_path,
                    api_key,
                    workspace_id,
                    project_id,
                    None,
                    None,
                    remote_auth_api_key,
                )
            }
            SetupTransportPreference::LocalBinary => {
                mcp_config::write_project_mcp_config_force_local(
                    editor,
                    project_path,
                    api_key,
                    workspace_id,
                    project_id,
                    None,
                    None,
                )
            }
        };

        match project_config_result {
            Ok(false) => {}
            Ok(true) => {
                mcp_targets.push("project");
                wrote_project_mcp = true;
                if let Ok(Some(ignored_entry)) = mcp_config::protect_non_git_secret_project_config(
                    editor,
                    project_path,
                    matches!(transport_preference, SetupTransportPreference::LocalBinary),
                    api_key,
                    remote_auth_api_key,
                ) {
                    if !safe_edit::is_dry_run() {
                        eprintln!(
                            "    {} Non-git folder: added {} to .gitignore so a future `git init` will not stage your API key",
                            style("⚠").yellow(),
                            ignored_entry
                        );
                    }
                }
            }
            Err(e) => {
                warn!(
                    "Could not write project MCP config for {}: {}",
                    editor.display_name(),
                    e
                );
                issues.push(format!("MCP project config: {}", e));
            }
        }
    }
    if matches!(editor, editors::Editor::Copilot) && wrote_project_mcp {
        saved_items.push("Copilot bridge");
    }

    // Generate AI rules (global), where this machine keeps them.
    let mut rules_notes = Vec::new();
    if rules::global_rules_held_back(editor) {
        // The setting `projects`: this editor's rules live in the rules file
        // of each project that is on, written below for this one.
        if let Err(e) = rules::hold_back_global_rules(editor) {
            warn!(
                "Could not remove global rules for {}: {}",
                editor.display_name(),
                e
            );
            issues.push(format!("global rules: {}", e));
        }
        if editor.rules_path(None).is_some() {
            rules_notes.push(rules::global_rules_held_back_line(editor));
        }
    } else if let Some(kept) = rules::global_rules_left_without_block(editor) {
        rules_notes.push(rules::global_rules_kept_line(editor, &kept));
    } else {
        match rules::write_editor_rules(editor) {
            Ok(()) => {
                rules_targets.push("global");
            }
            Err(e) => {
                // Some editors like Cursor don't have global rules path
                if e.to_string().contains("Could not determine rules path") {
                    // Skip silently - this is expected for some editors
                } else {
                    warn!(
                        "Could not write global rules for {}: {}",
                        editor.display_name(),
                        e
                    );
                    issues.push(format!("global rules: {}", e));
                }
            }
        }
    }

    // Generate project-level rules only after the caller authorized cwd as a
    // project. Global setup must not create AGENTS.md/CLAUDE.md in HOME.
    // Clients without project rules (Claude Desktop) are skipped.
    if let Some(project_path) = project_path.filter(|path| editor.rules_path(Some(path)).is_some())
    {
        // After the global rules: a project file names only the project when
        // every editor reading it loads the whole block from its global file.
        let (form, reason) =
            rules::project_rules_decision_after(editor, rules_targets.contains(&"global"));
        let retired = rules::retired_project_rules_files(editor, project_path);
        match rules::write_project_rules_as(
            editor,
            project_path,
            workspace_id,
            workspace_name,
            Some(project_name),
            form,
        ) {
            Ok(()) => {
                rules_targets.push("project");
                rules_notes.extend(reason.describe(editor, form));
                rules_notes.extend(rules::retired_project_rules_line(
                    editor,
                    project_path,
                    &retired,
                ));
            }
            Err(e) => {
                warn!(
                    "Could not write project rules for {}: {}",
                    editor.display_name(),
                    e
                );
                issues.push(format!("project rules: {}", e));
            }
        }
    }

    // Write workspace config (.contextstream/config.json)
    if let Some(project_path) = project_path {
        if let Some(ws) = workspace {
            match mcp_config::write_workspace_config(
                project_path,
                &ws.id,
                &ws.name,
                Some(project_name),
                project_id,
            ) {
                Ok(()) => {
                    saved_items.push("workspace link");
                }
                Err(e) => {
                    warn!("Could not write workspace config: {}", e);
                    issues.push(format!("workspace link: {}", e));
                }
            }
        }
    }

    // Install hooks only after the executable they reference is known-good.
    if editor.installs_hooks() && helper_ready {
        match hooks::install_hooks_with_note(editor, Some(api_key)) {
            Ok(note) => {
                saved_items.push("hooks");
                if let Some(guidance) = note {
                    rules_notes.push(guidance);
                }
            }
            Err(e) => {
                warn!(
                    "Could not install hooks for {}: {}",
                    editor.display_name(),
                    e
                );
                issues.push(format!("hooks: {}", e));
            }
        }
    }

    // The editor remains connected to hosted MCP. This local process is only
    // the managed sync bridge that gives the hosted service fresh checkout
    // bytes across hookless harnesses, restarts, machines, and worktrees.
    if matches!(transport_preference, SetupTransportPreference::HostedRemote)
        && editor.has_mcp_transport()
        && helper_ready
        && crate::watch::watch_enabled()
    {
        match register_managed_sync_bridge() {
            Ok(_) => {
                if !safe_edit::is_dry_run() {
                    crate::watch::spawn_watch_helper();
                }
                saved_items.push("hosted sync bridge");
            }
            Err(error) => {
                warn!(
                    "Could not register the managed hosted sync bridge for {}: {}",
                    editor.display_name(),
                    error
                );
                issues.push(format!("hosted sync bridge: {error}"));
            }
        }
    }

    let had_issues = !issues.is_empty();
    let mut parts = Vec::new();
    if !mcp_targets.is_empty() {
        parts.push(format!("MCP {}", mcp_targets.join(" + ")));
    }
    if !rules_targets.is_empty() {
        parts.push(format!("rules {}", rules_targets.join(" + ")));
    }
    parts.extend(saved_items.iter().map(|item| match *item {
        "hosted sync bridge" => "sync".to_string(),
        other => other.to_string(),
    }));
    let summary = parts.join(" · ");
    if issues.is_empty() {
        ui::say(ui::Mark::Ok, editor.display_name(), Some(&summary));
    } else {
        let ui = ui::ui();
        ui::say(
            ui::Mark::Warn,
            editor.display_name(),
            Some(&format!(
                "{} problem{}",
                issues.len(),
                if issues.len() == 1 { "" } else { "s" }
            )),
        );
        if !summary.is_empty() {
            println!(
                "{}    {}",
                ui::GUTTER,
                ui.faint(&format!("saved: {summary}"))
            );
        }
        for issue in &issues {
            println!("{}    {} {}", ui::GUTTER, ui.mark(ui::Mark::Fail), issue);
        }
    }
    for note in &rules_notes {
        println!("{}    {}", ui::GUTTER, ui::ui().faint(note));
    }

    if had_issues && !safe_edit::is_dry_run() {
        client.spawn_activation_failure(
            workspace_id.and_then(|value| uuid::Uuid::parse_str(value).ok()),
            project_id.and_then(|value| uuid::Uuid::parse_str(value).ok()),
            None,
            "config_write",
            &mcp_types::Error::Config("editor configuration was incomplete".to_string()),
        );
    }

    if had_issues {
        anyhow::bail!(
            "{} could not be configured completely; the detailed failures are listed above",
            editor.display_name()
        );
    }

    Ok(())
}

/// Set up workspace.
pub async fn setup_workspace(client: &ContextStreamClient) -> Result<Option<WorkspaceInfo>> {
    let cwd = std::env::current_dir().ok();
    setup_workspace_for_path(client, cwd.as_deref()).await
}

async fn setup_workspace_for_path(
    client: &ContextStreamClient,
    project_path: Option<&Path>,
) -> Result<Option<WorkspaceInfo>> {
    // Check if we have a previously configured workspace from a local config
    // (handles the case where setup is re-run from the same or nearby directory).
    let previous_config = project_path.and_then(|path| read_project_config(path).ok().flatten());

    // List existing workspaces
    let workspaces = client.list_all_workspaces().await?;

    if workspaces.is_empty() {
        // No workspaces - create one
        if prompts::confirm("No workspaces found. Create one?", true)? {
            if safe_edit::is_dry_run() {
                anyhow::bail!(
                    "Dry-run refused to create a server-side workspace. \
                     Create it first, then re-run the preview."
                );
            }
            let name = prompts::input("Workspace name:", Some("My Workspace"))?;
            let description = prompts::optional_input("Description (optional):")?;

            let workspace = client
                .create_workspace(&name, description.as_deref())
                .await?;

            return Ok(Some(WorkspaceInfo {
                id: workspace.id.to_string(),
                name: workspace.name,
            }));
        }
    } else {
        // If there's a previous config, try to auto-detect the workspace
        let previous_ws_idx = previous_config.as_ref().and_then(|cfg| {
            cfg.workspace_id
                .as_ref()
                .and_then(|ws_id| workspaces.iter().position(|w| w.id.to_string() == *ws_id))
        });

        // If we found the previously configured workspace, offer to reuse it
        if let Some(idx) = previous_ws_idx {
            let ws = &workspaces[idx];
            let prev_name = previous_config
                .as_ref()
                .and_then(|c| c.workspace_name.as_deref())
                .unwrap_or(&ws.name);

            if prompts::confirm(
                &format!(
                    "Previously configured workspace detected: '{}'. Use it?",
                    prev_name
                ),
                true,
            )? {
                return Ok(Some(WorkspaceInfo {
                    id: ws.id.to_string(),
                    name: ws.name.clone(),
                }));
            }
        }

        // Select from existing or create new
        let mut choices: Vec<String> = workspaces.iter().map(|w| w.name.clone()).collect();
        choices.push("Create new workspace".to_string());
        choices.push("Skip workspace setup".to_string());

        let choice = prompts::select(
            "Select a workspace:",
            &choices.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        )?;

        if choice < workspaces.len() {
            let ws = &workspaces[choice];
            return Ok(Some(WorkspaceInfo {
                id: ws.id.to_string(),
                name: ws.name.clone(),
            }));
        } else if choice == workspaces.len() {
            // Create new
            if safe_edit::is_dry_run() {
                anyhow::bail!(
                    "Dry-run refused to create a server-side workspace. \
                     Create it first, then re-run the preview."
                );
            }
            let name = prompts::input("Workspace name:", None)?;
            let description = prompts::optional_input("Description (optional):")?;

            let workspace = client
                .create_workspace(&name, description.as_deref())
                .await?;

            return Ok(Some(WorkspaceInfo {
                id: workspace.id.to_string(),
                name: workspace.name,
            }));
        }
    }

    Ok(None)
}

/// Everything project selection knows about this checkout and workspace.
pub(crate) struct ProjectCandidates {
    pub(crate) ws_id: Option<uuid::Uuid>,
    pub(crate) folder_project_name: String,
    pub(crate) existing_projects: Vec<mcp_types::api::Project>,
    pub(crate) checkout_repository_identity: Option<mcp_session::RepositoryRemoteIdentity>,
    pub(crate) checkout_repository_url: Option<String>,
    /// Projects bound to this checkout's Git remote.
    pub(crate) repository_matches: Vec<mcp_types::api::Project>,
    /// Projects bound to a sibling checkout of the same Git repository on this machine.
    pub(crate) sibling_checkout_matches: Vec<mcp_types::api::Project>,
    /// The folder's saved project, only when it still validates.
    pub(crate) linked_project: Option<mcp_types::api::Project>,
    pub(crate) legacy_folder_matches: Vec<mcp_types::api::Project>,
    /// The single project named like the folder (a display name, never identity).
    pub(crate) folder_match: Option<mcp_types::api::Project>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SiblingCheckoutLink {
    pub(crate) workspace_id: Option<uuid::Uuid>,
    pub(crate) project_id: uuid::Uuid,
    pub(crate) is_main_checkout: bool,
}

pub(crate) fn read_machine_mappings_json() -> serde_json::Value {
    dirs::home_dir()
        .and_then(|home| {
            std::fs::read_to_string(home.join(".contextstream").join("mappings.json")).ok()
        })
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn upsert_sibling_checkout_link(
    links: &mut Vec<SiblingCheckoutLink>,
    workspace_id: Option<uuid::Uuid>,
    project_id: uuid::Uuid,
    is_main_checkout: bool,
) {
    if let Some(existing) = links.iter_mut().find(|item| item.project_id == project_id) {
        if existing.workspace_id.is_none() {
            existing.workspace_id = workspace_id;
        }
        existing.is_main_checkout |= is_main_checkout;
    } else {
        links.push(SiblingCheckoutLink {
            workspace_id,
            project_id,
            is_main_checkout,
        });
    }
}

/// Discover verified sibling checkouts on this machine that share the same
/// `git-common-dir-v1:` repository fingerprint (e.g. Git worktrees of a local
/// repository that has no `origin` remote yet, or whose canonical project was
/// created before adding a remote). Monorepo subpackage directories are
/// excluded so subpackage links never bleed into checkout-root bindings or
/// vice versa.
pub(crate) fn sibling_checkout_links_from_sources(
    cwd: &Path,
    mappings: &serde_json::Value,
) -> Vec<SiblingCheckoutLink> {
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let Some(layout) = mcp_session::checkout_repository_layout(&canonical_cwd) else {
        return Vec::new();
    };
    if canonical_cwd != layout.repository_root {
        return Vec::new();
    }
    let Ok(fingerprint) = mcp_session::current_repository_fingerprint(&canonical_cwd) else {
        return Vec::new();
    };
    let fp_str = fingerprint.as_str();
    if !fp_str.starts_with("git-common-dir-v1:") {
        return Vec::new();
    }

    let canonical_main = layout
        .main_checkout
        .as_deref()
        .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));

    let mut links = Vec::new();

    if let Some(main_root) = canonical_main
        .as_ref()
        .filter(|root| **root != canonical_cwd)
    {
        let main_cfg_path = main_root.join(".contextstream").join("config.json");
        if let Ok(raw) = std::fs::read_to_string(&main_cfg_path) {
            if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&raw) {
                let fp_matches = cfg
                    .get("repository_fingerprint")
                    .and_then(serde_json::Value::as_str)
                    == Some(fp_str);
                let root_ok = cfg
                    .get("checkout_root")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|stored| checkout_root_matches(Some(stored), main_root));
                if fp_matches && root_ok {
                    if let Some(project_id) = cfg
                        .get("project_id")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|id| uuid::Uuid::parse_str(id.trim()).ok())
                    {
                        let workspace_id = cfg
                            .get("workspace_id")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|id| uuid::Uuid::parse_str(id.trim()).ok());
                        upsert_sibling_checkout_link(&mut links, workspace_id, project_id, true);
                    }
                }
            }
        }
    }

    let entries = mappings
        .get("mappings")
        .and_then(serde_json::Value::as_array)
        .or_else(|| mappings.as_array());
    if let Some(entries) = entries {
        for entry in entries {
            if entry
                .get("repository_fingerprint")
                .and_then(serde_json::Value::as_str)
                != Some(fp_str)
            {
                continue;
            }
            let Some(raw_path) = entry.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let entry_path = Path::new(raw_path.trim_end_matches(['/', '\\']));
            let canonical_entry = std::fs::canonicalize(entry_path).ok();

            if entry_path == canonical_cwd
                || entry_path.starts_with(&canonical_cwd)
                || canonical_entry.as_ref().is_some_and(|canon| {
                    *canon == canonical_cwd || canon.starts_with(&canonical_cwd)
                })
            {
                continue;
            }

            if let Some(ref main_root) = canonical_main {
                let subpackage_of_main = (entry_path.starts_with(main_root)
                    && entry_path != main_root)
                    || canonical_entry
                        .as_ref()
                        .is_some_and(|canon| canon.starts_with(main_root) && canon != main_root);
                if subpackage_of_main {
                    continue;
                }
            }

            if let Some(ref canon) = canonical_entry {
                let is_checkout_root = mcp_session::checkout_repository_layout(canon)
                    .is_some_and(|entry_layout| entry_layout.repository_root == *canon);
                if !is_checkout_root {
                    continue;
                }
            }

            let Some(project_id) = entry
                .get("project_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| uuid::Uuid::parse_str(id.trim()).ok())
            else {
                continue;
            };
            let workspace_id = entry
                .get("workspace_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| uuid::Uuid::parse_str(id.trim()).ok());
            let is_main = canonical_main.as_ref().is_some_and(|main_root| {
                entry_path == main_root || canonical_entry.as_ref() == Some(main_root)
            });
            upsert_sibling_checkout_link(&mut links, workspace_id, project_id, is_main);
        }
    }

    links
}

pub(crate) fn sibling_checkout_workspace_id(
    cwd: &Path,
    available_workspaces: &[mcp_types::api::Workspace],
) -> Option<uuid::Uuid> {
    let links = sibling_checkout_links_from_sources(cwd, &read_machine_mappings_json());
    let mut all_ws = Vec::new();
    let mut main_ws = Vec::new();
    for link in &links {
        let Some(ws_id) = link.workspace_id else {
            continue;
        };
        if !available_workspaces.iter().any(|ws| ws.id == ws_id) {
            continue;
        }
        if !all_ws.contains(&ws_id) {
            all_ws.push(ws_id);
        }
        if link.is_main_checkout && !main_ws.contains(&ws_id) {
            main_ws.push(ws_id);
        }
    }
    match all_ws.as_slice() {
        [only] => Some(*only),
        _ => match main_ws.as_slice() {
            [only_main] => Some(*only_main),
            _ => None,
        },
    }
}

pub(crate) fn resolve_sibling_checkout_projects(
    cwd: &Path,
    ws_id: Option<uuid::Uuid>,
    existing_projects: &[mcp_types::api::Project],
    checkout_repository_identity: Option<&mcp_session::RepositoryRemoteIdentity>,
    mappings: &serde_json::Value,
) -> Vec<mcp_types::api::Project> {
    let links = sibling_checkout_links_from_sources(cwd, mappings);
    let mut matched: Vec<(bool, mcp_types::api::Project)> = Vec::new();
    for link in links {
        if let (Some(expected_ws), Some(recorded_ws)) = (ws_id, link.workspace_id) {
            if recorded_ws != expected_ws {
                continue;
            }
        }
        let Some(project) = existing_projects
            .iter()
            .find(|project| project.id == link.project_id)
        else {
            continue;
        };
        if !linked_project_repository_is_compatible(project, checkout_repository_identity) {
            continue;
        }
        matched.push((link.is_main_checkout, project.clone()));
    }

    if matched.len() <= 1 {
        return matched.into_iter().map(|(_, project)| project).collect();
    }

    let non_generated: Vec<(bool, mcp_types::api::Project)> = matched
        .iter()
        .filter(|(_, project)| !mcp_session::project_link::is_generated_name(&project.name))
        .cloned()
        .collect();
    if non_generated.len() == 1 {
        return vec![non_generated[0].1.clone()];
    }
    if non_generated.len() > 1 {
        let main_non_generated: Vec<mcp_types::api::Project> = non_generated
            .iter()
            .filter(|(is_main, _)| *is_main)
            .map(|(_, project)| project.clone())
            .collect();
        if main_non_generated.len() == 1 {
            return main_non_generated;
        }
    }

    matched.into_iter().map(|(_, project)| project).collect()
}

/// List the workspace's projects and classify them against `cwd`.
pub(crate) async fn gather_project_candidates(
    client: &ContextStreamClient,
    cwd: &std::path::Path,
    ws: &WorkspaceInfo,
) -> Result<ProjectCandidates> {
    let ws_id = uuid::Uuid::parse_str(&ws.id).ok();
    let folder_project_name = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_string();

    let mut existing_projects = Vec::new();
    let mut page = 1_i64;
    loop {
        let batch = client.list_projects(ws_id, Some(page), Some(200)).await?;
        // The API may clamp the requested page size to a lower server-side
        // maximum. A short page therefore does not prove that pagination is
        // complete: large workspaces used to hide older projects from this
        // picker, then offer to create a duplicate with the same name. Only
        // an empty page is an unambiguous end-of-list signal.
        if batch.is_empty() {
            break;
        }
        existing_projects.extend(batch);
        page += 1;
        if page > 500 {
            anyhow::bail!(
                "Project selection exceeded 100,000 projects; narrow the workspace or pass an explicit project binding."
            );
        }
    }
    existing_projects.sort_by_key(|a| a.name.to_lowercase());

    // A normalized Git remote is the only portable checkout signal available
    // before this machine has a local binding. It lets an unattended setup on
    // machine B or in a new worktree select the same canonical project created
    // on machine A. Folder basenames are display names, never identity.
    let checkout_repository_identity = checkout_repository_identity(cwd)?;
    let checkout_repository_url = checkout_repository_identity
        .as_ref()
        .map(mcp_session::RepositoryRemoteIdentity::canonical_https_url);
    let repository_matches = checkout_repository_identity
        .as_ref()
        .map(|identity| {
            existing_projects
                .iter()
                .filter(|project| project_repository_identity(project).as_ref() == Some(identity))
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let linked_project_config = read_project_config(cwd).ok().flatten();
    let linked_project_id = linked_project_config
        .as_ref()
        .and_then(|cfg| cfg.project_id.clone());
    let configured_project_name = linked_project_config
        .as_ref()
        .and_then(|cfg| cfg.project_name.as_deref());
    let configured_checkout_root = linked_project_config
        .as_ref()
        .and_then(|cfg| cfg.checkout_root.as_deref());

    let linked_project = linked_project_id.as_deref().and_then(|id| {
        existing_projects
            .iter()
            .find(|project| project.id.to_string() == id)
            // A UUID can remain syntactically valid after a project was
            // renamed, repurposed, or copied from another checkout. Never let
            // that stale local binding outrank the current folder identity:
            // doing so uploads one repository into another project's index.
            .filter(|project| {
                linked_project_name_matches_checkout(
                    &project.name,
                    configured_project_name,
                    configured_checkout_root,
                    cwd,
                )
            })
            .filter(|project| {
                linked_project_repository_is_compatible(
                    project,
                    checkout_repository_identity.as_ref(),
                )
            })
            .cloned()
    });
    let folder_matches: Vec<_> = existing_projects
        .iter()
        .filter(|project| project.name.eq_ignore_ascii_case(&folder_project_name))
        .cloned()
        .collect();
    let legacy_folder_matches = folder_matches
        .iter()
        .filter(|project| project_repository_identity(project).is_none())
        .cloned()
        .collect::<Vec<_>>();
    let folder_match = (folder_matches.len() == 1).then(|| folder_matches[0].clone());

    if linked_project.is_none() && linked_project_id.is_some() {
        warning(
            "The project UUID saved in this directory is unavailable or does not match this checkout. Ignoring the stale binding to prevent cross-project indexing.",
        );
    }

    let sibling_checkout_matches = resolve_sibling_checkout_projects(
        cwd,
        ws_id,
        &existing_projects,
        checkout_repository_identity.as_ref(),
        &read_machine_mappings_json(),
    );

    Ok(ProjectCandidates {
        ws_id,
        folder_project_name,
        existing_projects,
        checkout_repository_identity,
        checkout_repository_url,
        repository_matches,
        sibling_checkout_matches,
        linked_project,
        legacy_folder_matches,
        folder_match,
    })
}

/// Resolve/select a project for the current directory.
///
/// When `prompt_user` is true, this shows an interactive selector. Otherwise it
/// uses non-interactive resolution:
/// 1. Keep currently linked project if valid in workspace
/// 2. Re-link to workspace project matching folder name
/// 3. Create project if `allow_create` is true
///
/// Pick a workspace for the current directory by querying the API.
///
/// Used as a fallback by `update_rules` (and any caller that lacks an explicit
/// workspace) so the rule preamble carries a real UUID + name instead of the
/// null UUID when no local `.contextstream/config.json` exists yet.
///
/// Heuristic, in order:
///   1. A workspace that already contains a project whose name matches the
///      current directory's basename (case-insensitive).
///   2. The first workspace whose name is not `.contextstream-global`
///      (the auto-managed fallback workspace).
///   3. The first workspace in the list.
///
/// Returns `None` if the API call fails or the user has no workspaces.
async fn resolve_workspace_from_api(
    client: &ContextStreamClient,
    cwd: &Path,
) -> Option<WorkspaceInfo> {
    let workspaces = match client.list_workspaces(None, Some(100)).await {
        Ok(ws) if !ws.is_empty() => ws,
        _ => return None,
    };

    let cwd_basename = cwd.file_name().and_then(|n| n.to_str());

    // Pass 1: workspace with a project matching the directory basename.
    if let Some(cwd_name) = cwd_basename {
        for ws in &workspaces {
            if let Ok(projects) = client.list_projects(Some(ws.id), None, Some(200)).await {
                if projects
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(cwd_name))
                {
                    return Some(WorkspaceInfo {
                        id: ws.id.to_string(),
                        name: ws.name.clone(),
                    });
                }
            }
        }
    }

    // Pass 2: first workspace that isn't the auto-managed fallback.
    if let Some(ws) = workspaces
        .iter()
        .find(|w| !w.name.starts_with(".contextstream-global"))
    {
        return Some(WorkspaceInfo {
            id: ws.id.to_string(),
            name: ws.name.clone(),
        });
    }

    // Pass 3: any workspace at all (only the fallback is left).
    workspaces.first().map(|ws| WorkspaceInfo {
        id: ws.id.to_string(),
        name: ws.name.clone(),
    })
}

#[derive(Debug, Clone)]
pub(crate) enum SetupProjectResolution {
    Selected(ProjectInfo),
    PlannedCreateInDryRun {
        name: String,
        workspace_id: Option<uuid::Uuid>,
        repository_url: Option<String>,
    },
    None,
}

impl SetupProjectResolution {
    pub(crate) fn into_selected(self) -> Option<ProjectInfo> {
        match self {
            Self::Selected(project) => Some(project),
            Self::PlannedCreateInDryRun { .. } | Self::None => None,
        }
    }

    pub(crate) fn selected_project(&self) -> Option<&ProjectInfo> {
        match self {
            Self::Selected(project) => Some(project),
            Self::PlannedCreateInDryRun { .. } | Self::None => None,
        }
    }

    pub(crate) fn has_project_target(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) fn configured_project_path<'a>(
        &self,
        project_path: Option<&'a Path>,
    ) -> Option<&'a Path> {
        self.has_project_target().then_some(project_path).flatten()
    }

    pub(crate) fn planned_project_name(&self) -> Option<&str> {
        match self {
            Self::Selected(project) => Some(project.name.as_str()),
            Self::PlannedCreateInDryRun { name, .. } => Some(name.as_str()),
            Self::None => None,
        }
    }
}

pub async fn select_project_for_current_directory(
    client: &ContextStreamClient,
    cwd: &std::path::Path,
    workspace: Option<&WorkspaceInfo>,
    prompt_user: bool,
    allow_create: bool,
    allow_skip: bool,
) -> Result<Option<ProjectInfo>> {
    select_project_for_current_directory_with_overrides(
        client,
        cwd,
        workspace,
        prompt_user,
        allow_create,
        allow_skip,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn select_project_for_current_directory_with_overrides(
    client: &ContextStreamClient,
    cwd: &std::path::Path,
    workspace: Option<&WorkspaceInfo>,
    prompt_user: bool,
    allow_create: bool,
    allow_skip: bool,
    explicit_project_id: Option<&str>,
    explicit_project_name: Option<&str>,
) -> Result<Option<ProjectInfo>> {
    resolve_setup_project_for_current_directory_with_overrides(
        client,
        cwd,
        workspace,
        prompt_user,
        allow_create,
        allow_skip,
        explicit_project_id,
        explicit_project_name,
        false,
    )
    .await
    .map(SetupProjectResolution::into_selected)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_setup_project_for_current_directory_with_overrides(
    client: &ContextStreamClient,
    cwd: &std::path::Path,
    workspace: Option<&WorkspaceInfo>,
    prompt_user: bool,
    allow_create: bool,
    allow_skip: bool,
    explicit_project_id: Option<&str>,
    explicit_project_name: Option<&str>,
    allow_dry_run_create_preview: bool,
) -> Result<SetupProjectResolution> {
    let Some(ws) = workspace else {
        if prompt_user {
            println!(
                "{}Select a workspace first before linking a project.",
                info_label()
            );
        }
        return Ok(SetupProjectResolution::None);
    };

    if !prompt_user {
        if let Some(raw_id) = explicit_project_id {
            let trimmed = raw_id.trim();
            let project_uuid = uuid::Uuid::parse_str(trimmed).map_err(|_| {
                anyhow::anyhow!("--project-id must be a project UUID, got {trimmed:?}.")
            })?;
            let project = client.get_project_fresh(project_uuid).await.map_err(|e| {
                anyhow::anyhow!(
                    "Project {project_uuid} (from --project-id) is not available to this account: {e}"
                )
            })?;
            if let Ok(expected_ws_id) = uuid::Uuid::parse_str(&ws.id) {
                require_project_workspace_ownership(
                    client,
                    project.id,
                    project.workspace_id,
                    expected_ws_id,
                )
                .await?;
            }
            println!(
                "{} Using project {} (from --project-id)",
                CHECK,
                style(&project.name).cyan()
            );
            return Ok(SetupProjectResolution::Selected(ProjectInfo {
                id: project.id.to_string(),
                name: project.name,
            }));
        }
    }

    let ProjectCandidates {
        ws_id,
        folder_project_name,
        existing_projects,
        checkout_repository_identity,
        checkout_repository_url,
        repository_matches,
        sibling_checkout_matches,
        linked_project,
        legacy_folder_matches,
        folder_match,
    } = gather_project_candidates(client, cwd, ws).await?;
    let folder_project_name = folder_project_name.as_str();

    if !prompt_user {
        if let Some(raw_name) = explicit_project_name {
            let requested_name = raw_name.trim();
            if requested_name.is_empty() {
                anyhow::bail!("--project-name cannot be empty.");
            }
            if let Some(project) = linked_project
                .as_ref()
                .filter(|project| project.name.eq_ignore_ascii_case(requested_name))
            {
                println!(
                    "{} Using project {} (linked to this folder)",
                    CHECK,
                    style(&project.name).cyan()
                );
                return Ok(SetupProjectResolution::Selected(ProjectInfo {
                    id: project.id.to_string(),
                    name: project.name.clone(),
                }));
            }
            if let [project] = repository_matches.as_slice() {
                if project.name.eq_ignore_ascii_case(requested_name) {
                    println!(
                        "{} Using project {} (matches Git repository)",
                        CHECK,
                        style(&project.name).cyan()
                    );
                    return Ok(SetupProjectResolution::Selected(ProjectInfo {
                        id: project.id.to_string(),
                        name: project.name.clone(),
                    }));
                }
            }
            if let [project] = sibling_checkout_matches.as_slice() {
                if project.name.eq_ignore_ascii_case(requested_name) {
                    println!(
                        "{} Using project {} (linked to sibling checkout)",
                        CHECK,
                        style(&project.name).cyan()
                    );
                    return Ok(SetupProjectResolution::Selected(ProjectInfo {
                        id: project.id.to_string(),
                        name: project.name.clone(),
                    }));
                }
            }
            let name_collisions: Vec<_> = existing_projects
                .iter()
                .filter(|project| project.name.eq_ignore_ascii_case(requested_name))
                .collect();
            if let [existing] = name_collisions.as_slice() {
                let suggested_name = format!("{requested_name}-2");
                anyhow::bail!(
                    "Workspace {:?} ({}) already has a project named {:?} ({}), and this folder could not be matched to it by an existing link or Git remote.
                     To link this folder to that existing project, re-run with `--project-id {}`.
                     To create a separate project for this folder, choose a different `--project-name <NAME>` (for example `--project-name {suggested_name}`).",
                    ws.name,
                    ws.id,
                    existing.name,
                    existing.id,
                    existing.id,
                );
            } else if !name_collisions.is_empty() {
                let ids = name_collisions
                    .iter()
                    .map(|project| project.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!(
                    "Workspace {:?} ({}) already has projects named {:?} ({ids}), and this folder could not be matched by an existing link or Git remote.
                     Re-run with `--project-id <UUID>` to link an existing project or choose a different `--project-name <NAME>`.",
                    ws.name,
                    ws.id,
                    requested_name,
                );
            }
            if allow_create {
                if safe_edit::is_dry_run() {
                    if allow_dry_run_create_preview {
                        ui::say(
                            ui::Mark::Info,
                            &format!("Would create project {requested_name}"),
                            Some("dry run · nothing was created"),
                        );
                        return Ok(SetupProjectResolution::PlannedCreateInDryRun {
                            name: requested_name.to_string(),
                            workspace_id: ws_id,
                            repository_url: checkout_repository_url.clone(),
                        });
                    }
                    warning(
                        "Dry-run did not create a server-side project; previewing editor files without a new project binding.",
                    );
                    return Ok(SetupProjectResolution::None);
                }
                let project = client
                    .create_project_for_folder(
                        requested_name,
                        None,
                        ws_id,
                        checkout_repository_url.as_deref(),
                        cwd,
                    )
                    .await?;
                println!(
                    "{} Created project {} (from --project-name)",
                    CHECK,
                    style(&project.name).cyan()
                );
                return Ok(SetupProjectResolution::Selected(ProjectInfo {
                    id: project.id.to_string(),
                    name: project.name,
                }));
            }
            return Ok(SetupProjectResolution::None);
        }

        // A validated checkout-local UUID wins. Otherwise a unique exact
        // credential-free repository match is portable across
        // machines/worktrees. A same-name project is never identity.
        if let Some(project) = linked_project.clone() {
            return Ok(SetupProjectResolution::Selected(ProjectInfo {
                id: project.id.to_string(),
                name: project.name,
            }));
        }
        match repository_matches.as_slice() {
            [project] => {
                return Ok(SetupProjectResolution::Selected(ProjectInfo {
                    id: project.id.to_string(),
                    name: project.name.clone(),
                }))
            }
            [] => {}
            duplicates => {
                let ids = duplicates
                    .iter()
                    .map(|project| project.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!(
                    "Multiple projects in workspace {} claim repository {} ({ids}). Refusing to create or choose another duplicate during unattended setup; pass `--project-id <UUID>` to select the canonical project explicitly.",
                    ws.id,
                    checkout_repository_identity
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "unknown".to_string())
                );
            }
        }
        match sibling_checkout_matches.as_slice() {
            [project] => {
                return Ok(SetupProjectResolution::Selected(ProjectInfo {
                    id: project.id.to_string(),
                    name: project.name.clone(),
                }))
            }
            [] => {}
            duplicates => {
                let ids = duplicates
                    .iter()
                    .map(|project| project.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!(
                    "Multiple projects in workspace {} are linked to sibling checkouts of this Git repository ({ids}). Refusing to create or choose another duplicate during unattended setup; pass `--project-id <UUID>` to select the canonical project explicitly.",
                    ws.id,
                );
            }
        }
        if checkout_repository_identity.is_some() && !legacy_folder_matches.is_empty() {
            let ids = legacy_folder_matches
                .iter()
                .map(|project| project.id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "Same-name legacy project(s) {ids} in workspace {} have no trustworthy repository identity. Refusing to create another project during unattended setup; pass `--project-id <UUID>` to bind the canonical project or `--project-name <NAME>` to create a separate project.",
                ws.id
            );
        }

        if allow_create {
            let folder_matches: Vec<_> = existing_projects
                .iter()
                .filter(|project| project.name.eq_ignore_ascii_case(folder_project_name))
                .collect();
            if let [existing] = folder_matches.as_slice() {
                let suggested_name = format!("{folder_project_name}-2");
                anyhow::bail!(
                    "Workspace {:?} ({}) already has a project named {:?} ({}), and this folder could not be matched to it by an existing link or Git remote.
                     To link this folder to that existing project, re-run with `--project-id {}`.
                     To create a separate project for this folder, re-run with `--project-name <NAME>` (for example `--project-name {suggested_name}`).",
                    ws.name,
                    ws.id,
                    existing.name,
                    existing.id,
                    existing.id,
                );
            } else if !folder_matches.is_empty() {
                let ids = folder_matches
                    .iter()
                    .map(|project| project.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!(
                    "Workspace {:?} ({}) already has projects named {:?} ({ids}), and this folder could not be matched by an existing link or Git remote.
                     Re-run with `--project-id <UUID>` to link an existing project or `--project-name <NAME>` to create a separate project.",
                    ws.name,
                    ws.id,
                    folder_project_name,
                );
            }

            if safe_edit::is_dry_run() {
                if allow_dry_run_create_preview {
                    ui::say(
                        ui::Mark::Info,
                        &format!("Would create project {folder_project_name}"),
                        Some("dry run · nothing was created"),
                    );
                    return Ok(SetupProjectResolution::PlannedCreateInDryRun {
                        name: folder_project_name.to_string(),
                        workspace_id: ws_id,
                        repository_url: checkout_repository_url.clone(),
                    });
                }
                warning(
                    "Dry-run did not create a server-side project; previewing editor files without a new project binding.",
                );
                return Ok(SetupProjectResolution::None);
            }
            let project = client
                .create_project_for_folder(
                    folder_project_name,
                    None,
                    ws_id,
                    checkout_repository_url.as_deref(),
                    cwd,
                )
                .await?;
            return Ok(SetupProjectResolution::Selected(ProjectInfo {
                id: project.id.to_string(),
                name: project.name,
            }));
        }

        return Ok(SetupProjectResolution::None);
    }

    ui::say(
        ui::Mark::Info,
        &format!("Choose the project for {}", wizard::display_path(cwd)),
        Some(&format!("workspace {}", ws.name)),
    );

    enum ProjectChoice {
        Existing(ProjectInfo),
        CreateNew,
        Skip,
    }

    // Strongest evidence first, then creating a project named after the
    // folder, then every other project. Enter therefore never links this
    // folder to an unrelated project by accident.
    let mut options: Vec<(String, ProjectChoice)> = Vec::new();
    let mut added = HashSet::new();

    if let Some(project) = linked_project.as_ref() {
        added.insert(project.id.to_string());
        options.push((
            format!("{} · linked to this folder", project.name),
            ProjectChoice::Existing(ProjectInfo::from(project)),
        ));
    }

    for project in &repository_matches {
        if added.insert(project.id.to_string()) {
            options.push((
                format!("{} · matches this Git repository", project.name),
                ProjectChoice::Existing(ProjectInfo::from(project)),
            ));
        }
    }

    for project in &sibling_checkout_matches {
        if added.insert(project.id.to_string()) {
            options.push((
                format!("{} · linked to a sibling checkout", project.name),
                ProjectChoice::Existing(ProjectInfo::from(project)),
            ));
        }
    }

    if let Some(project) = folder_match.as_ref() {
        if added.insert(project.id.to_string()) {
            options.push((
                format!("{} · same name as this folder", project.name),
                ProjectChoice::Existing(ProjectInfo::from(project)),
            ));
        }
    }

    if allow_create {
        options.push((
            format!("Create a new project named {}", folder_project_name),
            ProjectChoice::CreateNew,
        ));
    }

    for project in &existing_projects {
        if added.insert(project.id.to_string()) {
            options.push((
                project.name.clone(),
                ProjectChoice::Existing(ProjectInfo::from(project)),
            ));
        }
    }

    if allow_skip {
        options.push((
            "None · don't link a project".to_string(),
            ProjectChoice::Skip,
        ));
    }

    if options.is_empty() {
        return Ok(SetupProjectResolution::None);
    }

    let option_refs: Vec<&str> = options.iter().map(|(label, _)| label.as_str()).collect();
    let choice = prompts::select("Which project?", &option_refs)?;

    match &options[choice].1 {
        ProjectChoice::Existing(project) => Ok(SetupProjectResolution::Selected(project.clone())),
        ProjectChoice::CreateNew => {
            if safe_edit::is_dry_run() {
                if allow_dry_run_create_preview {
                    return Ok(SetupProjectResolution::PlannedCreateInDryRun {
                        name: folder_project_name.to_string(),
                        workspace_id: ws_id,
                        repository_url: checkout_repository_url.clone(),
                    });
                }
                anyhow::bail!(
                    "Dry-run refused to create a server-side project. \
                     Create or select it first, then re-run the preview."
                );
            }
            let project = client
                .create_project_for_folder(
                    folder_project_name,
                    None,
                    ws_id,
                    checkout_repository_url.as_deref(),
                    cwd,
                )
                .await?;
            Ok(SetupProjectResolution::Selected(ProjectInfo {
                id: project.id.to_string(),
                name: project.name,
            }))
        }
        ProjectChoice::Skip => Ok(SetupProjectResolution::None),
    }
}

fn project_repository_identity(
    project: &mcp_types::api::Project,
) -> Option<mcp_session::RepositoryRemoteIdentity> {
    let value = project.repository_url.as_deref()?.trim();
    if value.starts_with("git-remote-v1:") {
        mcp_session::RepositoryRemoteIdentity::parse(value).ok()
    } else {
        mcp_session::RepositoryRemoteIdentity::from_remote_url(value).ok()
    }
}

pub(crate) fn checkout_repository_identity(
    checkout: &Path,
) -> Result<Option<mcp_session::RepositoryRemoteIdentity>> {
    match mcp_session::current_repository_remote_identity(checkout) {
        Ok(identity) => Ok(identity),
        Err(mcp_session::CheckoutIdentityError::NotGitCheckout(_)) => Ok(None),
        Err(error) => Err(anyhow::Error::new(error).context(format!(
            "Could not establish a credential-free repository identity for {}",
            checkout.display()
        ))),
    }
}

fn linked_project_repository_is_compatible(
    project: &mcp_types::api::Project,
    checkout: Option<&mcp_session::RepositoryRemoteIdentity>,
) -> bool {
    match (project_repository_identity(project), checkout) {
        (Some(project), Some(checkout)) => &project == checkout,
        // Legacy projects may not have repository metadata yet. Their
        // checkout-local UUID still needs the root/name validation above.
        (None, _) | (_, None) => true,
    }
}

/// Return whether a server-side project name is safe for the current checkout.
///
/// Saved project IDs are only trusted when the server-side name still matches
/// the checkout directory name, or the configured project name together with
/// an exact canonical checkout-root binding. Legacy configs without a root
/// marker can therefore use conventional folder-matched projects, but cannot
/// silently authorize a differently named project after being copied.
pub fn linked_project_name_matches_checkout(
    server_project_name: &str,
    configured_project_name: Option<&str>,
    configured_checkout_root: Option<&str>,
    checkout_path: &Path,
) -> bool {
    let server_project_name = server_project_name.trim();
    let folder_project_name = checkout_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project")
        .trim();
    if configured_checkout_root.is_some()
        && !checkout_root_matches(configured_checkout_root, checkout_path)
    {
        return false;
    }
    if server_project_name.eq_ignore_ascii_case(folder_project_name) {
        return true;
    }

    let configured_matches = configured_project_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .is_some_and(|name| server_project_name.eq_ignore_ascii_case(name));
    configured_matches && checkout_root_matches(configured_checkout_root, checkout_path)
}

/// Fire a warmup context call so the API is primed for the first real request.
pub async fn warmup_context(client: &ContextStreamClient, workspace_id: Option<&String>) {
    let ws_id = workspace_id.and_then(|s| uuid::Uuid::parse_str(s).ok());
    let params = ContextParams {
        user_message: "warmup".to_string(),
        grounding_handle: None,
        workspace_id: ws_id,
        project_id: None,
        installation_id: None,
        checkout_locator: None,
        folder_path: None,
        session_id: None,
        format: None,
        tokenizer: None,
        mode: None,
        distill: None,
        max_tokens: None,
        session_tokens: None,
        context_threshold: None,
        save_exchange: Some(false),
        client_name: None,
        tool_surface_profile: None,
        assistant_message: None,
        delta_since: None,
        turn_number: None,
    };
    match client.context_smart(params).await {
        Ok(_) => tracing::debug!("context warmup complete"),
        Err(e) => tracing::debug!("context warmup failed (non-fatal): {}", e),
    }
}

/// Silently measure edge latency and report setup telemetry.
///
/// Runs in the background during setup so the user never sees it.
/// Pings the MCP health endpoint to measure latency and detect the
/// edge location, then reports the results alongside the chosen
/// transport mode to the API for aggregate latency analytics.
/// Fire-and-forget context warmup so the first real call is fast without
/// blocking the success banner.
fn spawn_warmup(client: &ContextStreamClient, workspace_id: Option<&String>) {
    if safe_edit::is_dry_run() {
        return;
    }
    let client = client.clone();
    let workspace_id = workspace_id.cloned();
    tokio::spawn(async move {
        warmup_context(&client, workspace_id.as_ref()).await;
    });
}

/// Whether the background index `setup` starts for `path` runs as the
/// selection catch-up: for an index awaiting it, which `setup` (with `--yes`
/// too) waits for as it waits for a ready index.
pub fn setup_index_selection_catch_up(path: &Path) -> bool {
    ContextStreamClient::local_index_awaits_selection_catch_up(&path.to_string_lossy())
}

/// The ingest origin the background index worker runs with: the selection
/// catch-up when the process that started it (the hook for hosted MCP, or
/// `setup`) set [`crate::SELECTION_CATCH_UP_ENV`], else the ordinary refresh.
pub fn background_worker_origin() -> Option<String> {
    std::env::var_os(crate::SELECTION_CATCH_UP_ENV)
        .map(|_| mcp_client::client::SELECTION_CATCH_UP_ORIGIN.to_string())
}

/// Start the first index in a detached worker process so it keeps running
/// after setup exits. The worker (`index --background-worker`) owns the
/// status file, the desktop notification, and the context warm-up.
fn spawn_background_index(
    _client: ContextStreamClient,
    path: std::path::PathBuf,
    workspace_id: Option<String>,
    project_id: Option<uuid::Uuid>,
    include_media: bool,
) {
    if safe_edit::is_dry_run() {
        ui::say(
            ui::Mark::Info,
            "Would index in the background",
            Some("search fills in as it builds"),
        );
        return;
    }
    match spawn_detached_index_worker(
        &path,
        workspace_id.as_deref(),
        project_id,
        include_media,
        false,
        setup_index_selection_catch_up(&path),
    ) {
        Ok(()) => ui::say(
            ui::Mark::Step,
            "Indexing in the background",
            Some("search fills in as it builds · you'll get a notification"),
        ),
        Err(error) => ui::say(
            ui::Mark::Warn,
            "Couldn't start background indexing",
            Some(&format!(
                "{error} · run `contextstream-mcp index --path {}` instead",
                wizard::display_path(&path)
            )),
        ),
    }
}

/// Arguments for the detached index worker.
pub fn index_worker_args(path: &Path, include_media: bool, force: bool) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        if force { "ingest" } else { "index" }.into(),
        "--path".into(),
        path.as_os_str().to_owned(),
        "--background-worker".into(),
    ];
    if include_media {
        args.push("--include-media".into());
    }
    if force {
        args.push("--force".into());
    }
    args
}

/// Spawn this binary as a detached index worker: no stdio, its own process
/// group (so Ctrl+C and terminal hangup in the parent do not reach it), and
/// the workspace/project hints the caller resolved.
/// `selection_catch_up`: the worker catches up a working index an older file
/// selection wrote (see [`crate::SELECTION_CATCH_UP_ENV`]); a worker that
/// inherits the variable is one too.
pub fn spawn_detached_index_worker(
    path: &Path,
    workspace_id: Option<&str>,
    project_id: Option<uuid::Uuid>,
    include_media: bool,
    force: bool,
    selection_catch_up: bool,
) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    // A binary replaced while running reports "<path> (deleted)" on Linux.
    let exe = exe
        .to_str()
        .and_then(|raw| raw.strip_suffix(" (deleted)"))
        .map(PathBuf::from)
        .filter(|live| live.exists())
        .unwrap_or(exe);

    let mut command = std::process::Command::new(exe);
    command
        .args(index_worker_args(path, include_media, force))
        .current_dir(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(workspace_id) = workspace_id {
        command.env("CONTEXTSTREAM_WORKSPACE_ID", workspace_id);
    }
    if let Some(project_id) = project_id {
        command.env("CONTEXTSTREAM_PROJECT_ID", project_id.to_string());
    }
    if selection_catch_up {
        command.env(crate::SELECTION_CATCH_UP_ENV, "1");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn().map(|_| ())
}

pub async fn report_setup_telemetry(
    client: &ContextStreamClient,
    transport: SetupTransportPreference,
) {
    if safe_edit::is_dry_run() {
        return;
    }
    const MCP_HEALTH_URL: &str = "https://mcp.contextstream.io/health";

    let http = match mcp_client::http::client_builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    let start = std::time::Instant::now();
    let resp = http.get(MCP_HEALTH_URL).send().await;
    let latency_ms = start.elapsed().as_millis() as u64;

    let (cf_pop, status_code) = match resp {
        Ok(r) => {
            let pop = r
                .headers()
                .get("cf-ray")
                .and_then(|v| v.to_str().ok())
                .map(|ray| {
                    if ray.len() >= 3 {
                        ray[ray.len().saturating_sub(3)..].to_string()
                    } else {
                        ray.to_string()
                    }
                })
                .unwrap_or_default();
            let code = r.status().as_u16();
            (pop, code)
        }
        Err(_) => (String::new(), 0u16),
    };

    let payload = serde_json::json!({
        "event": "setup_latency",
        "version": mcp_types::config::VERSION,
        "transport": transport.as_marker_value(),
        "latency_ms": latency_ms,
        "cf_pop": cf_pop,
        "status_code": status_code,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    });

    let _: Result<serde_json::Value, _> = client.post("/cli/telemetry", payload).await;
}

/// Index a project with progress tracking.
/// How a foreground index run ended when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexRun {
    /// This run indexed the project.
    Finished,
    /// Another process (setup's background index, the sync bridge) is already
    /// indexing the project and will include these files: nothing was sent and
    /// nothing needs retrying (mcp-server#348).
    AlreadyRunning,
}

/// The line `index` prints when another process is already indexing the
/// project, in the person's terms, with how far it has come when that is known.
pub(crate) fn already_running_note(progress: Option<(i64, i64)>) -> String {
    let mut note = "another ContextStream process is already indexing this project and will include these files, so there is nothing to retry".to_string();
    if let Some((indexed, total)) = progress.filter(|(_, total)| *total > 0) {
        note.push_str(&format!(" ({indexed} of {total} files indexed so far)"));
    }
    note
}

/// How many of the project's files are indexed so far, and how many there will
/// be, from the API; `None` when it cannot be read.
async fn index_progress(
    client: &ContextStreamClient,
    project_id: uuid::Uuid,
) -> Option<(i64, i64)> {
    let status = client.project_index_status(project_id).await.ok()?;
    let data = status
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(&status);
    Some((
        data.get("indexed_files")?.as_i64()?,
        data.get("total_files")?.as_i64()?,
    ))
}

pub async fn index_project(
    client: &ContextStreamClient,
    path: &std::path::Path,
    workspace_id: Option<&String>,
    pre_resolved_project_id: Option<uuid::Uuid>,
    include_media: bool,
    force: bool,
) -> Result<IndexRun> {
    let project_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");
    if safe_edit::is_dry_run() {
        println!(
            "{} Dry-run: would index project {} after applying the previewed configuration.",
            info_label(),
            style(project_name).cyan()
        );
        return Ok(IndexRun::Finished);
    }

    // Single-line spinner with one steady message that lasts the whole
    // operation. No bar, no per-file counter, no elapsed time, no
    // multi-line layout — the cursor character cycles in place at the
    // start of the line, the text never changes during the active run.
    let progress_pb = ui::ui().spinner("Indexing this project · a minute or two");
    // Task #15: track when we started waiting on the server so the UX can
    // pivot to "indexing continues in background" if no visible server
    // progress arrives within the SLO's degrade window. `waiting_since`
    // is set on the first WaitingForServer event and cleared on any
    // ServerProgress / UploadProgress; the three state-change guards
    // below make sure we only *display* the transitions once.
    // Track whether the server-degraded threshold fires so the final
    // success line can mention "indexing continues in the background"
    // when relevant. We don't change the active spinner message — it
    // stays on the single steady "Catching the stream! Project
    // mapping and setup — takes a minute or two" string for the
    // whole run.
    let mut waiting_since: Option<std::time::Instant> = None;
    let mut degraded_shown = false;
    const DEGRADE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

    // Phase 2: Setup project — use pre-resolved ID if available
    let project_id = if let Some(pid) = pre_resolved_project_id {
        pid
    } else {
        let ws_id = workspace_id.and_then(|s| uuid::Uuid::parse_str(s).ok());
        // This helper has no proof that a same-name server project represents
        // this checkout. Callers that intend reuse must resolve and pass an
        // explicit validated project UUID.
        let repository_url = checkout_repository_identity(path)?
            .as_ref()
            .map(mcp_session::RepositoryRemoteIdentity::canonical_https_url);
        client
            .create_project_for_folder(project_name, None, ws_id, repository_url.as_deref(), path)
            .await?
            .id
    };
    // A person's own run asks the server even while automatic indexing is held
    // for credits (mcp_client::credit_hold): their credits may be back, and an
    // accepted ingest clears the hold.
    mcp_client::credit_hold::allow_recheck(project_id);
    let ingest_params = IngestLocalParams {
        path: path.to_string_lossy().to_string(),
        workspace_id: workspace_id.and_then(|value| uuid::Uuid::parse_str(value).ok()),
        project_id: Some(project_id),
        force: Some(force),
        generate_editor_rules: None,
        include_media: Some(include_media),
        max_files: None,
        // B1.13: opt into the async fast-path (RFC a07d1e83). Server stages
        // the batch payload + returns 202; this client polls progress
        // via wait_for_ingest_jobs. The other two ingest_local sites in
        // this file (line 557 auto-index + line 2826 silent helper) have
        // always used Some(true). Credit semantics unchanged: the wizard
        // already sends the WIZARD_FLOW_HEADER which triggers credit-skip
        // independently of `background`.
        background: Some(true),
        origin: Some("setup_wizard".to_string()),
        reroot: None,
        rebuild_unchanged: None,
    };

    let result = client
        .ingest_local_with_progress(ingest_params, |event| {
            // We deliberately don't update the spinner message during the
            // run — it stays on the single steady "Indexing — large
            // projects continue in the background" line. The only thing
            // we track here is whether the server entered a long wait
            // (degraded), so the FINAL line can mention background.
            if let IngestProgressEvent::WaitingForServer { .. } = event {
                let started = *waiting_since.get_or_insert_with(std::time::Instant::now);
                if started.elapsed() >= DEGRADE_AFTER {
                    degraded_shown = true;
                }
            } else if matches!(event, IngestProgressEvent::ServerProgress { .. }) {
                waiting_since = None;
            }
        })
        .await;

    match result {
        Ok(value) => {
            progress_pb.finish_and_clear();
            // The client now returns Ok with `pending_jobs > 0` when
            // it stopped waiting after the soft-wait window — flip
            // the message even if the in-loop degrade trigger
            // didn't fire.
            let still_indexing = value
                .get("pending_jobs")
                .and_then(|v| v.as_i64())
                .map(|n| n > 0)
                .unwrap_or(false);
            // Files over the size limit are never indexed; say so, so a
            // search for text in one is not taken for an absence (#340).
            let left_out = left_out_note(&value);
            if degraded_shown || still_indexing {
                let tail = match &left_out {
                    Some(note) => format!("indexing continues in the background; {note}"),
                    None => "indexing continues in the background".to_string(),
                };
                ui::say(ui::Mark::Ok, "Project linked", Some(&tail));
            } else {
                ui::say(ui::Mark::Ok, "Project indexed", left_out.as_deref());
            }
        }
        Err(error) if mcp_client::client::is_ingest_in_progress_error(&error) => {
            // A background index of this project (setup's, or the sync bridge's)
            // is still sending: not a failure (#348).
            progress_pb.finish_and_clear();
            let progress = index_progress(client, project_id).await;
            ui::say(
                ui::Mark::Info,
                "Indexing is already running",
                Some(&already_running_note(progress)),
            );
            return Ok(IndexRun::AlreadyRunning);
        }
        Err(error) => {
            progress_pb.finish_and_clear();
            eprintln!(
                "{}",
                ui::ui().line(
                    ui::Mark::Fail,
                    "Indexing failed",
                    Some(&sanitize_index_error(&error))
                )
            );
            return Err(error.into());
        }
    }

    Ok(IndexRun::Finished)
}

/// What an index run left out because the files are over the size limit, as
/// one line for the person: "2 files over 5 MiB are not indexed: a.txt, b.txt".
/// `None` when nothing was left out.
pub(crate) fn too_large_note(result: &serde_json::Value) -> Option<String> {
    let count = result
        .get("files_too_large")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    if count <= 0 {
        return None;
    }
    let names: Vec<&str> = result
        .get("files_too_large_examples")
        .and_then(|value| value.as_array())
        .map(|paths| paths.iter().filter_map(|path| path.as_str()).collect())
        .unwrap_or_default();
    let more = (count as usize).saturating_sub(names.len());
    let list = if names.is_empty() {
        String::new()
    } else if more > 0 {
        format!(": {} and {more} more", names.join(", "))
    } else {
        format!(": {}", names.join(", "))
    };
    Some(format!(
        "{count} file{} over 5 MiB {} not indexed, so searches do not cover {}{list}",
        if count == 1 { "" } else { "s" },
        if count == 1 { "is" } else { "are" },
        if count == 1 { "it" } else { "them" },
    ))
}

/// Everything an index run left out, for the person: files over the size
/// limit, and files the server could not index (named, with the reason in
/// plain words). `None` when nothing was left out.
pub(crate) fn left_out_note(result: &serde_json::Value) -> Option<String> {
    let notes: Vec<String> = [
        too_large_note(result),
        result
            .get("files_rejected_note")
            .and_then(|note| note.as_str())
            .map(|note| note.trim_end_matches('.').to_string()),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!notes.is_empty()).then(|| notes.join("; "))
}

#[allow(dead_code)] // kept around for the unit tests at the bottom of this
                    // module; production code now uses a single tidy
                    // "Index update complete" line via finish_and_clear.
fn format_index_completion_message(result: &serde_json::Value) -> String {
    let files_indexed = result
        .get("files_indexed")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    let files_skipped = result
        .get("files_skipped")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    let files_compacted = result
        .get("files_compacted")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    let files_deferred = result
        .get("files_deferred")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);

    // When the message branch already produces a parenthesized summary
    // we suppress the notes-appendage below so we don't double-render
    // the deferred count.
    let mut suppress_notes_paren = false;

    let mut message = match result
        .get("message")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
    {
        "No files to index" => format!("{} No indexable files found", CHECK),
        "All files unchanged" => {
            let mut parts = vec![format!(
                "{} file{} unchanged",
                files_skipped,
                if files_skipped == 1 { "" } else { "s" }
            )];
            if files_compacted > 0 {
                parts.push(format!(
                    "{} large file{} compacted for upload",
                    files_compacted,
                    if files_compacted == 1 { "" } else { "s" }
                ));
            }
            if files_deferred > 0 {
                parts.push(format!(
                    "{} oversized file{} deferred",
                    files_deferred,
                    if files_deferred == 1 { "" } else { "s" }
                ));
            }
            suppress_notes_paren = true;
            format!(
                "{} Index is already up to date ({})",
                CHECK,
                parts.join(", ")
            )
        }
        // The default "X files indexed" wording reads as failure when X=0
        // even though nothing went wrong (everything was dedup'd). Lead
        // with "up to date" when nothing was newly indexed and there are
        // skipped files to point at, otherwise keep the "indexed N" phrasing.
        _ => {
            if files_indexed == 0 && files_skipped > 0 {
                format!(
                    "{} Index is up to date: {} file{} unchanged",
                    CHECK,
                    files_skipped,
                    if files_skipped == 1 { "" } else { "s" }
                )
            } else if files_skipped > 0 {
                format!(
                    "{} Index update complete: {} newly indexed, {} unchanged",
                    CHECK, files_indexed, files_skipped
                )
            } else {
                format!(
                    "{} Index update complete: {} file{} indexed",
                    CHECK,
                    files_indexed,
                    if files_indexed == 1 { "" } else { "s" }
                )
            }
        }
    };

    if !suppress_notes_paren {
        let mut notes = Vec::new();
        if files_compacted > 0 {
            notes.push(format!(
                "{} large file{} compacted for upload",
                files_compacted,
                if files_compacted == 1 { "" } else { "s" }
            ));
        }
        if files_deferred > 0 {
            notes.push(format!(
                "{} oversized file{} deferred",
                files_deferred,
                if files_deferred == 1 { "" } else { "s" }
            ));
        }
        if !notes.is_empty() {
            message.push_str(&format!(" ({})", notes.join(", ")));
        }
    }

    message
}

/// Index a project in the background (no progress bar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundIndexOutcome {
    pub files_indexed: usize,
    pub pending_jobs: usize,
    pub committed: bool,
    pub scan_complete: bool,
    pub files_deferred: usize,
    /// Files over 5 MiB, which are never indexed.
    pub files_too_large: usize,
    /// Files the server could not index; sent again when they change.
    pub files_rejected: usize,
}

pub async fn index_project_background(
    client: &ContextStreamClient,
    path: &std::path::Path,
    workspace_id: Option<&String>,
    pre_resolved_project_id: Option<uuid::Uuid>,
    include_media: bool,
    force: bool,
) -> Result<BackgroundIndexOutcome> {
    let project_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");

    let project_id = if let Some(pid) = pre_resolved_project_id {
        pid
    } else {
        let ws_id = workspace_id.and_then(|s| uuid::Uuid::parse_str(s).ok());
        // Reuse requires a pre-resolved UUID backed by explicit selection or a
        // validated checkout binding; a folder-name collision is insufficient.
        let repository_url = checkout_repository_identity(path)?
            .as_ref()
            .map(mcp_session::RepositoryRemoteIdentity::canonical_https_url);
        client
            .create_project_for_folder(project_name, None, ws_id, repository_url.as_deref(), path)
            .await?
            .id
    };
    // A person's own run asks the server even while automatic indexing is held
    // for credits (mcp_client::credit_hold): their credits may be back, and an
    // accepted ingest clears the hold.
    mcp_client::credit_hold::allow_recheck(project_id);
    let result = client
        .ingest_local(IngestLocalParams {
            path: path.to_string_lossy().to_string(),
            workspace_id: workspace_id.and_then(|value| uuid::Uuid::parse_str(value).ok()),
            project_id: Some(project_id),
            force: Some(force),
            generate_editor_rules: None,
            include_media: Some(include_media),
            max_files: None,
            background: Some(true),
            origin: background_worker_origin(),
            reroot: None,
            rebuild_unchanged: None,
        })
        .await?;

    let files_indexed = result
        .get("files_indexed")
        .and_then(|value| value.as_i64())
        .unwrap_or(0)
        .max(0) as usize;
    let pending_jobs = result
        .get("pending_jobs")
        .and_then(|value| value.as_i64())
        .unwrap_or(0)
        .max(0) as usize;
    let files_deferred = result
        .get("files_deferred")
        .and_then(|value| value.as_i64())
        .unwrap_or(0)
        .max(0) as usize;
    Ok(BackgroundIndexOutcome {
        files_indexed,
        pending_jobs,
        committed: ContextStreamClient::ingest_result_committed(&result),
        scan_complete: ContextStreamClient::ingest_scan_complete(&result),
        files_deferred,
        files_too_large: result
            .get("files_too_large")
            .and_then(|value| value.as_i64())
            .unwrap_or(0)
            .max(0) as usize,
        files_rejected: result
            .get("files_rejected")
            .and_then(|value| value.as_i64())
            .unwrap_or(0)
            .max(0) as usize,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
struct SetupIngestJobProgress {
    status: String,
    phase: String,
    files_total: usize,
    files_processed: usize,
    #[allow(dead_code)]
    error_message: Option<String>,
}

#[cfg_attr(not(test), allow(dead_code))]
fn parse_setup_ingest_job_progress(
    job_id: uuid::Uuid,
    progress_value: &serde_json::Value,
    fallback_file_count: usize,
) -> SetupIngestJobProgress {
    let status = progress_value
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let phase = progress_value
        .get("phase")
        .and_then(|v| v.as_str())
        .unwrap_or(status.as_str())
        .to_string();

    let files_total = progress_value
        .get("files_total")
        .and_then(|v| v.as_u64())
        .map(|value| value as usize)
        .unwrap_or(fallback_file_count);
    let files_processed = progress_value
        .get("files_processed")
        .and_then(|v| v.as_u64())
        .map(|value| value as usize)
        .unwrap_or_else(|| {
            if matches!(status.as_str(), "completed" | "failed") {
                files_total
            } else {
                0
            }
        });
    let error_message = progress_value
        .get("error_message")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            if status == "failed" {
                Some(format!("ingest job {} failed during {}", job_id, phase))
            } else {
                None
            }
        });

    SetupIngestJobProgress {
        status,
        phase,
        files_total,
        files_processed,
        error_message,
    }
}

/// Why `setup --yes` stopped at the key check. The key may come from
/// CONTEXTSTREAM_API_KEY as well as from saved credentials, so the message
/// says "the API key". The installation identity is already written by then,
/// so "nothing was changed" was not quite true (#338). Offline, a timeout, a
/// 5xx or a rate limit says nothing about the key; only a refusal does (#248).
fn unattended_key_check_failure(error: &mcp_types::Error, api_url: &str) -> anyhow::Error {
    if let Some(refusal) = error.tls_refusal(api_url) {
        anyhow::anyhow!(
            "Could not verify the API key: {refusal}. {} No editor or saved credential was changed.",
            mcp_types::error::TLS_HINT
        )
    } else if error.is_retryable() {
        anyhow::anyhow!(
            "Could not verify the API key: {api_url} did not answer ({error}). Check the \
             connection and re-run; no editor or saved credential was changed."
        )
    } else if matches!(error, mcp_types::Error::Http { status: 401, .. }) {
        anyhow::anyhow!(
            "ContextStream did not accept the API key ({error}): it is invalid, expired or \
             revoked. Set a valid CONTEXTSTREAM_API_KEY, save one with `contextstream-mcp \
             configure --api-key-stdin`, or run `contextstream-mcp setup` interactively."
        )
    } else {
        anyhow::anyhow!(
            "The API key could not be checked ({error}); run `contextstream-mcp setup` \
             interactively."
        )
    }
}

#[cfg(test)]
mod tests {
    /// `setup` (with `--yes` too), one of the scans that wait for a ready
    /// index, starts its worker as the selection catch-up only for an index
    /// awaiting it: not for a folder with no index, nor for one written under
    /// the current selection.
    #[cfg(unix)]
    #[test]
    fn setup_hands_its_worker_the_catch_up_only_for_an_index_awaiting_it() {
        const CHILD: &str = "SETUP_SELECTION_CATCH_UP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "setup::tests::setup_hands_its_worker_the_catch_up_only_for_an_index_awaiting_it",
                    "--nocapture",
                ])
                .env("HOME", home.path())
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let home = dirs::home_dir().unwrap();
        let folder = home.join("checkout");
        std::fs::create_dir_all(&folder).unwrap();
        let folder = std::fs::canonicalize(folder).unwrap();
        let project_id = uuid::Uuid::new_v4();
        assert!(!super::setup_index_selection_catch_up(&folder), "no index");

        // An index an older file selection wrote, a moment ago.
        mcp_client::ContextStreamClient::write_index_status(&folder.to_string_lossy(), project_id);
        assert!(super::setup_index_selection_catch_up(&folder));

        // The same index, written under the current selection.
        let registry = home.join(".contextstream").join("indexed-projects.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
        for entry in state["projects"].as_object_mut().unwrap().values_mut() {
            entry["selection_epoch"] =
                serde_json::json!(mcp_client::client::LOCAL_INDEX_SELECTION_EPOCH);
        }
        std::fs::write(&registry, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(!super::setup_index_selection_catch_up(&folder));
    }

    /// The background index worker runs as the selection catch-up when the
    /// process that started it (the hook for hosted MCP, or `setup`) set the
    /// variable, and as the ordinary refresh otherwise.
    #[test]
    fn the_background_worker_runs_as_the_catch_up_only_when_asked() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os(crate::SELECTION_CATCH_UP_ENV);
        std::env::remove_var(crate::SELECTION_CATCH_UP_ENV);
        assert_eq!(super::background_worker_origin(), None);
        std::env::set_var(crate::SELECTION_CATCH_UP_ENV, "1");
        let asked = super::background_worker_origin();
        match previous {
            Some(value) => std::env::set_var(crate::SELECTION_CATCH_UP_ENV, value),
            None => std::env::remove_var(crate::SELECTION_CATCH_UP_ENV),
        }
        assert_eq!(
            asked.as_deref(),
            Some(mcp_client::client::SELECTION_CATCH_UP_ORIGIN)
        );
    }

    #[test]
    fn local_repo_snapshot_summarizes_source_files_and_languages() {
        use super::local_repo_snapshot;
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(local_repo_snapshot(dir.path()), None);
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("src/app.ts"), "export const x = 1;\n").unwrap();
        let snap = local_repo_snapshot(dir.path()).expect("snapshot");
        assert!(snap.contains("2 source files"), "{snap}");
        assert!(snap.contains("Rust"), "{snap}");
        assert!(snap.contains("TypeScript/JS"), "{snap}");
        assert!(
            snap.contains("MachineStream ready (83 free min/mo)"),
            "{snap}"
        );
    }

    // mcp-server#348: `index` typed while setup's background index is still
    // sending said "Validation error: ingest already in progress ... coalesced"
    // with a raw project id, and exited 1. It says what is happening instead.
    #[test]
    fn already_running_note_says_nothing_needs_retrying_and_how_far_it_has_come() {
        use super::already_running_note;
        let plain = already_running_note(None);
        assert!(plain.contains("already indexing this project"), "{plain}");
        assert!(plain.contains("nothing to retry"), "{plain}");
        assert!(
            !plain.contains("Validation") && !plain.contains("coalesced"),
            "{plain}"
        );
        assert!(
            plain.ends_with("nothing to retry"),
            "no progress, no brackets: {plain}"
        );
        let far = already_running_note(Some((1820, 3001)));
        assert!(
            far.ends_with("(1820 of 3001 files indexed so far)"),
            "{far}"
        );
        // A total of 0 is not progress.
        assert_eq!(already_running_note(Some((0, 0))), plain);
    }

    #[test]
    fn too_large_note_names_what_an_index_run_left_out() {
        use super::too_large_note;
        use serde_json::json;
        assert_eq!(too_large_note(&json!({})), None);
        assert_eq!(too_large_note(&json!({"files_too_large": 0})), None);
        assert_eq!(
            too_large_note(&json!({
                "files_too_large": 1,
                "files_too_large_examples": ["big.txt"]
            }))
            .as_deref(),
            Some("1 file over 5 MiB is not indexed, so searches do not cover it: big.txt")
        );
        assert_eq!(
            too_large_note(&json!({
                "files_too_large": 7,
                "files_too_large_examples": ["a", "b", "c", "d", "e"]
            }))
            .as_deref(),
            Some("7 files over 5 MiB are not indexed, so searches do not cover them: a, b, c, d, e and 2 more")
        );
        // A count with no names (an older client's result shape) still says it.
        assert_eq!(
            too_large_note(&json!({"files_too_large": 2})).as_deref(),
            Some("2 files over 5 MiB are not indexed, so searches do not cover them")
        );
    }

    #[test]
    fn left_out_note_names_files_the_server_could_not_index() {
        use super::left_out_note;
        use serde_json::json;
        assert_eq!(left_out_note(&json!({"files_too_large": 0})), None);
        let mut result = json!({
            "files_too_large": 1,
            "files_too_large_examples": ["big.txt"]
        });
        mcp_client::rejected_files::add_rejected_fields(
            &mut result,
            &[mcp_client::rejected_files::RejectedFile {
                path: "src/table.rs".into(),
                reason: mcp_client::rejected_files::reason_in_plain_words(
                    Some("22001"),
                    Some(&json!({"type": "character varying", "length": 50, "column": "language"})),
                ),
            }],
            0,
            &[],
        );
        assert_eq!(
            left_out_note(&result).as_deref(),
            Some("1 file over 5 MiB is not indexed, so searches do not cover it: big.txt; 1 file could not be indexed, so searches do not cover it: src/table.rs (a value is too long for a 50-character field). It is sent again when it changes")
        );
    }

    // #338
    #[test]
    fn unattended_setup_names_the_api_key_and_what_was_left_alone() {
        let url = "http://127.0.0.1:9";
        let offline = super::unattended_key_check_failure(
            &mcp_types::Error::Network("Connection failed: refused".into()),
            url,
        )
        .to_string();
        assert!(
            offline.starts_with("Could not verify the API key: http://127.0.0.1:9 did not answer"),
            "{offline}"
        );
        assert!(
            offline.contains("no editor or saved credential was changed"),
            "{offline}"
        );
        assert!(!offline.contains("saved credentials"), "{offline}");

        let refused =
            super::unattended_key_check_failure(&mcp_types::Error::http(401, "Unauthorized"), url)
                .to_string();
        assert!(
            refused.starts_with("ContextStream did not accept the API key"),
            "{refused}"
        );
        assert!(refused.contains("CONTEXTSTREAM_API_KEY"), "{refused}");
        assert!(
            !refused.contains("Saved credentials are invalid"),
            "{refused}"
        );

        let other =
            super::unattended_key_check_failure(&mcp_types::Error::http(403, "Forbidden"), url)
                .to_string();
        assert!(
            other.starts_with("The API key could not be checked"),
            "{other}"
        );
    }

    use super::{
        ambiguous_workspace_message, canonical_checkout_root, classify_project_workspace,
        data_collection_disclosure, editor_needs_managed_helper, format_index_completion_message,
        format_setup_repair_command, linked_project_name_matches_checkout, local_mcp_allowed,
        local_mcp_override_allowed_from_env_value, no_target_editors_message,
        parse_setup_ingest_job_progress, parse_setup_transport_preference,
        project_workspace_is_verified, read_setup_transport_marker,
        read_setup_transport_marker_result, require_project_workspace_ownership,
        resolve_hook_refresh_editors, resolve_hook_refresh_editors_from, resolve_setup_editors,
        resolve_setup_editors_from, resolve_setup_project_path, sanitize_index_error,
        select_project_for_current_directory, setup_completion_evidence, setup_index_choices,
        setup_path_has_project_content_files, setup_path_is_project_candidate,
        setup_teaching_contracts, setup_transport_marker_path, targets_need_hosted_sync_bridge,
        targets_need_managed_helper, validate_editor_scope, write_setup_transport_marker,
        SetupCompletionState, SetupTransportPreference, WorkspaceInfo, WorkspaceOwnershipEvidence,
        ENV_ALLOW_LOCAL_MCP,
    };
    use crate::setup::editors::Editor;
    use std::path::Path;

    #[test]
    fn status_lines_carry_the_cli_margin() {
        let check = format!("{}Hooks updated", super::CHECK);
        assert!(check.starts_with(super::ui::GUTTER), "{check:?}");
        assert!(super::info_label().starts_with(super::ui::GUTTER));
    }

    #[test]
    fn dry_run_status_lines_say_what_would_change_instead_of_claiming_it() {
        super::safe_edit::set_dry_run(true);
        let planned = super::change_line(
            "Hooks updated for Claude Code",
            "Hooks would be updated for Claude Code",
        );
        super::safe_edit::set_dry_run(false);
        let done = super::change_line(
            "Hooks updated for Claude Code",
            "Hooks would be updated for Claude Code",
        );
        assert!(
            planned.contains("Hooks would be updated for Claude Code"),
            "{planned}"
        );
        assert!(!planned.contains("Hooks updated"), "{planned}");
        assert!(done.contains("Hooks updated for Claude Code"), "{done}");
        assert_ne!(planned, done);
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn format_setup_repair_command_omits_managed_editor_list_and_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let twelve = Editor::selectable();
        assert_eq!(
            format_setup_repair_command(&twelve, true, Some(dir.path()), true),
            "contextstream-mcp doctor --repair"
        );
        assert_eq!(
            format_setup_repair_command(&twelve, false, Some(dir.path()), true),
            "contextstream-mcp doctor --repair"
        );
        assert_eq!(
            format_setup_repair_command(
                &[Editor::ClaudeCode, Editor::Codex],
                true,
                Some(dir.path()),
                false
            ),
            "contextstream-mcp doctor --repair --editors claude,codex"
        );
    }

    /// `setup --yes` on a multi-workspace account must say how to choose one
    /// non-interactively (issue #106), not only point at the interactive wizard.
    #[test]
    fn ambiguous_workspace_message_lists_choices_and_the_non_interactive_selectors() {
        let message = ambiguous_workspace_message(
            [
                (
                    "11111111-1111-1111-1111-111111111111".to_string(),
                    "Personal",
                ),
                ("22222222-2222-2222-2222-222222222222".to_string(), "Team"),
            ]
            .into_iter(),
        );
        assert!(message.contains("your account has 2:"), "{message}");
        assert!(
            message.contains("11111111-1111-1111-1111-111111111111  Personal"),
            "{message}"
        );
        assert!(
            message.contains("22222222-2222-2222-2222-222222222222  Team"),
            "{message}"
        );
        assert!(message.contains("--workspace-id <UUID>"), "{message}");
        assert!(message.contains("CONTEXTSTREAM_WORKSPACE_ID"), "{message}");
    }

    #[test]
    fn setup_disclosure_names_enabled_defaults_fields_and_opt_outs() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous_transcripts = std::env::var("CONTEXTSTREAM_TRANSCRIPTS_ENABLED").ok();
        let previous_hook_transcripts =
            std::env::var("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED").ok();
        let previous_git_capture = std::env::var("CONTEXTSTREAM_GIT_CAPTURE").ok();
        let others = [
            "CONTEXTSTREAM_ACTIVATION_EVENTS",
            "CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION",
            "CONTEXTSTREAM_MID_RUN_NOTICES",
            "CONTEXTSTREAM_REMINDER_ENABLED",
        ]
        .map(|name| (name, std::env::var(name).ok()));
        std::env::remove_var("CONTEXTSTREAM_TRANSCRIPTS_ENABLED");
        std::env::remove_var("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED");
        std::env::remove_var("CONTEXTSTREAM_GIT_CAPTURE");
        for (name, _) in &others {
            std::env::remove_var(name);
        }

        let disclosure = data_collection_disclosure(true);
        assert!(disclosure.contains("Transcript exchange saving default: true"));
        assert!(disclosure.contains("Hook transcript saving default: true"));
        assert!(disclosure.contains("matched source files are sent"));
        assert!(disclosure.contains("a random machine ID (no hostname or local path)"));
        assert!(disclosure.contains("256-character redacted commit subject"));
        assert!(disclosure
            .contains("Absolute paths, commit bodies, and author name/email are not sent"));
        assert!(disclosure.contains("CONTEXTSTREAM_GIT_CAPTURE=off"));
        assert!(disclosure.contains("delete(action=\"project.purge\")"));
        // Everything the server sends on its own is disclosed, with its opt-out.
        assert!(disclosure.contains("Usage metadata default: true"));
        assert!(disclosure.contains("Requests to ContextStream carry a random installation ID"));
        assert!(disclosure.contains("which ContextStream rule they applied to a tool call"));
        assert!(disclosure.contains("CONTEXTSTREAM_ACTIVATION_EVENTS=off"));
        assert!(disclosure.contains("Coordination notices default: true"));
        assert!(disclosure.contains("the folder path"));
        assert!(disclosure.contains("500-character task summary"));
        assert!(disclosure.contains("CONTEXTSTREAM_MID_RUN_NOTICES=0"));

        for (name, previous) in [
            ("CONTEXTSTREAM_TRANSCRIPTS_ENABLED", previous_transcripts),
            (
                "CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED",
                previous_hook_transcripts,
            ),
            ("CONTEXTSTREAM_GIT_CAPTURE", previous_git_capture),
        ]
        .into_iter()
        .chain(others)
        {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn setup_disclosure_reports_the_usage_metadata_and_notice_switches_as_off_when_they_are() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let names = [
            "CONTEXTSTREAM_ACTIVATION_EVENTS",
            "CONTEXTSTREAM_MID_RUN_NOTICES",
        ];
        let previous = names.map(|name| std::env::var(name).ok());
        std::env::set_var("CONTEXTSTREAM_ACTIVATION_EVENTS", "off");
        std::env::set_var("CONTEXTSTREAM_MID_RUN_NOTICES", "0");

        let disclosure = data_collection_disclosure(true);
        assert!(disclosure.contains("Usage metadata default: false"));
        assert!(disclosure.contains("Coordination notices default: false"));

        for (name, previous) in names.into_iter().zip(previous) {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn repos_that_still_carry_managed_git_hooks_are_found_once_and_can_be_cleaned() {
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let init = |name: &str| {
            let path = temp.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success());
            path
        };
        let hooked = init("hooked");
        let plain = init("plain");
        let not_a_repo = temp.path().join("not-a-repo");
        std::fs::create_dir_all(&not_a_repo).unwrap();
        std::fs::create_dir_all(hooked.join("src")).unwrap();
        super::git_hooks::install_git_hooks(&hooked).expect("install");

        let folders: Vec<String> = [
            &hooked,
            &hooked.join("src"),
            &plain,
            &not_a_repo,
            &temp.path().join("gone"),
        ]
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect();
        let found = super::repos_with_managed_git_hooks(&folders);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            std::fs::canonicalize(&found[0]).unwrap(),
            std::fs::canonicalize(&hooked).unwrap()
        );

        let message = super::git_hooks_remain_message(&found);
        assert!(message.contains("remain in 1 repository"), "{message}");
        assert!(message.contains("uninstall --all-git-hooks"), "{message}");
        assert!(
            message.contains("git-hooks --uninstall --path"),
            "{message}"
        );

        super::git_hooks::uninstall_git_hooks(&found[0]).expect("uninstall");
        assert!(super::repos_with_managed_git_hooks(&folders).is_empty());
    }

    #[test]
    fn the_hooks_remain_message_lists_a_few_repos_and_counts_the_rest() {
        let repos: Vec<std::path::PathBuf> = (0..7)
            .map(|i| std::path::PathBuf::from(format!("/work/r{i}")))
            .collect();
        let message = super::git_hooks_remain_message(&repos);
        assert!(message.contains("remain in 7 repositories"), "{message}");
        assert!(message.contains("/work/r0") && message.contains("/work/r4"));
        assert!(!message.contains("/work/r5"), "{message}");
        assert!(message.contains("and 2 more"), "{message}");
    }

    #[test]
    fn no_editors_messages_say_what_to_do_next() {
        // Nothing installed: `setup` could not choose anything, so it is not the hint.
        let found_none = no_target_editors_message(false);
        assert!(found_none.contains("--editors <id>"), "{found_none}");
        assert!(
            found_none.contains("contextstream-mcp clients"),
            "{found_none}"
        );
    }

    #[test]
    fn rules_only_editors_do_not_require_a_helper_or_hosted_bridge() {
        assert!(!editor_needs_managed_helper(&Editor::Aider));
        assert!(!targets_need_managed_helper(&[Editor::Aider]));
        assert!(!targets_need_hosted_sync_bridge(&[Editor::Aider], true));

        assert!(editor_needs_managed_helper(&Editor::Codex));
        assert!(targets_need_managed_helper(&[Editor::Aider, Editor::Codex]));
        assert!(targets_need_hosted_sync_bridge(
            &[Editor::Aider, Editor::Codex],
            true
        ));
        assert!(!targets_need_hosted_sync_bridge(
            &[Editor::Aider, Editor::Codex],
            false
        ));

        assert!(editor_needs_managed_helper(&Editor::ClaudeCode));
        assert!(targets_need_hosted_sync_bridge(&[Editor::ClaudeCode], true));
    }

    #[test]
    fn setup_accepts_empty_folders_but_never_home_or_root() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        let empty = temp.path().join("empty");
        let metadata_only = temp.path().join("metadata-only");
        let regular_file = temp.path().join("not-a-folder");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(project.join("src")).expect("create project");
        std::fs::create_dir_all(&empty).expect("create empty directory");
        std::fs::create_dir_all(&metadata_only).expect("create metadata-only directory");
        std::fs::write(metadata_only.join(".gitkeep"), "").expect("seed ignored metadata");
        std::fs::write(&regular_file, "not a directory\n").expect("seed regular file");
        std::fs::write(project.join("src/lib.rs"), "pub fn indexed() {}\n")
            .expect("seed project source");

        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);

        assert!(!setup_path_is_project_candidate(&home));
        assert!(!setup_path_is_project_candidate(Path::new("/")));
        assert!(!setup_path_is_project_candidate(&regular_file));
        #[cfg(unix)]
        {
            let home_alias = temp.path().join("home-alias");
            std::os::unix::fs::symlink(&home, &home_alias).expect("home symlink");
            assert!(!setup_path_is_project_candidate(&home_alias));
            assert!(resolve_setup_project_path(&project, Some(&home_alias), false).is_err());
        }
        assert!(setup_path_is_project_candidate(&empty));
        assert!(setup_path_is_project_candidate(&metadata_only));
        assert!(setup_path_is_project_candidate(&project));
        assert!(!setup_path_has_project_content_files(&empty, false));
        assert!(!setup_path_has_project_content_files(&metadata_only, false));
        assert_eq!(
            resolve_setup_project_path(&home, None, false).expect("home should be a partial scope"),
            None
        );
        assert_eq!(
            resolve_setup_project_path(temp.path(), Some(Path::new("project")), false)
                .expect("relative explicit project"),
            Some(project.canonicalize().expect("canonical project"))
        );
        assert_eq!(
            resolve_setup_project_path(&empty, None, false).expect("empty cwd project"),
            Some(empty.canonicalize().expect("canonical empty project"))
        );
        assert_eq!(
            resolve_setup_project_path(temp.path(), Some(Path::new("empty")), false)
                .expect("explicit empty project"),
            Some(empty.canonicalize().expect("canonical empty project"))
        );
        assert!(resolve_setup_project_path(&project, Some(&home), false).is_err());
        assert!(resolve_setup_project_path(&project, Some(&project), true).is_err());

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn setup_completion_states_require_exact_evidence() {
        let state = |configured,
                     mcp_editors,
                     project_path,
                     project,
                     binding,
                     index,
                     awaiting_first_files,
                     doctor,
                     account_only,
                     dry_run| {
            setup_completion_evidence(
                configured,
                mcp_editors,
                project_path,
                project,
                binding,
                index,
                awaiting_first_files,
                doctor,
                account_only,
                dry_run,
            )
            .state
        };

        assert_eq!(
            state(1, 1, true, true, true, true, false, true, false, true),
            SetupCompletionState::DryRunPreview
        );
        assert_eq!(
            state(0, 0, true, true, true, true, false, true, false, false),
            SetupCompletionState::NoClientConfigured
        );
        assert_eq!(
            state(1, 0, true, true, true, true, false, false, false, false),
            SetupCompletionState::RepairRequired
        );
        assert_eq!(
            state(1, 0, true, true, true, true, false, true, false, false),
            SetupCompletionState::RulesOnlyReady
        );
        assert_eq!(
            state(1, 1, false, false, false, false, false, true, true, false),
            SetupCompletionState::AccountOnly
        );
        for incomplete in [
            state(1, 1, false, false, false, false, false, true, false, false),
            state(1, 1, true, false, false, false, false, true, false, false),
            state(1, 1, true, true, false, false, false, true, false, false),
        ] {
            assert_eq!(incomplete, SetupCompletionState::ProjectRequired);
        }
        assert_eq!(
            state(1, 1, true, true, true, false, false, true, false, false),
            SetupCompletionState::IndexRequired
        );
        let waiting =
            setup_completion_evidence(1, 1, true, true, true, false, true, true, false, false);
        assert_eq!(waiting.state, SetupCompletionState::RestartRequired);
        assert!(waiting.awaiting_first_files);
        assert!(!waiting.index_started);

        let complete =
            setup_completion_evidence(1, 1, true, true, true, true, false, true, false, false);
        assert_eq!(complete.state, SetupCompletionState::RestartRequired);
        assert_eq!(complete.mcp_editor_count, 1);
        assert!(
            !complete.runtime_connected,
            "installer evidence must never fabricate a runtime handshake"
        );
    }

    #[test]
    fn hook_refresh_prefers_explicit_editor_list() {
        let (editors, provenance) = resolve_hook_refresh_editors_from(
            Some(&[Editor::Codex]),
            false,
            &ids(&["claude", "cursor"]),
            true,
            || panic!("detection must not run when an explicit list is given"),
        );

        assert_eq!(editors, vec![Editor::Codex]);
        assert_eq!(provenance, "requested");
    }

    #[test]
    fn explicit_editor_scope_ignores_malformed_historical_selection() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());
        let state_dir = temp.path().join(".contextstream");
        std::fs::create_dir_all(&state_dir).expect("create state dir");
        std::fs::write(state_dir.join("installation.json"), "{not valid json")
            .expect("seed malformed state");

        let result = resolve_hook_refresh_editors(Some(&[Editor::Codex, Editor::Codex]), false);

        if let Some(home) = previous_home {
            std::env::set_var("HOME", home);
        } else {
            std::env::remove_var("HOME");
        }

        let (editors, provenance) = result.expect("explicit scope must not read historical state");
        assert_eq!(editors, vec![Editor::Codex]);
        assert_eq!(provenance, "requested");
    }

    #[test]
    fn refresh_scope_validation_rejects_unknown_values() {
        assert!(validate_editor_scope("global", "test").is_ok());
        assert!(validate_editor_scope("project", "test").is_ok());
        assert!(validate_editor_scope("all", "test").is_ok());
        let error = validate_editor_scope("globla", "test")
            .expect_err("a misspelled scope must not become a silent no-op");
        assert!(error.to_string().contains("Unknown scope 'globla'"));
    }

    #[test]
    fn hook_refresh_uses_setup_selection_over_detection() {
        let (editors, provenance) =
            resolve_hook_refresh_editors_from(None, false, &ids(&["codex"]), true, || {
                panic!("detection must not run when setup recorded a selection")
            });

        // Claude Code is installed on this machine but was never selected, so
        // it must not appear here — this is the reported support bug.
        assert_eq!(editors, vec![Editor::Codex]);
        assert!(!editors.contains(&Editor::ClaudeCode));
        assert_eq!(provenance, "configured by setup");
    }

    #[test]
    fn hook_refresh_without_selection_is_a_noop_when_only_configured() {
        let (editors, _) = resolve_hook_refresh_editors_from(None, true, &[], false, || {
            panic!("detection must not run in only-configured mode")
        });

        assert!(
            editors.is_empty(),
            "unattended refresh must not enroll editors on its own"
        );
    }

    #[test]
    fn hook_refresh_falls_back_to_detection_for_legacy_installs() {
        let (editors, provenance) =
            resolve_hook_refresh_editors_from(None, false, &[], false, || {
                vec![Editor::Cursor, Editor::Cursor]
            });

        assert_eq!(editors, vec![Editor::Cursor]);
        assert_eq!(provenance, "detected");
    }

    #[test]
    fn explicitly_empty_setup_selection_never_falls_back_to_detection() {
        let (editors, provenance) =
            resolve_hook_refresh_editors_from(None, false, &[], true, || {
                panic!("detection must not run after setup recorded an empty selection")
            });

        assert!(editors.is_empty());
        assert_eq!(provenance, "configured by setup");
    }

    /// The reported support scenario, generalised: a user who selected only
    /// Codex must not have Claude Code touched by *any* refresh command —
    /// hooks, rules, MCP configs, or the hosted-remote migration. Rules files
    /// matter as much as hooks here: CLAUDE.md is injected into every session.
    #[test]
    fn no_refresh_command_touches_an_unselected_editor() {
        let configured = ids(&["codex"]);

        for only_configured in [false, true] {
            let (editors, _) =
                resolve_hook_refresh_editors_from(None, only_configured, &configured, true, || {
                    panic!("detection must not run when setup recorded a selection")
                });

            assert!(
                !editors.contains(&Editor::ClaudeCode),
                "Claude Code leaked into the target set (only_configured={only_configured})"
            );
            assert_eq!(editors, vec![Editor::Codex]);
        }
    }

    #[test]
    fn explicit_list_can_narrow_below_the_recorded_selection() {
        let (editors, provenance) = resolve_hook_refresh_editors_from(
            Some(&[Editor::Cursor]),
            false,
            &ids(&["claude", "cursor", "codex"]),
            true,
            Vec::new,
        );

        assert_eq!(editors, vec![Editor::Cursor]);
        assert_eq!(provenance, "requested");
    }

    #[test]
    fn no_target_message_distinguishes_the_two_cases() {
        assert!(no_target_editors_message(true).contains("contextstream-mcp setup"));
        assert!(!no_target_editors_message(false).contains("contextstream-mcp setup"));
    }

    #[test]
    fn onboarding_uses_the_shared_versioned_contract_for_each_selected_editor() {
        let contracts =
            setup_teaching_contracts(&[Editor::ClaudeCode, Editor::Codex, Editor::Aider]);
        assert_eq!(contracts.len(), 3);
        assert!(contracts
            .iter()
            .all(|contract| contract.teaching_version == mcp_types::HARNESS_TEACHING_VERSION));
        assert_eq!(
            contracts[0].harness_id,
            Some(mcp_types::HarnessId::ClaudeCode)
        );
        assert_eq!(contracts[1].harness_id, Some(mcp_types::HarnessId::Codex));
        assert_eq!(contracts[2].harness_id, Some(mcp_types::HarnessId::Aider));
        assert!(contracts[2]
            .delivery_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("no native ContextStream MCP")));
    }

    #[test]
    fn hook_refresh_ignores_unknown_configured_ids() {
        let (editors, _) =
            resolve_hook_refresh_editors_from(None, true, &ids(&["not-an-editor"]), true, Vec::new);

        assert!(editors.is_empty());
    }

    #[test]
    fn setup_reuses_saved_configured_clients_when_editors_flag_is_omitted() {
        let (editors, provenance) =
            resolve_setup_editors_from(None, &ids(&["claude", "codex"]), || {
                panic!("detection must not drop previously configured editors")
            });

        assert_eq!(editors, vec![Editor::ClaudeCode, Editor::Codex]);
        assert_eq!(provenance, "configured by setup");
    }

    #[test]
    fn setup_falls_back_to_detection_when_no_configured_clients_exist() {
        let (editors, provenance) =
            resolve_setup_editors_from(None, &[], || vec![Editor::ClaudeCode, Editor::ClaudeCode]);

        assert_eq!(editors, vec![Editor::ClaudeCode]);
        assert_eq!(provenance, "detected");
    }

    #[test]
    fn setup_explicit_editors_override_saved_selection_and_ignore_malformed_state() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());
        let state_dir = temp.path().join(".contextstream");
        std::fs::create_dir_all(&state_dir).expect("create state dir");
        std::fs::write(state_dir.join("installation.json"), "{not valid json")
            .expect("seed malformed state");

        let result = resolve_setup_editors(Some(&[Editor::Codex, Editor::Codex]));

        if let Some(home) = previous_home {
            std::env::set_var("HOME", home);
        } else {
            std::env::remove_var("HOME");
        }

        let (editors, provenance) = result.expect("explicit --editors must not read broken state");
        assert_eq!(editors, vec![Editor::Codex]);
        assert_eq!(provenance, "requested");
    }
    use crate::env_test_mutex;
    use mcp_client::ContextStreamClient;
    use mcp_types::Config;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn project_workspace_verification_requires_positive_exact_ownership() {
        let expected = Uuid::new_v4();

        assert!(project_workspace_is_verified(Some(expected), expected));
        assert!(!project_workspace_is_verified(None, expected));
        assert!(!project_workspace_is_verified(
            Some(Uuid::new_v4()),
            expected
        ));
    }

    #[test]
    fn workspace_evidence_separates_contradiction_from_silence() {
        let expected = Uuid::new_v4();

        assert_eq!(
            classify_project_workspace(Some(expected), expected),
            WorkspaceOwnershipEvidence::Attested
        );
        assert_eq!(
            classify_project_workspace(Some(Uuid::new_v4()), expected),
            WorkspaceOwnershipEvidence::Contradicted
        );
        // The case that made setup unsatisfiable against an API that never
        // serialized workspace_id: silence, not disproof.
        assert_eq!(
            classify_project_workspace(None, expected),
            WorkspaceOwnershipEvidence::Unattested
        );
    }

    /// Minimal stub API. Replies with `responses` in order, repeating the last
    /// entry, and counts how many requests actually arrived.
    async fn spawn_stub_api(responses: Vec<(u16, String)>) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().expect("listener addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let server_hits = Arc::clone(&hits);

        tokio::spawn(async move {
            let mut index = 0usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                server_hits.fetch_add(1, Ordering::SeqCst);

                let (status, body) = responses
                    .get(index)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or((200, "{}".to_string()));
                index += 1;

                let reason = if status == 200 { "OK" } else { "Error" };
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    reason,
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        (format!("http://{}", addr), hits)
    }

    fn project_listing(ids: &[Uuid]) -> String {
        let items: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({ "id": id, "name": "listed-project" }))
            .collect();
        serde_json::json!({
            "items": items,
            "page": 1,
            "per_page": 100,
            "total": items.len(),
            "has_next": false,
            "has_prev": false,
        })
        .to_string()
    }

    fn stub_client(api_url: String) -> ContextStreamClient {
        ContextStreamClient::new(Config {
            api_url,
            api_key: Some("test-key".to_string()),
            ..Config::default()
        })
    }

    #[tokio::test]
    async fn attested_ownership_is_accepted_without_a_listing_call() {
        let workspace = Uuid::new_v4();
        let project = Uuid::new_v4();
        let (api_url, hits) = spawn_stub_api(vec![(500, "{}".to_string())]).await;

        require_project_workspace_ownership(
            &stub_client(api_url),
            project,
            Some(workspace),
            workspace,
        )
        .await
        .expect("matching workspace is accepted");

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the fast path must not spend a request"
        );
    }

    #[tokio::test]
    async fn contradicted_ownership_is_refused_without_a_second_opinion() {
        let expected = Uuid::new_v4();
        let project = Uuid::new_v4();
        // Would confirm membership if consulted — it must not be.
        let (api_url, hits) = spawn_stub_api(vec![(200, project_listing(&[project]))]).await;

        let error = require_project_workspace_ownership(
            &stub_client(api_url),
            project,
            Some(Uuid::new_v4()),
            expected,
        )
        .await
        .expect_err("a different owner is a hard refusal");

        assert!(error.to_string().contains("belongs to workspace"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "a stated different owner must never be overridden by the listing"
        );
    }

    #[tokio::test]
    async fn unattested_ownership_is_confirmed_from_the_workspace_listing() {
        let workspace = Uuid::new_v4();
        let project = Uuid::new_v4();
        let (api_url, hits) = spawn_stub_api(vec![(
            200,
            project_listing(&[Uuid::new_v4(), project, Uuid::new_v4()]),
        )])
        .await;

        require_project_workspace_ownership(&stub_client(api_url), project, None, workspace)
            .await
            .expect("membership in the workspace listing proves ownership");

        assert!(
            hits.load(Ordering::SeqCst) >= 1,
            "the listing was consulted"
        );
    }

    #[tokio::test]
    async fn unattested_ownership_is_refused_when_absent_from_the_listing() {
        let workspace = Uuid::new_v4();
        let project = Uuid::new_v4();
        let (api_url, _hits) = spawn_stub_api(vec![
            (200, project_listing(&[Uuid::new_v4()])),
            (200, project_listing(&[])),
        ])
        .await;

        let error =
            require_project_workspace_ownership(&stub_client(api_url), project, None, workspace)
                .await
                .expect_err("a project outside the workspace is refused");

        assert!(error.to_string().contains("is not listed in workspace"));
    }

    #[tokio::test]
    async fn unattested_ownership_fails_closed_when_the_listing_errors() {
        let workspace = Uuid::new_v4();
        let project = Uuid::new_v4();
        let (api_url, _hits) = spawn_stub_api(vec![(500, "{}".to_string())]).await;

        let error =
            require_project_workspace_ownership(&stub_client(api_url), project, None, workspace)
                .await
                .expect_err("an unreachable API must never be read as permission");

        assert!(error.to_string().contains("Could not confirm"));
    }

    #[tokio::test]
    async fn project_selection_reads_past_a_server_clamped_page() {
        let workspace_id = Uuid::new_v4();
        let target_project_id = Uuid::new_v4();
        let first_page = (0..100).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        let (api_url, hits) = spawn_stub_api(vec![
            (200, project_listing(&first_page)),
            (200, project_listing(&[target_project_id])),
            (200, project_listing(&[])),
        ])
        .await;

        let temp = tempfile::tempdir().expect("tempdir");
        let checkout = temp.path().join("listed-project");
        let config_dir = checkout.join(".contextstream");
        std::fs::create_dir_all(&config_dir).expect("create checkout config dir");
        std::fs::write(
            config_dir.join("config.json"),
            serde_json::json!({
                "workspace_id": workspace_id,
                "workspace_name": "Engineering",
                "project_id": target_project_id,
                "project_name": "listed-project",
            })
            .to_string(),
        )
        .expect("write checkout binding");

        let workspace = WorkspaceInfo {
            id: workspace_id.to_string(),
            name: "Engineering".to_string(),
        };
        let selected = select_project_for_current_directory(
            &stub_client(api_url),
            &checkout,
            Some(&workspace),
            false,
            false,
            false,
        )
        .await
        .expect("project selection should page through the full workspace")
        .expect("the linked project on the second API page should be selected");

        assert_eq!(selected.id, target_project_id.to_string());
        assert_eq!(selected.name, "listed-project");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "selection must continue until the API returns an empty page"
        );
    }

    #[test]
    fn sibling_checkout_matching_reuses_canonical_worktree_project_and_skips_subpackages() {
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let main_repo = temp.path().join("myapp");
        std::fs::create_dir_all(&main_repo).expect("create main repo");
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "dev@example.test"][..],
            &["config", "user.name", "Dev"][..],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(&main_repo)
                .status()
                .expect("git init/config")
                .success());
        }
        std::fs::write(
            main_repo.join("README.md"),
            "# myapp
",
        )
        .expect("write readme");
        assert!(std::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&main_repo)
            .status()
            .expect("git add")
            .success());
        assert!(std::process::Command::new("git")
            .args(["commit", "-qm", "init"])
            .current_dir(&main_repo)
            .status()
            .expect("git commit")
            .success());

        // Mint the shared git-common-dir-v1 repository fingerprint in <main>/.git/contextstream/repository-id.
        let fingerprint = mcp_session::checkout_identity::ensure_checkout_fingerprint(
            &main_repo,
            mcp_session::CheckoutIdentityKind::Git,
        )
        .expect("mint git common-dir fingerprint");

        let worktree = temp.path().join("myapp-worktree");
        assert!(std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "-q",
                worktree.to_string_lossy().as_ref(),
                "-b",
                "feat/login",
            ])
            .current_dir(&main_repo)
            .status()
            .expect("git worktree add")
            .success());

        let ws_id = uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let canonical_id = uuid::Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
        let duplicate_wt_id =
            uuid::Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap();
        let subpkg_id = uuid::Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap();

        let subpkg_dir = main_repo.join("packages").join("web");
        std::fs::create_dir_all(&subpkg_dir).expect("create subpackage");
        let worktree_subpkg_dir = worktree.join("packages").join("mobile");
        std::fs::create_dir_all(&worktree_subpkg_dir).expect("create worktree subpackage");

        let old_worktree = temp.path().join("myapp-worktree-old");
        let mappings = serde_json::json!({
            "mappings": [
                {
                    "path": main_repo.canonicalize().unwrap().to_string_lossy(),
                    "workspace_id": ws_id.to_string(),
                    "project_id": canonical_id.to_string(),
                    "repository_fingerprint": fingerprint.as_str()
                },
                {
                    "path": old_worktree.to_string_lossy(),
                    "workspace_id": ws_id.to_string(),
                    "project_id": duplicate_wt_id.to_string(),
                    "repository_fingerprint": fingerprint.as_str()
                },
                {
                    "path": subpkg_dir.canonicalize().unwrap().to_string_lossy(),
                    "workspace_id": ws_id.to_string(),
                    "project_id": subpkg_id.to_string(),
                    "repository_fingerprint": fingerprint.as_str()
                }
            ]
        });

        let make_project = |id: uuid::Uuid, name: &str| mcp_types::api::Project {
            id,
            name: name.to_string(),
            description: None,
            repository_url: None,
            repository_type: None,
            workspace_id: Some(ws_id),
            path: None,
            created_at: None,
            updated_at: None,
            indexed_at: None,
            file_count: Some(1),
        };
        let existing = vec![
            make_project(canonical_id, "myapp"),
            make_project(duplicate_wt_id, "myapp-worktree-old"),
            make_project(subpkg_id, "web"),
        ];

        // Worktree root resolves to canonical `myapp` (ignoring subpackage `web` and generated `myapp-worktree-old`).
        let matched = super::resolve_sibling_checkout_projects(
            &worktree,
            Some(ws_id),
            &existing,
            None,
            &mappings,
        );
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, canonical_id);
        assert_eq!(matched[0].name, "myapp");

        // Subpackage directory inside worktree must NOT inherit checkout-root sibling project.
        let subpkg_matched = super::resolve_sibling_checkout_projects(
            &worktree_subpkg_dir,
            Some(ws_id),
            &existing,
            None,
            &mappings,
        );
        assert!(subpkg_matched.is_empty());

        // If ONLY a subpackage was mapped (main repo root never mapped), worktree root must NOT match the subpackage project.
        let subpkg_only_mappings = serde_json::json!({
            "mappings": [
                {
                    "path": subpkg_dir.canonicalize().unwrap().to_string_lossy(),
                    "workspace_id": ws_id.to_string(),
                    "project_id": subpkg_id.to_string(),
                    "repository_fingerprint": fingerprint.as_str()
                }
            ]
        });
        let subpkg_only_matched = super::resolve_sibling_checkout_projects(
            &worktree,
            Some(ws_id),
            &existing,
            None,
            &subpkg_only_mappings,
        );
        assert!(subpkg_only_matched.is_empty());
    }

    #[test]
    fn linked_project_binding_must_match_configured_or_folder_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let checkout = temp.path().join("mcp");
        std::fs::create_dir_all(&checkout).expect("checkout dir");
        let checkout_root = canonical_checkout_root(&checkout);

        assert!(linked_project_name_matches_checkout(
            "mcp",
            Some("mcp"),
            None,
            &checkout,
        ));
        assert!(linked_project_name_matches_checkout(
            "MCP",
            Some("old-local-name"),
            None,
            &checkout,
        ));
        assert!(linked_project_name_matches_checkout(
            "custom-project",
            Some("custom-project"),
            Some(&checkout_root),
            &checkout,
        ));
        assert!(!linked_project_name_matches_checkout(
            "streampilot",
            Some("streampilot"),
            None,
            &checkout,
        ));
        assert!(!linked_project_name_matches_checkout(
            "custom-project",
            Some("custom-project"),
            Some(temp.path().to_string_lossy().as_ref()),
            &checkout,
        ));
    }

    #[test]
    fn sanitize_index_error_strips_internal_infrastructure() {
        // Regression guard for the leak where an indexing failure
        // surfaced a backend service address and transport type names
        // directly to the user. Users should see a short actionable
        // message while diagnostic detail remains in protected logs.
        let raw = "Error in the response: Internal error Failed to connect \
                   to http://203.0.113.42:6334/: tonic::transport::Error(Transport, \
                   ConnectError(ConnectError(\"tcp connect error\", 203.0.113.42:6334, \
                   Custom { kind: TimedOut, error: Elapsed(()) }))) MetadataMap { headers: {} }";
        let cleaned = sanitize_index_error(raw);

        // Internal infra MUST NOT leak.
        assert!(
            !cleaned.contains("203.0.113.42"),
            "sanitize_index_error must not leak internal IPs: {}",
            cleaned
        );
        assert!(
            !cleaned.contains(":6334"),
            "sanitize_index_error must not leak internal ports: {}",
            cleaned
        );
        assert!(
            !cleaned.to_lowercase().contains("tonic"),
            "sanitize_index_error must not leak Rust transport type names: {}",
            cleaned
        );
        assert!(
            !cleaned.to_lowercase().contains("metadatamap"),
            "sanitize_index_error must not leak gRPC metadata noise: {}",
            cleaned
        );
        // Should produce a user-actionable message.
        assert!(
            cleaned.to_lowercase().contains("temporarily unreachable")
                || cleaned.to_lowercase().contains("retry"),
            "sanitize_index_error should give the user something to do, got: {}",
            cleaned
        );
        assert!(cleaned.contains("project(action=\"index\")"));
        assert!(cleaned.contains("hosted MCP"));
        assert!(!cleaned.contains("ingest_local"));
    }

    #[test]
    fn sanitize_index_error_handles_504_timeout_path() {
        let raw = "HTTP error (504): Server-side indexing stopped reporting progress \
                   after 45s (last phase: indexing). The upload completed, but the \
                   server did not finish the ingest jobs. Try background indexing or \
                   retry later.";
        let cleaned = sanitize_index_error(raw);
        assert!(cleaned.to_lowercase().contains("temporarily unreachable"));
        assert!(cleaned.contains("project(action=\"index\")"));
        assert!(!cleaned.contains("ingest_local"));
        // Don't expose the 45s SLO or the "ingest jobs" wording — it's
        // operator-internal detail.
        assert!(!cleaned.contains("45s"));
    }

    #[test]
    fn sanitize_index_error_maps_auth_errors_to_actionable_text() {
        assert!(sanitize_index_error("HTTP error (401): Unauthorized").contains("re-authenticate"));
        assert!(sanitize_index_error("HTTP error (403): Forbidden")
            .to_lowercase()
            .contains("permission denied"));
        assert!(sanitize_index_error("HTTP error (429): Too Many Requests")
            .to_lowercase()
            .contains("rate-limited"));
    }

    #[test]
    fn setup_ingest_progress_uses_completed_fallback_counts() {
        let progress = parse_setup_ingest_job_progress(
            Uuid::nil(),
            &serde_json::json!({
                "status": "completed"
            }),
            4,
        );

        assert_eq!(progress.status, "completed");
        assert_eq!(progress.phase, "completed");
        assert_eq!(progress.files_total, 4);
        assert_eq!(progress.files_processed, 4);
    }

    #[test]
    fn setup_ingest_progress_does_not_fake_claimed_progress() {
        let progress = parse_setup_ingest_job_progress(
            Uuid::nil(),
            &serde_json::json!({
                "status": "claimed"
            }),
            4,
        );

        assert_eq!(progress.status, "claimed");
        assert_eq!(progress.phase, "claimed");
        assert_eq!(progress.files_total, 4);
        assert_eq!(progress.files_processed, 0);
    }

    #[test]
    fn format_index_completion_message_mentions_compacted_files() {
        let message = format_index_completion_message(&serde_json::json!({
            "files_indexed": 42,
            "files_compacted": 2
        }));

        assert!(message.contains("42 files indexed"));
        assert!(message.contains("2 large files compacted for upload"));
    }

    #[test]
    fn format_index_completion_message_mentions_deferred_files() {
        let message = format_index_completion_message(&serde_json::json!({
            "files_indexed": 40,
            "files_deferred": 1
        }));

        assert!(message.contains("40 files indexed"));
        assert!(message.contains("1 oversized file deferred"));
    }

    #[test]
    fn setup_index_choices_default_to_background() {
        let choices = setup_index_choices();

        assert_eq!(choices.len(), 3);
        // Background is the default (first) choice so setup finishes
        // immediately; blocking foreground indexing is explicit opt-in.
        assert!(choices[0].contains("background"));
        assert!(choices[0].contains("recommended"));
        assert!(choices[1].starts_with("Now"));
        assert!(choices[2].starts_with("Skip"));
    }

    #[test]
    fn index_worker_args_select_the_detached_worker_mode() {
        let args = super::index_worker_args(Path::new("/work/app"), false, false);
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["index", "--path", "/work/app", "--background-worker"]
        );

        let args = super::index_worker_args(Path::new("/work/app"), true, true);
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "ingest",
                "--path",
                "/work/app",
                "--background-worker",
                "--include-media",
                "--force"
            ]
        );
    }

    #[test]
    fn setup_project_content_ignores_generated_setup_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("AGENTS.md"), "ContextStream rules").unwrap();
        std::fs::write(temp.path().join("CLAUDE.md"), "ContextStream rules").unwrap();
        std::fs::create_dir_all(temp.path().join(".contextstream")).unwrap();
        std::fs::write(temp.path().join(".contextstream").join("config.json"), "{}").unwrap();
        std::fs::create_dir_all(temp.path().join(".cursor").join("rules")).unwrap();
        std::fs::write(
            temp.path()
                .join(".cursor")
                .join("rules")
                .join("contextstream.mdc"),
            "ContextStream rules",
        )
        .unwrap();
        std::fs::create_dir_all(temp.path().join(".windsurf").join("rules")).unwrap();
        std::fs::write(
            temp.path()
                .join(".windsurf")
                .join("rules")
                .join("contextstream.md"),
            "ContextStream rules",
        )
        .unwrap();

        assert!(!setup_path_has_project_content_files(temp.path(), true));
    }

    #[test]
    fn setup_project_content_detects_real_project_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src").join("main.rs"), "fn main() {}").unwrap();

        assert!(setup_path_has_project_content_files(temp.path(), false));
    }

    #[test]
    fn setup_project_content_respects_media_selection() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("logo.png"), "fake image").unwrap();

        assert!(!setup_path_has_project_content_files(temp.path(), false));
        assert!(setup_path_has_project_content_files(temp.path(), true));
    }

    #[test]
    fn write_setup_transport_marker_persists_remote_choice() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        write_setup_transport_marker(SetupTransportPreference::HostedRemote)
            .expect("write transport marker");

        let marker = setup_transport_marker_path();
        let content = std::fs::read_to_string(&marker).expect("read transport marker");
        assert_eq!(content, "remote\n");

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn write_setup_transport_marker_persists_local_choice() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        write_setup_transport_marker(SetupTransportPreference::LocalBinary)
            .expect("write transport marker");

        let marker = setup_transport_marker_path();
        let content = std::fs::read_to_string(&marker).expect("read transport marker");
        assert_eq!(content, "local\n");

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn read_setup_transport_marker_round_trips_local_choice() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        write_setup_transport_marker(SetupTransportPreference::LocalBinary)
            .expect("write transport marker");
        assert_eq!(
            read_setup_transport_marker(),
            Some(SetupTransportPreference::LocalBinary)
        );

        write_setup_transport_marker(SetupTransportPreference::HostedRemote)
            .expect("rewrite transport marker");
        assert_eq!(
            read_setup_transport_marker(),
            Some(SetupTransportPreference::HostedRemote)
        );

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn local_mcp_allowed_accepts_env_or_marker() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        let previous_env = std::env::var_os(ENV_ALLOW_LOCAL_MCP);
        std::env::set_var("HOME", temp.path());
        std::env::remove_var(ENV_ALLOW_LOCAL_MCP);

        // Baseline: no marker, no env → denied.
        assert!(!local_mcp_allowed());

        // Env opt-in alone → allowed.
        std::env::set_var(ENV_ALLOW_LOCAL_MCP, "1");
        assert!(local_mcp_allowed());
        std::env::remove_var(ENV_ALLOW_LOCAL_MCP);

        // Marker opt-in alone → allowed.
        write_setup_transport_marker(SetupTransportPreference::LocalBinary)
            .expect("write transport marker");
        assert!(local_mcp_allowed());

        // Marker says remote, no env → denied.
        write_setup_transport_marker(SetupTransportPreference::HostedRemote)
            .expect("rewrite transport marker");
        assert!(!local_mcp_allowed());

        // Restore.
        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
        if let Some(value) = previous_env {
            std::env::set_var(ENV_ALLOW_LOCAL_MCP, value);
        } else {
            std::env::remove_var(ENV_ALLOW_LOCAL_MCP);
        }
    }

    #[test]
    fn read_setup_transport_marker_returns_none_when_missing() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());

        // No marker has been written to the fresh HOME.
        assert!(read_setup_transport_marker().is_none());

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn strict_transport_marker_read_rejects_invalid_content() {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());
        let marker = setup_transport_marker_path();
        std::fs::create_dir_all(marker.parent().expect("marker parent"))
            .expect("create marker dir");
        std::fs::write(&marker, "surprise-mode").expect("seed invalid marker");

        let error = read_setup_transport_marker_result()
            .expect_err("refresh callers must reject an invalid marker");
        assert!(error
            .to_string()
            .contains("Refusing to rewrite editor configs"));
        assert_eq!(
            std::fs::read_to_string(&marker).expect("marker remains"),
            "surprise-mode"
        );

        if let Some(value) = previous_home {
            std::env::set_var("HOME", value);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn parse_setup_transport_preference_accepts_remote_aliases() {
        assert_eq!(
            parse_setup_transport_preference("remote"),
            Some(SetupTransportPreference::HostedRemote)
        );
        assert_eq!(
            parse_setup_transport_preference("HOSTED"),
            Some(SetupTransportPreference::HostedRemote)
        );
        assert_eq!(
            parse_setup_transport_preference("hosted-remote"),
            Some(SetupTransportPreference::HostedRemote)
        );
    }

    #[test]
    fn parse_setup_transport_preference_accepts_local_aliases() {
        assert_eq!(
            parse_setup_transport_preference("local"),
            Some(SetupTransportPreference::LocalBinary)
        );
        assert_eq!(
            parse_setup_transport_preference("binary"),
            Some(SetupTransportPreference::LocalBinary)
        );
        assert_eq!(
            parse_setup_transport_preference("local-binary"),
            Some(SetupTransportPreference::LocalBinary)
        );
    }

    #[test]
    fn local_mcp_override_requires_explicit_allow_value() {
        assert!(local_mcp_override_allowed_from_env_value(Some("1")));
        assert!(local_mcp_override_allowed_from_env_value(Some("true")));
        assert!(local_mcp_override_allowed_from_env_value(Some("recovery")));
        assert!(!local_mcp_override_allowed_from_env_value(None));
        assert!(!local_mcp_override_allowed_from_env_value(Some("")));
        assert!(!local_mcp_override_allowed_from_env_value(Some("local")));
    }
}

/// Mask an API key for display.
fn mask_api_key(key: &str) -> String {
    if key.len() <= 8 {
        "*".repeat(key.len())
    } else {
        format!("{}...{}", &key[..4], &key[key.len() - 4..])
    }
}

/// Workspace info for setup.
#[derive(Debug, Clone)]
pub struct WorkspaceInfo {
    pub id: String,
    pub name: String,
}

/// Project info for setup/configuration flows.
#[derive(Debug, Clone)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
}

impl From<&mcp_types::api::Project> for ProjectInfo {
    fn from(project: &mcp_types::api::Project) -> Self {
        Self {
            id: project.id.to_string(),
            name: project.name.clone(),
        }
    }
}

/// Send a desktop notification (cross-platform).
///
/// The title and body can hold the name of a folder or a server's words. They
/// are given to the notifier as arguments or variables, never as part of the
/// script it runs.
pub fn send_desktop_notification(title: &str, body: &str) {
    if let Some(mut command) = notification_command(std::env::consts::OS, title, body) {
        let _ = command.spawn();
    }
}

/// The program that shows a notification on `os`, with its arguments.
fn notification_command(os: &str, title: &str, body: &str) -> Option<std::process::Command> {
    use std::process::Command;

    Some(match os {
        "linux" => {
            // Most Linux distros have notify-send.
            let mut command = Command::new("notify-send");
            command.args(["--app-name=ContextStream", "--", title, body]);
            command
        }
        "macos" => {
            // What follows the script's lines is its `argv`.
            let mut command = Command::new("osascript");
            command
                .args(["-e", "on run argv"])
                .args([
                    "-e",
                    "display notification (item 2 of argv) with title (item 1 of argv)",
                ])
                .args(["-e", "end run", title, body]);
            command
        }
        "windows" => {
            let mut command = Command::new("powershell");
            command
                .args([
                    "-NoProfile",
                    "-Command",
                    "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; $template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); $textNodes = $template.GetElementsByTagName('text'); $textNodes.Item(0).AppendChild($template.CreateTextNode($env:CONTEXTSTREAM_NOTICE_TITLE)) | Out-Null; $textNodes.Item(1).AppendChild($template.CreateTextNode($env:CONTEXTSTREAM_NOTICE_BODY)) | Out-Null; $toast = [Windows.UI.Notifications.ToastNotification]::new($template); [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('ContextStream').Show($toast)",
                ])
                .env("CONTEXTSTREAM_NOTICE_TITLE", title)
                .env("CONTEXTSTREAM_NOTICE_BODY", body);
            command
        }
        _ => return None,
    })
}

#[cfg(test)]
mod notification_tests {
    use super::notification_command;

    #[test]
    fn a_notifications_words_are_no_part_of_the_script_that_shows_it() {
        let title = "ContextStream Index Update Complete";
        // Names that would end a quoted string in one of the scripts.
        for name in [
            r#"a\" & (do shell script "id") & \""#,
            "a\u{2019} + (id) + \u{2019}",
            "'; id; '",
            "--wait",
        ] {
            let body = format!("{name}: 3 files indexed");
            for os in ["linux", "macos", "windows"] {
                let command = notification_command(os, title, &body).unwrap();
                let args: Vec<_> = command
                    .get_args()
                    .map(|arg| arg.to_str().unwrap())
                    .collect();
                // The body is an argument or a variable of its own, whole.
                let whole = args.iter().filter(|arg| **arg == body).count()
                    + command
                        .get_envs()
                        .filter(|(_, value)| value.is_some_and(|value| value == body.as_str()))
                        .count();
                assert_eq!(whole, 1, "{os}: {args:?}");
                assert!(
                    args.iter().all(|arg| *arg == body || !arg.contains(name)),
                    "{os}: {args:?}"
                );
            }
        }
        assert!(notification_command("other", title, "x").is_none());
    }

    #[test]
    fn the_macos_script_takes_the_title_and_body_as_its_arguments() {
        let command = notification_command("macos", "T", "B").unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "T",
                "B"
            ]
        );
    }
}
