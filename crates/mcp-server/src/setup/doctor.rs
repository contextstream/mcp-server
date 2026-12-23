//! `contextstream-mcp doctor` — validate editor integration health.
//!
//! For every explicitly selected or setup-configured editor, verifies the surfaces setup manages
//! exist and parse: MCP config (global + project) with a `contextstream`
//! entry of the editor-correct shape, rules files carrying the managed
//! marker, hook files/scripts, and local/remote readiness evidence. Every
//! repair command is editor-scoped. `--json` emits a stable machine-readable
//! v2 local report for install scripts. `--support` emits a separate
//! privacy-bounded report with no credentials or local paths. The process exit
//! code is non-zero when any check fails so scripts can gate on it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use console::style;
use futures::future::join_all;
use mcp_client::{
    harness_readiness::{
        effective_evidence_records_for, highest_effective_stage, read_harness_readiness,
        CurrentHarnessVersions, HarnessReadinessLedger,
    },
    harness_remote::HarnessReadinessStatusResponse,
    ContextStreamClient,
};
use mcp_types::{
    config::DEFAULT_API_URL, Config, Error as McpError, HarnessId, HarnessReadinessEvidence,
    HarnessReadinessStage, McpTransportSupport, ReadinessEvidenceSource, ReadinessEvidenceStatus,
    TeachingLoadEvidence, HARNESS_TEACHING_VERSION,
};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::editors::Editor;
use super::mcp_config::{try_parse_json_like, MANAGED_CONFIG_VERSION};
use super::rules::{content_has_owned_contextstream_rules, has_duplicated_generated_frontmatter};

pub const DOCTOR_REPORT_SCHEMA_VERSION: u16 = 2;
const DOCTOR_COMPLETION_SUMMARY_SCHEMA_VERSION: u16 = 1;
const DOCTOR_SUPPORT_REPORT_SCHEMA_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoctorTransportState {
    Hosted,
    Local,
    LegacyUnknown,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorScope {
    Global,
    Project,
    All,
}

impl DoctorScope {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "global" => Ok(Self::Global),
            "project" => Ok(Self::Project),
            "all" => Ok(Self::All),
            _ => anyhow::bail!(
                "Unknown doctor scope '{}'. Supported values: global, project, all.",
                value
            ),
        }
    }

    const fn include_global(self) -> bool {
        matches!(self, Self::Global | Self::All)
    }

    const fn include_project(self) -> bool {
        matches!(self, Self::Project | Self::All)
    }

    const fn as_cli_value(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::All => "all",
        }
    }
}

impl DoctorTransportState {
    const fn as_support_value(self) -> &'static str {
        match self {
            Self::Hosted => "hosted_remote",
            Self::Local => "local_recovery",
            Self::LegacyUnknown => "legacy_unknown",
            Self::Unreadable => "unreadable",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub project_path: Option<PathBuf>,
    pub explicit_editors: Option<Vec<Editor>>,
    pub only_configured: bool,
    pub scope: DoctorScope,
    pub scope_was_explicit: bool,
    pub repair: bool,
    pub dry_run: bool,
}

impl DoctorOptions {
    pub fn new(project_path: Option<PathBuf>) -> Self {
        Self {
            project_path,
            explicit_editors: None,
            only_configured: false,
            scope: DoctorScope::All,
            scope_was_explicit: false,
            repair: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurfaceCheck {
    pub surface: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl SurfaceCheck {
    fn pass(surface: &'static str, detail: impl Into<String>, path: Option<&Path>) -> Self {
        Self {
            surface,
            status: CheckStatus::Pass,
            detail: detail.into(),
            path: path.map(|p| p.display().to_string()),
            fix: None,
        }
    }

    fn skipped(surface: &'static str, detail: impl Into<String>) -> Self {
        Self {
            surface,
            status: CheckStatus::Skipped,
            detail: detail.into(),
            path: None,
            fix: None,
        }
    }

    fn warning(
        surface: &'static str,
        detail: impl Into<String>,
        path: Option<&Path>,
        fix: Option<&str>,
    ) -> Self {
        Self {
            surface,
            status: CheckStatus::Warn,
            detail: detail.into(),
            path: path.map(|p| p.display().to_string()),
            fix: fix.map(str::to_string),
        }
    }

    fn failure(
        surface: &'static str,
        detail: impl Into<String>,
        path: Option<&Path>,
        fix: Option<&str>,
    ) -> Self {
        Self {
            surface,
            status: CheckStatus::Fail,
            detail: detail.into(),
            path: path.map(|p| p.display().to_string()),
            fix: fix.map(str::to_string),
        }
    }

    fn problem(
        surface: &'static str,
        status: CheckStatus,
        detail: impl Into<String>,
        path: Option<&Path>,
        fix: &str,
    ) -> Self {
        Self {
            surface,
            status,
            detail: detail.into(),
            path: path.map(|p| p.display().to_string()),
            fix: Some(fix.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessSnapshotState {
    Ready,
    Partial,
    Stale,
    Missing,
    NotObservable,
    Failed,
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadinessStageReport {
    pub stage: HarnessReadinessStage,
    pub status: ReadinessEvidenceStatus,
    pub evidence: Vec<HarnessReadinessEvidence>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadinessSnapshot {
    pub state: ReadinessSnapshotState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highest_ready_stage: Option<HarnessReadinessStage>,
    pub stages: Vec<ReadinessStageReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessReadinessReport {
    pub harness_id: HarnessId,
    pub teaching_load_evidence: TeachingLoadEvidence,
    pub local: ReadinessSnapshot,
    pub remote: ReadinessSnapshot,
}

#[derive(Debug, Clone, Serialize)]
pub struct EditorReport {
    pub editor: &'static str,
    pub editor_name: &'static str,
    pub checks: Vec<SurfaceCheck>,
    pub readiness: HarnessReadinessReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorTargeting {
    pub scope: DoctorScope,
    pub source: &'static str,
    pub editors: Vec<&'static str>,
    pub detection_fallback_allowed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepairChange {
    pub path: String,
    pub action: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorRepairReport {
    pub mode: &'static str,
    pub operations: Vec<&'static str>,
    pub changes: Vec<RepairChange>,
    pub failures: Vec<String>,
}

/// Where ContextStream is on, as `doctor` reports it.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorActive {
    /// `everywhere` or `projects`; `null` when this machine's `active.json`
    /// cannot be read, so it is not known.
    pub setting: Option<mcp_session::active::ActiveSetting>,
    /// `machine`, `account` or `default`; `null` with `setting`.
    pub setting_source: Option<mcp_session::active::SettingSource>,
    /// The account's choice as this machine last saw it, and when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<mcp_session::active::AccountSetting>,
    /// The three above, as a sentence.
    pub summary: String,
    /// The project folder's own state and the reason, when doctor looks at
    /// a project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The folders and patterns this machine's list turns off, as written
    /// (the home folder as `~`).
    pub turned_off: Vec<String>,
    /// For each editor doctor looks at, what ContextStream leaves in its
    /// session in a folder where it is off (`docs/clients.md`).
    pub off_folder: Vec<DoctorOffFolder>,
}

/// What ContextStream leaves in one editor's session in a folder where it
/// is off, on this machine.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorOffFolder {
    pub editor: &'static str,
    pub name: &'static str,
    /// "Absent", "Silent", "Per project only", or what still shows, under
    /// the setting in effect.
    pub grade: &'static str,
    /// What keeps ContextStream's tools out, in words.
    pub how: String,
    /// Why it falls short of "Absent", when it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    /// The command that makes it hold, when one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// [`DoctorOffFolder`] for `editor`: its row of the clients table
/// ([`super::clients::off_folder_row`]) under `setting`, and what this
/// machine's files change in it: a client the relay serves whose global
/// entry is still hosted while this machine uses off by folder, and the
/// project's own hosted entry of such a client when the project is off.
fn doctor_off_folder(
    editor: &Editor,
    setting: mcp_session::active::ActiveSetting,
    uses_off_by_folder: bool,
    project_off: Option<&Path>,
) -> DoctorOffFolder {
    use super::clients::{OffMechanism, OffTools};
    use super::mcp_config::relay::{self, Form};
    let mut row = super::clients::off_folder_row(*editor);
    // What the client itself cannot do, then what this machine's files
    // change in it.
    let mut short: Vec<String> = row.shortfall(setting).into_iter().collect();
    let mut fix = None;
    let mut how = row.how();
    if row.mechanism == OffMechanism::Relay {
        let hosted_tools = if row.backup.is_some() {
            OffTools::Refused
        } else {
            OffTools::Usable
        };
        match relay::global_form(editor) {
            Some(Form::Hosted) if uses_off_by_folder => {
                row.tools = hosted_tools;
                short.push(
                    "its global entry is still the hosted one, so the tools stay listed in an off folder"
                        .to_string(),
                );
                fix = Some(format!(
                    "contextstream-mcp update-configs --scope global --editors {}",
                    editor.id()
                ));
            }
            Some(Form::Hosted) => {
                how = format!("{how}, written once a folder is turned off");
            }
            _ => {}
        }
        if let Some(root) = project_off {
            if let Some((Form::Hosted, path, tracked)) =
                super::mcp_config::project_entry_form(editor, root)
            {
                row.tools = hosted_tools;
                let file = path.strip_prefix(root).map_or_else(
                    |_| path.display().to_string(),
                    |rest| rest.display().to_string(),
                );
                if tracked {
                    short.push(format!(
                        "this project's {file} holds a hosted entry that reaches ContextStream past the relay, and Git tracks it: it is the team's"
                    ));
                } else {
                    short.push(format!(
                        "this project's {file} holds a hosted entry that reaches ContextStream past the relay"
                    ));
                    fix.get_or_insert_with(|| {
                        format!(
                            "contextstream-mcp update-configs --scope project --editors {}",
                            editor.id()
                        )
                    });
                }
            }
        }
    }
    DoctorOffFolder {
        editor: editor.id(),
        name: editor.display_name(),
        grade: row.grade(setting),
        how,
        short: (!short.is_empty()).then(|| short.join("; ")),
        fix,
    }
}

/// `path` with the home folder written as `~`.
fn home_tilde(path: &str, home: Option<&Path>) -> String {
    let Some(home) = home.map(|home| home.to_string_lossy().to_string()) else {
        return path.to_string();
    };
    match path.strip_prefix(&home) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') || rest.starts_with('\\') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// [`DoctorActive`] from local files, for the project doctor looks at (else
/// the folder it runs in: the setting is the same in every folder), and
/// what off means in each of `targets`.
fn doctor_active(project_path: Option<&Path>, targets: &[Editor]) -> DoctorActive {
    use mcp_session::active::{read_active_file, ActiveContext, ActiveSetting, ActiveState};
    let folder = project_path
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let context = ActiveContext::from_process();
    let decision = mcp_session::active::resolve_active_in(&folder, &context);
    let report = crate::active::where_report(&decision);
    let turned_off = context
        .active_file_path()
        .and_then(|path| read_active_file(&path).ok())
        .map(|list| {
            list.folders
                .iter()
                .filter(|entry| entry.state == ActiveState::Off)
                .filter_map(|entry| entry.path.as_deref().or(entry.glob.as_deref()))
                .map(|written| home_tilde(written, context.home.as_deref()))
                .collect()
        })
        .unwrap_or_default();
    // The rules are written for this setting (`everywhere` when the list
    // cannot be read, as `rules::machine_active_setting`).
    let setting = decision.setting.unwrap_or(ActiveSetting::Everywhere);
    let uses_off_by_folder = context.uses_off_by_folder().unwrap_or(false);
    let project_off = project_path
        .filter(|_| !decision.is_on())
        .map(|_| decision.root.as_path());
    let off_folder = targets
        .iter()
        .map(|editor| doctor_off_folder(editor, setting, uses_off_by_folder, project_off))
        .collect();
    DoctorActive {
        setting: report.decision.setting,
        setting_source: report.decision.setting_source,
        account: report.decision.account.clone(),
        folder: project_path.map(|_| report.summary),
        summary: report.setting_summary,
        turned_off,
        off_folder,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub schema_version: u16,
    pub targeting: DoctorTargeting,
    pub editors: Vec<EditorReport>,
    pub installation: SurfaceCheck,
    pub credentials: SurfaceCheck,
    /// Old ContextStream keys in the folder's project configs, and keys in
    /// files Git tracks (`mcp_config::old_keys`): paths, never a key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub old_api_keys: Vec<SurfaceCheck>,
    /// Whether the project folder is linked to the right ContextStream project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_link: Option<SurfaceCheck>,
    /// Whether the managed Local Git capture hooks in the project repository
    /// are executable. Absent when the project has no managed hooks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_hooks: Option<SurfaceCheck>,
    /// Where ContextStream is on, on this machine: the setting, whose choice
    /// it is, and the account's choice with the time it was read.
    /// Information, not a check: it is not counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<DoctorActive>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair: Option<DoctorRepairReport>,
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ActivationGuidanceState {
    RepairRequired,
    RulesOnly,
    RestartRequired,
    ConnectionUnverified,
    ConnectionObserved,
    GroundingObserved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorActivationGuidance {
    editor_name: &'static str,
    state: ActivationGuidanceState,
    status: String,
    next_step: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DoctorSupportRecommendedAction {
    RepairManagedSurfaces,
    ReloadRules,
    ReloadEditor,
    ReloadAndRetryDoctor,
    VerifyCheckoutIndex,
}

#[derive(Debug, Clone, Serialize)]
struct DoctorSupportEditor {
    editor: &'static str,
    activation_state: ActivationGuidanceState,
    recommended_action: DoctorSupportRecommendedAction,
    remote_readiness: ReadinessSnapshotState,
    #[serde(skip_serializing_if = "Option::is_none")]
    highest_server_stage: Option<HarnessReadinessStage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repair_command: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DoctorSupportProjectState {
    NotChecked,
    Missing,
    Unreadable,
    BindingMismatch,
    Bound,
    ExactCheckout,
}

#[derive(Debug, Clone, Serialize)]
struct DoctorSupportProject {
    state: DoctorSupportProjectState,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout_locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_fingerprint: Option<String>,
}

impl DoctorSupportProject {
    const fn with_state(state: DoctorSupportProjectState) -> Self {
        Self {
            state,
            workspace_id: None,
            project_id: None,
            checkout_id: None,
            checkout_locator: None,
            repository_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct DoctorSupportBridge {
    required: bool,
    registration_readable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    registration_state: Option<super::SyncBridgeRegistrationState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_state: Option<super::SyncBridgeActivationState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health_state: Option<crate::watch::SyncBridgeHealthState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heartbeat_fresh: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct DoctorSupportTargeting {
    scope: DoctorScope,
    source: &'static str,
    editors: Vec<&'static str>,
    detection_fallback_allowed: bool,
}

#[derive(Debug, Clone, Serialize)]
struct DoctorSupportSummary {
    installation: CheckStatus,
    credentials: CheckStatus,
    pass: usize,
    warn: usize,
    fail: usize,
    skipped: usize,
    setup_healthy: bool,
    doctor_has_failures: bool,
}

#[derive(Debug, Clone, Serialize)]
struct DoctorSupportReport {
    schema_version: u16,
    source_report_schema_version: u16,
    mcp_version: &'static str,
    transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    installation_id: Option<Uuid>,
    targeting: DoctorSupportTargeting,
    editors: Vec<DoctorSupportEditor>,
    project: DoctorSupportProject,
    sync_bridge: DoctorSupportBridge,
    summary: DoctorSupportSummary,
}

/// Privacy-bounded projection used by setup completion telemetry.
///
/// The interactive/JSON doctor report intentionally carries local paths and
/// actionable diagnostics. Those belong on the user's machine and must not be
/// copied into the setup device record. Keep this projection to closed enums
/// and aggregate counts: no paths, details, fixes, evidence records, or
/// timestamps.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorCompletionSummary {
    pub schema_version: u16,
    pub source_report_schema_version: u16,
    pub editors: Vec<DoctorCompletionEditorSummary>,
    pub installation: CheckStatus,
    pub credentials: CheckStatus,
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub skipped: usize,
    pub has_failures: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorCompletionEditorSummary {
    pub editor: &'static str,
    pub checks: DoctorCompletionCheckCounts,
    pub local_readiness: ReadinessSnapshotState,
    pub remote_readiness: ReadinessSnapshotState,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct DoctorCompletionCheckCounts {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub skipped: usize,
}

impl DoctorReport {
    pub fn has_failures(&self) -> bool {
        self.fail > 0
            || self
                .repair
                .as_ref()
                .is_some_and(|repair| !repair.failures.is_empty())
    }

    /// Whether setup-owned configuration is broken.
    ///
    /// Runtime readiness is deliberately excluded. Missing or stale handshake
    /// evidence is expected immediately after setup changes a client config,
    /// and must lead to reload guidance rather than a false repair claim.
    pub(crate) fn has_setup_failures(&self) -> bool {
        self.installation.status == CheckStatus::Fail
            || self.credentials.status == CheckStatus::Fail
            || self.editors.iter().any(|editor| {
                editor.checks.iter().any(|check| {
                    check.status == CheckStatus::Fail
                        && !matches!(check.surface, "readiness_local" | "readiness_remote")
                })
            })
            || self
                .repair
                .as_ref()
                .is_some_and(|repair| !repair.failures.is_empty())
    }

    pub(crate) fn completion_summary(&self) -> DoctorCompletionSummary {
        let editors = self
            .editors
            .iter()
            .map(|editor| {
                let mut checks = DoctorCompletionCheckCounts::default();
                for check in &editor.checks {
                    match check.status {
                        CheckStatus::Pass => checks.pass += 1,
                        CheckStatus::Warn => checks.warn += 1,
                        CheckStatus::Fail => checks.fail += 1,
                        CheckStatus::Skipped => checks.skipped += 1,
                    }
                }
                DoctorCompletionEditorSummary {
                    editor: editor.editor,
                    checks,
                    local_readiness: editor.readiness.local.state,
                    remote_readiness: editor.readiness.remote.state,
                }
            })
            .collect();

        DoctorCompletionSummary {
            schema_version: DOCTOR_COMPLETION_SUMMARY_SCHEMA_VERSION,
            source_report_schema_version: self.schema_version,
            editors,
            installation: self.installation.status,
            credentials: self.credentials.status,
            pass: self.pass,
            warn: self.warn,
            fail: self.fail,
            skipped: self.skipped,
            has_failures: self.has_failures(),
        }
    }
}

/// Locate the contextstream server entry in a parsed editor config. Global
/// and project files can store servers at different paths (Roo's global
/// config is VS Code settings, its project `.roo/mcp.json` is plain JSON).
fn contextstream_entry<'a>(editor: &Editor, config: &'a Value, surface: &str) -> Option<&'a Value> {
    let descriptor = editor.descriptor();
    let path: Vec<&str> = if surface == "mcp_project" {
        descriptor
            .project_config
            .map_or_else(Vec::new, |project| project.server_path.to_vec())
    } else {
        descriptor.dialect.server_path()
    };
    if path.is_empty() {
        return None;
    }
    path.iter()
        .try_fold(config, |node, key| node.get(*key))?
        .get("contextstream")
}

fn json_identity_value<'a>(entry: &'a Value, env_name: &str, header_name: &str) -> Option<&'a str> {
    ["headers", "env", "environment"]
        .into_iter()
        .find_map(|container| {
            let key = if container == "headers" {
                header_name
            } else {
                env_name
            };
            entry.get(container)?.get(key)?.as_str()
        })
}

/// `key_by_reference`: the entry holds its key by reference
/// (`${CONTEXTSTREAM_API_KEY}`), so it signs in as whoever runs the editor
/// and a refresh never changes the installation id it names (the one that
/// wrote it, or none). Nothing holds that id to this installation then.
fn validate_managed_identity_values(
    editor: &Editor,
    client: Option<&str>,
    managed_config_version: Option<&str>,
    teaching_version: Option<&str>,
    installation_id: Option<&str>,
    expected_installation_id: Option<Uuid>,
    key_by_reference: bool,
) -> std::result::Result<(), String> {
    if client != Some(editor.harness_id().as_str()) {
        return Err(format!(
            "managed client identity is missing or is not {}",
            editor.harness_id().as_str()
        ));
    }
    if managed_config_version != Some(MANAGED_CONFIG_VERSION) {
        return Err(format!(
            "managed config version is missing or stale (expected {})",
            MANAGED_CONFIG_VERSION
        ));
    }
    if teaching_version != Some(HARNESS_TEACHING_VERSION) {
        return Err(format!(
            "teaching version is missing or stale (expected {})",
            HARNESS_TEACHING_VERSION
        ));
    }
    if key_by_reference {
        return Ok(());
    }
    let installation_id = installation_id
        .and_then(|value| Uuid::parse_str(value).ok())
        .filter(|value| !value.is_nil())
        .ok_or_else(|| "managed installation identity is missing or invalid".to_string())?;
    if expected_installation_id.is_some_and(|expected| expected != installation_id) {
        return Err("managed installation identity does not match this installation".to_string());
    }
    Ok(())
}

fn validate_json_managed_identity(
    editor: &Editor,
    entry: &Value,
    expected_installation_id: Option<Uuid>,
) -> std::result::Result<(), String> {
    validate_managed_identity_values(
        editor,
        json_identity_value(entry, "CONTEXTSTREAM_CLIENT", "X-ContextStream-Client"),
        json_identity_value(
            entry,
            "CONTEXTSTREAM_MANAGED_CONFIG_VERSION",
            "X-ContextStream-Managed-Config-Version",
        ),
        json_identity_value(
            entry,
            "CONTEXTSTREAM_TEACHING_VERSION",
            "X-ContextStream-Teaching-Version",
        ),
        json_identity_value(
            entry,
            "CONTEXTSTREAM_INSTALLATION_ID",
            "X-ContextStream-Installation-Id",
        ),
        expected_installation_id,
        super::mcp_config::json_entry_holds_key_reference(entry),
    )
}

#[cfg(test)]
fn check_codex_mcp_config(
    surface: &'static str,
    path: &Path,
    content: &str,
    expected_installation_id: Option<Uuid>,
    fix: &str,
) -> SurfaceCheck {
    check_codex_mcp_config_with_api_key(surface, path, content, expected_installation_id, None, fix)
}

fn check_codex_mcp_config_with_api_key(
    surface: &'static str,
    path: &Path,
    content: &str,
    expected_installation_id: Option<Uuid>,
    expected_api_key: Option<&str>,
    fix: &str,
) -> SurfaceCheck {
    let document = match super::mcp_config::parse_codex_toml(content, path) {
        Ok(document) => document,
        Err(error) => {
            return SurfaceCheck::problem(
                surface,
                CheckStatus::Fail,
                format!("does not parse: {error}"),
                Some(path),
                fix,
            )
        }
    };
    let Some(entry) = super::mcp_config::contextstream_toml_item(&document) else {
        return SurfaceCheck::problem(
            surface,
            CheckStatus::Fail,
            "no [mcp_servers.contextstream] table",
            Some(path),
            fix,
        );
    };
    let shape = if super::mcp_config::toml_item_string(entry, "url").is_some_and(|v| !v.is_empty())
    {
        "remote url configured"
    } else if super::mcp_config::relay::codex_is_relay(entry) {
        RELAY_ENTRY
    } else if super::mcp_config::toml_item_string(entry, "command").is_some_and(|v| !v.is_empty()) {
        "local command configured"
    } else {
        return SurfaceCheck::problem(
            surface,
            CheckStatus::Fail,
            "contextstream table has neither a non-empty url nor command",
            Some(path),
            fix,
        );
    };
    let nested = |env_name: &str, header_name: &str| {
        super::mcp_config::toml_nested_string(entry, "env", env_name).or_else(|| {
            ["http_headers", "headers"]
                .into_iter()
                .find_map(|table| super::mcp_config::toml_nested_string(entry, table, header_name))
        })
    };
    match validate_managed_identity_values(
        &Editor::Codex,
        nested("CONTEXTSTREAM_CLIENT", "X-ContextStream-Client"),
        nested(
            "CONTEXTSTREAM_MANAGED_CONFIG_VERSION",
            "X-ContextStream-Managed-Config-Version",
        ),
        nested(
            "CONTEXTSTREAM_TEACHING_VERSION",
            "X-ContextStream-Teaching-Version",
        ),
        nested(
            "CONTEXTSTREAM_INSTALLATION_ID",
            "X-ContextStream-Installation-Id",
        ),
        expected_installation_id,
        super::mcp_config::codex_entry_holds_key_reference(entry),
    ) {
        Ok(()) => {
            if let Some(expected_key) = expected_api_key.map(str::trim).filter(|k| !k.is_empty()) {
                let embedded = super::mcp_config::embedded_codex_toml_api_keys(entry);
                if embedded.iter().any(|found| found != expected_key) {
                    return SurfaceCheck::problem(
                        surface,
                        CheckStatus::Fail,
                        "embedded API key does not match saved credentials",
                        Some(path),
                        fix,
                    );
                }
            }
            SurfaceCheck::pass(
                surface,
                format!("{shape}; managed identity current"),
                Some(path),
            )
        }
        Err(detail) => SurfaceCheck::problem(surface, CheckStatus::Fail, detail, Some(path), fix),
    }
}

/// What doctor calls a relay entry (`contextstream-mcp relay` in place of
/// the hosted entry, which keeps ContextStream off in an off folder).
const RELAY_ENTRY: &str = "relay entry (`contextstream-mcp relay`)";

/// Validate the transport shape of a contextstream server entry for `editor`.
/// Returns Err(detail) when the entry cannot work as written.
fn validate_entry_shape(editor: &Editor, entry: &Value) -> std::result::Result<String, String> {
    if matches!(editor, Editor::KiloCode) {
        // Kilo only accepts type local|remote (kilo.ai docs); the generic
        // "http" transport name was the silent-breakage bug fixed alongside
        // this doctor.
        return match entry.get("type").and_then(Value::as_str) {
            Some("local") => match entry.get("command").and_then(Value::as_array) {
                Some(command) if !command.is_empty() => Ok("local command configured".to_string()),
                _ => Err("type=local but command array is missing/empty".to_string()),
            },
            Some("remote") => match entry.get("url").and_then(Value::as_str) {
                Some(url) if !url.is_empty() => Ok(format!("remote → {}", url)),
                _ => Err("type=remote but url is missing".to_string()),
            },
            Some(other) => Err(format!(
                "type=\"{}\" is invalid for Kilo (must be local|remote)",
                other
            )),
            None => Err("entry has no type field (Kilo needs local|remote)".to_string()),
        };
    }

    // Generic editors: a usable entry has either a remote url (`serverUrl`,
    // `url`, or `httpUrl` by client) or a local command whose binary exists.
    if let Some(url) = entry
        .get("serverUrl")
        .or_else(|| entry.get("url"))
        .or_else(|| entry.get("httpUrl"))
        .and_then(Value::as_str)
    {
        if url.is_empty() {
            return Err("remote entry has an empty url".to_string());
        }
        return Ok(format!("remote → {}", url));
    }

    if let Some(command) = entry.get("command") {
        let binary = match command {
            Value::String(s) => Some(s.clone()),
            Value::Array(items) => items.first().and_then(Value::as_str).map(str::to_string),
            _ => None,
        };
        return match binary {
            Some(binary) if !binary.trim().is_empty() => {
                let bare = binary.trim_matches('"');
                if Path::new(bare).is_absolute() && !Path::new(bare).exists() {
                    Err(format!("local binary not found: {}", bare))
                } else if super::mcp_config::relay::json_is_relay(entry) {
                    Ok(RELAY_ENTRY.to_string())
                } else {
                    Ok("local command configured".to_string())
                }
            }
            _ => Err("local entry has an empty command".to_string()),
        };
    }

    Err("entry has neither a url/serverUrl nor a command".to_string())
}

#[cfg(test)]
fn check_mcp_config_file(
    editor: &Editor,
    surface: &'static str,
    path: &Path,
    missing_status: CheckStatus,
    expected_installation_id: Option<Uuid>,
    fix: &str,
) -> SurfaceCheck {
    check_mcp_config_file_with_api_key(
        editor,
        surface,
        path,
        missing_status,
        expected_installation_id,
        None,
        fix,
    )
}

/// Check one JSON-like MCP config file for a working contextstream entry.
fn check_mcp_config_file_with_api_key(
    editor: &Editor,
    surface: &'static str,
    path: &Path,
    missing_status: CheckStatus,
    expected_installation_id: Option<Uuid>,
    expected_api_key: Option<&str>,
    fix: &str,
) -> SurfaceCheck {
    if !path.exists() {
        return SurfaceCheck::problem(
            surface,
            missing_status,
            "config file missing",
            Some(path),
            fix,
        );
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            return SurfaceCheck::problem(
                surface,
                CheckStatus::Fail,
                format!("unreadable: {}", e),
                Some(path),
                fix,
            )
        }
    };

    if matches!(editor, Editor::Codex) {
        return check_codex_mcp_config_with_api_key(
            surface,
            path,
            &content,
            expected_installation_id,
            expected_api_key,
            fix,
        );
    }

    let parsed = match try_parse_json_like(&content) {
        Ok(parsed) => parsed,
        Err(e) => {
            return SurfaceCheck::problem(
                surface,
                CheckStatus::Fail,
                format!("does not parse: {}", e),
                Some(path),
                fix,
            )
        }
    };

    match contextstream_entry(editor, &parsed, surface) {
        Some(entry) => match validate_entry_shape(editor, entry) {
            Ok(detail) => {
                match validate_json_managed_identity(editor, entry, expected_installation_id) {
                    Ok(()) => {
                        if let Some(expected_key) =
                            expected_api_key.map(str::trim).filter(|k| !k.is_empty())
                        {
                            let embedded = super::mcp_config::embedded_json_api_keys(entry);
                            if embedded.iter().any(|found| found != expected_key) {
                                return SurfaceCheck::problem(
                                    surface,
                                    CheckStatus::Fail,
                                    "embedded API key does not match saved credentials",
                                    Some(path),
                                    fix,
                                );
                            }
                        }
                        SurfaceCheck::pass(
                            surface,
                            format!("{detail}; managed identity current"),
                            Some(path),
                        )
                    }
                    Err(identity) => {
                        SurfaceCheck::problem(surface, CheckStatus::Fail, identity, Some(path), fix)
                    }
                }
            }
            Err(detail) => {
                SurfaceCheck::problem(surface, CheckStatus::Fail, detail, Some(path), fix)
            }
        },
        None => SurfaceCheck::problem(
            surface,
            CheckStatus::Fail,
            "no contextstream server entry",
            Some(path),
            fix,
        ),
    }
}

/// Check a rules file for the managed ContextStream block.
/// The global rules of an editor that gets no global block under the setting
/// `projects` ([`super::rules::global_rules_held_back`]): a file without the
/// block is as it should be, and one that still holds it is what the next
/// rules write takes out.
fn check_held_back_global_rules(editor: &Editor, path: &Path, fix: &str) -> SurfaceCheck {
    let holds_block = editor.all_rules_paths(None).iter().any(|path| {
        std::fs::read_to_string(super::rules::resolve_rules_file_path(path))
            .is_ok_and(|content| content_has_owned_contextstream_rules(&content))
    });
    if holds_block {
        SurfaceCheck::problem(
            "rules_global",
            CheckStatus::Warn,
            "holds the ContextStream block, which under `active: projects` belongs in each project's own rules file",
            Some(path),
            fix,
        )
    } else {
        SurfaceCheck::pass(
            "rules_global",
            "no ContextStream block, on purpose: under `active: projects` the rules are in the rules file of each project that is on",
            Some(path),
        )
    }
}

/// A project's rules file in a folder where ContextStream is off: `off`
/// took the managed block out on purpose, so its absence is no finding. A
/// block that is still there is.
fn check_project_rules_in_an_off_folder(path: &Path, project: &Path) -> SurfaceCheck {
    let resolved = super::rules::resolve_rules_file_path(path);
    let holds_block = std::fs::read_to_string(&resolved)
        .is_ok_and(|content| content_has_owned_contextstream_rules(&content));
    if holds_block && super::rules::tracked_by_git(project, &resolved) {
        // `off` leaves a file Git tracks alone: it is the whole team's.
        SurfaceCheck::pass(
            "rules_project",
            "holds the ContextStream block, left in place on purpose: Git tracks this file, and ContextStream is off in this folder on this machine only",
            Some(&resolved),
        )
    } else if holds_block {
        SurfaceCheck::problem(
            "rules_project",
            CheckStatus::Warn,
            "ContextStream is off in this folder, and its rules file still holds the ContextStream block",
            Some(&resolved),
            &format!("contextstream-mcp off {}", project.display()),
        )
    } else {
        SurfaceCheck::pass(
            "rules_project",
            "no ContextStream block, on purpose: ContextStream is off in this folder",
            Some(&resolved),
        )
    }
}

fn check_rules_file(
    surface: &'static str,
    path: &Path,
    missing_status: CheckStatus,
    fix: &str,
) -> SurfaceCheck {
    let resolved = super::rules::resolve_rules_file_path(path);
    let path = resolved.as_path();
    if !path.exists() {
        return SurfaceCheck::problem(
            surface,
            missing_status,
            "rules file missing",
            Some(path),
            fix,
        );
    }
    match std::fs::read_to_string(path) {
        Ok(content)
            if content_has_owned_contextstream_rules(&content)
                && has_duplicated_generated_frontmatter(&content) =>
        {
            SurfaceCheck::problem(
                surface,
                missing_status,
                "managed ContextStream rules start with duplicated front matter",
                Some(path),
                fix,
            )
        }
        Ok(content) if content_has_owned_contextstream_rules(&content) => {
            let installed_hash = mcp_types::rules_hash::extract_hash_marker(&content);
            let canonical_hash = mcp_types::rules_hash::canonical_rules_hash();
            match (installed_hash.as_deref(), canonical_hash) {
                (Some(installed), Some(canonical)) if installed != canonical => {
                    SurfaceCheck::problem(
                        surface,
                        missing_status,
                        "managed ContextStream rules are stale",
                        Some(path),
                        fix,
                    )
                }
                (None, Some(_)) => SurfaceCheck::problem(
                    surface,
                    missing_status,
                    "managed ContextStream rules predate content-hash verification",
                    Some(path),
                    fix,
                ),
                _ => SurfaceCheck::pass(
                    surface,
                    "managed ContextStream rules present and current",
                    Some(path),
                ),
            }
        }
        Ok(_) => SurfaceCheck::problem(
            surface,
            missing_status,
            "file exists but has no ContextStream block",
            Some(path),
            fix,
        ),
        Err(e) => SurfaceCheck::problem(
            surface,
            CheckStatus::Fail,
            format!("unreadable: {}", e),
            Some(path),
            fix,
        ),
    }
}

/// Cascade hook entry fields documented at docs.devin.ai/desktop/cascade/hooks.
fn windsurf_entry_keys_valid(entry: &Value) -> bool {
    entry
        .as_object()
        .map(|obj| {
            obj.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "command" | "powershell" | "show_output" | "working_directory"
                )
            })
        })
        .unwrap_or(false)
}

/// Check the hooks surface for one editor: the hook entries, the helper binary
/// they all call, and (for Codex) live shell execution + trust status.
fn check_hooks(editor: &Editor) -> SurfaceCheck {
    if matches!(editor, Editor::Codex) {
        return check_codex_hooks();
    }
    let check = check_hooks_config(editor);
    if super::hooks::hooks_run_from_path(editor) {
        return with_path_helper_check(check, super::hooks::path_helper_problem());
    }
    with_helper_check(check, super::hooks::managed_helper_problem())
}

fn check_codex_hooks() -> SurfaceCheck {
    const SURFACE: &str = "hooks";
    let fix = "contextstream-mcp update-hooks --scope global --editors codex";
    let Some(path) = super::hooks::hook_config_path(&Editor::Codex) else {
        return SurfaceCheck::skipped(SURFACE, "no hook config path for this editor");
    };
    check_codex_hooks_at(
        &path,
        super::codex_hooks::codex_config_toml_path().as_deref(),
        &super::hooks::managed_binary_path(),
        super::hooks::managed_helper_problem(),
        fix,
    )
}

fn check_codex_hooks_at(
    path: &Path,
    config_toml_path: Option<&Path>,
    managed_binary: &Path,
    helper_problem: Option<String>,
    fix: &str,
) -> SurfaceCheck {
    const SURFACE: &str = "hooks";
    if !path.exists() {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Fail,
            "hooks file missing",
            Some(path),
            fix,
        );
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) => {
            return SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                format!("unreadable: {error}"),
                Some(path),
                fix,
            );
        }
    };
    let parsed = match try_parse_json_like(&content) {
        Ok(parsed) => parsed,
        Err(error) => {
            return SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                format!("does not parse: {error}"),
                Some(path),
                fix,
            );
        }
    };

    if let Err(missing_detail) = super::codex_hooks::find_installed_codex_notice_handler(
        &parsed,
        managed_binary,
        cfg!(windows),
    ) {
        return SurfaceCheck::problem(SURFACE, CheckStatus::Fail, missing_detail, Some(path), fix);
    }

    if let Some(problem) = helper_problem {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Fail,
            format!(
                "the helper binary the hooks run is unusable: {problem}, so every hook fails silently"
            ),
            Some(managed_binary),
            "contextstream-mcp doctor --repair",
        );
    }

    let schema_result = super::codex_hooks::validate_codex_notice_hooks_for_platform(
        &parsed,
        managed_binary,
        cfg!(windows),
    )
    .and_then(|notices| {
        super::codex_hooks::validate_codex_context_hooks_for_platform(
            &parsed,
            managed_binary,
            cfg!(windows),
        )
        .map(|context| notices + context)
    });
    let probe_result =
        super::codex_hooks::probe_installed_codex_hook_for_doctor(path, &parsed, managed_binary);

    match (schema_result, probe_result) {
        (Err(schema_err), Err(probe_err)) => SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Fail,
            format!("{schema_err}; live shell probe failed: {probe_err}"),
            Some(path),
            fix,
        ),
        (Err(schema_err), Ok(())) => {
            SurfaceCheck::problem(SURFACE, CheckStatus::Fail, schema_err, Some(path), fix)
        }
        (Ok(_), Err(probe_err)) => SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Fail,
            format!("live Codex hook execution failed: {probe_err}"),
            Some(path),
            "contextstream-mcp doctor --repair --scope global --editors codex",
        ),
        (Ok(count), Ok(())) => {
            match super::codex_hooks::inspect_codex_hook_trust_for_platform(
                path,
                &parsed,
                config_toml_path,
                managed_binary,
                cfg!(windows),
            ) {
                Ok(super::codex_hooks::CodexHookTrustState::Trusted { .. }) => {
                    // Codex skips an unapproved hook without a word: a hook
                    // would be written and never run.
                    let context_waiting =
                        super::codex_hooks::codex_context_hooks_awaiting_approval(
                            path,
                            &parsed,
                            config_toml_path,
                            managed_binary,
                            cfg!(windows),
                        );
                    if !context_waiting.is_empty() {
                        return SurfaceCheck::warning(
                            SURFACE,
                            format!(
                                "hook execution verified, but ContextStream's {} under {} {} not approved in Codex, so Codex does not run {} and a Codex session gets no ContextStream context at its start or with a message; approve {} when Codex asks at its next start, or run /hooks in Codex CLI",
                                if context_waiting.len() == 1 { "hook" } else { "hooks" },
                                context_waiting.join(" and "),
                                if context_waiting.len() == 1 { "is" } else { "are" },
                                if context_waiting.len() == 1 { "it" } else { "them" },
                                if context_waiting.len() == 1 { "it" } else { "them" },
                            ),
                            Some(path),
                            None,
                        );
                    }
                    let waiting = super::codex_hooks::codex_live_progress_hooks_awaiting_approval(
                        path,
                        &parsed,
                        config_toml_path,
                        managed_binary,
                        cfg!(windows),
                    );
                    if waiting.is_empty() {
                        SurfaceCheck::pass(
                            SURFACE,
                            format!(
                                "{count} current managed hook entries installed; shell execution verified; trusted in Codex"
                            ),
                            Some(path),
                        )
                    } else {
                        SurfaceCheck::warning(
                            SURFACE,
                            format!(
                                "hook execution verified, but the live-progress hook under {} is not approved in Codex, so Codex does not run it and a Codex session is not kept alive, shown or ended in live progress; run /hooks in Codex CLI to review/approve and reload your Codex session",
                                waiting.join(" and ")
                            ),
                            Some(path),
                            None,
                        )
                    }
                }
                Ok(super::codex_hooks::CodexHookTrustState::Modified { .. }) => {
                    SurfaceCheck::warning(
                        SURFACE,
                        "hook execution verified, but the hook command changed since Codex last trusted it; run /hooks in Codex CLI to review/approve and reload your Codex session",
                        Some(path),
                        None,
                    )
                }
                Ok(super::codex_hooks::CodexHookTrustState::Untrusted { .. }) => {
                    SurfaceCheck::warning(
                        SURFACE,
                        "hook execution verified, but Codex has not recorded trust for this hook yet; run /hooks in Codex CLI to review/approve and reload your Codex session",
                        Some(path),
                        None,
                    )
                }
                Ok(super::codex_hooks::CodexHookTrustState::DisabledByHookState { .. }) => {
                    SurfaceCheck::warning(
                        SURFACE,
                        "hook execution verified, but this hook is disabled in ~/.codex/config.toml ([hooks.state]); re-enable via /hooks in Codex CLI and reload your Codex session",
                        Some(path),
                        None,
                    )
                }
                Ok(super::codex_hooks::CodexHookTrustState::DisabledByFeatureFlag { .. }) => {
                    SurfaceCheck::warning(
                        SURFACE,
                        "hook execution verified, but Codex hooks are disabled (`[features].codex_hooks = false` in ~/.codex/config.toml); set `codex_hooks = true` and reload Codex",
                        Some(path),
                        None,
                    )
                }
                Err(error) => SurfaceCheck::warning(
                    SURFACE,
                    format!(
                        "hook execution verified, but could not inspect Codex trust state in ~/.codex/config.toml: {error}"
                    ),
                    Some(path),
                    None,
                ),
            }
        }
    }
}

/// The same for hooks that run `contextstream-mcp` from the PATH (the public
/// Antigravity plugin's): they do nothing, quietly, when it is not there.
fn with_path_helper_check(check: SurfaceCheck, problem: Option<String>) -> SurfaceCheck {
    match problem {
        Some(problem) if check.status == CheckStatus::Pass => SurfaceCheck::problem(
            "hooks",
            CheckStatus::Fail,
            format!(
                "the hooks run `contextstream-mcp` from the PATH and it is unusable: {problem}, so every hook does nothing"
            ),
            None,
            "npx -y @contextstream/mcp-server setup",
        ),
        _ => check,
    }
}

/// Fail a passing hooks check when the helper binary every managed hook runs
/// is missing or unusable. The entries still look installed in that case, so
/// without this every hook fails silently (#296). A check that already failed
/// keeps its own, more specific, detail.
fn with_helper_check(check: SurfaceCheck, helper_problem: Option<String>) -> SurfaceCheck {
    match helper_problem {
        Some(problem) if check.status == CheckStatus::Pass => SurfaceCheck::problem(
            "hooks",
            CheckStatus::Fail,
            format!(
                "the helper binary the hooks run is unusable: {problem}, so every hook fails silently"
            ),
            Some(&super::hooks::managed_binary_path()),
            "contextstream-mcp doctor --repair",
        ),
        _ => check,
    }
}

/// Check the hook entries for one editor.
fn check_hooks_config(editor: &Editor) -> SurfaceCheck {
    const SURFACE: &str = "hooks";
    let fix = format!(
        "contextstream-mcp update-hooks --scope global --editors {}",
        editor.id()
    );

    if !editor.installs_hooks() {
        return SurfaceCheck::skipped(
            SURFACE,
            match editor {
                Editor::KiloCode => "Kilo has no hook system (content watcher covers freshness)",
                _ => "editor has no hook lifecycle",
            },
        );
    }

    let home = match dirs::home_dir() {
        Some(home) => home,
        None => {
            return SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                "cannot resolve home directory",
                None,
                &fix,
            )
        }
    };

    // The clients whose hooks only hand a session its context.
    if let Some(found) = super::context_hooks::check(editor) {
        return match found.outcome {
            Ok(count) => SurfaceCheck::pass(
                SURFACE,
                format!("{count} current managed hook entries installed"),
                Some(&found.path),
            ),
            // Where running setup again changes nothing (a switch of the
            // client's that the person set), the problem names its own fix.
            Err(problem) => SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                problem.detail,
                Some(&found.path),
                problem.fix.as_deref().unwrap_or(&fix),
            ),
        };
    }

    match editor {
        Editor::ClaudeCode => {
            let path = home.join(".claude").join("settings.json");
            check_hook_file_has_owned_contextstream(editor, &path, &fix)
        }
        Editor::Cursor => {
            let path = home.join(".cursor").join("hooks.json");
            check_hook_file_has_owned_contextstream(editor, &path, &fix)
        }
        // Mid-run coordination notices only; these editors keep no
        // enforcement hooks.
        Editor::Codex | Editor::Antigravity => match super::hooks::hook_config_path(editor) {
            Some(path) => check_hook_file_has_owned_contextstream(editor, &path, &fix),
            None => SurfaceCheck::skipped(SURFACE, "no hook config path for this editor"),
        },
        Editor::Windsurf => {
            let path = home.join(".codeium").join("windsurf").join("hooks.json");
            let base = check_hook_file_has_owned_contextstream(editor, &path, &fix);
            if base.status != CheckStatus::Pass {
                return base;
            }
            // Schema hygiene: entries must only carry documented Cascade keys
            // (a `type: "command"` leak or missing powershell-on-Windows means
            // hooks silently never fire).
            let parsed = match std::fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|content| try_parse_json_like(&content))
            {
                Ok(parsed) => parsed,
                Err(error) => {
                    return SurfaceCheck::problem(
                        SURFACE,
                        CheckStatus::Fail,
                        format!("could not revalidate hook schema: {error}"),
                        Some(&path),
                        &fix,
                    )
                }
            };
            let all_valid = parsed
                .get("hooks")
                .and_then(Value::as_object)
                .map(|events| {
                    events.values().all(|entries| {
                        entries
                            .as_array()
                            .map(|list| {
                                list.iter()
                                    .filter(|entry| {
                                        entry
                                            .get("command")
                                            .and_then(Value::as_str)
                                            .map(super::hooks::is_owned_contextstream_hook_command)
                                            .unwrap_or(false)
                                    })
                                    .all(windsurf_entry_keys_valid)
                            })
                            .unwrap_or(true)
                    })
                })
                .unwrap_or(false);
            if all_valid {
                base
            } else {
                SurfaceCheck::problem(
                    SURFACE,
                    CheckStatus::Fail,
                    "contextstream entries carry undocumented Cascade fields",
                    Some(&path),
                    &fix,
                )
            }
        }
        Editor::Cline | Editor::RooCode => {
            let dir = if matches!(editor, Editor::Cline) {
                home.join("Documents")
                    .join("Cline")
                    .join("Rules")
                    .join("Hooks")
            } else {
                home.join(".roo").join("hooks")
            };
            match super::hooks::validate_managed_wrapper_set(&dir) {
                Ok(count) => SurfaceCheck::pass(
                    SURFACE,
                    format!("{count} current managed wrapper scripts installed"),
                    Some(&dir),
                ),
                Err(detail) => {
                    SurfaceCheck::problem(SURFACE, CheckStatus::Fail, detail, Some(&dir), &fix)
                }
            }
        }
        _ => SurfaceCheck::skipped(SURFACE, "no hook check for this editor"),
    }
}

fn check_hook_file_has_owned_contextstream(
    editor: &Editor,
    path: &Path,
    fix: &str,
) -> SurfaceCheck {
    const SURFACE: &str = "hooks";
    if !path.exists() {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Fail,
            "hooks file missing",
            Some(path),
            fix,
        );
    }
    match std::fs::read_to_string(path) {
        Ok(content) => match try_parse_json_like(&content) {
            Ok(value) => match super::hooks::validate_managed_hook_config(editor, &value) {
                Ok(count) => SurfaceCheck::pass(
                    SURFACE,
                    format!("{count} current managed hook entries installed"),
                    Some(path),
                ),
                Err(detail) => {
                    SurfaceCheck::problem(SURFACE, CheckStatus::Fail, detail, Some(path), fix)
                }
            },
            Err(error) => SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                format!("does not parse: {error}"),
                Some(path),
                fix,
            ),
        },
        Err(e) => SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Fail,
            format!("unreadable: {}", e),
            Some(path),
            fix,
        ),
    }
}

/// Run scoped filesystem checks for one editor (no network).
/// A project file the rules no longer live in that still holds a
/// ContextStream block (an older release wrote it there).
fn legacy_project_block(editor: &Editor, project: &Path) -> Option<PathBuf> {
    editor
        .legacy_cleanup_only_rules_paths(Some(project))
        .into_iter()
        .find(|path| {
            std::fs::read_to_string(path)
                .is_ok_and(|content| content_has_owned_contextstream_rules(&content))
        })
}

fn check_editor_surfaces(
    editor: &Editor,
    project_path: Option<&Path>,
    scope: DoctorScope,
    expected_installation_id: Option<Uuid>,
    expected_api_key: Option<&str>,
) -> Vec<SurfaceCheck> {
    let mut checks = Vec::new();

    // Global MCP config.
    if scope.include_global() {
        if matches!(editor, Editor::Aider) {
            checks.push(SurfaceCheck::skipped(
                "mcp_global",
                "Aider does not use MCP",
            ));
        } else {
            let fix = format!(
                "contextstream-mcp update-configs --scope global --editors {}",
                editor.id()
            );
            match editor.mcp_config_path() {
                Some(path) => checks.push(check_mcp_config_file_with_api_key(
                    editor,
                    "mcp_global",
                    &path,
                    CheckStatus::Fail,
                    expected_installation_id,
                    expected_api_key,
                    &fix,
                )),
                None => checks.push(SurfaceCheck::skipped("mcp_global", "no global config path")),
            }
        }
    }

    // Project MCP config (optional surface — global keeps the editor working).
    if scope.include_project() {
        if let Some(project) = project_path {
            if editor.supports_project_mcp_config() {
                if let Some(path) = editor.project_mcp_config_path(project) {
                    let fix = format!(
                        "contextstream-mcp update-configs --scope project --editors {}",
                        editor.id()
                    );
                    checks.push(check_mcp_config_file_with_api_key(
                        editor,
                        "mcp_project",
                        &path,
                        CheckStatus::Warn,
                        expected_installation_id,
                        expected_api_key,
                        &fix,
                    ));
                }
            }

            // Project rules.
            if let Some(path) = editor.rules_path(Some(project)) {
                let fix = format!(
                    "contextstream-mcp update-rules --scope project --editors {}",
                    editor.id()
                );
                // ContextStream is off in this folder: `off` took the block
                // out, so a file without it is as it should be.
                if !mcp_session::active::resolve_active(project).is_on() {
                    checks.push(check_project_rules_in_an_off_folder(&path, project));
                } else {
                    let mut check =
                        check_rules_file("rules_project", &path, CheckStatus::Fail, &fix);
                    // A project header names only the project; the whole block
                    // has to come from the editor's global rules file.
                    let header_only =
                        std::fs::read_to_string(super::rules::resolve_rules_file_path(&path))
                            .is_ok_and(|content| super::rules::content_is_project_header(&content));
                    if header_only && super::rules::project_header_lacks_global_rules(editor) {
                        check = SurfaceCheck::problem(
                        "rules_project",
                        CheckStatus::Fail,
                        "project rules name only the project, and the global rules they rely on are missing",
                        Some(&path),
                        &format!(
                            "contextstream-mcp update-rules --scope all --editors {}",
                            editor.id()
                        ),
                    );
                    }
                    // A ContextStream block an older release left in a project file
                    // the rules no longer live in (Claude Code's project CLAUDE.md):
                    // every session in this project loads it. Only the person's own
                    // `update-rules --scope project` here takes it out.
                    if check.status == CheckStatus::Pass {
                        if let Some(left) = legacy_project_block(editor, project) {
                            check = SurfaceCheck::problem(
                            "rules_project",
                            CheckStatus::Warn,
                            "an older release's ContextStream block is still in a project file the rules no longer live in",
                            Some(&left),
                            &fix,
                        );
                        }
                    }
                    checks.push(check);
                }
            }
        } else {
            checks.push(SurfaceCheck::problem(
                "project_scope",
                CheckStatus::Fail,
                "cannot resolve the current project directory",
                None,
                "run doctor from the project directory or use --scope global",
            ));
        }
    }

    // Global rules (some editors have none — skip silently via None).
    if scope.include_global() {
        if let Some(path) = editor.rules_path(None) {
            let fix = format!(
                "contextstream-mcp update-rules --scope global --editors {}",
                editor.id()
            );
            checks.push(if super::rules::global_rules_held_back(editor) {
                // The setting `projects`: no block here on purpose.
                check_held_back_global_rules(editor, &path, &fix)
            } else {
                match super::rules::global_rules_left_without_block(editor) {
                    // The rules live in this machine's project files, which the
                    // project rules check covers.
                    Some(kept) => SurfaceCheck::pass(
                        "rules_global",
                        "no ContextStream block: this machine keeps the rules in project files",
                        Some(&kept),
                    ),
                    None => check_rules_file("rules_global", &path, CheckStatus::Warn, &fix),
                }
            });
        }

        checks.push(check_hooks(editor));
        if matches!(editor, Editor::ClaudeCode) {
            checks.push(check_claude_auto_memory());
        }
        if matches!(editor, Editor::Antigravity) {
            checks.push(check_antigravity_plugin());
        }
    }

    checks
}

/// Antigravity loads ContextStream's rules, skill and hooks from one plugin
/// folder, and only while the folder has a manifest and the plugin is on.
/// The rules and hooks have their own checks; this one covers the rest.
fn check_antigravity_plugin() -> SurfaceCheck {
    use super::antigravity_plugin::{self as plugin, ManifestState};
    const SURFACE: &str = "plugin";
    const FIX: &str = "contextstream-mcp doctor --repair --scope global --editors antigravity";

    let manifest = plugin::manifest_path();
    match plugin::manifest_state() {
        ManifestState::Missing => {
            return SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                "plugin manifest missing, so Antigravity loads none of the ContextStream rules, skill or hooks",
                manifest.as_deref(),
                FIX,
            )
        }
        ManifestState::Unreadable(detail) => {
            return SurfaceCheck::problem(
                SURFACE,
                CheckStatus::Fail,
                format!("plugin manifest is unreadable ({detail}), so Antigravity skips the plugin"),
                manifest.as_deref(),
                FIX,
            )
        }
        ManifestState::Present => {}
    }
    if plugin::disabled_in_antigravity() {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Warn,
            "the ContextStream plugin is turned off in Antigravity",
            plugin::plugin_dir().as_deref(),
            "agy plugin enable contextstream (or turn it on in Antigravity's plugin settings)",
        );
    }
    if let Some(path) = super::hooks::legacy_antigravity_hook_entry_path() {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Warn,
            "an older ContextStream hook entry is still here, so each hook runs twice",
            Some(&path),
            FIX,
        );
    }
    if let Some(path) = super::rules::retired_antigravity_gemini_md_rules() {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Warn,
            "older ContextStream rules here also load into Antigravity, from the same rules budget",
            Some(&path),
            FIX,
        );
    }
    if !plugin::skill_installed() {
        return SurfaceCheck::problem(
            SURFACE,
            CheckStatus::Warn,
            "the contextstream skill (the full reference) is missing",
            plugin::skill_path().as_deref(),
            FIX,
        );
    }
    SurfaceCheck::pass(
        SURFACE,
        "ContextStream plugin installed and on",
        plugin::plugin_dir().as_deref(),
    )
}

/// Claude Code auto memory competes with ContextStream: while it is on, the
/// host's system prompt routes "remember" and preferences to local files.
fn check_claude_auto_memory() -> SurfaceCheck {
    const SURFACE: &str = "claude_auto_memory";
    const FIX: &str = "contextstream-mcp doctor --repair --scope global --editors claude";
    let (files, projects) = super::hooks::count_claude_auto_memory_files();
    let local_files = if files == 0 {
        String::new()
    } else {
        format!(
            " {files} local memory file(s) in {projects} project(s) may not be in ContextStream; copy them with `contextstream-mcp import-local-memory`."
        )
    };
    match super::hooks::claude_auto_memory_setting() {
        Some(super::hooks::ClaudeAutoMemory::Off) => SurfaceCheck::pass(
            SURFACE,
            format!(
                "auto memory is off; memories and preferences are saved to ContextStream.{local_files}"
            ),
            None,
        ),
        Some(super::hooks::ClaudeAutoMemory::On)
            if !mcp_client::activation::keep_claude_auto_memory_preference().unwrap_or(false) =>
        {
            let settings = super::hooks::claude_code_settings_display();
            SurfaceCheck::pass(
                SURFACE,
                format!(
                    "Claude Code auto memory is on because {settings} sets autoMemoryEnabled: true; setup and repair leave that choice alone, and ContextStream's hook still sends new memory writes to ContextStream.{local_files}"
                ),
                None,
            )
        }
        Some(_) if mcp_client::activation::keep_claude_auto_memory_preference().unwrap_or(false) => {
            SurfaceCheck::pass(
                SURFACE,
                format!(
                    "Claude Code auto memory is kept on by setup preference (--keep-claude-auto-memory); memories saved by Claude stay in ~/.claude/projects/*/memory.{local_files}"
                ),
                None,
            )
        }
        Some(_) => SurfaceCheck::warning(
            SURFACE,
            format!(
                "Claude Code auto memory is on: its system prompt saves \"remember\" requests and preferences to ~/.claude/projects/*/memory instead of ContextStream.{local_files}"
            ),
            None,
            Some(FIX),
        ),
        None => SurfaceCheck::skipped(SURFACE, "Claude settings could not be read"),
    }
}

/// Compatibility wrapper used by the compact post-setup summary.
pub fn check_editor(editor: &Editor, project_path: Option<&Path>) -> EditorReport {
    let installation_result = mcp_client::activation::existing_installation_id();
    let expected_installation_id = installation_result.as_ref().ok().copied().flatten();
    let scope = if project_path.is_some() {
        DoctorScope::All
    } else {
        DoctorScope::Global
    };
    let expected_api_key = doctor_client_config()
        .ok()
        .and_then(|cfg| cfg.api_key)
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty());
    let mut checks = check_editor_surfaces(
        editor,
        project_path,
        scope,
        expected_installation_id,
        expected_api_key.as_deref(),
    );
    if installation_result.is_err() {
        checks.insert(
            0,
            SurfaceCheck::failure(
                "installation",
                "installation identity is unreadable; managed config identity cannot be trusted",
                None,
                None,
            ),
        );
    } else if expected_installation_id.is_none() {
        checks.insert(
            0,
            SurfaceCheck::failure(
                "installation",
                "installation identity is missing; managed config identity cannot be correlated",
                None,
                Some("contextstream-mcp setup"),
            ),
        );
    }
    EditorReport {
        editor: editor.id(),
        editor_name: editor.display_name(),
        checks,
        readiness: HarnessReadinessReport {
            harness_id: editor.harness_id(),
            teaching_load_evidence: editor.profile().teaching_load_evidence,
            local: unavailable_readiness_snapshot(
                editor,
                "readiness is not queried during the compact setup summary",
            ),
            remote: unavailable_readiness_snapshot(
                editor,
                "readiness is not queried during the compact setup summary",
            ),
        },
    }
}

fn evidence_source_rank(source: ReadinessEvidenceSource) -> u8 {
    match source {
        ReadinessEvidenceSource::ManagedMcpConfig => 0,
        ReadinessEvidenceSource::ManagedRules => 1,
        ReadinessEvidenceSource::InstructionsLoadedHook => 2,
        ReadinessEvidenceSource::McpProtocolRequest => 3,
        ReadinessEvidenceSource::InitTool => 4,
        ReadinessEvidenceSource::ContextTool => 5,
        ReadinessEvidenceSource::ComplianceCheck => 6,
        ReadinessEvidenceSource::RuntimeBehavior => 7,
    }
}

fn default_missing_stage_status(
    editor: &Editor,
    stage: HarnessReadinessStage,
) -> ReadinessEvidenceStatus {
    let profile = editor.profile();
    match stage {
        HarnessReadinessStage::Configured
        | HarnessReadinessStage::Connected
        | HarnessReadinessStage::Grounded
            if profile.mcp_support == McpTransportSupport::None =>
        {
            ReadinessEvidenceStatus::NotObservable
        }
        HarnessReadinessStage::Loaded
            if profile.teaching_load_evidence == TeachingLoadEvidence::NotObservable =>
        {
            ReadinessEvidenceStatus::NotObservable
        }
        HarnessReadinessStage::Practicing
            if profile.teaching_load_evidence == TeachingLoadEvidence::NotObservable
                && !profile.dynamic_guidance =>
        {
            ReadinessEvidenceStatus::NotObservable
        }
        _ => ReadinessEvidenceStatus::Pending,
    }
}

fn strongest_stage_status(
    evidence: &[HarnessReadinessEvidence],
    fallback: ReadinessEvidenceStatus,
) -> ReadinessEvidenceStatus {
    for status in [
        ReadinessEvidenceStatus::Failed,
        ReadinessEvidenceStatus::Stale,
        ReadinessEvidenceStatus::Verified,
        ReadinessEvidenceStatus::Inferred,
        ReadinessEvidenceStatus::Pending,
        ReadinessEvidenceStatus::NotObservable,
    ] {
        if evidence.iter().any(|item| item.status == status) {
            return status;
        }
    }
    fallback
}

fn classify_readiness_snapshot(
    editor: &Editor,
    stages: &[ReadinessStageReport],
    highest_ready_stage: Option<HarnessReadinessStage>,
) -> ReadinessSnapshotState {
    if stages
        .iter()
        .any(|stage| stage.status == ReadinessEvidenceStatus::Failed)
    {
        return ReadinessSnapshotState::Failed;
    }
    if stages
        .iter()
        .any(|stage| stage.status == ReadinessEvidenceStatus::Stale)
    {
        return ReadinessSnapshotState::Stale;
    }
    let Some(highest) = highest_ready_stage else {
        return if stages
            .iter()
            .all(|stage| stage.status == ReadinessEvidenceStatus::NotObservable)
        {
            ReadinessSnapshotState::NotObservable
        } else {
            ReadinessSnapshotState::Missing
        };
    };
    if editor.profile().teaching_load_evidence == TeachingLoadEvidence::NotObservable
        && highest.rank() >= HarnessReadinessStage::Taught.rank()
        && highest.rank() < HarnessReadinessStage::Grounded.rank()
    {
        return ReadinessSnapshotState::NotObservable;
    }
    if highest.rank() >= HarnessReadinessStage::Grounded.rank() {
        ReadinessSnapshotState::Ready
    } else {
        ReadinessSnapshotState::Partial
    }
}

fn readiness_snapshot_from_evidence(
    editor: &Editor,
    mut evidence: Vec<HarnessReadinessEvidence>,
) -> ReadinessSnapshot {
    evidence.sort_by_key(|item| {
        (
            item.stage.rank(),
            evidence_source_rank(item.source),
            item.observed_at,
        )
    });
    let highest_ready_stage = highest_effective_stage(&evidence);
    let stages = HarnessReadinessStage::ALL
        .iter()
        .copied()
        .map(|stage| {
            let stage_evidence: Vec<_> = evidence
                .iter()
                .filter(|item| item.stage == stage)
                .cloned()
                .collect();
            ReadinessStageReport {
                stage,
                status: strongest_stage_status(
                    &stage_evidence,
                    default_missing_stage_status(editor, stage),
                ),
                evidence: stage_evidence,
            }
        })
        .collect::<Vec<_>>();
    ReadinessSnapshot {
        state: classify_readiness_snapshot(editor, &stages, highest_ready_stage),
        highest_ready_stage,
        stages,
        detail: None,
    }
}

fn unavailable_readiness_snapshot(editor: &Editor, detail: impl Into<String>) -> ReadinessSnapshot {
    let mut snapshot = readiness_snapshot_from_evidence(editor, Vec::new());
    snapshot.state = ReadinessSnapshotState::Unavailable;
    snapshot.detail = Some(detail.into());
    snapshot
}

fn failed_readiness_snapshot(editor: &Editor, detail: impl Into<String>) -> ReadinessSnapshot {
    let mut snapshot = readiness_snapshot_from_evidence(editor, Vec::new());
    snapshot.state = ReadinessSnapshotState::Failed;
    snapshot.detail = Some(detail.into());
    snapshot
}

fn current_versions(editor: &Editor) -> CurrentHarnessVersions<'static> {
    CurrentHarnessVersions {
        teaching_version: HARNESS_TEACHING_VERSION,
        managed_config_version: (editor.profile().mcp_support != McpTransportSupport::None)
            .then_some(MANAGED_CONFIG_VERSION),
        rules_hash: mcp_types::rules_hash::canonical_rules_hash(),
    }
}

fn local_readiness_snapshot(
    editor: &Editor,
    installation_id: Option<Uuid>,
    ledger: std::result::Result<Option<&HarnessReadinessLedger>, &str>,
) -> ReadinessSnapshot {
    match ledger {
        Ok(Some(ledger)) if Some(ledger.installation_id) != installation_id => {
            failed_readiness_snapshot(
                editor,
                "local readiness belongs to a different or missing installation identity",
            )
        }
        Ok(Some(ledger)) => readiness_snapshot_from_evidence(
            editor,
            effective_evidence_records_for(
                &ledger.evidence,
                editor.harness_id(),
                current_versions(editor),
            ),
        ),
        Ok(None) => readiness_snapshot_from_evidence(editor, Vec::new()),
        Err(detail) => failed_readiness_snapshot(editor, detail),
    }
}

fn remote_status_evidence(status: HarnessReadinessStatusResponse) -> Vec<HarnessReadinessEvidence> {
    status
        .evidence
        .into_iter()
        .map(|evidence| HarnessReadinessEvidence {
            schema_version: mcp_types::HARNESS_READINESS_SCHEMA_VERSION,
            harness_id: evidence.harness_id,
            stage: evidence.stage,
            status: evidence.status,
            source: evidence.source,
            observed_at: evidence.occurred_at,
            teaching_version: evidence.teaching_version,
            managed_config_version: evidence.managed_config_version,
            rules_hash: evidence.rules_hash,
        })
        .collect()
}

fn remote_readiness_snapshot(
    editor: &Editor,
    result: std::result::Result<HarnessReadinessStatusResponse, McpError>,
) -> ReadinessSnapshot {
    match result {
        Ok(status) => {
            let evidence = remote_status_evidence(status);
            readiness_snapshot_from_evidence(
                editor,
                effective_evidence_records_for(
                    &evidence,
                    editor.harness_id(),
                    current_versions(editor),
                ),
            )
        }
        Err(McpError::Http { status: 404, .. }) => unavailable_readiness_snapshot(
            editor,
            "the server readiness endpoint is not available on this deployment yet",
        ),
        Err(error) if error.is_retryable() => unavailable_readiness_snapshot(
            editor,
            "remote readiness is temporarily unavailable; local evidence remains available for diagnostics but cannot verify a server-observed connection",
        ),
        Err(_) => failed_readiness_snapshot(
            editor,
            "remote readiness response was rejected or failed identity validation",
        ),
    }
}

fn readiness_check(
    surface: &'static str,
    snapshot: &ReadinessSnapshot,
    stale_fix: Option<&str>,
) -> SurfaceCheck {
    let highest = snapshot
        .highest_ready_stage
        .map(|stage| format!("{stage:?}").to_ascii_lowercase());
    match snapshot.state {
        ReadinessSnapshotState::Ready => SurfaceCheck::pass(
            surface,
            format!(
                "current evidence reaches {}",
                highest.as_deref().unwrap_or("grounded")
            ),
            None,
        ),
        ReadinessSnapshotState::Partial => SurfaceCheck::warning(
            surface,
            format!(
                "current evidence reaches {}; run the harness and call init/context to prove use",
                highest.as_deref().unwrap_or("an early stage")
            ),
            None,
            None,
        ),
        ReadinessSnapshotState::Stale => SurfaceCheck::failure(
            surface,
            "evidence is stale for the current teaching/config/rules identity",
            None,
            stale_fix,
        ),
        ReadinessSnapshotState::Missing => SurfaceCheck::warning(
            surface,
            "no readiness evidence has been observed yet",
            None,
            None,
        ),
        ReadinessSnapshotState::NotObservable => SurfaceCheck::warning(
            surface,
            "this harness cannot directly prove that teaching entered context",
            None,
            None,
        ),
        ReadinessSnapshotState::Failed => SurfaceCheck::failure(
            surface,
            snapshot
                .detail
                .as_deref()
                .unwrap_or("readiness state failed validation"),
            None,
            stale_fix,
        ),
        ReadinessSnapshotState::Unavailable => SurfaceCheck::warning(
            surface,
            snapshot
                .detail
                .as_deref()
                .unwrap_or("readiness source is unavailable"),
            None,
            None,
        ),
    }
}

fn snapshot_has_verified_stage_from(
    snapshot: &ReadinessSnapshot,
    stage: HarnessReadinessStage,
    sources: &[ReadinessEvidenceSource],
) -> bool {
    snapshot.stages.iter().any(|stage_report| {
        stage_report.stage == stage
            && stage_report.evidence.iter().any(|evidence| {
                evidence.status == ReadinessEvidenceStatus::Verified
                    && sources.contains(&evidence.source)
            })
    })
}

fn activation_guidance_for_editor(
    report: &EditorReport,
    shared_failure: bool,
) -> EditorActivationGuidance {
    let editor = Editor::from_id(report.editor)
        .expect("doctor reports are constructed only from enabled editor identities");
    let has_editor_failure = report.checks.iter().any(|check| {
        check.status == CheckStatus::Fail
            && !matches!(check.surface, "readiness_local" | "readiness_remote")
    });
    let has_failed_readiness =
        matches!(report.readiness.local.state, ReadinessSnapshotState::Failed)
            || matches!(
                report.readiness.remote.state,
                ReadinessSnapshotState::Failed
            );

    if shared_failure || has_editor_failure || has_failed_readiness {
        let next_step = report
            .checks
            .iter()
            .find(|check| check.status == CheckStatus::Fail)
            .and_then(|check| check.fix.as_deref())
            .map(|fix| format!("{fix}; then rerun doctor."))
            .unwrap_or_else(|| {
                "Resolve the failing check shown above; if it has no fix, rerun setup for this editor. Then rerun doctor."
                    .to_string()
            });
        return EditorActivationGuidance {
            editor_name: report.editor_name,
            state: ActivationGuidanceState::RepairRequired,
            status: "managed setup is not healthy enough to verify activation".to_string(),
            next_step,
        };
    }

    if !editor.has_mcp_transport() {
        return EditorActivationGuidance {
            editor_name: report.editor_name,
            state: ActivationGuidanceState::RulesOnly,
            status: "rules are configured; this integration has no MCP transport or handshake"
                .to_string(),
            next_step: editor.activation_reload_instruction().to_string(),
        };
    }

    let remote = &report.readiness.remote;
    if snapshot_has_verified_stage_from(
        remote,
        HarnessReadinessStage::Grounded,
        &[
            ReadinessEvidenceSource::InitTool,
            ReadinessEvidenceSource::ContextTool,
        ],
    ) {
        return EditorActivationGuidance {
            editor_name: report.editor_name,
            state: ActivationGuidanceState::GroundingObserved,
            status: "the server observed a version-current init/context grounding call for this installation and harness; checkout identity and answer quality are not inferred"
                .to_string(),
            next_step:
                "Confirm the exact checkout binding and index status in the checkout-specific steps below."
                    .to_string(),
        };
    }

    if snapshot_has_verified_stage_from(
        remote,
        HarnessReadinessStage::Connected,
        &[ReadinessEvidenceSource::McpProtocolRequest],
    ) {
        return EditorActivationGuidance {
            editor_name: report.editor_name,
            state: ActivationGuidanceState::ConnectionObserved,
            status: "the server observed a real MCP protocol request for this installation and harness; exact checkout identity and grounding are still pending"
                .to_string(),
            next_step:
                "Confirm the exact checkout binding and index status in the checkout-specific steps below."
                    .to_string(),
        };
    }

    if remote.state == ReadinessSnapshotState::Unavailable {
        return EditorActivationGuidance {
            editor_name: report.editor_name,
            state: ActivationGuidanceState::ConnectionUnverified,
            status:
                "remote readiness is unavailable, so this doctor run cannot verify a connection"
                    .to_string(),
            next_step: format!(
                "{} Then rerun doctor; do not switch away from hosted MCP.",
                editor.activation_reload_instruction()
            ),
        };
    }

    EditorActivationGuidance {
        editor_name: report.editor_name,
        state: ActivationGuidanceState::RestartRequired,
        status: "no server-observed MCP handshake exists for the current managed identity"
            .to_string(),
        next_step: editor.activation_reload_instruction().to_string(),
    }
}

fn has_current_checkout_binding(project_path: Option<&Path>) -> bool {
    let Some(project_path) = project_path else {
        return false;
    };
    let Ok(Some(config)) = super::read_project_config(project_path) else {
        return false;
    };
    let valid_workspace = config
        .workspace_id
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok())
        .is_some_and(|value| !value.is_nil());
    let valid_project = config
        .project_id
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok())
        .is_some_and(|value| !value.is_nil());

    valid_workspace
        && valid_project
        && super::checkout_root_matches(config.checkout_root.as_deref(), project_path)
}

fn activation_guidance_lines(report: &DoctorReport, project_path: Option<&Path>) -> Vec<String> {
    if report.editors.is_empty() {
        return vec![
            "No coding harness is selected, so there is no runtime connection to verify."
                .to_string(),
            "Run contextstream-mcp setup --editors <editor-id> --project-path /path/to/project."
                .to_string(),
        ];
    }

    let shared_failure = report.installation.status == CheckStatus::Fail
        || report.credentials.status == CheckStatus::Fail;
    let mut lines = Vec::new();
    let mut has_mcp_editor = false;
    for editor_report in &report.editors {
        let guidance = activation_guidance_for_editor(editor_report, shared_failure);
        has_mcp_editor |=
            Editor::from_id(editor_report.editor).is_some_and(|editor| editor.has_mcp_transport());
        let marker = match guidance.state {
            ActivationGuidanceState::RepairRequired => "✗",
            ActivationGuidanceState::RulesOnly => "·",
            ActivationGuidanceState::RestartRequired => "○",
            ActivationGuidanceState::ConnectionUnverified => "⚠",
            ActivationGuidanceState::ConnectionObserved
            | ActivationGuidanceState::GroundingObserved => "✓",
        };
        lines.push(format!(
            "{marker} {}: {}.",
            guidance.editor_name, guidance.status
        ));
        lines.push(format!("  → {}", guidance.next_step));
    }

    if !has_mcp_editor {
        return lines;
    }

    let editor_ids = report.targeting.editors.join(",");
    if has_current_checkout_binding(project_path) {
        lines.push(
            "Before judging repository answers, ask the editor to run project(action=\"index_status\") for this exact checkout."
                .to_string(),
        );
        lines.push(
            "If it reports checkout_index_unconfirmed, checkout_not_registered, bridge_offline, or requires_sync_bridge, keep hosted MCP configured and repair the managed sync path."
                .to_string(),
        );
        lines.push(format!(
            "  → contextstream-mcp doctor --repair --scope global --editors {editor_ids}"
        ));
        lines.push(format!(
            "After index_status confirms this exact checkout is ready, first-value prompt: {}",
            super::first_value_prompt()
        ));
    } else {
        lines.push(
            "No exact checkout binding was confirmed, so repository-grounded first value is still pending."
                .to_string(),
        );
        lines.push(format!(
            "  → From the intended checkout, run contextstream-mcp setup --project-path . --editors {editor_ids}"
        ));
    }

    lines
}

fn print_activation_guidance(report: &DoctorReport, project_path: Option<&Path>) {
    let ui = super::ui::ui();
    println!();
    println!("{}{}", super::ui::GUTTER, ui.kicker("Activation path"));
    for line in activation_guidance_lines(report, project_path) {
        println!("{}  {line}", super::ui::GUTTER);
    }
}

fn support_command(report: &DoctorReport) -> String {
    let targets = if report.targeting.editors.is_empty() {
        "--only-configured".to_string()
    } else {
        format!("--editors {}", report.targeting.editors.join(","))
    };
    format!(
        "contextstream-mcp doctor --support --scope {} {targets}",
        report.targeting.scope.as_cli_value()
    )
}

fn current_transport_state() -> DoctorTransportState {
    match super::read_setup_transport_marker_result() {
        Ok(Some(super::SetupTransportPreference::HostedRemote)) => DoctorTransportState::Hosted,
        Ok(Some(super::SetupTransportPreference::LocalBinary)) => DoctorTransportState::Local,
        Ok(None) => DoctorTransportState::LegacyUnknown,
        Err(_) => DoctorTransportState::Unreadable,
    }
}

fn doctor_support_project(project_path: Option<&Path>) -> DoctorSupportProject {
    let Some(project_path) = project_path else {
        return DoctorSupportProject::with_state(DoctorSupportProjectState::NotChecked);
    };
    let config = match super::read_project_config(project_path) {
        Ok(Some(config)) => config,
        Ok(None) => {
            return DoctorSupportProject::with_state(DoctorSupportProjectState::Missing);
        }
        Err(_) => {
            return DoctorSupportProject::with_state(DoctorSupportProjectState::Unreadable);
        }
    };
    let workspace_id = config
        .workspace_id
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok())
        .filter(|value| !value.is_nil());
    let project_id = config
        .project_id
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok())
        .filter(|value| !value.is_nil());
    let (Some(workspace_id), Some(project_id)) = (workspace_id, project_id) else {
        return DoctorSupportProject::with_state(DoctorSupportProjectState::BindingMismatch);
    };
    if !super::checkout_root_matches(config.checkout_root.as_deref(), project_path) {
        return DoctorSupportProject {
            state: DoctorSupportProjectState::BindingMismatch,
            workspace_id: Some(workspace_id),
            project_id: Some(project_id),
            checkout_id: None,
            checkout_locator: None,
            repository_fingerprint: None,
        };
    }

    let mut support = DoctorSupportProject {
        state: DoctorSupportProjectState::Bound,
        workspace_id: Some(workspace_id),
        project_id: Some(project_id),
        checkout_id: None,
        checkout_locator: None,
        repository_fingerprint: None,
    };
    if let Ok(binding) = mcp_session::checkout_identity::validate_checkout_binding(
        project_path,
        Some(workspace_id),
        project_id,
    ) {
        support.state = DoctorSupportProjectState::ExactCheckout;
        support.checkout_id = Some(binding.checkout_id.to_string());
        support.repository_fingerprint = Some(binding.repository_fingerprint.to_string());
        support.checkout_locator = binding
            .checkout_root
            .to_str()
            .and_then(ContextStreamClient::checkout_routing_scope)
            .map(|scope| scope.checkout_locator);
    }
    support
}

fn doctor_support_bridge(
    report: &DoctorReport,
    transport: DoctorTransportState,
) -> DoctorSupportBridge {
    let required = transport == DoctorTransportState::Hosted
        && report.editors.iter().any(|editor| {
            Editor::from_id(editor.editor).is_some_and(|editor| editor.has_mcp_transport())
        });
    if !required {
        return DoctorSupportBridge {
            required: false,
            registration_readable: true,
            registration_state: None,
            activation_state: None,
            platform: None,
            health_state: None,
            heartbeat_fresh: None,
            target_count: None,
            version: None,
        };
    }

    let registration = super::sync_bridge_registration_status();
    let health = crate::watch::sync_bridge_health();
    DoctorSupportBridge {
        required: true,
        registration_readable: registration.is_ok(),
        registration_state: registration.as_ref().ok().map(|value| value.state),
        activation_state: registration.as_ref().ok().map(|value| value.activation),
        platform: registration.as_ref().ok().map(|value| value.platform),
        health_state: Some(health.state),
        heartbeat_fresh: Some(health.heartbeat_fresh),
        target_count: Some(health.target_count),
        version: health.version,
    }
}

fn doctor_support_report(
    report: &DoctorReport,
    project_path: Option<&Path>,
) -> DoctorSupportReport {
    let transport = current_transport_state();
    let installation_id = mcp_client::activation::existing_installation_id()
        .ok()
        .flatten();
    let project = doctor_support_project(project_path);
    let sync_bridge = doctor_support_bridge(report, transport);
    doctor_support_report_from_parts(report, transport, installation_id, project, sync_bridge)
}

fn doctor_support_report_from_parts(
    report: &DoctorReport,
    transport: DoctorTransportState,
    installation_id: Option<Uuid>,
    project: DoctorSupportProject,
    sync_bridge: DoctorSupportBridge,
) -> DoctorSupportReport {
    let shared_failure = report.installation.status == CheckStatus::Fail
        || report.credentials.status == CheckStatus::Fail;
    let editors = report
        .editors
        .iter()
        .map(|editor| {
            let guidance = activation_guidance_for_editor(editor, shared_failure);
            let recommended_action = match guidance.state {
                ActivationGuidanceState::RepairRequired => {
                    DoctorSupportRecommendedAction::RepairManagedSurfaces
                }
                ActivationGuidanceState::RulesOnly => DoctorSupportRecommendedAction::ReloadRules,
                ActivationGuidanceState::RestartRequired => {
                    DoctorSupportRecommendedAction::ReloadEditor
                }
                ActivationGuidanceState::ConnectionUnverified => {
                    DoctorSupportRecommendedAction::ReloadAndRetryDoctor
                }
                ActivationGuidanceState::ConnectionObserved
                | ActivationGuidanceState::GroundingObserved => {
                    DoctorSupportRecommendedAction::VerifyCheckoutIndex
                }
            };
            let repair_command =
                (guidance.state == ActivationGuidanceState::RepairRequired).then(|| {
                    format!(
                        "contextstream-mcp doctor --repair --scope {} --editors {}",
                        report.targeting.scope.as_cli_value(),
                        editor.editor
                    )
                });
            DoctorSupportEditor {
                editor: editor.editor,
                activation_state: guidance.state,
                recommended_action,
                remote_readiness: editor.readiness.remote.state,
                highest_server_stage: editor.readiness.remote.highest_ready_stage,
                repair_command,
            }
        })
        .collect();

    DoctorSupportReport {
        schema_version: DOCTOR_SUPPORT_REPORT_SCHEMA_VERSION,
        source_report_schema_version: report.schema_version,
        mcp_version: env!("CARGO_PKG_VERSION"),
        transport: transport.as_support_value(),
        installation_id,
        targeting: DoctorSupportTargeting {
            scope: report.targeting.scope,
            source: report.targeting.source,
            editors: report.targeting.editors.clone(),
            detection_fallback_allowed: report.targeting.detection_fallback_allowed,
        },
        editors,
        project,
        sync_bridge,
        summary: DoctorSupportSummary {
            installation: report.installation.status,
            credentials: report.credentials.status,
            pass: report.pass,
            warn: report.warn,
            fail: report.fail,
            skipped: report.skipped,
            setup_healthy: !report.has_setup_failures(),
            doctor_has_failures: report.has_failures(),
        },
    }
}

fn sync_bridge_check(
    editor: &Editor,
    transport: DoctorTransportState,
    registration: Option<&Result<super::SyncBridgeServiceRegistration>>,
    health: Option<&crate::watch::SyncBridgeHealth>,
) -> Option<SurfaceCheck> {
    if !editor.has_mcp_transport() {
        return None;
    }
    const SURFACE: &str = "sync_bridge";
    let fix = format!(
        "contextstream-mcp doctor --repair --scope global --editors {}",
        editor.id()
    );
    match transport {
        DoctorTransportState::Local => Some(SurfaceCheck::skipped(
            SURFACE,
            "local MCP recovery mode does not use the hosted sync bridge",
        )),
        DoctorTransportState::LegacyUnknown => Some(SurfaceCheck::warning(
            SURFACE,
            "transport selection predates managed bridge registration; rerun setup to keep hosted indexing fresh after login",
            None,
            Some("contextstream-mcp setup"),
        )),
        DoctorTransportState::Unreadable => Some(SurfaceCheck::failure(
            SURFACE,
            "transport selection is unreadable; bridge requirements cannot be validated",
            None,
            None,
        )),
        DoctorTransportState::Hosted => {
            if health.is_some_and(|health| {
                health.state == crate::watch::SyncBridgeHealthState::Disabled
            }) {
                return Some(SurfaceCheck::warning(
                    SURFACE,
                    "hosted sync bridge is explicitly disabled; local checkout edits require hooks or ContextStream Desktop",
                    None,
                    None,
                ));
            }
            let Some(registration) = registration else {
                return Some(SurfaceCheck::failure(
                    SURFACE,
                    "hosted sync bridge registration was not checked",
                    None,
                    Some(&fix),
                ));
            };
            let registration = match registration {
                Ok(registration) => registration,
                Err(_) => {
                    return Some(SurfaceCheck::failure(
                        SURFACE,
                        "hosted sync bridge registration is unreadable",
                        None,
                        Some(&fix),
                    ))
                }
            };
            match registration.state {
                super::SyncBridgeRegistrationState::Missing => {
                    return Some(SurfaceCheck::failure(
                        SURFACE,
                        "hosted sync bridge is not registered for machine startup",
                        None,
                        Some(&fix),
                    ))
                }
                super::SyncBridgeRegistrationState::Conflict => {
                    return Some(SurfaceCheck::failure(
                        SURFACE,
                        "the startup path is occupied by a non-matching file and was preserved",
                        None,
                        None,
                    ))
                }
                super::SyncBridgeRegistrationState::Unsupported => {
                    return Some(SurfaceCheck::warning(
                        SURFACE,
                        "automatic startup registration is not supported on this platform; setup still launches the bridge for the current login",
                        None,
                        None,
                    ))
                }
                super::SyncBridgeRegistrationState::Registered => {}
            }

            let Some(health) = health else {
                return Some(SurfaceCheck::failure(
                    SURFACE,
                    "hosted sync bridge health was not checked",
                    None,
                    Some(&fix),
                ));
            };
            match health.state {
                crate::watch::SyncBridgeHealthState::Running
                    if health.version.as_deref() != Some(mcp_types::config::VERSION) =>
                {
                    Some(SurfaceCheck::failure(
                        SURFACE,
                        format!(
                            "hosted sync bridge is running version {}, but this installer requires {}",
                            health.version.as_deref().unwrap_or("unknown"),
                            mcp_types::config::VERSION
                        ),
                        None,
                        Some(&fix),
                    ))
                }
                crate::watch::SyncBridgeHealthState::Running => {
                    Some(SurfaceCheck::pass(
                        SURFACE,
                        format!(
                            "hosted sync bridge is running and monitoring {} checkout root(s)",
                            health.target_count
                        ),
                        None,
                    ))
                }
                crate::watch::SyncBridgeHealthState::Disabled => unreachable!(
                    "disabled bridge health is handled before registration validation"
                ),
                crate::watch::SyncBridgeHealthState::Stopped => Some(SurfaceCheck::failure(
                    SURFACE,
                    "hosted sync bridge is registered but not running",
                    None,
                    Some(&fix),
                )),
                crate::watch::SyncBridgeHealthState::Degraded => Some(SurfaceCheck::failure(
                    SURFACE,
                    "hosted sync bridge heartbeat is stale, invalid, or inconsistent with its singleton lock",
                    None,
                    Some(&fix),
                )),
            }
        }
    }
}

/// The line under the doctor title: what it checked and why those editors.
/// With none, it says so plainly instead of printing a bare "none".
fn scope_line(scope: &str, editors: &[&str], source: &str) -> String {
    if editors.is_empty() {
        format!("scope {scope} · no editors {source}")
    } else {
        format!("scope {scope} · {} ({source})", editors.join(", "))
    }
}

/// A bridge that is running but monitors no checkout at all, while this
/// checkout is bound to a project, has not picked it up yet: a new checkout is
/// found within about two minutes. A green check would say otherwise (#306).
/// No fix is offered, because there is nothing to repair and a warning with
/// one would stop a quick `setup --yes` re-run from reporting a healthy setup.
fn with_checkout_monitoring_note(
    check: Option<SurfaceCheck>,
    health: Option<&crate::watch::SyncBridgeHealth>,
    checkout_is_bound: bool,
) -> Option<SurfaceCheck> {
    let check = check?;
    let not_monitoring_anything = health.is_some_and(|health| {
        health.state == crate::watch::SyncBridgeHealthState::Running && health.target_count == 0
    });
    if check.status == CheckStatus::Pass && checkout_is_bound && not_monitoring_anything {
        return Some(SurfaceCheck::warning(
            "sync_bridge",
            "hosted sync bridge is running but not monitoring this checkout yet; a new checkout is picked up within about two minutes (run doctor again, or doctor --repair to ask it now)",
            None,
            None,
        ));
    }
    Some(check)
}

pub(super) fn doctor_client_config() -> Result<Config> {
    let saved = super::read_saved_credentials()?;
    let nonempty_env = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let api_key = nonempty_env("CONTEXTSTREAM_API_KEY").or(saved.api_key);
    let jwt = nonempty_env("CONTEXTSTREAM_JWT").or(saved.jwt);
    if api_key.is_none() && jwt.is_none() {
        anyhow::bail!("no saved credentials");
    }
    let api_url = nonempty_env("CONTEXTSTREAM_API_URL")
        .or(saved.api_url)
        .unwrap_or_else(|| DEFAULT_API_URL.to_string());
    Ok(Config {
        api_url,
        api_key,
        jwt,
        is_http_transport: false,
        ..Default::default()
    })
}

struct CredentialProbe {
    check: SurfaceCheck,
    client: Option<ContextStreamClient>,
}

async fn probe_credentials_client(
    client: ContextStreamClient,
    timeout: std::time::Duration,
) -> CredentialProbe {
    const SURFACE: &str = "credentials";
    const FIX: &str = "contextstream-mcp setup";

    match tokio::time::timeout(timeout, client.me()).await {
        Ok(Ok(_)) => CredentialProbe {
            check: SurfaceCheck::pass(SURFACE, "valid", None),
            client: Some(client),
        },
        Ok(Err(error)) if error.is_retryable() => {
            tracing::debug!(%error, "doctor credential validation temporarily unavailable");
            CredentialProbe {
                check: SurfaceCheck::warning(
                    SURFACE,
                    "validation unavailable (offline or transient server error)",
                    None,
                    None,
                ),
                client: None,
            }
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, "doctor credential validation failed");
            CredentialProbe {
                check: SurfaceCheck::problem(
                    SURFACE,
                    CheckStatus::Fail,
                    "credentials were rejected",
                    None,
                    FIX,
                ),
                client: None,
            }
        }
        Err(_) => CredentialProbe {
            check: SurfaceCheck::warning(
                SURFACE,
                "validation timed out (offline?) — filesystem and local readiness checks still apply",
                None,
                None,
            ),
            client: None,
        },
    }
}

async fn check_credentials() -> CredentialProbe {
    const SURFACE: &str = "credentials";
    const FIX: &str = "contextstream-mcp setup";

    let config = match doctor_client_config() {
        Ok(config) => config,
        Err(error) => {
            tracing::debug!(%error, "doctor could not load credentials");
            return CredentialProbe {
                check: SurfaceCheck::problem(
                    SURFACE,
                    CheckStatus::Fail,
                    "credentials are missing or unreadable",
                    None,
                    FIX,
                ),
                client: None,
            };
        }
    };
    let client = ContextStreamClient::new(config);
    probe_credentials_client(client, std::time::Duration::from_secs(10)).await
}

fn resolve_doctor_targets(options: &DoctorOptions) -> Result<(Vec<Editor>, &'static str, bool)> {
    let detection_fallback_allowed =
        options.explicit_editors.is_none() && !options.only_configured && !options.repair;
    let suppress_detection = options.only_configured || options.repair;
    let (targets, source) = super::resolve_hook_refresh_editors(
        options.explicit_editors.as_deref(),
        suppress_detection,
    )?;
    if options.repair && targets.is_empty() {
        anyhow::bail!(
            "Doctor repair has no authorized targets. Run setup first or pass --editors explicitly; no editor files were changed."
        );
    }
    Ok((targets, source, detection_fallback_allowed))
}

/// The folder whose project configs `doctor` looks at for old keys: the
/// project, else the working folder (a folder need not be linked to hold an
/// old key); none for a check or repair asked for the global scope alone.
fn old_keys_folder(options: &DoctorOptions) -> Option<PathBuf> {
    if options.scope_was_explicit && !options.scope.include_project() {
        return None;
    }
    options
        .project_path
        .clone()
        .or_else(|| std::env::current_dir().ok())
}

pub(super) fn is_home_or_root_dir(canonical_dir: &Path) -> bool {
    if canonical_dir.parent().is_none() {
        return true;
    }
    dirs::home_dir()
        .and_then(|home| home.canonicalize().ok())
        .is_some_and(|home| home == canonical_dir)
}

/// Resolve the nearest linked project checkout at or above `project_path`,
/// stopping before HOME and the filesystem root. Used by read-only `doctor`
/// when `--scope` is omitted so running `contextstream-mcp doctor` from `~`,
/// an unlinked folder, or after `setup --account-only` checks global health
/// instead of reporting false missing-project-rules failures, while running
/// inside any subfolder of a linked project still checks that project.
pub(super) fn resolve_linked_project_root(project_path: Option<&Path>) -> Option<PathBuf> {
    let canonical_start = project_path?.canonicalize().ok()?;
    let mut current: &Path = canonical_start.as_path();
    loop {
        if is_home_or_root_dir(current) {
            return None;
        }
        if super::wizard_config::project_config_path(current).exists() {
            return Some(current.to_path_buf());
        }
        current = current.parent()?;
    }
}

fn infer_default_doctor_scope(project_path: Option<&Path>) -> (DoctorScope, Option<PathBuf>) {
    match resolve_linked_project_root(project_path) {
        Some(linked_root) => (DoctorScope::All, Some(linked_root)),
        None => (DoctorScope::Global, None),
    }
}

/// Default scope (and project root) for a bare `doctor --repair`: the linked
/// project the working directory is in, found the way read-only doctor finds
/// it (walking up from a subfolder, #243), else global. A `--project-path`
/// other than the working directory never infers project repair.
fn infer_default_repair_scope(
    project_path: Option<&Path>,
    cwd: Option<&Path>,
) -> (DoctorScope, Option<PathBuf>) {
    let (Some(project_path), Some(cwd)) = (project_path, cwd) else {
        return (DoctorScope::Global, None);
    };
    let (Ok(canonical_project), Ok(canonical_cwd)) =
        (project_path.canonicalize(), cwd.canonicalize())
    else {
        return (DoctorScope::Global, None);
    };
    if canonical_project != canonical_cwd {
        return (DoctorScope::Global, None);
    }
    match resolve_linked_project_root(Some(&canonical_cwd)) {
        Some(linked_root) => (DoctorScope::All, Some(linked_root)),
        None => (DoctorScope::Global, None),
    }
}

/// The scope and project a repair acts on. Without `--scope`: the linked
/// project the working directory is in, else global. With a project scope and
/// the working directory as the project path: the linked project above it, as
/// read-only doctor reads it (#243).
fn resolve_repair_project(options: &mut DoctorOptions, cwd: Option<&Path>) {
    if !options.scope_was_explicit {
        let (scope, linked_root) = infer_default_repair_scope(options.project_path.as_deref(), cwd);
        options.scope = scope;
        options.project_path = linked_root;
        return;
    }
    if !options.scope.include_project() {
        return;
    }
    let (Some(project), Some(cwd)) = (options.project_path.as_deref(), cwd) else {
        return;
    };
    let (Ok(canonical_project), Ok(canonical_cwd)) = (project.canonicalize(), cwd.canonicalize())
    else {
        return;
    };
    if canonical_project == canonical_cwd {
        if let Some(linked_root) = resolve_linked_project_root(Some(&canonical_cwd)) {
            options.project_path = Some(linked_root);
        }
    }
}

/// Move into the project root a validated project repair targets when it is
/// not the working directory itself (it then encloses it).
fn enter_repair_project_root(options: &DoctorOptions, cwd: Option<&Path>) -> Result<()> {
    if !options.scope.include_project() {
        return Ok(());
    }
    let (Some(root), Some(cwd)) = (options.project_path.as_deref(), cwd) else {
        return Ok(());
    };
    if root.canonicalize().ok() != cwd.canonicalize().ok() {
        std::env::set_current_dir(root).with_context(|| {
            format!(
                "Doctor could not enter project root {}; no files were changed",
                root.display()
            )
        })?;
    }
    Ok(())
}

fn validate_repair_scope(options: &DoctorOptions) -> Result<()> {
    if !options.scope.include_project() {
        return Ok(());
    }
    let cwd = std::env::current_dir().context(
        "Doctor could not resolve the working directory; project repair changed no files",
    )?;
    validate_repair_scope_in(options, &cwd)
}

/// Project repair may change only the working directory, or the linked
/// project root the working directory is inside.
fn validate_repair_scope_in(options: &DoctorOptions, cwd: &Path) -> Result<()> {
    if !options.scope.include_project() {
        return Ok(());
    }

    let project_path = options.project_path.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "Doctor could not resolve a project directory; project repair changed no files."
        )
    })?;
    let canonical_project = project_path.canonicalize().with_context(|| {
        format!(
            "Doctor could not resolve project directory {}; project repair changed no files",
            project_path.display()
        )
    })?;
    let canonical_cwd = cwd.canonicalize().with_context(|| {
        "Doctor could not resolve the working directory; project repair changed no files"
    })?;
    let encloses_cwd = resolve_linked_project_root(Some(&canonical_cwd)).as_deref()
        == Some(canonical_project.as_path());
    if canonical_project != canonical_cwd && !encloses_cwd {
        anyhow::bail!(
            "Doctor project repair target {} is not the current working directory {}; no files were changed.",
            canonical_project.display(),
            canonical_cwd.display()
        );
    }
    let is_root = canonical_project.parent().is_none();
    let is_home = dirs::home_dir()
        .and_then(|home| home.canonicalize().ok())
        .is_some_and(|home| home == canonical_project);
    if is_root || is_home {
        anyhow::bail!(
            "Doctor refuses project repair in {}; run it from the intended project directory or use --scope global. No files were changed.",
            canonical_project.display()
        );
    }
    Ok(())
}

/// Refresh the managed git hooks that are already installed in the project's
/// repository, which also restores the execute bit on hooks that earlier
/// releases created as 0600. Never installs hooks into a repository that has
/// none: `None` means there was nothing managed to refresh.
///
/// Returns what changed, to be reported. A dry run's `safe_edit` plan already
/// lists each hook it would rewrite, so it adds only the execute bit it would
/// restore, which the plan cannot show because it is not a content change.
fn repair_managed_git_hooks(
    project_path: Option<&Path>,
    dry_run: bool,
) -> Option<Result<Vec<RepairChange>>> {
    let repo_root = project_path.and_then(super::git_hooks::resolve_repo_root)?;
    let has_managed = super::git_hooks::managed_hooks_status(&repo_root)
        .is_some_and(|status| !status.installed.is_empty());
    if !has_managed {
        return None;
    }
    Some(
        super::git_hooks::install_git_hooks_reporting(&repo_root).map(|changes| {
            changes
                .into_iter()
                .filter(|change| {
                    !dry_run || change.action == super::git_hooks::HOOK_EXECUTE_BIT_RESTORED
                })
                .map(|change| RepairChange {
                    path: change.path.display().to_string(),
                    action: change.action,
                })
                .collect()
        }),
    )
}

const READINESS_RETIRED_ACTION: &str =
    "retired readiness evidence the harness recorded under an older teaching, config or rules";
const READINESS_WOULD_RETIRE_ACTION: &str =
    "would retire readiness evidence the harness recorded under an older teaching, config or rules";

/// Whether a repair of `targets` would retire anything (a dry run's preview).
fn superseded_readiness_exists(targets: &[Editor]) -> bool {
    targets.iter().any(|editor| {
        mcp_client::harness_readiness::stale_runtime_evidence(
            editor.harness_id(),
            current_versions(editor),
        )
        .is_ok_and(|stale| !stale.is_empty())
    })
}

/// The readiness check fails on any stale record, and suggests this repair.
/// The repair rewrites each target's managed config and rules, which record
/// fresh `configured` and `taught` evidence; what the harness itself recorded
/// while it ran (the rules hash Claude Code last loaded, above all) is
/// recorded again only when it next runs, so it stayed stale and the check
/// stayed red after the repair. Retire those records: the stage then reads as
/// not yet observed for the current bundle until the harness records it again.
/// Returns whether anything was retired, and the failures to report.
fn retire_superseded_readiness(targets: &[Editor]) -> (bool, Vec<String>) {
    use mcp_client::harness_readiness::{retire_stale_runtime_evidence, EvidenceWriteOutcome};

    let mut retired = false;
    let mut failures = Vec::new();
    for editor in targets {
        match retire_stale_runtime_evidence(editor.harness_id(), current_versions(editor)) {
            Ok(EvidenceWriteOutcome::Unchanged) => {}
            Ok(_) => retired = true,
            Err(error) => failures.push(format!("readiness ({}): {error}", editor.id())),
        }
    }
    (retired, failures)
}

async fn run_repairs(options: &DoctorOptions, targets: &[Editor]) -> DoctorRepairReport {
    let scope = options.scope.as_cli_value();
    let mut operations = vec!["configs", "rules"];
    let mut failures = Vec::new();
    // A dry run lists what it would write; a real repair lists what it wrote (#264).
    if !options.dry_run {
        super::safe_edit::begin_applied_journal();
    }
    if let Err(error) =
        super::update_configs_scoped_noninteractive(scope, Some(targets), true).await
    {
        failures.push(format!("configs: {error}"));
    }
    if let Err(error) = super::update_rules_scoped(scope, None, None, Some(targets), true).await {
        failures.push(format!("rules: {error}"));
    }
    if options.scope.include_project() && !options.dry_run {
        if let (Some(project_path), Ok(config)) = (
            options.project_path.as_deref(),
            crate::config::load_config(),
        ) {
            operations.push("project_link");
            let client = ContextStreamClient::new(config);
            match mcp_session::project_link::load_candidates(&client).await {
                Ok(candidates) => {
                    let outcomes = crate::link::audit_folders(
                        &candidates,
                        &[project_path.to_path_buf()],
                        crate::link::RepairMode::Confident,
                        None,
                        "doctor_repair",
                    )
                    .await;
                    for outcome in outcomes {
                        if let Some(error) = outcome.error {
                            failures.push(format!("project_link: {error}"));
                        }
                    }
                }
                Err(error) => failures.push(format!("project_link: {error}")),
            }
        }
    }
    if let Some(folder) = old_keys_folder(options) {
        operations.push("old_api_keys");
        failures.extend(super::mcp_config::old_keys::repair(&folder));
    }
    let mut hook_changes = Vec::new();
    if options.scope.include_project() {
        if let Some(outcome) =
            repair_managed_git_hooks(options.project_path.as_deref(), options.dry_run)
        {
            operations.push("git_hooks");
            match outcome {
                Ok(changes) => hook_changes = changes,
                Err(error) => failures.push(format!("git_hooks: {error}")),
            }
        }
    }
    if options.scope.include_global() {
        operations.push("hooks");
        if let Err(error) = super::update_hooks_scoped("global", Some(targets), true).await {
            failures.push(format!("hooks: {error}"));
        }
        // An explicit global repair for Claude Code also turns off its auto
        // memory, which otherwise routes memories away from ContextStream,
        // unless setup explicitly opted in to keeping it on. Like setup, it
        // only fills in a missing key: an explicit `true` is the person's.
        if targets.contains(&Editor::ClaudeCode)
            && !mcp_client::activation::keep_claude_auto_memory_preference().unwrap_or(false)
        {
            operations.push("claude_auto_memory");
            if let Err(error) = super::hooks::default_claude_auto_memory_off() {
                failures.push(format!("claude_auto_memory: {error}"));
            }
        }
    }
    if !options.dry_run && options.scope.include_project() {
        // A bridge that has not found this checkout yet would only do so on its
        // next two-minute pass; ask it now (a no-op when none is running).
        let _ = crate::watch::request_sync_bridge_reload();
    }
    let mut readiness_change = None;
    if crate::readiness_evidence_writes_enabled() {
        operations.push("readiness");
        let (retired, action) = if options.dry_run {
            let would_retire = superseded_readiness_exists(targets);
            (would_retire, READINESS_WOULD_RETIRE_ACTION)
        } else {
            let (retired, readiness_failures) = retire_superseded_readiness(targets);
            failures.extend(readiness_failures);
            (retired, READINESS_RETIRED_ACTION)
        };
        if retired {
            readiness_change = Some(RepairChange {
                path: mcp_client::harness_readiness::harness_readiness_path()
                    .display()
                    .to_string(),
                action,
            });
        }
    }
    let recorded = if options.dry_run {
        super::safe_edit::take_planned_changes()
    } else {
        super::safe_edit::take_applied_changes()
    };
    let mut changes: Vec<RepairChange> = recorded
        .into_iter()
        .map(|change| RepairChange {
            path: change.path.display().to_string(),
            action: change.action.label(),
        })
        .collect();
    changes.extend(hook_changes);
    changes.extend(readiness_change);
    DoctorRepairReport {
        mode: if options.dry_run {
            "dry_run"
        } else {
            "applied"
        },
        operations,
        changes,
        failures,
    }
}

async fn build_report_for_targets(
    options: &DoctorOptions,
    targets: &[Editor],
    source: &'static str,
    detection_fallback_allowed: bool,
    repair: Option<DoctorRepairReport>,
) -> DoctorReport {
    let bridge_transport = current_transport_state();
    let needs_bridge_check = bridge_transport == DoctorTransportState::Hosted
        && targets.iter().any(Editor::has_mcp_transport);
    let bridge_registration = needs_bridge_check.then(super::sync_bridge_registration_status);
    let bridge_health = needs_bridge_check.then(crate::watch::sync_bridge_health);
    let checkout_is_bound = options.scope.include_project()
        && options.project_path.as_deref().is_some_and(|path| {
            super::read_project_config(path)
                .ok()
                .flatten()
                .is_some_and(|config| config.project_id.is_some())
        });

    let installation_result = mcp_client::activation::existing_installation_id();
    let installation_id = installation_result.as_ref().ok().copied().flatten();
    let installation = match &installation_result {
        Ok(Some(_)) => SurfaceCheck::pass(
            "installation",
            "managed installation identity is valid",
            None,
        ),
        Ok(None) => SurfaceCheck::failure(
            "installation",
            "managed installation identity is missing",
            None,
            Some("contextstream-mcp setup"),
        ),
        Err(error) => {
            tracing::debug!(%error, "doctor could not read installation identity");
            SurfaceCheck::failure(
                "installation",
                "managed installation identity is unreadable; state was preserved unchanged",
                None,
                None,
            )
        }
    };
    let ledger_result = read_harness_readiness();
    let expected_api_key = doctor_client_config()
        .ok()
        .and_then(|cfg| cfg.api_key)
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty());
    let credential_probe = check_credentials().await;
    let remote_results = if let (Some(client), Some(installation_id)) =
        (credential_probe.client.as_ref(), installation_id)
    {
        join_all(targets.iter().map(|editor| {
            client.harness_readiness_status_for_installation(installation_id, editor.harness_id())
        }))
        .await
        .into_iter()
        .map(Some)
        .collect::<Vec<_>>()
    } else {
        (0..targets.len()).map(|_| None).collect()
    };

    let editor_reports: Vec<EditorReport> = targets
        .iter()
        .zip(remote_results)
        .map(|(editor, remote_result)| {
            let mut checks = check_editor_surfaces(
                editor,
                options.project_path.as_deref(),
                options.scope,
                installation_id,
                expected_api_key.as_deref(),
            );
            let local = match (&installation_result, &ledger_result) {
                (Err(_), _) => failed_readiness_snapshot(
                    editor,
                    "installation identity is unreadable; readiness state was preserved unchanged",
                ),
                (_, Ok(ledger)) => {
                    local_readiness_snapshot(editor, installation_id, Ok(ledger.as_ref()))
                }
                (_, Err(_)) => local_readiness_snapshot(
                    editor,
                    installation_id,
                    Err("local readiness ledger is unreadable; it was preserved unchanged"),
                ),
            };
            let remote = match remote_result {
                Some(result) => remote_readiness_snapshot(editor, result),
                None if installation_id.is_none() => unavailable_readiness_snapshot(
                    editor,
                    "no existing installation identity is available for a remote query",
                ),
                None => unavailable_readiness_snapshot(
                    editor,
                    "remote readiness was skipped because credentials could not be validated",
                ),
            };
            let repair_fix = format!(
                "contextstream-mcp doctor --repair --scope {} --editors {}",
                options.scope.as_cli_value(),
                editor.id()
            );
            checks.push(readiness_check(
                "readiness_local",
                &local,
                Some(&repair_fix),
            ));
            checks.push(readiness_check("readiness_remote", &remote, None));
            if let Some(check) = with_checkout_monitoring_note(
                sync_bridge_check(
                    editor,
                    bridge_transport,
                    bridge_registration.as_ref(),
                    bridge_health.as_ref(),
                ),
                bridge_health.as_ref(),
                checkout_is_bound,
            ) {
                checks.push(check);
            }
            EditorReport {
                editor: editor.id(),
                editor_name: editor.display_name(),
                checks,
                readiness: HarnessReadinessReport {
                    harness_id: editor.harness_id(),
                    teaching_load_evidence: editor.profile().teaching_load_evidence,
                    local,
                    remote,
                },
            }
        })
        .collect();
    let project_link = match (
        options.scope.include_project(),
        options.project_path.as_deref(),
        credential_probe.client.as_ref(),
    ) {
        (true, Some(project_path), Some(client)) => {
            Some(check_project_link(client, project_path).await)
        }
        _ => None,
    };
    let git_hooks = match (
        options.scope.include_project(),
        options.project_path.as_deref(),
    ) {
        (true, Some(project_path)) => check_git_hooks(project_path),
        _ => None,
    };
    let credentials = credential_probe.check;
    let old_api_keys = old_keys_folder(options)
        .map(|folder| super::mcp_config::old_keys::doctor_checks(&folder))
        .unwrap_or_default();

    let mut pass = 0;
    let mut warn = 0;
    let mut fail = 0;
    let mut skipped = 0;
    for check in editor_reports
        .iter()
        .flat_map(|report| report.checks.iter())
        .chain(std::iter::once(&installation))
        .chain(std::iter::once(&credentials))
        .chain(old_api_keys.iter())
        .chain(project_link.iter())
        .chain(git_hooks.iter())
    {
        match check.status {
            CheckStatus::Pass => pass += 1,
            CheckStatus::Warn => warn += 1,
            CheckStatus::Fail => fail += 1,
            CheckStatus::Skipped => skipped += 1,
        }
    }

    DoctorReport {
        schema_version: DOCTOR_REPORT_SCHEMA_VERSION,
        targeting: DoctorTargeting {
            scope: options.scope,
            source,
            editors: targets.iter().map(Editor::id).collect(),
            detection_fallback_allowed,
        },
        editors: editor_reports,
        installation,
        credentials,
        old_api_keys,
        project_link,
        git_hooks,
        active: Some(doctor_active(options.project_path.as_deref(), targets)),
        repair,
        pass,
        warn,
        fail,
        skipped,
    }
}

/// What `doctor` prints under "Where ContextStream is on": the setting
/// with whose choice it is (and the account's choice with its read time),
/// the folders turned off, the project folder's own state, and what off
/// means in each editor, with why it falls short where it does.
fn active_lines(active: &DoctorActive) -> Vec<String> {
    let mut lines = vec![active.summary.clone()];
    lines.push(if active.turned_off.is_empty() {
        "Turned off: no folder.".to_string()
    } else {
        format!("Turned off: {}", active.turned_off.join(", "))
    });
    lines.extend(active.folder.iter().cloned());
    if !active.off_folder.is_empty() {
        lines.push("In a folder where it is off:".to_string());
        for editor in &active.off_folder {
            let mut line = format!("  {} · {} · {}", editor.name, editor.grade, editor.how);
            if let Some(short) = &editor.short {
                line.push_str(&format!(" · falls short: {short}"));
            }
            if let Some(fix) = &editor.fix {
                line.push_str(&format!(" · fix: {fix}"));
            }
            lines.push(line);
        }
    }
    lines
}

/// Whether the managed Local Git capture hooks will run. Git silently skips a
/// hook that is not executable, so a present-but-0600 hook means capture is
/// off while setup still reports it as on.
fn check_git_hooks(project_path: &Path) -> Option<SurfaceCheck> {
    const SURFACE: &str = "git_hooks";
    let repo_root = super::git_hooks::resolve_repo_root(project_path)?;
    let status = super::git_hooks::managed_hooks_status(&repo_root)?;
    let hooks_dir = status.installed.first()?.parent();
    if status.not_executable.is_empty() {
        return Some(SurfaceCheck::pass(
            SURFACE,
            format!(
                "{} managed Local Git capture hook(s) are executable",
                status.installed.len()
            ),
            hooks_dir,
        ));
    }
    let names: Vec<String> = status
        .not_executable
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    Some(SurfaceCheck::problem(
        SURFACE,
        CheckStatus::Fail,
        format!(
            "managed hook(s) are not executable, so Git skips them and Local Git capture does not run: {}",
            names.join(", ")
        ),
        hooks_dir,
        "contextstream-mcp doctor --repair --scope project",
    ))
}

/// Which ContextStream project the folder should be linked to, from the
/// same resolver as `contextstream-mcp link`.
async fn check_project_link(client: &ContextStreamClient, project_path: &Path) -> SurfaceCheck {
    const SURFACE: &str = "project_link";
    const FIX: &str = "contextstream-mcp link --fix";
    if project_path
        .canonicalize()
        .ok()
        .is_some_and(|canonical| is_home_or_root_dir(&canonical))
    {
        return SurfaceCheck::skipped(
            SURFACE,
            "home and root directories cannot be linked as a project",
        );
    }
    // The runtime fails closed on a config it cannot read, whatever the folder
    // mapping says: report what it reads, not the mapping's "linked" (#387).
    if let Some(broken) =
        mcp_session::auto_init::unreadable_local_config(&project_path.to_string_lossy()).await
    {
        return SurfaceCheck::failure(
            SURFACE,
            format!(
                ".contextstream/config.json cannot be read ({})",
                broken.reason
            ),
            Some(broken.path.as_path()),
            Some("fix or delete that file, then run contextstream-mcp setup in this folder"),
        );
    }
    let candidates = match mcp_session::project_link::load_candidates(client).await {
        Ok(candidates) => candidates,
        Err(error) => {
            return SurfaceCheck::skipped(SURFACE, format!("projects could not be listed: {error}"))
        }
    };
    let outcome = crate::link::audit_folders(
        &candidates,
        &[project_path.to_path_buf()],
        crate::link::RepairMode::Check,
        None,
        "doctor",
    )
    .await;
    let Some(outcome) = outcome.first() else {
        return SurfaceCheck::skipped(SURFACE, "no folder to check");
    };
    let assessment = &outcome.assessment;
    let best = assessment
        .recommended()
        .map(|best| {
            format!(
                " Best match: {} in {}.",
                best.project_name, best.workspace_name
            )
        })
        .unwrap_or_default();
    let path = Some(assessment.root.as_path());
    use mcp_session::project_link::LinkStatus;
    match &assessment.status {
        LinkStatus::Correct => SurfaceCheck::pass(SURFACE, "linked to the right project", path),
        LinkStatus::Unverified => SurfaceCheck::warning(
            SURFACE,
            format!("linked without a verified repository fingerprint, so automatic sync skips it.{best}"),
            path,
            Some(FIX),
        ),
        LinkStatus::Unlinked => SurfaceCheck::warning(SURFACE, format!("not linked.{best}"), path, Some(FIX)),
        LinkStatus::Broken { reason } | LinkStatus::Wrong { reason } => {
            SurfaceCheck::failure(SURFACE, format!("{reason}.{best}"), path, Some(FIX))
        }
    }
}

/// Build a post-setup report for the editors that setup just configured.
///
/// The explicit target list is important: setup completion must never broaden
/// its diagnostic scope by detecting another editor on the machine.
pub async fn build_report(project_path: Option<&Path>, targets: &[Editor]) -> DoctorReport {
    let mut options = DoctorOptions::new(project_path.map(Path::to_path_buf));
    options.scope = if project_path.is_some() {
        DoctorScope::All
    } else {
        DoctorScope::Global
    };
    options.explicit_editors = Some(targets.to_vec());
    options.only_configured = true;
    build_report_for_targets(&options, targets, "configured by setup", false, None).await
}

fn status_glyph(status: CheckStatus) -> String {
    let ui = super::ui::ui();
    match status {
        CheckStatus::Pass => ui.mark(super::ui::Mark::Ok),
        CheckStatus::Warn => ui.mark(super::ui::Mark::Warn),
        CheckStatus::Fail => ui.mark(super::ui::Mark::Fail),
        CheckStatus::Skipped => ui.mark(super::ui::Mark::Pending),
    }
}

fn print_check(check: &SurfaceCheck, indent: &str) {
    let ui = super::ui::ui();
    let mut line = format!(
        "{}{indent}{} {:<13} {}",
        super::ui::GUTTER,
        status_glyph(check.status),
        check.surface.replace('_', " "),
        check.detail
    );
    if let Some(path) = &check.path {
        line.push_str(&format!("  {}", ui.faint(path)));
    }
    println!("{}", line);
    if let Some(fix) = &check.fix {
        println!(
            "{}{indent}    {} {}",
            super::ui::GUTTER,
            ui.accent("→"),
            ui.path(fix)
        );
    }
}

/// The human report of a repair run, one line per entry.
fn repair_report_lines(repair: &DoctorRepairReport) -> Vec<String> {
    let ui = super::ui::ui();
    let mut lines = vec![format!(
        "{}{}",
        super::ui::GUTTER,
        ui.kicker(if repair.mode == "dry_run" {
            "Repair · preview only"
        } else {
            "Repair · applied"
        })
    )];
    if repair.changes.is_empty() && repair.failures.is_empty() {
        lines.push(format!(
            "{}{} No managed changes were needed.",
            super::ui::GUTTER,
            status_glyph(CheckStatus::Pass)
        ));
    }
    let mut touched_codex_hooks = false;
    for change in &repair.changes {
        let normalized_path = change.path.replace('\\', "/");
        if normalized_path.ends_with("/.codex/hooks.json") || normalized_path == ".codex/hooks.json"
        {
            touched_codex_hooks = true;
        }
        lines.push(format!(
            "{}{} {} {}",
            super::ui::GUTTER,
            ui.accent("→"),
            change.action,
            ui.faint(&change.path)
        ));
    }
    if touched_codex_hooks && repair.failures.is_empty() {
        let note = if repair.mode == "dry_run" {
            "After applying Codex hook changes, run /hooks in Codex CLI to review/approve the updated hook and reload your Codex session."
        } else {
            "Codex hook updated: run /hooks in Codex CLI to review/approve the updated hook if prompted, then reload your Codex session."
        };
        lines.push(format!(
            "{}{} {}",
            super::ui::GUTTER,
            ui.accent("·"),
            ui.faint(note)
        ));
    }
    for failure in &repair.failures {
        lines.push(format!(
            "{}{} {}",
            super::ui::GUTTER,
            status_glyph(CheckStatus::Fail),
            failure
        ));
    }
    lines
}

struct DoctorDryRunReset;

impl Drop for DoctorDryRunReset {
    fn drop(&mut self) {
        super::safe_edit::set_dry_run(false);
        let _ = super::safe_edit::take_planned_changes();
    }
}

/// Run doctor and print a human, complete local JSON, or privacy-bounded
/// support report.
/// Returns whether any check failed so main can set the exit code.
pub async fn run_doctor(mut options: DoctorOptions, json: bool, support: bool) -> Result<bool> {
    if options.dry_run && !options.repair {
        anyhow::bail!("--dry-run requires --repair; no files were changed");
    }
    if json && support {
        anyhow::bail!("--json and --support are mutually exclusive");
    }

    let (targets, source, detection_fallback_allowed) = resolve_doctor_targets(&options)?;
    // The account's choice of where ContextStream is on, before anything
    // reads the setting: silent, bounded, and nothing without credentials.
    if !options.dry_run {
        crate::active_account::refresh().await;
    }
    if options.repair {
        let cwd = std::env::current_dir().ok();
        resolve_repair_project(&mut options, cwd.as_deref());
        validate_repair_scope(&options)?;
        // Repairs write project files relative to the working directory, so a
        // repair started in a subfolder runs at the linked project root (#243).
        enter_repair_project_root(&options, cwd.as_deref())?;
        mcp_client::activation::existing_installation_id().context(
            "installation identity is unreadable; repair was refused before any editor file changed",
        )?;
        super::read_setup_transport_marker_result().context(
            "transport state is unreadable; repair was refused before any editor file changed",
        )?;
        if super::get_api_key_result()
            .context(
                "credentials are unreadable; repair was refused before any editor file changed",
            )?
            .is_none()
        {
            anyhow::bail!(
                "No API key found. Run 'contextstream-mcp setup' first; repair changed no editor files."
            );
        }
    } else if !options.scope_was_explicit {
        let (inferred_scope, inferred_project) =
            infer_default_doctor_scope(options.project_path.as_deref());
        options.scope = inferred_scope;
        options.project_path = inferred_project;
    } else if options.scope == DoctorScope::Global {
        options.project_path = None;
    }
    super::safe_edit::set_dry_run(options.dry_run);
    let _dry_run_reset = DoctorDryRunReset;
    if !options.repair {
        // A check writes nothing. set_dry_run(false) turned installation-state
        // persistence on, and building the API client would then create the
        // identity this same run had just reported missing (#341).
        mcp_client::activation::set_installation_state_persistence_enabled(false);
    }
    if options.dry_run {
        let _ = super::safe_edit::take_planned_changes();
    }
    let repair = if options.repair {
        Some(run_repairs(&options, &targets).await)
    } else {
        None
    };
    let report = build_report_for_targets(
        &options,
        &targets,
        source,
        detection_fallback_allowed,
        repair,
    )
    .await;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(report.has_failures());
    }
    if support {
        let support_report = doctor_support_report(&report, options.project_path.as_deref());
        println!("{}", serde_json::to_string_pretty(&support_report)?);
        return Ok(report.has_failures());
    }

    let (learning, checks) = if let Some(client) = (report.credentials.status == CheckStatus::Pass)
        .then(doctor_client_config)
        .and_then(Result::ok)
        .map(ContextStreamClient::new)
    {
        let (learning, checks) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                client.account_learning_status()
            ),
            client.remote_checks()
        );
        (
            learning
                .ok()
                .and_then(Result::ok)
                .map(|v| super::account_learning::status_label(&v))
                .unwrap_or("Unavailable"),
            checks.map(|s| s.state()).unwrap_or("status unavailable"),
        )
    } else {
        ("Unavailable", "status unavailable")
    };
    let ui = super::ui::ui();
    println!();
    println!(
        "{}{}  {}",
        super::ui::GUTTER,
        ui.paint(
            "CONTEXTSTREAM DOCTOR",
            Some(super::ui::Tok::AccentInk),
            true
        ),
        ui.faint(&format!("v{}", mcp_types::config::VERSION))
    );
    println!(
        "{}{}",
        super::ui::GUTTER,
        ui.muted(&scope_line(
            report.targeting.scope.as_cli_value(),
            &report.targeting.editors,
            report.targeting.source,
        ))
    );
    println!();
    print_check(&report.installation, "");
    print_check(&report.credentials, "");
    for check in &report.old_api_keys {
        print_check(check, "");
    }
    println!(
        "{}  {}",
        super::ui::GUTTER,
        ui.muted(&format!(
            "Deep project learning: {learning} (status only; Settings → Privacy controls consent)"
        ))
    );
    println!(
        "{}  {}",
        super::ui::GUTTER,
        ui.muted(&format!("Remote checks: {checks}"))
    );
    if let Some(project_link) = &report.project_link {
        print_check(project_link, "");
    }
    if let Some(git_hooks) = &report.git_hooks {
        print_check(git_hooks, "");
    }
    println!();
    if let Some(active) = &report.active {
        println!(
            "{}{}",
            super::ui::GUTTER,
            ui.kicker("Where ContextStream is on")
        );
        for line in active_lines(active) {
            println!("{}  {}", super::ui::GUTTER, ui.muted(&line));
        }
        println!();
    }
    for editor_report in &report.editors {
        println!(
            "{}{}",
            super::ui::GUTTER,
            ui.kicker(editor_report.editor_name)
        );
        for check in &editor_report.checks {
            print_check(check, "  ");
        }
        println!();
    }
    if let Some(repair) = &report.repair {
        for line in repair_report_lines(repair) {
            println!("{line}");
        }
        println!();
    }
    let badge = if report.has_failures() {
        "needs attention"
    } else {
        "healthy"
    };
    println!(
        "{}",
        ui.status_bar(
            badge,
            &[
                ui.success(&format!("{} pass", report.pass)),
                ui.warning(&format!("{} warn", report.warn)),
                ui.error(&format!("{} fail", report.fail)),
                ui.faint(&format!("{} skipped", report.skipped)),
            ],
            if report.has_failures() {
                "fixes are listed under each failing check"
            } else {
                ""
            },
        )
    );
    print_activation_guidance(&report, options.project_path.as_deref());
    println!();
    println!(
        "{}{} {}",
        super::ui::GUTTER,
        ui.faint("Shareable support report (no credentials or local paths) ·"),
        ui.path(&support_command(&report))
    );

    Ok(report.has_failures())
}

/// Compact post-setup health summary: prints only problems (or one green
/// line), no network. Used at the end of the setup wizard.
pub fn print_setup_health_summary(configured: &[Editor], project_path: Option<&Path>) {
    let mut problems = Vec::new();
    for editor in configured {
        let report = check_editor(editor, project_path);
        for check in report.checks {
            if matches!(check.status, CheckStatus::Fail) {
                problems.push((report.editor_name, check));
            }
        }
    }

    if problems.is_empty() {
        println!(
            "  {} All configured editor surfaces verified. Re-check anytime: {}",
            style("✓").green(),
            style("contextstream-mcp doctor").cyan()
        );
        return;
    }

    println!(
        "  {} {} surface(s) still need attention:",
        style("⚠").yellow(),
        problems.len()
    );
    for (editor_name, check) in problems {
        println!(
            "    {} {} {}: {}",
            style("✗").red(),
            editor_name,
            check.surface.replace('_', " "),
            check.detail
        );
        if let Some(fix) = check.fix {
            println!("      → {}", style(fix).cyan());
        }
    }
}

/// Print the compact setup summary from the exact report used to classify the
/// setup outcome. This keeps terminal claims and completion telemetry on one
/// evidence set and includes top-level installation/credential failures that
/// the legacy editor-only summary could not show.
pub fn print_setup_health_report(report: &DoctorReport) {
    let mut problems: Vec<(&str, &SurfaceCheck)> = Vec::new();
    if matches!(report.installation.status, CheckStatus::Fail) {
        problems.push(("Installation", &report.installation));
    }
    if matches!(report.credentials.status, CheckStatus::Fail) {
        problems.push(("Credentials", &report.credentials));
    }
    for editor in &report.editors {
        for check in &editor.checks {
            if matches!(check.status, CheckStatus::Fail)
                && !matches!(check.surface, "readiness_local" | "readiness_remote")
            {
                problems.push((editor.editor_name, check));
            }
        }
    }

    let ui = super::ui::ui();
    if problems.is_empty() {
        super::ui::say(
            super::ui::Mark::Ok,
            "Everything checks out",
            (!report.editors.is_empty()).then_some("your editor connects the next time it starts"),
        );
        return;
    }

    super::ui::say(
        super::ui::Mark::Warn,
        &format!(
            "{} thing{} still need{} attention",
            problems.len(),
            if problems.len() == 1 { "" } else { "s" },
            if problems.len() == 1 { "s" } else { "" }
        ),
        None,
    );
    for (owner, check) in problems {
        println!(
            "{}    {} {} {}: {}",
            super::ui::GUTTER,
            ui.mark(super::ui::Mark::Fail),
            owner,
            check.surface.replace('_', " "),
            check.detail
        );
        if let Some(fix) = &check.fix {
            println!(
                "{}      {} {}",
                super::ui::GUTTER,
                ui.accent("→"),
                ui.path(fix)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bridge_health(state: crate::watch::SyncBridgeHealthState) -> crate::watch::SyncBridgeHealth {
        crate::watch::SyncBridgeHealth {
            state,
            enabled: true,
            lock_held: Some(state == crate::watch::SyncBridgeHealthState::Running),
            heartbeat_fresh: state == crate::watch::SyncBridgeHealthState::Running,
            pid: Some(42),
            target_count: 2,
            refreshed_at: Some("2026-07-29T00:00:00Z".to_string()),
            role: "hosted_sync_bridge",
            version: Some(mcp_types::config::VERSION.to_string()),
            detail: "test".to_string(),
        }
    }

    #[test]
    fn every_hosted_mcp_harness_requires_registered_healthy_bridge() {
        let registered = Ok(super::super::SyncBridgeServiceRegistration {
            state: super::super::SyncBridgeRegistrationState::Registered,
            activation: super::super::SyncBridgeActivationState::Active,
            platform: "test",
            changed: false,
        });
        let running = bridge_health(crate::watch::SyncBridgeHealthState::Running);
        let healthy = sync_bridge_check(
            &Editor::Codex,
            DoctorTransportState::Hosted,
            Some(&registered),
            Some(&running),
        )
        .expect("check");
        assert_eq!(healthy.status, CheckStatus::Pass);
        assert!(healthy.detail.contains("2 checkout root"));

        let hook_capable = sync_bridge_check(
            &Editor::ClaudeCode,
            DoctorTransportState::Hosted,
            Some(&registered),
            Some(&running),
        )
        .expect("hook-capable hosted editors still depend on the sync bridge");
        assert_eq!(hook_capable.status, CheckStatus::Pass);

        let missing = Ok(super::super::SyncBridgeServiceRegistration {
            state: super::super::SyncBridgeRegistrationState::Missing,
            activation: super::super::SyncBridgeActivationState::Deferred,
            platform: "test",
            changed: false,
        });
        let absent = sync_bridge_check(
            &Editor::Codex,
            DoctorTransportState::Hosted,
            Some(&missing),
            Some(&running),
        )
        .expect("check");
        assert_eq!(absent.status, CheckStatus::Fail);

        let stopped = bridge_health(crate::watch::SyncBridgeHealthState::Stopped);
        let inactive = sync_bridge_check(
            &Editor::Codex,
            DoctorTransportState::Hosted,
            Some(&registered),
            Some(&stopped),
        )
        .expect("check");
        assert_eq!(inactive.status, CheckStatus::Fail);

        let mut stale_version = running;
        stale_version.version = Some("0.0.0-stale".to_string());
        let stale = sync_bridge_check(
            &Editor::Codex,
            DoctorTransportState::Hosted,
            Some(&registered),
            Some(&stale_version),
        )
        .expect("check");
        assert_eq!(stale.status, CheckStatus::Fail);
        assert!(stale.detail.contains("0.0.0-stale"));
    }

    #[test]
    fn the_scope_line_says_when_no_editor_was_found() {
        assert_eq!(
            scope_line("global", &[], "detected"),
            "scope global · no editors detected"
        );
        assert_eq!(
            scope_line("project", &[], "requested"),
            "scope project · no editors requested"
        );
        assert_eq!(
            scope_line("all", &["claude", "codex"], "configured by setup"),
            "scope all · claude, codex (configured by setup)"
        );
    }

    #[test]
    fn a_running_bridge_that_monitors_nothing_is_a_warning_for_a_bound_checkout() {
        let registered = Ok(super::super::SyncBridgeServiceRegistration {
            state: super::super::SyncBridgeRegistrationState::Registered,
            activation: super::super::SyncBridgeActivationState::Active,
            platform: "test",
            changed: false,
        });
        let mut idle = bridge_health(crate::watch::SyncBridgeHealthState::Running);
        idle.target_count = 0;
        let mut busy = idle.clone();
        busy.target_count = 3;
        let check = |health: &crate::watch::SyncBridgeHealth, bound: bool| {
            with_checkout_monitoring_note(
                sync_bridge_check(
                    &Editor::Codex,
                    DoctorTransportState::Hosted,
                    Some(&registered),
                    Some(health),
                ),
                Some(health),
                bound,
            )
            .expect("check")
        };

        // Bound to a project, bridge up, nothing monitored yet: a warning that
        // offers no fix, so it never blocks a quiet healthy re-run.
        let warned = check(&idle, true);
        assert_eq!(warned.status, CheckStatus::Warn);
        assert!(
            warned.detail.contains("not monitoring this checkout yet"),
            "{}",
            warned.detail
        );
        assert!(warned.fix.is_none());

        // Monitoring something, or no checkout bound here: unchanged.
        assert_eq!(check(&busy, true).status, CheckStatus::Pass);
        assert_eq!(check(&idle, false).status, CheckStatus::Pass);

        // A failing bridge check keeps its own failure.
        let stopped = bridge_health(crate::watch::SyncBridgeHealthState::Stopped);
        let failing = with_checkout_monitoring_note(
            sync_bridge_check(
                &Editor::Codex,
                DoctorTransportState::Hosted,
                Some(&registered),
                Some(&stopped),
            ),
            Some(&stopped),
            true,
        )
        .expect("check");
        assert_eq!(failing.status, CheckStatus::Fail);
        assert!(with_checkout_monitoring_note(None, Some(&idle), true).is_none());
    }

    #[test]
    fn bridge_check_respects_transport_and_mcp_capability() {
        assert!(
            sync_bridge_check(&Editor::Aider, DoctorTransportState::Hosted, None, None,).is_none()
        );
        assert_eq!(
            sync_bridge_check(&Editor::Codex, DoctorTransportState::Local, None, None,)
                .unwrap()
                .status,
            CheckStatus::Skipped
        );
        assert_eq!(
            sync_bridge_check(
                &Editor::Codex,
                DoctorTransportState::LegacyUnknown,
                None,
                None,
            )
            .unwrap()
            .status,
            CheckStatus::Warn
        );
        assert_eq!(
            sync_bridge_check(
                &Editor::Codex,
                DoctorTransportState::Hosted,
                None,
                Some(&bridge_health(
                    crate::watch::SyncBridgeHealthState::Disabled
                )),
            )
            .unwrap()
            .status,
            CheckStatus::Warn
        );
    }

    #[test]
    fn kilo_entry_shape_validation_matches_docs() {
        // Valid local + remote shapes.
        assert!(validate_entry_shape(
            &Editor::KiloCode,
            &json!({"type": "local", "command": ["contextstream-mcp"], "enabled": true})
        )
        .is_ok());
        assert!(validate_entry_shape(
            &Editor::KiloCode,
            &json!({"type": "remote", "url": "https://mcp.contextstream.io/mcp"})
        )
        .is_ok());

        // The historic breakage: generic "http" type is invalid for Kilo.
        let err = validate_entry_shape(&Editor::KiloCode, &json!({"type": "http", "url": "x"}))
            .unwrap_err();
        assert!(err.contains("invalid for Kilo"));

        assert!(validate_entry_shape(&Editor::KiloCode, &json!({"type": "local"})).is_err());
        assert!(validate_entry_shape(&Editor::KiloCode, &json!({"type": "remote"})).is_err());
        assert!(validate_entry_shape(&Editor::KiloCode, &json!({})).is_err());
    }

    #[test]
    fn generic_entry_shape_accepts_remote_and_command_forms() {
        assert!(validate_entry_shape(
            &Editor::Windsurf,
            &json!({"serverUrl": "https://mcp.contextstream.io/mcp"})
        )
        .is_ok());
        assert!(validate_entry_shape(
            &Editor::Cursor,
            &json!({"type": "http", "url": "https://mcp.contextstream.io/mcp"})
        )
        .is_ok());
        // Non-absolute commands can't be existence-checked — accepted.
        assert!(
            validate_entry_shape(&Editor::Cursor, &json!({"command": "contextstream-mcp"})).is_ok()
        );
        // Absolute-but-missing binary is a hard failure.
        assert!(validate_entry_shape(
            &Editor::Cursor,
            &json!({"command": "/definitely/not/here/contextstream-mcp"})
        )
        .is_err());
        assert!(validate_entry_shape(&Editor::Cursor, &json!({})).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn git_hooks_check_fails_for_non_executable_managed_hooks() {
        use std::os::unix::fs::PermissionsExt;

        // Other tests swap HOME and PATH; hold the shared lock so `git` and the
        // hook binary path resolve the same way for the whole test.
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let git_init = std::process::Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["init", "-q"])
            .status()
            .expect("git runs");
        assert!(git_init.success());

        // A repository without managed hooks gets no git_hooks check at all.
        assert!(check_git_hooks(temp.path()).is_none());

        crate::setup::git_hooks::install_git_hooks(temp.path()).expect("install");
        let healthy = check_git_hooks(temp.path()).expect("managed hooks are checked");
        assert_eq!(healthy.status, CheckStatus::Pass, "{}", healthy.detail);

        let repo_root = crate::setup::git_hooks::resolve_repo_root(temp.path()).unwrap();
        let hooks_dir = crate::setup::git_hooks::resolve_hooks_dir(&repo_root).unwrap();
        let post_commit = hooks_dir.join("post-commit");
        std::fs::set_permissions(&post_commit, std::fs::Permissions::from_mode(0o600)).unwrap();

        let broken = check_git_hooks(temp.path()).expect("managed hooks are checked");
        assert_eq!(broken.status, CheckStatus::Fail);
        assert!(broken.detail.contains("post-commit"), "{}", broken.detail);
        assert!(!broken.detail.contains("pre-push"), "{}", broken.detail);
        assert!(broken.fix.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn repair_reports_the_execute_bit_it_restores_on_a_managed_hook() {
        use std::os::unix::fs::PermissionsExt;

        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let git_init = std::process::Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["init", "-q"])
            .status()
            .expect("git runs");
        assert!(git_init.success());

        // No managed hooks: nothing to refresh, and none are installed.
        assert!(repair_managed_git_hooks(Some(temp.path()), false).is_none());
        assert!(repair_managed_git_hooks(None, false).is_none());

        crate::setup::git_hooks::install_git_hooks(temp.path()).expect("install");
        let repo_root = crate::setup::git_hooks::resolve_repo_root(temp.path()).unwrap();
        let hooks_dir = crate::setup::git_hooks::resolve_hooks_dir(&repo_root).unwrap();
        let post_commit = hooks_dir.join("post-commit");
        assert!(repair_managed_git_hooks(Some(temp.path()), false)
            .expect("managed hooks")
            .expect("repair")
            .is_empty());

        // The repro of #191: `chmod 600` on a hook, then `doctor --repair`.
        std::fs::set_permissions(&post_commit, std::fs::Permissions::from_mode(0o600)).unwrap();
        let changes = repair_managed_git_hooks(Some(temp.path()), false)
            .expect("managed hooks")
            .expect("repair");
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].action, "restore execute bit");
        assert_eq!(changes[0].path, post_commit.display().to_string());
        let mode = std::fs::metadata(&post_commit)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);

        let repair = DoctorRepairReport {
            mode: "applied",
            operations: vec!["git_hooks"],
            changes,
            failures: Vec::new(),
        };
        let report = repair_report_lines(&repair).join("\n");
        assert!(report.contains("restore execute bit"), "{report}");
        assert!(report.contains("post-commit"), "{report}");
        assert!(!report.contains("No managed changes"), "{report}");

        // Once repaired, there is truly nothing left to do.
        assert!(repair_managed_git_hooks(Some(temp.path()), false)
            .expect("managed hooks")
            .expect("repair")
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn repair_dry_run_lists_the_execute_bit_it_would_restore() {
        use std::os::unix::fs::PermissionsExt;

        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let git_init = std::process::Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["init", "-q"])
            .status()
            .expect("git runs");
        assert!(git_init.success());
        crate::setup::git_hooks::install_git_hooks(temp.path()).expect("install");
        let repo_root = crate::setup::git_hooks::resolve_repo_root(temp.path()).unwrap();
        let hooks_dir = crate::setup::git_hooks::resolve_hooks_dir(&repo_root).unwrap();
        let post_commit = hooks_dir.join("post-commit");
        std::fs::set_permissions(&post_commit, std::fs::Permissions::from_mode(0o600)).unwrap();

        super::super::safe_edit::set_dry_run(true);
        let outcome = repair_managed_git_hooks(Some(temp.path()), true);
        super::super::safe_edit::set_dry_run(false);
        let _ = super::super::safe_edit::take_planned_changes();

        let changes = outcome.expect("managed hooks").expect("dry run");
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].action, "restore execute bit");
        let mode = std::fs::metadata(&post_commit)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "a dry run changes nothing");
    }

    #[test]
    fn repair_report_says_nothing_was_needed_only_when_nothing_happened() {
        let report = |changes: Vec<RepairChange>, failures: Vec<String>| {
            repair_report_lines(&DoctorRepairReport {
                mode: "applied",
                operations: vec!["git_hooks"],
                changes,
                failures,
            })
            .join("\n")
        };
        assert!(report(Vec::new(), Vec::new()).contains("No managed changes were needed"));
        let repaired = report(
            vec![RepairChange {
                path: "/repo/.git/hooks/post-commit".to_string(),
                action: "restore execute bit",
            }],
            Vec::new(),
        );
        assert!(!repaired.contains("No managed changes were needed"));
        assert!(repaired.contains("restore execute bit"));
        let failed = report(Vec::new(), vec!["git_hooks: boom".to_string()]);
        assert!(!failed.contains("No managed changes were needed"));
        assert!(failed.contains("git_hooks: boom"));
    }

    #[test]
    fn mcp_config_file_check_reports_missing_parse_and_entry_states() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("kilo.jsonc");
        let installation_id = Uuid::from_u128(0x1234);
        const FIX: &str = "contextstream-mcp update-configs --scope global";

        // Missing file.
        let missing = check_mcp_config_file(
            &Editor::KiloCode,
            "mcp_global",
            &path,
            CheckStatus::Fail,
            Some(installation_id),
            FIX,
        );
        assert_eq!(missing.status, CheckStatus::Fail);
        assert!(missing.fix.is_some());

        // Unparseable file.
        std::fs::write(&path, "{ not json").unwrap();
        let unparseable = check_mcp_config_file(
            &Editor::KiloCode,
            "mcp_global",
            &path,
            CheckStatus::Fail,
            Some(installation_id),
            FIX,
        );
        assert_eq!(unparseable.status, CheckStatus::Fail);

        // Parseable but no contextstream entry.
        std::fs::write(
            &path,
            r#"{"mcp": {"other": {"type": "local", "command": ["x"]}}}"#,
        )
        .unwrap();
        let absent = check_mcp_config_file(
            &Editor::KiloCode,
            "mcp_global",
            &path,
            CheckStatus::Fail,
            Some(installation_id),
            FIX,
        );
        assert_eq!(absent.status, CheckStatus::Fail);
        assert!(absent.detail.contains("no contextstream"));

        // Healthy remote entry (with JSONC comment to prove json-like parsing).
        std::fs::write(
            &path,
            format!(
                concat!(
                    "// managed\n",
                    "{{\"mcp\": {{\"contextstream\": {{",
                    "\"type\": \"remote\",",
                    "\"url\": \"https://mcp.contextstream.io/mcp\",",
                    "\"headers\": {{",
                    "\"X-ContextStream-Client\": \"kilo\",",
                    "\"X-ContextStream-Managed-Config-Version\": \"{}\",",
                    "\"X-ContextStream-Teaching-Version\": \"{}\",",
                    "\"X-ContextStream-Installation-Id\": \"{}\"",
                    "}}}}}}}}"
                ),
                MANAGED_CONFIG_VERSION, HARNESS_TEACHING_VERSION, installation_id
            ),
        )
        .unwrap();
        let healthy = check_mcp_config_file(
            &Editor::KiloCode,
            "mcp_global",
            &path,
            CheckStatus::Fail,
            Some(installation_id),
            FIX,
        );
        assert_eq!(healthy.status, CheckStatus::Pass);

        let wrong_identity = check_mcp_config_file(
            &Editor::KiloCode,
            "mcp_global",
            &path,
            CheckStatus::Fail,
            Some(Uuid::from_u128(0x5678)),
            FIX,
        );
        assert_eq!(wrong_identity.status, CheckStatus::Fail);
        assert!(wrong_identity
            .detail
            .contains("does not match this installation"));
    }

    #[test]
    fn a_key_held_by_reference_keeps_the_installation_id_its_entry_names() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join(".mcp.json");
        const FIX: &str = "contextstream-mcp update-configs --scope project";
        let this_installation = Uuid::from_u128(0x1234);
        let entry = |key: &str, installation: Option<Uuid>| {
            let mut headers = json!({
                "X-ContextStream-Client": "claude",
                "X-ContextStream-Managed-Config-Version": MANAGED_CONFIG_VERSION,
                "X-ContextStream-Teaching-Version": HARNESS_TEACHING_VERSION,
                "X-ContextStream-API-Key": key,
            });
            if let Some(id) = installation {
                headers["X-ContextStream-Installation-Id"] = json!(id.to_string());
            }
            json!({"mcpServers": {"contextstream": {
                "type": "http",
                "url": "https://mcp.contextstream.io/mcp",
                "headers": headers,
            }}})
            .to_string()
        };
        let check = |content: String| {
            std::fs::write(&path, content).unwrap();
            check_mcp_config_file(
                &Editor::ClaudeCode,
                "mcp_project",
                &path,
                CheckStatus::Warn,
                Some(this_installation),
                FIX,
            )
        };

        // A refresh never changes the installation id of an entry whose key
        // is held by reference, so the doctor does not hold it to this one.
        for installation in [None, Some(Uuid::from_u128(0x5678))] {
            let result = check(entry("${CONTEXTSTREAM_API_KEY}", installation));
            assert_eq!(result.status, CheckStatus::Pass, "{}", result.detail);
        }
        // A literal key still has to name this installation.
        for installation in [None, Some(Uuid::from_u128(0x5678))] {
            let result = check(entry("cs_literal_key_for_the_doctor", installation));
            assert_eq!(result.status, CheckStatus::Fail, "{}", result.detail);
            assert!(
                result.detail.contains("installation identity"),
                "{}",
                result.detail
            );
        }
    }

    #[test]
    fn rules_file_check_requires_contextstream_block() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("contextstream.md");
        const FIX: &str = "contextstream-mcp update-rules --scope project";
        crate::setup::install_canonical_rules_hash();
        let canonical_hash =
            mcp_types::rules_hash::canonical_rules_hash().expect("canonical rules hash");

        let missing = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(missing.status, CheckStatus::Fail);

        std::fs::write(&path, "# Unrelated rules\n").unwrap();
        let unrelated = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(unrelated.status, CheckStatus::Fail);

        std::fs::write(
            &path,
            format!(
                "<contextstream>\n<!-- contextstream-rules-hash: {canonical_hash} -->\n# ContextStream Rules\n</contextstream>\n"
            ),
        )
        .unwrap();
        let managed = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(managed.status, CheckStatus::Pass);

        let stale_hash = if canonical_hash == "0000000000000000" {
            "1111111111111111"
        } else {
            "0000000000000000"
        };
        std::fs::write(
            &path,
            format!(
                "<contextstream>\n<!-- contextstream-rules-hash: {stale_hash} -->\n# ContextStream Rules\n</contextstream>\n"
            ),
        )
        .unwrap();
        let stale = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(stale.status, CheckStatus::Fail);
        assert!(stale.detail.contains("stale"));

        std::fs::write(
            &path,
            "<contextstream>\nUser-authored XML that mentions ContextStream.\n</contextstream>\n",
        )
        .unwrap();
        let unowned = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(unowned.status, CheckStatus::Fail);
    }

    #[test]
    fn rules_file_check_flags_front_matter_stacked_by_earlier_releases() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("contextstream.md");
        const FIX: &str = "contextstream-mcp update-rules --scope project";
        const FRONT_MATTER: &str = "---\ntrigger: always_on\n---\n\n";
        crate::setup::install_canonical_rules_hash();
        let canonical_hash =
            mcp_types::rules_hash::canonical_rules_hash().expect("canonical rules hash");
        let block = format!(
            "<contextstream>\n<!-- contextstream-rules-hash: {canonical_hash} -->\n# ContextStream Rules\n</contextstream>\n"
        );

        std::fs::write(&path, format!("{FRONT_MATTER}{block}")).unwrap();
        let single = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(single.status, CheckStatus::Pass);

        // Up to 1.0.41 every rewrite added another copy above the block while
        // the rules hash stayed current, so doctor reported it healthy.
        std::fs::write(&path, format!("{FRONT_MATTER}{FRONT_MATTER}{block}")).unwrap();
        let stacked = check_rules_file("rules_project", &path, CheckStatus::Fail, FIX);
        assert_eq!(stacked.status, CheckStatus::Fail);
        assert!(
            stacked.detail.contains("duplicated front matter"),
            "{}",
            stacked.detail
        );
    }

    #[test]
    fn hooks_that_run_from_the_path_are_judged_by_the_path_not_the_managed_helper() {
        let healthy = SurfaceCheck::pass("hooks", "3 current managed hook entries installed", None);
        assert_eq!(
            with_path_helper_check(healthy.clone(), None).status,
            CheckStatus::Pass
        );
        let missing = with_path_helper_check(
            healthy,
            Some("`contextstream-mcp` is not on the PATH".to_string()),
        );
        assert_eq!(missing.status, CheckStatus::Fail);
        assert!(
            missing.detail.contains("from the PATH"),
            "{}",
            missing.detail
        );
        assert!(
            !missing.detail.contains(".contextstream"),
            "{}",
            missing.detail
        );
        assert_eq!(
            missing.fix.as_deref(),
            Some("npx -y @contextstream/mcp-server setup")
        );
    }

    #[test]
    fn hooks_check_fails_when_the_helper_binary_they_run_is_gone() {
        let healthy = SurfaceCheck::pass("hooks", "5 current managed hook entries installed", None);

        let in_place = with_helper_check(healthy.clone(), None);
        assert_eq!(in_place.status, CheckStatus::Pass);

        let missing = with_helper_check(
            healthy,
            Some("/home/u/.contextstream/bin/contextstream-mcp is missing".to_string()),
        );
        assert_eq!(missing.status, CheckStatus::Fail);
        assert!(missing.detail.contains("is missing"), "{}", missing.detail);
        assert!(
            missing.detail.contains("every hook fails silently"),
            "{}",
            missing.detail
        );
        assert_eq!(
            missing.fix.as_deref(),
            Some("contextstream-mcp doctor --repair")
        );

        // A hooks check that already failed keeps its own, more specific, detail.
        let broken = SurfaceCheck::problem(
            "hooks",
            CheckStatus::Fail,
            "hooks file missing",
            None,
            "contextstream-mcp update-hooks",
        );
        let kept = with_helper_check(broken, Some("the binary is missing".to_string()));
        assert_eq!(kept.detail, "hooks file missing");
    }

    #[test]
    fn windsurf_entry_key_validation_flags_cursor_shape_leak() {
        assert!(windsurf_entry_keys_valid(&json!({
            "command": "\"/usr/local/bin/contextstream-mcp\" hook pre-tool-use",
            "show_output": true
        })));
        assert!(!windsurf_entry_keys_valid(&json!({
            "command": "x",
            "type": "command"
        })));
        assert!(!windsurf_entry_keys_valid(&json!({
            "command": "x",
            "timeout": 5
        })));
    }

    #[test]
    fn doctor_report_serializes_stable_schema() {
        let readiness = HarnessReadinessReport {
            harness_id: HarnessId::KiloCode,
            teaching_load_evidence: Editor::KiloCode.profile().teaching_load_evidence,
            local: unavailable_readiness_snapshot(&Editor::KiloCode, "not checked"),
            remote: unavailable_readiness_snapshot(&Editor::KiloCode, "not checked"),
        };
        let report = DoctorReport {
            schema_version: DOCTOR_REPORT_SCHEMA_VERSION,
            targeting: DoctorTargeting {
                scope: DoctorScope::All,
                source: "requested",
                editors: vec!["kilo"],
                detection_fallback_allowed: false,
            },
            editors: vec![EditorReport {
                editor: "kilo",
                editor_name: "Kilo Code",
                checks: vec![SurfaceCheck::pass("mcp_global", "ok", None)],
                readiness,
            }],
            installation: SurfaceCheck::pass("installation", "ok", None),
            project_link: None,
            git_hooks: None,
            active: None,
            credentials: SurfaceCheck::skipped("credentials", "not checked"),
            repair: None,
            old_api_keys: Vec::new(),
            pass: 2,
            warn: 0,
            fail: 0,
            skipped: 1,
        };
        let value = serde_json::to_value(&report).expect("serialize");
        assert_eq!(value["schema_version"], DOCTOR_REPORT_SCHEMA_VERSION);
        assert_eq!(value["targeting"]["source"], "requested");
        assert_eq!(value["targeting"]["editors"], json!(["kilo"]));
        assert_eq!(value["editors"][0]["editor"], "kilo");
        assert_eq!(value["editors"][0]["checks"][0]["surface"], "mcp_global");
        assert_eq!(value["editors"][0]["checks"][0]["status"], "pass");
        assert_eq!(value["installation"]["status"], "pass");
        assert_eq!(value["credentials"]["status"], "skipped");
        assert_eq!(value["pass"], 2);
        assert_eq!(
            value["editors"][0]["readiness"]["local"]["stages"]
                .as_array()
                .unwrap()
                .len(),
            HarnessReadinessStage::ALL.len()
        );
        assert!(!value.as_object().unwrap().contains_key("repair"));
        assert!(!value["editors"][0]["checks"][0]
            .as_object()
            .unwrap()
            .contains_key("fix"));
    }

    #[test]
    fn privacy_bounded_reports_exclude_local_diagnostics_and_evidence() {
        let private_path = Path::new("/home/alice/private-project/.codex/config.toml");
        let mut evidence = readiness_evidence(
            Editor::Codex,
            HarnessReadinessStage::Grounded,
            ReadinessEvidenceStatus::Verified,
            ReadinessEvidenceSource::ContextTool,
        );
        evidence.teaching_version = Some("private-evidence-value".to_string());
        let readiness = HarnessReadinessReport {
            harness_id: HarnessId::Codex,
            teaching_load_evidence: Editor::Codex.profile().teaching_load_evidence,
            local: ReadinessSnapshot {
                state: ReadinessSnapshotState::Ready,
                highest_ready_stage: Some(HarnessReadinessStage::Grounded),
                stages: vec![ReadinessStageReport {
                    stage: HarnessReadinessStage::Grounded,
                    status: ReadinessEvidenceStatus::Verified,
                    evidence: vec![evidence],
                }],
                detail: Some("local detail with /home/alice and a token".to_string()),
            },
            remote: failed_readiness_snapshot(
                &Editor::Codex,
                "remote detail with private-server.example",
            ),
        };
        let report = DoctorReport {
            project_link: None,
            git_hooks: None,
            active: None,
            schema_version: DOCTOR_REPORT_SCHEMA_VERSION,
            targeting: DoctorTargeting {
                scope: DoctorScope::All,
                source: "requested",
                editors: vec!["codex"],
                detection_fallback_allowed: false,
            },
            editors: vec![EditorReport {
                editor: "codex",
                editor_name: "Codex",
                checks: vec![
                    SurfaceCheck::pass("mcp_global", "private detail", Some(private_path)),
                    SurfaceCheck::failure(
                        "hooks",
                        "secret diagnostic",
                        Some(private_path),
                        Some("private repair command"),
                    ),
                ],
                readiness,
            }],
            installation: SurfaceCheck::failure(
                "installation",
                "private installation detail",
                Some(private_path),
                None,
            ),
            credentials: SurfaceCheck::warning(
                "credentials",
                "private credential detail",
                Some(private_path),
                None,
            ),
            old_api_keys: Vec::new(),
            repair: Some(DoctorRepairReport {
                mode: "applied",
                operations: vec!["private-operation"],
                changes: vec![RepairChange {
                    path: private_path.display().to_string(),
                    action: "private-action",
                }],
                failures: vec!["private repair failure".to_string()],
            }),
            pass: 1,
            warn: 1,
            fail: 2,
            skipped: 0,
        };
        assert_eq!(
            support_command(&report),
            "contextstream-mcp doctor --support --scope all --editors codex"
        );

        let value = serde_json::to_value(report.completion_summary()).expect("serialize");
        assert_eq!(
            value["schema_version"],
            DOCTOR_COMPLETION_SUMMARY_SCHEMA_VERSION
        );
        assert_eq!(
            value["source_report_schema_version"],
            DOCTOR_REPORT_SCHEMA_VERSION
        );
        assert_eq!(value["editors"][0]["editor"], "codex");
        assert_eq!(value["editors"][0]["checks"]["pass"], 1);
        assert_eq!(value["editors"][0]["checks"]["fail"], 1);
        assert_eq!(value["editors"][0]["local_readiness"], "ready");
        assert_eq!(value["editors"][0]["remote_readiness"], "failed");
        assert_eq!(value["installation"], "fail");
        assert_eq!(value["credentials"], "warn");
        assert_eq!(value["has_failures"], true);

        let encoded = serde_json::to_string(&value).expect("encode");
        for private_fragment in [
            "/home/alice",
            "private-project",
            "private-server",
            "private-evidence",
            "private repair",
            "secret diagnostic",
            "\"path\"",
            "\"detail\"",
            "\"fix\"",
            "\"evidence\"",
            "\"repair\"",
        ] {
            assert!(
                !encoded.contains(private_fragment),
                "completion summary leaked {private_fragment}: {encoded}"
            );
        }

        let installation_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let support = doctor_support_report_from_parts(
            &report,
            DoctorTransportState::Hosted,
            Some(installation_id),
            DoctorSupportProject {
                state: DoctorSupportProjectState::ExactCheckout,
                workspace_id: Some(workspace_id),
                project_id: Some(project_id),
                checkout_id: Some("checkout-v1:11111111-1111-4111-8111-111111111111".to_string()),
                checkout_locator: Some("checkout-locator-v1:opaque".to_string()),
                repository_fingerprint: Some(
                    "git-common-dir-v1:22222222-2222-4222-8222-222222222222".to_string(),
                ),
            },
            DoctorSupportBridge {
                required: true,
                registration_readable: true,
                registration_state: Some(super::super::SyncBridgeRegistrationState::Registered),
                activation_state: Some(super::super::SyncBridgeActivationState::Active),
                platform: Some("linux_systemd_user"),
                health_state: Some(crate::watch::SyncBridgeHealthState::Running),
                heartbeat_fresh: Some(true),
                target_count: Some(2),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            },
        );
        let support_value = serde_json::to_value(&support).expect("serialize support report");
        assert_eq!(
            support_value["schema_version"],
            DOCTOR_SUPPORT_REPORT_SCHEMA_VERSION
        );
        assert_eq!(support_value["mcp_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(support_value["transport"], "hosted_remote");
        assert_eq!(
            support_value["installation_id"],
            installation_id.to_string()
        );
        assert_eq!(
            support_value["editors"][0]["activation_state"],
            "repair_required"
        );
        assert_eq!(
            support_value["editors"][0]["recommended_action"],
            "repair_managed_surfaces"
        );
        assert_eq!(
            support_value["editors"][0]["repair_command"],
            "contextstream-mcp doctor --repair --scope all --editors codex"
        );
        assert_eq!(support_value["project"]["state"], "exact_checkout");
        assert_eq!(
            support_value["project"]["workspace_id"],
            workspace_id.to_string()
        );
        assert_eq!(
            support_value["project"]["project_id"],
            project_id.to_string()
        );
        assert_eq!(support_value["sync_bridge"]["target_count"], 2);
        assert_eq!(support_value["summary"]["setup_healthy"], false);

        let support_encoded = serde_json::to_string(&support_value).expect("encode support report");
        for private_fragment in [
            "/home/alice",
            "private-project",
            "private-server",
            "private-evidence",
            "private repair",
            "private-operation",
            "private-action",
            "secret diagnostic",
            "\"path\"",
            "\"detail\"",
            "\"fix\"",
            "\"evidence\"",
            "\"git_branch\"",
            "\"git_commit",
            "\"repository_identity\"",
        ] {
            assert!(
                !support_encoded.contains(private_fragment),
                "support report leaked {private_fragment}: {support_encoded}"
            );
        }
    }

    fn readiness_evidence(
        editor: Editor,
        stage: HarnessReadinessStage,
        status: ReadinessEvidenceStatus,
        source: ReadinessEvidenceSource,
    ) -> HarnessReadinessEvidence {
        HarnessReadinessEvidence::new(
            editor.harness_id(),
            stage,
            status,
            source,
            chrono::Utc::now(),
        )
    }

    fn activation_report(
        editor: Editor,
        remote: ReadinessSnapshot,
        checks: Vec<SurfaceCheck>,
    ) -> DoctorReport {
        DoctorReport {
            schema_version: DOCTOR_REPORT_SCHEMA_VERSION,
            targeting: DoctorTargeting {
                scope: DoctorScope::All,
                source: "requested",
                editors: vec![editor.id()],
                detection_fallback_allowed: false,
            },
            editors: vec![EditorReport {
                editor: editor.id(),
                editor_name: editor.display_name(),
                checks,
                readiness: HarnessReadinessReport {
                    harness_id: editor.harness_id(),
                    teaching_load_evidence: editor.profile().teaching_load_evidence,
                    local: unavailable_readiness_snapshot(&editor, "not used"),
                    remote,
                },
            }],
            installation: SurfaceCheck::pass("installation", "ok", None),
            project_link: None,
            git_hooks: None,
            active: None,
            credentials: SurfaceCheck::pass("credentials", "ok", None),
            repair: None,
            old_api_keys: Vec::new(),
            pass: 2,
            warn: 0,
            fail: 0,
            skipped: 0,
        }
    }

    #[test]
    fn activation_requires_exact_verified_server_evidence() {
        let missing = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(&Editor::Codex, Vec::new()),
            Vec::new(),
        );
        assert_eq!(
            activation_guidance_for_editor(&missing.editors[0], false).state,
            ActivationGuidanceState::RestartRequired
        );

        let inferred_protocol = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(
                &Editor::Codex,
                vec![readiness_evidence(
                    Editor::Codex,
                    HarnessReadinessStage::Connected,
                    ReadinessEvidenceStatus::Inferred,
                    ReadinessEvidenceSource::McpProtocolRequest,
                )],
            ),
            Vec::new(),
        );
        assert_eq!(
            activation_guidance_for_editor(&inferred_protocol.editors[0], false).state,
            ActivationGuidanceState::RestartRequired
        );

        let wrong_source = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(
                &Editor::Codex,
                vec![readiness_evidence(
                    Editor::Codex,
                    HarnessReadinessStage::Connected,
                    ReadinessEvidenceStatus::Verified,
                    ReadinessEvidenceSource::RuntimeBehavior,
                )],
            ),
            Vec::new(),
        );
        assert_eq!(
            activation_guidance_for_editor(&wrong_source.editors[0], false).state,
            ActivationGuidanceState::RestartRequired
        );

        let stale = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(
                &Editor::Codex,
                vec![readiness_evidence(
                    Editor::Codex,
                    HarnessReadinessStage::Connected,
                    ReadinessEvidenceStatus::Stale,
                    ReadinessEvidenceSource::McpProtocolRequest,
                )],
            ),
            vec![SurfaceCheck::failure(
                "readiness_remote",
                "stale",
                None,
                Some("reload"),
            )],
        );
        assert_eq!(
            activation_guidance_for_editor(&stale.editors[0], false).state,
            ActivationGuidanceState::RestartRequired,
            "stale runtime evidence is a reload state, not broken setup"
        );
        let mut stale_report = stale;
        stale_report.fail = 1;
        assert!(stale_report.has_failures());
        assert!(
            !stale_report.has_setup_failures(),
            "runtime evidence alone must not turn healthy configuration into repair_required"
        );

        let connected = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(
                &Editor::Codex,
                vec![readiness_evidence(
                    Editor::Codex,
                    HarnessReadinessStage::Connected,
                    ReadinessEvidenceStatus::Verified,
                    ReadinessEvidenceSource::McpProtocolRequest,
                )],
            ),
            Vec::new(),
        );
        assert_eq!(
            activation_guidance_for_editor(&connected.editors[0], false).state,
            ActivationGuidanceState::ConnectionObserved
        );

        let grounded = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(
                &Editor::Codex,
                vec![readiness_evidence(
                    Editor::Codex,
                    HarnessReadinessStage::Grounded,
                    ReadinessEvidenceStatus::Verified,
                    ReadinessEvidenceSource::ContextTool,
                )],
            ),
            Vec::new(),
        );
        let guidance = activation_guidance_for_editor(&grounded.editors[0], false);
        assert_eq!(guidance.state, ActivationGuidanceState::GroundingObserved);
        assert!(guidance.status.contains("checkout identity"));
        assert!(guidance.status.contains("answer quality"));
        assert!(guidance.status.contains("not inferred"));
    }

    #[test]
    fn activation_is_truthful_for_rules_only_offline_and_failed_states() {
        let aider = activation_report(
            Editor::Aider,
            readiness_snapshot_from_evidence(&Editor::Aider, Vec::new()),
            Vec::new(),
        );
        let rules_only = activation_guidance_for_editor(&aider.editors[0], false);
        assert_eq!(rules_only.state, ActivationGuidanceState::RulesOnly);
        assert!(rules_only.status.contains("no MCP transport"));
        assert!(rules_only.next_step.contains("no MCP handshake"));

        let offline = activation_report(
            Editor::Codex,
            unavailable_readiness_snapshot(&Editor::Codex, "offline"),
            Vec::new(),
        );
        let unverified = activation_guidance_for_editor(&offline.editors[0], false);
        assert_eq!(
            unverified.state,
            ActivationGuidanceState::ConnectionUnverified
        );
        assert!(unverified.status.contains("cannot verify"));
        assert!(unverified.next_step.contains("hosted MCP"));

        let rejected = activation_report(
            Editor::Codex,
            failed_readiness_snapshot(&Editor::Codex, "rejected"),
            vec![SurfaceCheck::failure(
                "readiness_remote",
                "rejected",
                None,
                None,
            )],
        );
        assert_eq!(
            activation_guidance_for_editor(&rejected.editors[0], false).state,
            ActivationGuidanceState::RepairRequired
        );

        let failed = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(&Editor::Codex, Vec::new()),
            vec![SurfaceCheck::failure(
                "mcp_global",
                "broken",
                None,
                Some("repair"),
            )],
        );
        assert_eq!(
            activation_guidance_for_editor(&failed.editors[0], false).state,
            ActivationGuidanceState::RepairRequired
        );
        assert_eq!(
            activation_guidance_for_editor(&offline.editors[0], true).state,
            ActivationGuidanceState::RepairRequired
        );
    }

    #[test]
    fn activation_guidance_requires_an_exact_checkout_binding_before_first_value() {
        let connected = activation_report(
            Editor::Codex,
            readiness_snapshot_from_evidence(
                &Editor::Codex,
                vec![readiness_evidence(
                    Editor::Codex,
                    HarnessReadinessStage::Connected,
                    ReadinessEvidenceStatus::Verified,
                    ReadinessEvidenceSource::McpProtocolRequest,
                )],
            ),
            Vec::new(),
        );
        let unbound = tempfile::tempdir().expect("unbound checkout");
        let unbound_lines = activation_guidance_lines(&connected, Some(unbound.path())).join("\n");
        assert!(unbound_lines.contains("No exact checkout binding was confirmed"));
        assert!(unbound_lines.contains("setup --project-path . --editors codex"));
        assert!(!unbound_lines.contains(super::super::first_value_prompt()));

        let bound = tempfile::tempdir().expect("bound checkout");
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let config_dir = bound.path().join(".contextstream");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        std::fs::write(
            config_dir.join("config.json"),
            serde_json::to_vec(&json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "checkout_root": super::super::canonical_checkout_root(bound.path()),
                "configured_editors": ["codex"]
            }))
            .expect("serialize binding"),
        )
        .expect("write binding");

        let bound_lines = activation_guidance_lines(&connected, Some(bound.path())).join("\n");
        assert!(bound_lines.contains("project(action=\"index_status\")"));
        assert!(bound_lines.contains("checkout_index_unconfirmed"));
        assert!(bound_lines.contains("keep hosted MCP configured"));
        assert!(bound_lines.contains(super::super::first_value_prompt()));
    }

    #[test]
    fn rules_only_activation_does_not_offer_mcp_or_index_steps() {
        let aider = activation_report(
            Editor::Aider,
            readiness_snapshot_from_evidence(&Editor::Aider, Vec::new()),
            Vec::new(),
        );
        let lines = activation_guidance_lines(&aider, None).join("\n");
        assert!(lines.contains("rules-only"));
        assert!(!lines.contains("index_status"));
        assert!(!lines.contains("First-value prompt:"));

        let broken_aider = activation_report(
            Editor::Aider,
            readiness_snapshot_from_evidence(&Editor::Aider, Vec::new()),
            vec![SurfaceCheck::failure(
                "rules_global",
                "missing",
                None,
                Some("repair Aider rules"),
            )],
        );
        let broken_lines = activation_guidance_lines(&broken_aider, None).join("\n");
        assert!(broken_lines.contains("repair Aider rules"));
        assert!(!broken_lines.contains("index_status"));
        assert!(!broken_lines.contains(super::super::first_value_prompt()));
    }

    #[test]
    fn conflicting_readiness_evidence_fails_closed() {
        let verified = readiness_evidence(
            Editor::Codex,
            HarnessReadinessStage::Grounded,
            ReadinessEvidenceStatus::Verified,
            ReadinessEvidenceSource::ContextTool,
        );
        let failed = readiness_evidence(
            Editor::Codex,
            HarnessReadinessStage::Grounded,
            ReadinessEvidenceStatus::Failed,
            ReadinessEvidenceSource::ComplianceCheck,
        );

        let snapshot = readiness_snapshot_from_evidence(&Editor::Codex, vec![verified, failed]);
        assert_eq!(snapshot.state, ReadinessSnapshotState::Failed);
        assert_eq!(
            snapshot
                .stages
                .iter()
                .find(|stage| stage.stage == HarnessReadinessStage::Grounded)
                .unwrap()
                .status,
            ReadinessEvidenceStatus::Failed
        );
    }

    #[test]
    fn stale_versioned_evidence_is_not_reported_ready() {
        let mut configured = readiness_evidence(
            Editor::Codex,
            HarnessReadinessStage::Configured,
            ReadinessEvidenceStatus::Verified,
            ReadinessEvidenceSource::ManagedMcpConfig,
        );
        configured.managed_config_version = Some("stale-version".to_string());
        let effective = effective_evidence_records_for(
            &[configured],
            HarnessId::Codex,
            current_versions(&Editor::Codex),
        );

        let snapshot = readiness_snapshot_from_evidence(&Editor::Codex, effective);
        assert_eq!(snapshot.state, ReadinessSnapshotState::Stale);
        assert_eq!(snapshot.highest_ready_stage, None);
    }

    #[test]
    fn readiness_distinguishes_missing_not_observable_and_ready() {
        let missing = readiness_snapshot_from_evidence(&Editor::Codex, Vec::new());
        assert_eq!(missing.state, ReadinessSnapshotState::Missing);

        let mut taught = readiness_evidence(
            Editor::Aider,
            HarnessReadinessStage::Taught,
            ReadinessEvidenceStatus::Verified,
            ReadinessEvidenceSource::ManagedRules,
        );
        taught.teaching_version = Some(HARNESS_TEACHING_VERSION.to_string());
        let not_observable = readiness_snapshot_from_evidence(&Editor::Aider, vec![taught]);
        assert_eq!(not_observable.state, ReadinessSnapshotState::NotObservable);

        let grounded = readiness_evidence(
            Editor::Codex,
            HarnessReadinessStage::Grounded,
            ReadinessEvidenceStatus::Verified,
            ReadinessEvidenceSource::ContextTool,
        );
        let ready = readiness_snapshot_from_evidence(&Editor::Codex, vec![grounded]);
        assert_eq!(ready.state, ReadinessSnapshotState::Ready);
        assert_eq!(
            ready.highest_ready_stage,
            Some(HarnessReadinessStage::Grounded)
        );
    }

    #[test]
    fn local_readiness_rejects_an_orphaned_installation_ledger() {
        let ledger_installation_id = Uuid::from_u128(0x1111);
        let current_installation_id = Uuid::from_u128(0x2222);
        let now = chrono::Utc::now();
        let ledger = HarnessReadinessLedger {
            schema_version: mcp_client::harness_readiness::HARNESS_READINESS_LEDGER_SCHEMA_VERSION,
            installation_id: ledger_installation_id,
            created_at: now,
            updated_at: now,
            evidence: vec![readiness_evidence(
                Editor::Codex,
                HarnessReadinessStage::Grounded,
                ReadinessEvidenceStatus::Verified,
                ReadinessEvidenceSource::ContextTool,
            )],
        };

        let snapshot = local_readiness_snapshot(
            &Editor::Codex,
            Some(current_installation_id),
            Ok(Some(&ledger)),
        );
        assert_eq!(snapshot.state, ReadinessSnapshotState::Failed);
        assert!(snapshot
            .detail
            .as_deref()
            .unwrap()
            .contains("different or missing installation"));
    }

    // Doctor failed "readiness local evidence is stale" and suggested
    // `doctor --repair`. The repair rewrote the rules and recorded `taught` for
    // the current bundle, but the rules hash Claude Code had loaded under the
    // older bundle stayed in the ledger, so the check stayed red after the
    // repair it had asked for.
    #[test]
    fn the_suggested_repair_turns_the_stale_readiness_check_green() {
        use mcp_client::harness_readiness as readiness;

        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::setup::install_canonical_rules_hash();
        let temp = tempfile::tempdir().expect("tempdir");
        // HOME and installation persistence come back even when an assertion
        // below fails, so the later tests of this binary run in the real home.
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _restore = Restore(std::env::var_os("HOME"));
        std::env::set_var("HOME", temp.path());
        mcp_client::activation::set_installation_state_persistence_enabled(true);
        mcp_client::activation::replace_configured_clients(&["claude".to_string()])
            .expect("configured client");

        let editor = Editor::ClaudeCode;
        let harness = editor.harness_id();
        let older_rules = "0123456789abcdef";
        let current_rules =
            mcp_types::rules_hash::canonical_rules_hash().expect("canonical rules hash");
        assert_ne!(older_rules, current_rules);
        // What setup, the hooks and a session recorded under an older rules bundle.
        readiness::record_configured(harness, MANAGED_CONFIG_VERSION, HARNESS_TEACHING_VERSION)
            .expect("configured");
        readiness::record_taught(harness, HARNESS_TEACHING_VERSION, older_rules).expect("taught");
        readiness::record_direct_instruction_load(harness, older_rules)
            .expect("loaded")
            .expect("managed hook identity");
        readiness::record_deterministic_practice(harness)
            .expect("practicing")
            .expect("managed hook identity");

        let fix = "contextstream-mcp doctor --repair --scope global --editors claude";
        let check = || {
            let installation_id =
                mcp_client::activation::existing_installation_id().expect("installation");
            let ledger = readiness::read_harness_readiness().expect("ledger");
            let snapshot = local_readiness_snapshot(&editor, installation_id, Ok(ledger.as_ref()));
            readiness_check("readiness_local", &snapshot, Some(fix))
        };
        let before = check();
        assert_eq!(before.status, CheckStatus::Fail, "{before:?}");
        assert!(before.detail.contains("stale"), "{before:?}");
        assert_eq!(before.fix.as_deref(), Some(fix));

        // The repair rewrites the rules, which records `taught` for the
        // current bundle. That alone left the check red: the reported fault.
        readiness::record_taught(harness, HARNESS_TEACHING_VERSION, current_rules)
            .expect("taught again");
        assert_eq!(check().status, CheckStatus::Fail);

        // A dry run previews the retirement and changes nothing.
        let ledger_path = readiness::harness_readiness_path();
        let before = std::fs::read(&ledger_path).expect("ledger bytes");
        assert!(superseded_readiness_exists(&[editor]));
        assert_eq!(std::fs::read(&ledger_path).expect("ledger bytes"), before);

        // The repair now also retires what Claude Code recorded under the older bundle.
        let (retired, failures) = retire_superseded_readiness(&[editor]);
        assert!(retired);
        assert!(failures.is_empty(), "{failures:?}");
        let after = check();
        assert_eq!(after.status, CheckStatus::Pass, "{after:?}");

        // Only the stale observation went; the current records stay.
        let ledger = readiness::read_harness_readiness()
            .expect("ledger")
            .expect("ledger exists");
        let mut stages: Vec<HarnessReadinessStage> = ledger
            .evidence
            .iter()
            .filter(|evidence| evidence.harness_id == harness)
            .map(|evidence| evidence.stage)
            .collect();
        stages.sort_by_key(|stage| stage.rank());
        assert_eq!(
            stages,
            vec![
                HarnessReadinessStage::Configured,
                HarnessReadinessStage::Taught,
                HarnessReadinessStage::Practicing,
            ]
        );
        // A second repair finds nothing more to retire, and a dry run says so.
        assert_eq!(retire_superseded_readiness(&[editor]), (false, Vec::new()));
        assert!(!superseded_readiness_exists(&[editor]));
    }

    #[test]
    fn remote_failures_are_privacy_bounded_and_offline_is_nonfatal() {
        let offline = remote_readiness_snapshot(
            &Editor::Codex,
            Err(McpError::Network(
                "secret token and /home/private/path".to_string(),
            )),
        );
        assert_eq!(offline.state, ReadinessSnapshotState::Unavailable);
        assert!(!offline.detail.as_deref().unwrap().contains("secret"));
        assert!(!offline.detail.as_deref().unwrap().contains("/home"));

        let rejected = remote_readiness_snapshot(
            &Editor::Codex,
            Err(McpError::Validation(
                "server echoed another installation and secret".to_string(),
            )),
        );
        assert_eq!(rejected.state, ReadinessSnapshotState::Failed);
        assert!(!rejected.detail.as_deref().unwrap().contains("secret"));
    }

    #[tokio::test]
    async fn offline_credential_probe_warns_without_echoing_connection_details() {
        let client = ContextStreamClient::new(Config {
            api_url: "http://127.0.0.1:0/api/v1".to_string(),
            api_key: Some("doctor-test-secret".to_string()),
            ..Default::default()
        });
        let probe = probe_credentials_client(client, std::time::Duration::from_millis(250)).await;

        assert_eq!(probe.check.status, CheckStatus::Warn);
        assert!(probe.client.is_none());
        assert!(!probe.check.detail.contains("doctor-test-secret"));
        assert!(!probe.check.detail.contains("127.0.0.1"));
    }

    #[test]
    fn explicit_repair_targets_bypass_historical_selection_state() {
        let mut options = DoctorOptions::new(None);
        options.explicit_editors = Some(vec![Editor::Codex, Editor::Codex]);
        options.repair = true;

        let (targets, source, detection_allowed) =
            resolve_doctor_targets(&options).expect("explicit target resolution");
        assert_eq!(targets, vec![Editor::Codex]);
        assert_eq!(source, "requested");
        assert!(!detection_allowed);
    }

    #[test]
    fn repair_infers_safe_default_scope_and_enforces_matching_project_directory() {
        let unlinked = tempfile::tempdir().expect("unlinked directory");
        assert_eq!(
            infer_default_repair_scope(Some(unlinked.path()), Some(unlinked.path())).0,
            DoctorScope::Global,
            "unlinked folder defaults to global repair so random folders never get project files"
        );

        let linked = tempfile::tempdir().expect("linked directory");
        let cs_dir = linked.path().join(".contextstream");
        std::fs::create_dir_all(&cs_dir).expect("create .contextstream");
        std::fs::write(
            cs_dir.join("config.json"),
            "{}
",
        )
        .expect("write config.json");
        assert_eq!(
            infer_default_repair_scope(Some(linked.path()), Some(linked.path())).0,
            DoctorScope::All,
            "linked project folder defaults bare doctor --repair to all"
        );
        assert_eq!(
            infer_default_repair_scope(Some(linked.path()), Some(unlinked.path())).0,
            DoctorScope::Global,
            "mismatched cwd never infers project repair"
        );

        // From a subfolder, bare repair targets the linked root above it (#243),
        // and only that root.
        let sub = linked.path().join("src").join("sub");
        std::fs::create_dir_all(&sub).expect("create subfolder");
        let linked_root = linked.path().canonicalize().expect("canonical root");
        assert_eq!(
            infer_default_repair_scope(Some(&sub), Some(&sub)),
            (DoctorScope::All, Some(linked_root.clone()))
        );
        let mut from_sub = DoctorOptions::new(Some(linked_root));
        from_sub.repair = true;
        from_sub.scope = DoctorScope::All;
        validate_repair_scope_in(&from_sub, &sub).expect("linked root enclosing cwd");

        // An explicit project scope from the subfolder targets the same root.
        let mut explicit = DoctorOptions::new(Some(sub.clone()));
        explicit.repair = true;
        explicit.scope = DoctorScope::Project;
        explicit.scope_was_explicit = true;
        resolve_repair_project(&mut explicit, Some(&sub));
        assert_eq!(explicit.project_path, from_sub.project_path);
        // ...but never one picked with --project-path elsewhere.
        let mut elsewhere = DoctorOptions::new(Some(unlinked.path().to_path_buf()));
        elsewhere.repair = true;
        elsewhere.scope = DoctorScope::Project;
        elsewhere.scope_was_explicit = true;
        resolve_repair_project(&mut elsewhere, Some(&sub));
        assert_eq!(elsewhere.project_path.as_deref(), Some(unlinked.path()));
        assert!(validate_repair_scope_in(&from_sub, unlinked.path())
            .expect_err("a root that does not enclose cwd is refused")
            .to_string()
            .contains("not the current working directory"));

        let mut global = DoctorOptions::new(None);
        global.repair = true;
        global.scope = DoctorScope::Global;
        validate_repair_scope(&global).expect("global repair is safe");

        let other_directory = tempfile::tempdir().expect("other directory");
        let mut project = DoctorOptions::new(Some(other_directory.path().to_path_buf()));
        project.repair = true;
        project.scope = DoctorScope::Project;
        project.scope_was_explicit = true;
        assert!(validate_repair_scope(&project)
            .expect_err("repair must not inspect one directory and mutate another")
            .to_string()
            .contains("not the current working directory"));
    }

    #[test]
    fn doctor_dry_run_guard_clears_process_state_and_plans() {
        super::super::safe_edit::set_dry_run(true);
        super::super::safe_edit::record_external_change(
            Path::new("/doctor-dry-run-test"),
            super::super::safe_edit::ChangeAction::Modify,
        );
        {
            let _reset = DoctorDryRunReset;
        }
        assert!(!super::super::safe_edit::is_dry_run());
        assert!(super::super::safe_edit::take_planned_changes().is_empty());
    }

    #[test]
    fn codex_check_requires_a_real_owned_table_and_current_identity() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.toml");
        let installation_id = Uuid::from_u128(0x1234);
        const FIX: &str = "contextstream-mcp update-configs --scope global --editors codex";

        let mention_only = check_codex_mcp_config(
            "mcp_global",
            &path,
            "# my-contextstream-sync.sh\nmodel = \"gpt\"\n",
            Some(installation_id),
            FIX,
        );
        assert_eq!(mention_only.status, CheckStatus::Fail);

        let managed = format!(
            concat!(
                "[mcp_servers.contextstream]\n",
                "url = \"https://mcp.contextstream.io/mcp\"\n",
                "[mcp_servers.contextstream.http_headers]\n",
                "\"X-ContextStream-Client\" = \"codex\"\n",
                "\"X-ContextStream-Managed-Config-Version\" = \"{}\"\n",
                "\"X-ContextStream-Teaching-Version\" = \"{}\"\n",
                "\"X-ContextStream-Installation-Id\" = \"{}\"\n"
            ),
            MANAGED_CONFIG_VERSION, HARNESS_TEACHING_VERSION, installation_id
        );
        let healthy =
            check_codex_mcp_config("mcp_global", &path, &managed, Some(installation_id), FIX);
        assert_eq!(healthy.status, CheckStatus::Pass);
    }

    #[test]
    fn read_only_doctor_infers_linked_project_root_and_defaults_to_global_outside_projects() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let unlinked = home.join("code").join("unlinked");
        let linked = home.join("code").join("my-app");
        let nested_src = linked.join("src").join("components");
        let nested_pkg = linked.join("packages").join("web");
        std::fs::create_dir_all(&unlinked).expect("create unlinked");
        std::fs::create_dir_all(&nested_src).expect("create nested_src");
        std::fs::create_dir_all(nested_pkg.join(".contextstream")).expect("create nested_pkg");
        std::fs::create_dir_all(linked.join(".contextstream")).expect("create linked");
        std::fs::create_dir_all(home.join(".contextstream")).expect("create home .contextstream");
        // Even if ~/.contextstream/config.json accidentally exists, HOME is never a project.
        std::fs::write(home.join(".contextstream").join("config.json"), "{}\n")
            .expect("write home config");
        std::fs::write(linked.join(".contextstream").join("config.json"), "{}\n")
            .expect("write linked config");
        std::fs::write(
            nested_pkg.join(".contextstream").join("config.json"),
            "{}\n",
        )
        .expect("write nested_pkg config");

        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);

        let canonical_linked = linked.canonicalize().expect("canonical linked");
        let canonical_nested_pkg = nested_pkg.canonicalize().expect("canonical nested_pkg");

        assert_eq!(
            infer_default_doctor_scope(Some(&home)),
            (DoctorScope::Global, None),
            "HOME must never infer project scope"
        );
        assert_eq!(
            infer_default_doctor_scope(Some(Path::new("/"))),
            (DoctorScope::Global, None),
            "filesystem root must never infer project scope"
        );
        assert_eq!(
            infer_default_doctor_scope(Some(&unlinked)),
            (DoctorScope::Global, None),
            "unlinked directory defaults bare doctor to global scope"
        );
        assert_eq!(
            infer_default_doctor_scope(Some(&linked)),
            (DoctorScope::All, Some(canonical_linked.clone())),
            "linked project root defaults bare doctor to all scope"
        );
        assert_eq!(
            infer_default_doctor_scope(Some(&nested_src)),
            (DoctorScope::All, Some(canonical_linked)),
            "subdirectory inside a linked project resolves to its linked project root"
        );
        assert_eq!(
            infer_default_doctor_scope(Some(&nested_pkg)),
            (DoctorScope::All, Some(canonical_nested_pkg)),
            "nested linked package resolves to its nearest linked project root"
        );

        match previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn project_link_skips_home_and_root_without_suggesting_link_fix() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("create home");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        runtime.block_on(async {
            let client = ContextStreamClient::new(Config {
                api_url: "http://127.0.0.1:9/api/v1".to_string(),
                api_key: Some("test-key".to_string()),
                ..Default::default()
            });
            let home_check = check_project_link(&client, &home).await;
            assert_eq!(home_check.status, CheckStatus::Skipped);
            assert!(home_check.fix.is_none());

            let root_check = check_project_link(&client, Path::new("/")).await;
            assert_eq!(root_check.status, CheckStatus::Skipped);
            assert!(root_check.fix.is_none());
        });

        match previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn mcp_config_checks_flag_stale_embedded_api_keys_without_leaking_secret_values() {
        let temp = tempfile::tempdir().expect("tempdir");
        let installation_id = Uuid::from_u128(0x1234);
        let stale_secret = "cs_revoked_dead_key_000";
        let active_secret = "cs_active_rotated_key_999";
        const FIX: &str = "contextstream-mcp doctor --repair";

        let claude_path = temp.path().join(".claude.json");
        let claude_json = serde_json::json!({
            "mcpServers": {
                "contextstream": {
                    "type": "http",
                    "url": "https://mcp.contextstream.io/mcp",
                    "headers": {
                        "Authorization": format!("Bearer {stale_secret}"),
                        "X-ContextStream-Client": "claude",
                        "X-ContextStream-Managed-Config-Version": MANAGED_CONFIG_VERSION,
                        "X-ContextStream-Teaching-Version": HARNESS_TEACHING_VERSION,
                        "X-ContextStream-Installation-Id": installation_id.to_string(),
                    }
                }
            }
        });
        std::fs::write(
            &claude_path,
            serde_json::to_string_pretty(&claude_json).unwrap(),
        )
        .expect("write claude config");

        let stale_check = check_mcp_config_file_with_api_key(
            &Editor::ClaudeCode,
            "mcp_global",
            &claude_path,
            CheckStatus::Fail,
            Some(installation_id),
            Some(active_secret),
            FIX,
        );
        assert_eq!(stale_check.status, CheckStatus::Fail);
        assert!(
            stale_check
                .detail
                .contains("does not match saved credentials"),
            "unexpected detail: {}",
            stale_check.detail
        );
        assert!(!stale_check.detail.contains(stale_secret));
        assert!(!stale_check.detail.contains(active_secret));

        let matching_check = check_mcp_config_file_with_api_key(
            &Editor::ClaudeCode,
            "mcp_global",
            &claude_path,
            CheckStatus::Fail,
            Some(installation_id),
            Some(stale_secret),
            FIX,
        );
        assert_eq!(matching_check.status, CheckStatus::Pass);

        let codex_path = temp.path().join("config.toml");
        let codex_raw = format!(
            concat!(
                "# ContextStream MCP Server Configuration\n",
                "[mcp_servers.contextstream]\n",
                "url = \"https://mcp.contextstream.io/mcp\"\n",
                "http_headers = {{ ",
                "\"Authorization\" = \"Bearer {}\", ",
                "\"X-ContextStream-Client\" = \"codex\", ",
                "\"X-ContextStream-Managed-Config-Version\" = \"{}\", ",
                "\"X-ContextStream-Teaching-Version\" = \"{}\", ",
                "\"X-ContextStream-Installation-Id\" = \"{}\" ",
                "}}\n"
            ),
            stale_secret, MANAGED_CONFIG_VERSION, HARNESS_TEACHING_VERSION, installation_id
        );
        let codex_stale = check_codex_mcp_config_with_api_key(
            "mcp_global",
            &codex_path,
            &codex_raw,
            Some(installation_id),
            Some(active_secret),
            FIX,
        );
        assert_eq!(codex_stale.status, CheckStatus::Fail);
        assert!(!codex_stale.detail.contains(stale_secret));
        assert!(!codex_stale.detail.contains(active_secret));

        let codex_matching = check_codex_mcp_config_with_api_key(
            "mcp_global",
            &codex_path,
            &codex_raw,
            Some(installation_id),
            Some(stale_secret),
            FIX,
        );
        assert_eq!(codex_matching.status, CheckStatus::Pass);
    }

    #[test]
    fn antigravity_plugin_check_reports_manifest_switch_and_leftovers() {
        let _guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp.path());
        let config = temp.path().join(".gemini").join("config");

        let missing = check_antigravity_plugin();
        assert_eq!(missing.status, CheckStatus::Fail);
        assert!(
            missing.detail.contains("manifest missing"),
            "{}",
            missing.detail
        );

        super::super::rules::write_editor_rules(&Editor::Antigravity).expect("rules");
        super::super::hooks::install_hooks(&Editor::Antigravity, None).expect("hooks");
        let healthy = check_antigravity_plugin();
        assert_eq!(healthy.status, CheckStatus::Pass, "{}", healthy.detail);

        std::fs::write(
            config.join("config.json"),
            r#"{"plugins": {"contextstream": {"enabled": false}}}"#,
        )
        .unwrap();
        let disabled = check_antigravity_plugin();
        assert_eq!(disabled.status, CheckStatus::Warn);
        assert!(disabled
            .fix
            .as_deref()
            .unwrap()
            .contains("agy plugin enable contextstream"));
        std::fs::remove_file(config.join("config.json")).unwrap();

        std::fs::write(
            config.join("hooks.json"),
            r#"{"contextstream": {"SessionStart": []}}"#,
        )
        .unwrap();
        let twice = check_antigravity_plugin();
        assert_eq!(twice.status, CheckStatus::Warn);
        assert!(twice.detail.contains("runs twice"), "{}", twice.detail);

        if let Some(home) = previous_home {
            std::env::set_var("HOME", home);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_hooks_doctor_check_executes_command_and_verifies_exit_output_timeout_and_trust() {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let space_quote_dir = temp
            .path()
            .join("Program Files (x86)")
            .join("O'Brien's Tools");
        std::fs::create_dir_all(&space_quote_dir).expect("create dir");
        let helper = space_quote_dir.join("mock-cs-mcp.sh");
        let hooks_path = temp.path().join(".codex").join("hooks.json");
        let config_path = temp.path().join(".codex").join("config.toml");
        std::fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();

        let write_helper = |body: &str| {
            std::fs::write(&helper, format!("#!/bin/sh\n{body}\n")).unwrap();
            let mut perms = std::fs::metadata(&helper).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&helper, perms).unwrap();
        };

        let write_hooks_with_timeout = |timeout_secs: u64| {
            let mut doc = super::super::codex_hooks::update_codex_hooks_document_for_platform(
                &serde_json::Value::Null,
                &hooks_path,
                &helper.to_string_lossy(),
                &helper,
                false,
            )
            .unwrap()
            .0;
            doc["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"] = serde_json::json!(timeout_secs);
            std::fs::write(&hooks_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
            doc
        };

        // 1. Non-zero exit with PowerShell-style stderr -> Fail.
        write_helper("echo \"Unexpected token 'hook' in expression or statement.\" >&2; exit 1");
        write_hooks_with_timeout(5);
        let check = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(
            check.detail.contains("Unexpected token 'hook'"),
            "{}",
            check.detail
        );

        // 2. Invalid Codex PreToolUse JSON output (unsupported field) -> Fail.
        write_helper("cat >/dev/null; printf '%s\\n' '{\"user_message\":\"not-codex\"}'");
        let check = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(
            check.detail.contains("unsupported Codex PreToolUse field"),
            "{}",
            check.detail
        );

        // 3. Command exceeding timeout -> Fail.
        write_helper("sleep 3; printf '{}'");
        write_hooks_with_timeout(1);
        let check = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(check.detail.contains("timed out"), "{}", check.detail);

        // 4. Valid stdin->stdout execution, untrusted -> Warn with fix: None.
        write_helper(
            "stdin_payload=$(cat); case \"$stdin_payload\" in *PreToolUse*) printf '{}' ;; *) exit 2 ;; esac",
        );
        let doc = write_hooks_with_timeout(5);
        let untrusted = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(untrusted.status, CheckStatus::Warn, "{untrusted:?}");
        assert!(
            untrusted.fix.is_none(),
            "trust review is an interactive Codex step"
        );
        assert!(untrusted.detail.contains("/hooks"), "{}", untrusted.detail);

        // 5. Stale trusted_hash -> Warn (modified).
        let state_key = format!("{}:pre_tool_use:0:0", hooks_path.display());
        std::fs::write(
            &config_path,
            format!(
                "[hooks.state.{state_key:?}]\nenabled = true\ntrusted_hash = \"sha256:0000\"\n"
            ),
        )
        .unwrap();
        let modified = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(modified.status, CheckStatus::Warn, "{modified:?}");
        assert!(
            modified
                .detail
                .contains("changed since Codex last trusted it"),
            "{}",
            modified.detail
        );

        // 6. Feature flag disabled -> Warn.
        let group = &doc["hooks"]["PreToolUse"][0];
        let handler = &group["hooks"][0];
        let current_hash = super::super::codex_hooks::codex_hook_identity_hash_for_platform(
            group,
            handler,
            cfg!(windows),
        )
        .expect("codex hook identity hash");
        std::fs::write(
            &config_path,
            format!(
                "[features]\ncodex_hooks = false\n\n[hooks.state.{state_key:?}]\nenabled = true\ntrusted_hash = {current_hash:?}\n"
            ),
        )
        .unwrap();
        let disabled_flag = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(disabled_flag.status, CheckStatus::Warn, "{disabled_flag:?}");
        assert!(
            disabled_flag.detail.contains("codex_hooks = false"),
            "{}",
            disabled_flag.detail
        );

        // 7. The notice hook approved, the two that give a session its
        //    context not yet -> Warn that names them.
        let notice_approved = format!(
            "[features]\ncodex_hooks = true\n\n[hooks.state.{state_key:?}]\nenabled = true\ntrusted_hash = {current_hash:?}\n"
        );
        std::fs::write(&config_path, &notice_approved).unwrap();
        let context_waits = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(context_waits.status, CheckStatus::Warn, "{context_waits:?}");
        assert!(context_waits.fix.is_none(), "approval is a step in Codex");
        assert!(
            context_waits
                .detail
                .contains("under SessionStart and UserPromptSubmit are not approved"),
            "{}",
            context_waits.detail
        );

        // 8. Every hook approved as written -> Pass.
        let mut all_approved = notice_approved;
        for (event, label) in [
            ("SessionStart", "session_start"),
            ("UserPromptSubmit", "user_prompt_submit"),
        ] {
            let group = &doc["hooks"][event][0];
            let hash = super::super::codex_hooks::codex_hook_identity_hash_for_event(
                group,
                &group["hooks"][0],
                cfg!(windows),
                event,
            )
            .expect("codex hook identity hash");
            let key = format!("{}:{label}:0:0", hooks_path.display());
            all_approved.push_str(&format!(
                "\n[hooks.state.{key:?}]\nenabled = true\ntrusted_hash = {hash:?}\n"
            ));
        }
        std::fs::write(&config_path, all_approved).unwrap();
        let trusted = check_codex_hooks_at(
            &hooks_path,
            Some(&config_path),
            &helper,
            None,
            "contextstream-mcp update-hooks --scope global --editors codex",
        );
        assert_eq!(trusted.status, CheckStatus::Pass, "{trusted:?}");
        assert!(
            trusted.detail.contains("shell execution verified"),
            "{}",
            trusted.detail
        );
    }

    #[test]
    fn repair_report_lines_explains_codex_trust_review_when_hooks_json_changes() {
        let applied = DoctorRepairReport {
            mode: "apply",
            operations: vec!["hooks"],
            changes: vec![RepairChange {
                path: r"C:\Users\O'Brien\.codex\hooks.json".to_string(),
                action: "modified",
            }],
            failures: Vec::new(),
        };
        let rendered = repair_report_lines(&applied).join("\n");
        assert!(rendered.contains("/hooks"), "{rendered}");
        assert!(rendered.contains("reload your Codex session"), "{rendered}");

        let preview = DoctorRepairReport {
            mode: "dry_run",
            operations: vec!["hooks"],
            changes: vec![RepairChange {
                path: "/home/dev/.codex/hooks.json".to_string(),
                action: "would_modify",
            }],
            failures: Vec::new(),
        };
        let preview_rendered = repair_report_lines(&preview).join("\n");
        assert!(preview_rendered.contains("/hooks"), "{preview_rendered}");
    }
}
