//! `contextstream-mcp link`: show, check and repair which ContextStream
//! project a local checkout is linked to.
//!
//! The same audit runs in the background in the sync bridge. There it only
//! repairs a link when the evidence is strong (the Git repository, or another
//! linked checkout of it on this machine), the target is not an isolated
//! benchmark/test workspace, and the folder is not pinned. Every change is
//! recorded with the previous link so it can be undone.

use anyhow::Result;
use mcp_client::ContextStreamClient;
use mcp_session::checkout_identity::RepositoryRemoteIdentity;
use mcp_session::project_link::{
    assess, gather_checkout_facts, is_isolated_workspace, load_candidates, KnownProject,
    LinkAssessment, LinkStatus, ProjectCandidate, ScoredProject, Verdict,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Who asked for a repair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairMode {
    /// Report only.
    Check,
    /// `link --fix`: apply any confident recommendation.
    Confident,
    /// Background bridge: apply only strongly evidenced recommendations.
    Automatic,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LinkedProjectSummary {
    pub project_id: Uuid,
    pub project_name: String,
    pub workspace_id: Uuid,
    pub workspace_name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct LinkOutcome {
    pub assessment: LinkAssessment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_project: Option<LinkedProjectSummary>,
    pub pinned: bool,
    /// The project the folder was re-linked to, when a repair ran.
    pub relinked_to: Option<ScoredProject>,
    pub error: Option<String>,
    /// The project was named with `--project-id`.
    #[serde(skip)]
    pub named: bool,
    /// The link check would not choose the project the folder ends linked
    /// to: it tracks another Git repository than the folder's, or another
    /// project matches the folder far better.
    #[serde(skip)]
    pub check_disagrees: bool,
}

impl LinkOutcome {
    /// The folder is linked as the person chose (pinned, or named with
    /// `--project-id`), to a project the link check would not choose for it.
    pub fn linked_as_chosen(&self) -> bool {
        self.error.is_none() && self.check_disagrees && (self.pinned || self.named)
    }
}

fn contextstream_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream"))
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null)
}

fn read_mappings() -> Value {
    contextstream_dir()
        .map(|dir| read_json(&dir.join("mappings.json")))
        .unwrap_or(Value::Null)
}

// ============================================================================
// Pins and audit log
// ============================================================================

#[derive(Debug, Default, Serialize, Deserialize)]
struct Pins {
    #[serde(default)]
    folders: BTreeMap<String, String>,
}

/// The file of the pinned folders, in `~/.contextstream`.
const PINS_FILE_NAME: &str = "link-pins.json";

fn pins_path() -> Option<PathBuf> {
    contextstream_dir().map(|dir| dir.join(PINS_FILE_NAME))
}

fn read_pins_at(path: &Path) -> Pins {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn read_pins() -> Pins {
    pins_path()
        .map(|path| read_pins_at(&path))
        .unwrap_or_default()
}

/// The pins and the audit hold folder paths and projects: written by
/// temporary file and rename, readable by the person alone (0600 on Unix),
/// a looser file made so as it is written again.
fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    crate::active::write_json_file(path, value)
}

/// Keep automatic and unrequested repairs from changing this folder's link.
pub fn pin_folder(root: &Path, project_id: Uuid) -> Result<()> {
    let path = pins_path().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let mut pins = read_pins();
    pins.folders
        .insert(root.to_string_lossy().to_string(), project_id.to_string());
    write_json_file(&path, &pins)
}

fn unpin_folder(root: &Path) -> Result<()> {
    let Some(path) = pins_path() else {
        return Ok(());
    };
    if !path.exists() {
        return Ok(());
    }
    let mut pins = read_pins();
    if pins
        .folders
        .remove(root.to_string_lossy().as_ref())
        .is_some()
    {
        write_json_file(&path, &pins)?;
    }
    Ok(())
}

fn pinned_project_for_root(pins: &Pins, root: &Path) -> Option<Uuid> {
    pins.folders
        .get(root.to_string_lossy().as_ref())
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
}

/// Whether `root` is pinned (`link --pin`) in the ContextStream folder `dir`
/// (`~/.contextstream`): nothing that runs by itself links it, or offers to,
/// whatever it is linked to now.
pub(crate) fn is_pinned_in(dir: &Path, root: &Path) -> bool {
    read_pins_at(&dir.join(PINS_FILE_NAME))
        .folders
        .contains_key(root.to_string_lossy().as_ref())
}

#[derive(Debug, Serialize, Deserialize)]
struct AuditEntry {
    at: String,
    folder: String,
    actor: String,
    previous_project_id: Option<String>,
    previous_workspace_id: Option<String>,
    project_id: String,
    workspace_id: String,
    reason: String,
}

const MAX_AUDIT_ENTRIES: usize = 500;

fn record_audit(entry: AuditEntry) {
    let Some(path) = contextstream_dir().map(|dir| dir.join("link-audit.json")) else {
        return;
    };
    let mut entries: Vec<AuditEntry> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    entries.push(entry);
    if entries.len() > MAX_AUDIT_ENTRIES {
        let excess = entries.len() - MAX_AUDIT_ENTRIES;
        entries.drain(..excess);
    }
    let _ = write_json_file(&path, &entries);
}

// ============================================================================
// Audit and repair
// ============================================================================

fn status_reason(status: &LinkStatus) -> String {
    match status {
        LinkStatus::Correct => "link is correct".to_string(),
        LinkStatus::Unverified => {
            "link has no verified repository fingerprint; re-established".to_string()
        }
        LinkStatus::Unlinked => "folder was not linked".to_string(),
        LinkStatus::Broken { reason } | LinkStatus::Wrong { reason } => reason.clone(),
    }
}

/// Link `root` to `target` with a verified repository fingerprint.
async fn relink(root: &Path, target: &ScoredProject) -> Result<()> {
    mcp_session::auto_init::establish_folder_binding(
        &root.to_string_lossy(),
        target.workspace_id,
        &target.workspace_name,
        Some(target.project_id),
        Some(&target.project_name),
    )
    .await
    .map_err(|error| anyhow::anyhow!("could not link {}: {error}", root.display()))?;
    // The bridge uploads a watched checkout's edits as they happen. A folder
    // linked just now may hold a branch or edits the server has never seen,
    // so its first sync covers the whole checkout.
    let _ = crate::hook_handlers::dirty_drain::mark_watch_force_full(&root.to_string_lossy());
    Ok(())
}

/// Link the unlinked folder `root` to `target` the way the automatic repair
/// does, and record it in the audit log as done by `actor`. Local files only:
/// the caller has chosen `target` from the account's projects.
pub(crate) async fn link_unlinked(root: &Path, target: &ScoredProject, actor: &str) -> Result<()> {
    relink(root, target).await?;
    record_audit(AuditEntry {
        at: chrono::Utc::now().to_rfc3339(),
        folder: root.to_string_lossy().to_string(),
        actor: actor.to_string(),
        previous_project_id: None,
        previous_workspace_id: None,
        project_id: target.project_id.to_string(),
        workspace_id: target.workspace_id.to_string(),
        reason: status_reason(&LinkStatus::Unlinked),
    });
    Ok(())
}

/// Assess every folder and repair according to `mode`. `explicit` forces a
/// specific project (validated against the projects the account can open).
pub async fn audit_folders(
    candidates: &[ProjectCandidate],
    folders: &[PathBuf],
    mode: RepairMode,
    explicit: Option<Uuid>,
    actor: &str,
) -> Vec<LinkOutcome> {
    let mappings = read_mappings();
    let pins = read_pins();
    let now = chrono::Utc::now();
    let mut outcomes = Vec::new();
    for folder in folders {
        let facts = gather_checkout_facts(folder, &mappings);
        let has_pin_entry = pins
            .folders
            .contains_key(facts.root.to_string_lossy().as_ref());
        let pinned_project = pinned_project_for_root(&pins, &facts.root);
        let current_matches_pin = match (&facts.current, pinned_project) {
            (Some(current), Some(pinned_id)) => current.project_id == pinned_id,
            (Some(_), None) => has_pin_entry,
            (None, _) => false,
        };
        let pinned = has_pin_entry && (facts.current.is_none() || current_matches_pin);
        let mut assessment = assess(&facts, candidates, now);
        // What the check itself says of the current link, before a pin has
        // its say.
        let check_finds_better = matches!(assessment.status, LinkStatus::Wrong { .. });
        if current_matches_pin && matches!(assessment.status, LinkStatus::Wrong { .. }) {
            if assessment
                .current
                .as_ref()
                .is_some_and(|current| current.verified)
            {
                assessment.status = LinkStatus::Correct;
            } else {
                assessment.status = LinkStatus::Unverified;
            }
        }
        let target = match explicit {
            Some(project_id) => candidates
                .iter()
                .find(|candidate| candidate.project.id == project_id)
                .map(|candidate| {
                    assessment
                        .ranked
                        .iter()
                        .find(|scored| scored.project_id == project_id)
                        .cloned()
                        .unwrap_or_else(|| ScoredProject {
                            project_id,
                            project_name: candidate.project.name.clone(),
                            workspace_id: candidate.workspace.id,
                            workspace_name: candidate.workspace.name.clone(),
                            score: 0,
                            reasons: vec!["chosen explicitly".to_string()],
                            strong_evidence: false,
                            isolated_workspace: false,
                        })
                }),
            None => match mode {
                RepairMode::Check => None,
                RepairMode::Confident if !pinned => assessment.recommended().cloned(),
                RepairMode::Confident => None,
                RepairMode::Automatic if !pinned && assessment.safe_to_auto_fix() => {
                    assessment.recommended().cloned()
                }
                RepairMode::Automatic => None,
            },
        };
        let linked_project = assessment.current.as_ref().and_then(|current| {
            candidates
                .iter()
                .find(|candidate| candidate.project.id == current.project_id)
                .map(|candidate| LinkedProjectSummary {
                    project_id: candidate.project.id,
                    project_name: candidate.project.name.clone(),
                    workspace_id: candidate.workspace.id,
                    workspace_name: candidate.workspace.name.clone(),
                })
        });
        let mut outcome = LinkOutcome {
            assessment,
            linked_project,
            pinned,
            relinked_to: None,
            error: None,
            named: explicit.is_some(),
            check_disagrees: false,
        };
        if explicit.is_some() && target.is_none() {
            outcome.error =
                Some("that project is not in any workspace this account can open".to_string());
        }
        if let Some(target) = target {
            let previous = outcome.assessment.current.clone();
            let unchanged = previous
                .as_ref()
                .is_some_and(|current| current.project_id == target.project_id && current.verified);
            if unchanged {
                if explicit == Some(target.project_id) {
                    outcome.assessment.status = LinkStatus::Correct;
                }
            } else {
                match relink(&facts.root, &target).await {
                    Ok(()) => {
                        record_audit(AuditEntry {
                            at: chrono::Utc::now().to_rfc3339(),
                            folder: facts.root.to_string_lossy().to_string(),
                            actor: actor.to_string(),
                            previous_project_id: previous
                                .as_ref()
                                .map(|current| current.project_id.to_string()),
                            previous_workspace_id: previous
                                .as_ref()
                                .and_then(|current| current.workspace_id)
                                .map(|id| id.to_string()),
                            project_id: target.project_id.to_string(),
                            workspace_id: target.workspace_id.to_string(),
                            reason: status_reason(&outcome.assessment.status),
                        });
                        outcome.assessment.current = Some(mcp_session::project_link::CurrentLink {
                            workspace_id: Some(target.workspace_id),
                            project_id: target.project_id,
                            verified: true,
                            source: "checkout_config",
                        });
                        outcome.assessment.status = LinkStatus::Correct;
                        outcome.linked_project = Some(LinkedProjectSummary {
                            project_id: target.project_id,
                            project_name: target.project_name.clone(),
                            workspace_id: target.workspace_id,
                            workspace_name: target.workspace_name.clone(),
                        });
                        outcome.relinked_to = Some(target);
                    }
                    Err(error) => outcome.error = Some(error.to_string()),
                }
            }
        }
        if outcome.error.is_none() {
            if let Some(current) = &outcome.assessment.current {
                outcome.check_disagrees = (outcome.relinked_to.is_none() && check_finds_better)
                    || tracks_another_repository(
                        candidates,
                        current.project_id,
                        facts.repository.as_ref(),
                    );
            }
        }
        outcomes.push(outcome);
    }
    outcomes
}

// ============================================================================
// A project the person chose
// ============================================================================

/// The Git repository `candidate`'s project tracks, as a remote identity:
/// what the link scoring compares (`mcp_session::project_link::score_known`).
fn tracked_repository(candidate: &ProjectCandidate) -> Option<RepositoryRemoteIdentity> {
    candidate
        .project
        .repository_url
        .as_deref()
        .and_then(|url| RepositoryRemoteIdentity::from_remote_url(url).ok())
}

/// Whether the project `project_id` tracks a known repository that is not
/// the folder's (`folder`: its remote identity, when it has one).
fn tracks_another_repository(
    candidates: &[ProjectCandidate],
    project_id: Uuid,
    folder: Option<&RepositoryRemoteIdentity>,
) -> bool {
    let Some(folder) = folder else {
        return false;
    };
    candidates
        .iter()
        .find(|candidate| candidate.project.id == project_id)
        .and_then(tracked_repository)
        .is_some_and(|theirs| &theirs != folder)
}

/// The repository the project `project_id` tracks, as this machine knows it
/// without asking anything more: from the projects just read, else from
/// `~/.contextstream/known-projects.json`. `None` when neither says.
fn project_repository(candidates: &[ProjectCandidate], project_id: Uuid) -> Option<String> {
    candidates
        .iter()
        .find(|candidate| candidate.project.id == project_id)
        .map(KnownProject::of)
        .and_then(|known| known.repository)
        .or_else(|| {
            let account = crate::known_projects::account_of_process()?;
            crate::known_projects::load(
                &mcp_session::active::ActiveContext::from_process(),
                &account,
            )?
            .into_iter()
            .find(|known| known.project_id == project_id)?
            .repository
        })
}

/// The project of the person's that tracks the folder's repository
/// (`folder`), other than `except`: the first the link check ranks
/// (`ranked`), else the first in `candidates`. Never one in a workspace for
/// benchmarks, fixtures or test data.
fn project_tracking<'a>(
    candidates: &'a [ProjectCandidate],
    ranked: &[ScoredProject],
    folder: &RepositoryRemoteIdentity,
    except: Uuid,
) -> Option<&'a ProjectCandidate> {
    let tracks = |candidate: &&ProjectCandidate| {
        candidate.project.id != except
            && !is_isolated_workspace(&candidate.workspace)
            && tracked_repository(candidate).is_some_and(|theirs| &theirs == folder)
    };
    ranked
        .iter()
        .find_map(|scored| {
            candidates
                .iter()
                .filter(tracks)
                .find(|candidate| candidate.project.id == scored.project_id)
        })
        .or_else(|| candidates.iter().find(tracks))
}

/// A repository as a person reads it: host and path, with no credentials
/// (`github.com/acme/billing`).
fn repository_words(identity: &RepositoryRemoteIdentity) -> String {
    let url = identity.canonical_https_url();
    url.strip_prefix("https://")
        .and_then(|rest| rest.strip_suffix(".git"))
        .map(str::to_string)
        .unwrap_or(url)
}

/// What `on --project-id` and `link --project-id` add when the folder they
/// linked tracks another Git repository (`checkout`: its remote, as the link
/// check reads it) than the project `project_name` (`project`: its remote
/// identity, as `known-projects.json` keeps it). The same test as the link
/// scoring's: one remote identity. It ends with a project of the person's
/// that tracks the folder's repository and the command that links the
/// folder to it (`tracking`: its name and that command), when one is known.
/// Nothing when either repository is unknown.
pub(crate) fn other_repository_line(
    checkout: Option<&str>,
    project: Option<&str>,
    project_name: &str,
    tracking: Option<(&str, &str)>,
) -> Option<String> {
    let ours = RepositoryRemoteIdentity::from_remote_url(checkout?).ok()?;
    let theirs = RepositoryRemoteIdentity::parse(project?).ok()?;
    if ours == theirs {
        return None;
    }
    let mut line = format!(
        "Warning: this folder's Git repository is {}, and the project {project_name} tracks {}. It is linked as you asked.",
        repository_words(&ours),
        repository_words(&theirs)
    );
    if let Some((name, command)) = tracking {
        line.push_str(&format!(
            " Your project {name} tracks this folder's repository: {command}"
        ));
    }
    Some(line)
}

/// [`other_repository_line`] for the folder of `outcome`, linked to the
/// project `project_id` the person named, from the projects just read
/// (`candidates`). `link_to` is the command that links the folder to
/// another project instead.
pub(crate) fn other_repository_warning(
    candidates: &[ProjectCandidate],
    outcome: &LinkOutcome,
    project_id: Uuid,
    link_to: impl Fn(Uuid) -> String,
) -> Option<String> {
    let checkout = outcome.assessment.repository.as_deref();
    let project_name = candidates
        .iter()
        .find(|candidate| candidate.project.id == project_id)
        .map(|candidate| candidate.project.name.clone())
        .unwrap_or_else(|| project_id.to_string());
    let tracking = checkout
        .and_then(|url| RepositoryRemoteIdentity::from_remote_url(url).ok())
        .and_then(|ours| {
            project_tracking(candidates, &outcome.assessment.ranked, &ours, project_id)
        })
        .map(|other| (other.project.name.clone(), link_to(other.project.id)));
    other_repository_line(
        checkout,
        project_repository(candidates, project_id).as_deref(),
        &project_name,
        tracking
            .as_ref()
            .map(|(name, command)| (name.as_str(), command.as_str())),
    )
}

/// Folders listed in `mappings.json` and `indexed-projects.json`.
pub(crate) fn registry_folders(mappings: &Value, indexed: &Value) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    if let Some(entries) = mappings
        .get("mappings")
        .and_then(Value::as_array)
        .or_else(|| mappings.as_array())
    {
        paths.extend(
            entries
                .iter()
                .filter_map(|entry| entry.get("path").and_then(Value::as_str))
                .map(str::to_string),
        );
    }
    if let Some(projects) = indexed.get("projects").and_then(Value::as_object) {
        paths.extend(projects.keys().cloned());
    }
    paths
}

/// Folders an agent session worked in on this machine, from
/// `session-scopes.json` (the hooks keep a day of sessions). A machine set up
/// for hosted MCP has no other record of a checkout it never linked, so
/// without these the bridge would never sync it.
fn session_folders(session_scopes: &Value) -> Vec<String> {
    session_scopes
        .get("sessions")
        .and_then(Value::as_object)
        .map(|sessions| {
            sessions
                .values()
                .filter_map(|scope| scope.get("cwd").and_then(Value::as_str))
                .filter(|cwd| !cwd.trim().is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Worktrees a coding agent makes for one task and removes afterwards.
pub(crate) fn is_agent_worktree(path: &str) -> bool {
    path.replace('\\', "/").contains("/.claude/worktrees/")
}

fn auditable_root(root: &Path) -> bool {
    root.parent().is_some() && Some(root) != dirs::home_dir().as_deref()
}

/// Folders this machine has linked or indexed (every existing directory in
/// `mappings.json` and `indexed-projects.json`) and the Git checkouts agent
/// sessions worked in, reduced to checkout roots.
pub fn known_folders() -> Vec<PathBuf> {
    let Some(dir) = contextstream_dir() else {
        return Vec::new();
    };
    let paths = registry_folders(
        &read_json(&dir.join("mappings.json")),
        &read_json(&dir.join("indexed-projects.json")),
    );
    let mut roots: Vec<PathBuf> = paths
        .into_iter()
        // Throwaway clones and worktrees under temporary directories are never
        // audited: linking them would start syncing scratch copies.
        .filter(|path| {
            Path::new(path).is_dir() && !mcp_session::project_link::is_generated_path(path)
        })
        .filter_map(|path| {
            mcp_session::checkout_repository_layout(&path)
                .map(|layout| layout.repository_root)
                .or_else(|| std::fs::canonicalize(&path).ok())
        })
        .filter(|root| auditable_root(root))
        .collect();
    // Only Git checkouts: the automatic repair links a folder only when its
    // repository names the project, which a plain folder never does.
    roots.extend(
        session_folders(&read_json(&dir.join("session-scopes.json")))
            .into_iter()
            .filter(|path| {
                Path::new(path).is_dir()
                    && !mcp_session::project_link::is_generated_path(path)
                    && !is_agent_worktree(path)
            })
            .filter_map(|path| {
                mcp_session::checkout_repository_layout(&path).map(|layout| layout.repository_root)
            })
            .filter(|root| auditable_root(root) && !is_agent_worktree(&root.to_string_lossy())),
    );
    roots.sort();
    roots.dedup();
    roots
}

/// Background audit for the sync bridge. Returns how many folders it
/// re-linked; failures are logged and never stop the bridge.
pub async fn background_audit(client: &ContextStreamClient) -> usize {
    let folders = known_folders();
    if folders.is_empty() {
        return 0;
    }
    let candidates = match load_candidates(client).await {
        Ok(candidates) if !candidates.is_empty() => candidates,
        Ok(_) => return 0,
        Err(error) => {
            tracing::debug!(%error, "link audit: could not list projects");
            return 0;
        }
    };
    let outcomes = audit_folders(
        &candidates,
        &folders,
        RepairMode::Automatic,
        None,
        "sync_bridge",
    )
    .await;
    let mut relinked = 0;
    for outcome in &outcomes {
        if let Some(target) = &outcome.relinked_to {
            relinked += 1;
            tracing::info!(
                path_chars = outcome.assessment.root.as_os_str().len(),
                project = %target.project_name,
                workspace = %target.workspace_name,
                "link audit: re-linked folder"
            );
        } else if let Some(error) = &outcome.error {
            tracing::warn!(
                path_chars = outcome.assessment.root.as_os_str().len(),
                %error,
                "link audit: repair failed"
            );
        }
    }
    relinked
}

// ============================================================================
// CLI
// ============================================================================

pub struct LinkCommand {
    pub path: Option<PathBuf>,
    pub all: bool,
    pub fix: bool,
    pub project_id: Option<Uuid>,
    pub pin: bool,
    pub json: bool,
}

fn describe_status(status: &LinkStatus) -> (&'static str, String) {
    match status {
        LinkStatus::Correct => ("ok", "linked correctly".to_string()),
        LinkStatus::Unverified => (
            "warn",
            "linked to the right project, but without a verified repository fingerprint"
                .to_string(),
        ),
        LinkStatus::Unlinked => ("warn", "not linked".to_string()),
        LinkStatus::Broken { reason } => ("fail", reason.clone()),
        LinkStatus::Wrong { reason } => ("fail", reason.clone()),
    }
}

fn format_outcome_lines(outcome: &LinkOutcome) -> Vec<String> {
    let assessment = &outcome.assessment;
    let (level, base_detail) = describe_status(&assessment.status);
    let (mark, detail) = if outcome.error.is_some() {
        let status_text = if assessment.current.is_some() {
            if matches!(assessment.status, LinkStatus::Correct) {
                "re-link failed; existing link left unchanged".to_string()
            } else {
                format!("re-link failed; existing link left unchanged ({base_detail})")
            }
        } else {
            "link failed; not linked".to_string()
        };
        ("✗", status_text)
    } else if outcome.linked_as_chosen()
        && (outcome.relinked_to.is_some() || matches!(assessment.status, LinkStatus::Correct))
    {
        // The person's choice, which the check would not make: not
        // "correctly".
        ("✓", "linked as you chose".to_string())
    } else if outcome.relinked_to.is_some() {
        ("✓", "linked correctly".to_string())
    } else {
        let mark = match level {
            "ok" => "✓",
            "warn" => "!",
            _ => "✗",
        };
        (mark, base_detail)
    };
    let mut lines = vec![format!("{mark} {}", assessment.root.display())];
    if let Some(repository) = &assessment.repository {
        lines.push(format!("    repository  {repository}"));
    }
    lines.push(format!("    status      {detail}"));
    if let Some(linked) = &outcome.linked_project {
        lines.push(format!(
            "    project     {} in {} ({})",
            linked.project_name, linked.workspace_name, linked.project_id
        ));
    } else if let Some(target) = &outcome.relinked_to {
        lines.push(format!(
            "    project     {} in {} ({})",
            target.project_name, target.workspace_name, target.project_id
        ));
    }
    if outcome.pinned {
        lines.push("    pinned      the background audit leaves this folder alone".to_string());
    }
    if outcome.relinked_to.is_none() && !matches!(assessment.status, LinkStatus::Correct) {
        match &assessment.verdict {
            Verdict::Confident { best } => lines.push(format!(
                "    best match  {} in {} (score {}: {})",
                best.project_name,
                best.workspace_name,
                best.score,
                best.reasons.join("; ")
            )),
            Verdict::Ambiguous { candidates } => {
                lines.push(
                    "    ambiguous   several projects fit; pick one with --project-id:".to_string(),
                );
                for candidate in candidates {
                    lines.push(format!(
                        "                {} {} in {} (score {})",
                        candidate.project_id,
                        candidate.project_name,
                        candidate.workspace_name,
                        candidate.score
                    ));
                }
            }
            Verdict::NoMatch if outcome.error.is_none() => {
                if matches!(assessment.status, LinkStatus::Unverified) {
                    if let Some(linked) = &outcome.linked_project {
                        lines.push(format!(
                            "    re-verify   contextstream-mcp link --project-id {}",
                            linked.project_id
                        ));
                    } else {
                        lines.push(
                            "    best match  none; link it with --project-id <id>".to_string(),
                        );
                    }
                } else {
                    lines.push("    best match  none; link it with --project-id <id>".to_string());
                }
            }
            Verdict::NoMatch => {}
        }
    }
    if let Some(target) = &outcome.relinked_to {
        lines.push(format!(
            "    re-linked   {} in {} ({})",
            target.project_name, target.workspace_name, target.project_id
        ));
    } else if let Some(error) = &outcome.error {
        lines.push(format!("    error       {error}"));
    }
    lines
}

/// Whether `outcome`'s folder ended up correctly linked.
fn ends_linked(outcome: &LinkOutcome) -> bool {
    outcome.error.is_none()
        && (outcome.relinked_to.is_some()
            || matches!(outcome.assessment.status, LinkStatus::Correct))
}

/// Print `outcome` on stdout. Under `-q` stdout is discarded, so a folder that
/// is not linked correctly reports on stderr: the command exits 1 for it and
/// says why (#354).
fn print_outcome(outcome: &LinkOutcome) {
    let to_stderr = crate::setup::ui::is_quiet() && !ends_linked(outcome);
    for line in format_outcome_lines(outcome) {
        if to_stderr {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

/// The command that links the folder `root` to the project `project_id`,
/// pinned too when `pin`.
fn link_command(root: &Path, project_id: Uuid, pin: bool) -> String {
    format!(
        "contextstream-mcp link --path {} --project-id {project_id}{}",
        crate::active::shell_word(&root.to_string_lossy()),
        if pin { " --pin" } else { "" }
    )
}

/// Run `contextstream-mcp link`. Returns whether every folder ended up
/// correctly linked. With `--json`, a failure is a JSON object on stdout too
/// (`{"error": …}`), and the command exits 1 (#343).
pub async fn run(command: LinkCommand) -> Result<bool> {
    let json = command.json;
    match run_checked(command).await {
        Err(error) if json => {
            println!("{}", serde_json::json!({ "error": error.to_string() }));
            Ok(false)
        }
        result => result,
    }
}

async fn run_checked(command: LinkCommand) -> Result<bool> {
    let config = crate::config::load_config().map_err(|error| {
        anyhow::anyhow!(
            "no ContextStream credentials ({error}); run `contextstream-mcp setup` first"
        )
    })?;
    let api_url = config.api_url.clone();
    let client = ContextStreamClient::new(config);
    let folders = if command.all {
        known_folders()
    } else {
        let path = match command.path {
            Some(path) => path,
            None => std::env::current_dir()?,
        };
        vec![path]
    };
    let candidates = load_candidates(&client)
        .await
        .map_err(|error| anyhow::anyhow!(error.reach_message(&api_url)))?;
    let mode = if command.fix || command.project_id.is_some() {
        RepairMode::Confident
    } else {
        RepairMode::Check
    };
    let mut outcomes = audit_folders(&candidates, &folders, mode, command.project_id, "cli").await;

    if command.pin {
        for outcome in &mut outcomes {
            if outcome.error.is_some() {
                continue;
            }
            let project = outcome
                .relinked_to
                .as_ref()
                .map(|target| target.project_id)
                .or(outcome
                    .assessment
                    .current
                    .as_ref()
                    .map(|current| current.project_id));
            if let Some(project) = project {
                pin_folder(&outcome.assessment.root, project)?;
                outcome.pinned = true;
                if outcome.relinked_to.is_none()
                    && matches!(outcome.assessment.status, LinkStatus::Wrong { .. })
                    && outcome
                        .assessment
                        .current
                        .as_ref()
                        .is_some_and(|current| current.project_id == project && current.verified)
                {
                    outcome.assessment.status = LinkStatus::Correct;
                }
            }
        }
    } else if command.project_id.is_some() {
        for outcome in &mut outcomes {
            if outcome.relinked_to.is_some() {
                let _ = unpin_folder(&outcome.assessment.root);
                outcome.pinned = false;
            }
        }
    }

    // A project named with --project-id is linked as asked. One that tracks
    // another repository than the folder's is likely the wrong one: the
    // person is told so, with their project that tracks it. Without a pin
    // the background link check may change the link later.
    let mut notes = Vec::new();
    if let Some(project_id) = command.project_id {
        for outcome in outcomes.iter().filter(|outcome| outcome.error.is_none()) {
            notes.extend(other_repository_warning(
                &candidates,
                outcome,
                project_id,
                |other| link_command(&outcome.assessment.root, other, command.pin),
            ));
            if !outcome.pinned {
                notes.push(
                    "Add --pin to keep the background link check from changing it.".to_string(),
                );
            }
        }
    }

    if command.json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    } else {
        for outcome in &outcomes {
            print_outcome(outcome);
        }
        for note in &notes {
            println!("{note}");
        }
        if mode == RepairMode::Check
            && outcomes
                .iter()
                .any(|outcome| outcome.assessment.recommended().is_some())
        {
            println!("\nRun again with --fix to apply the best matches.");
        }
    }
    if outcomes.iter().any(|outcome| outcome.relinked_to.is_some()) {
        let _ = crate::watch::request_sync_bridge_reload();
    }
    Ok(outcomes.iter().all(ends_linked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registry_folders_come_from_mappings_and_the_local_index() {
        let mappings = json!({"mappings": [{"path": "/work/a"}, {"project_id": "x"}]});
        let indexed = json!({"projects": {"/work/b": {"project_id": "y"}}});
        assert_eq!(
            registry_folders(&mappings, &indexed),
            vec!["/work/a".to_string(), "/work/b".to_string()]
        );
        // The older mappings layout is a bare array.
        assert_eq!(
            registry_folders(&json!([{"path": "/work/c"}]), &Value::Null),
            vec!["/work/c".to_string()]
        );
    }

    #[test]
    fn session_folders_are_where_agent_sessions_worked() {
        let scopes = json!({"sessions": {
            "a": {"cwd": "/work/app", "workspace_id": "w", "project_id": null},
            "b": {"cwd": "  ", "workspace_id": "w"},
            "c": {"workspace_id": "w"}
        }});
        assert_eq!(session_folders(&scopes), vec!["/work/app".to_string()]);
        assert!(session_folders(&Value::Null).is_empty());
    }

    /// The pins and the audit hold folder paths and projects: the person's
    /// alone, and a file others could read is made so when it is written.
    #[cfg(unix)]
    #[test]
    fn pins_and_the_audit_are_the_persons_alone() {
        use std::os::unix::fs::PermissionsExt;
        struct Home(Option<std::ffi::OsString>);
        impl Drop for Home {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let dir = home.join(".contextstream");
        std::fs::create_dir_all(&dir).unwrap();
        let _home = Home(std::env::var_os("HOME"));
        std::env::set_var("HOME", &home);
        let mode = |name: &str| {
            std::fs::metadata(dir.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        // Made readable by others by an earlier version.
        for (name, empty) in [(PINS_FILE_NAME, "{}"), ("link-audit.json", "[]")] {
            std::fs::write(dir.join(name), empty).unwrap();
            std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o664))
                .unwrap();
        }
        let folder = temp.path().join("code/billing");
        pin_folder(&folder, Uuid::nil()).unwrap();
        record_audit(AuditEntry {
            at: chrono::Utc::now().to_rfc3339(),
            folder: folder.to_string_lossy().to_string(),
            actor: "cli_on".to_string(),
            previous_project_id: None,
            previous_workspace_id: None,
            project_id: Uuid::nil().to_string(),
            workspace_id: Uuid::nil().to_string(),
            reason: "unlinked".to_string(),
        });
        assert_eq!(mode(PINS_FILE_NAME), 0o600);
        assert_eq!(mode("link-audit.json"), 0o600);
        assert!(is_pinned_in(&dir, &folder));
        unpin_folder(&folder).unwrap();
        assert!(!is_pinned_in(&dir, &folder));
        assert_eq!(mode(PINS_FILE_NAME), 0o600);
    }

    #[test]
    fn the_warning_names_both_repositories_and_the_persons_project_that_tracks_this_one() {
        let billing = "git-remote-v1:github.com/acme/billing";
        let website = "https://github.com/acme/website.git";
        // No project of the person's tracks the folder's repository: the
        // warning ends with the link as asked, and sends no one to `link`.
        assert_eq!(
            other_repository_line(Some(website), Some(billing), "billing", None).as_deref(),
            Some(
                "Warning: this folder's Git repository is github.com/acme/website, and the project billing tracks github.com/acme/billing. It is linked as you asked."
            )
        );
        // One does: it is named, with the command that links the folder to it.
        let command =
            "contextstream-mcp on /work/website --project-id 55555555-5555-4555-8555-555555555555";
        assert_eq!(
            other_repository_line(Some(website), Some(billing), "billing", Some(("site", command)))
                .as_deref(),
            Some(
                "Warning: this folder's Git repository is github.com/acme/website, and the project billing tracks github.com/acme/billing. It is linked as you asked. Your project site tracks this folder's repository: contextstream-mcp on /work/website --project-id 55555555-5555-4555-8555-555555555555"
            )
        );
        // No user name or token of a remote is ever said.
        let line = other_repository_line(
            Some("https://someone:pass-word-1@github.com/acme/website.git"),
            Some(billing),
            "billing",
            None,
        )
        .unwrap();
        assert!(
            !line.contains("someone") && !line.contains("pass-word-1"),
            "{line}"
        );
        // The same repository, however it is reached: nothing to say.
        for same in [
            "https://github.com/acme/billing.git",
            "git@github.com:acme/billing.git",
            "ssh://git@github.com/acme/billing",
        ] {
            assert_eq!(
                other_repository_line(Some(same), Some(billing), "billing", None),
                None,
                "{same}"
            );
        }
        // Either repository unknown: nothing to say.
        assert_eq!(
            other_repository_line(None, Some(billing), "billing", None),
            None
        );
        assert_eq!(
            other_repository_line(Some(website), None, "billing", None),
            None
        );
    }

    fn candidate(name: &str, repository: Option<&str>, workspace: &str) -> ProjectCandidate {
        ProjectCandidate {
            project: serde_json::from_value(json!({
                "id": Uuid::new_v4(),
                "name": name,
                "repository_url": repository,
            }))
            .unwrap(),
            workspace: serde_json::from_value(json!({
                "id": Uuid::new_v4(),
                "name": workspace,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
            }))
            .unwrap(),
        }
    }

    fn linked_outcome(
        root: &str,
        repository: Option<&str>,
        ranked: Vec<ScoredProject>,
    ) -> LinkOutcome {
        LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from(root),
                repository: repository.map(str::to_string),
                current: None,
                status: LinkStatus::Correct,
                verdict: Verdict::NoMatch,
                ranked,
            },
            linked_project: None,
            pinned: false,
            relinked_to: None,
            error: None,
            named: true,
            check_disagrees: false,
        }
    }

    #[test]
    fn the_warning_names_the_best_ranked_of_the_persons_projects_that_track_the_folders_repository()
    {
        let billing = candidate(
            "billing",
            Some("https://github.com/acme/billing.git"),
            "Acme",
        );
        let benchmark = candidate(
            "website-bench",
            Some("git@github.com:acme/website.git"),
            "Benchmarks",
        );
        let old = candidate(
            "website-old",
            Some("https://github.com/acme/website"),
            "Acme",
        );
        let site = candidate("site", Some("https://github.com/acme/website.git"), "Acme");
        let notes = candidate("notes", None, "Acme");
        let candidates = vec![
            billing.clone(),
            benchmark.clone(),
            old.clone(),
            site.clone(),
            notes,
        ];
        let link_to = |id: Uuid| format!("contextstream-mcp on /work/website --project-id {id}");
        let ranked = |project: &ProjectCandidate| ScoredProject {
            project_id: project.project.id,
            project_name: project.project.name.clone(),
            workspace_id: project.workspace.id,
            workspace_name: project.workspace.name.clone(),
            score: 115,
            reasons: vec!["tracks the same Git repository".to_string()],
            strong_evidence: true,
            isolated_workspace: false,
        };

        // Ranked by the link check: its first. A benchmark workspace's
        // project is never named.
        let outcome = linked_outcome(
            "/work/website",
            Some("https://github.com/acme/website.git"),
            vec![ranked(&benchmark), ranked(&site), ranked(&old)],
        );
        let line =
            other_repository_warning(&candidates, &outcome, billing.project.id, link_to).unwrap();
        assert!(
            line.ends_with(&format!(
                "It is linked as you asked. Your project site tracks this folder's repository: contextstream-mcp on /work/website --project-id {}",
                site.project.id
            )),
            "{line}"
        );
        // Not ranked: the first the account lists.
        let outcome = linked_outcome(
            "/work/website",
            Some("https://github.com/acme/website.git"),
            Vec::new(),
        );
        let line =
            other_repository_warning(&candidates, &outcome, billing.project.id, link_to).unwrap();
        assert!(line.contains("Your project website-old tracks"), "{line}");
        // None tracks it: the warning ends after "It is linked as you asked."
        let outcome = linked_outcome(
            "/work/docs",
            Some("https://github.com/acme/docs.git"),
            Vec::new(),
        );
        let line =
            other_repository_warning(&candidates, &outcome, billing.project.id, link_to).unwrap();
        assert!(line.ends_with("It is linked as you asked."), "{line}");
        assert!(!line.contains("contextstream-mcp link"), "{line}");
        // The project the folder's repository names: nothing to say.
        let outcome = linked_outcome(
            "/work/website",
            Some("https://github.com/acme/website.git"),
            Vec::new(),
        );
        assert_eq!(
            other_repository_warning(&candidates, &outcome, site.project.id, link_to),
            None
        );
    }

    #[test]
    fn a_link_the_person_chose_over_the_check_says_so() {
        let project_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let workspace_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let mut outcome = LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/work/website"),
                repository: Some("https://github.com/acme/website.git".to_string()),
                current: Some(mcp_session::project_link::CurrentLink {
                    workspace_id: Some(workspace_id),
                    project_id,
                    verified: true,
                    source: "checkout_config",
                }),
                status: LinkStatus::Correct,
                verdict: Verdict::NoMatch,
                ranked: Vec::new(),
            },
            linked_project: Some(LinkedProjectSummary {
                project_id,
                project_name: "billing".to_string(),
                workspace_id,
                workspace_name: "Acme".to_string(),
            }),
            pinned: true,
            relinked_to: None,
            error: None,
            named: false,
            check_disagrees: true,
        };
        let status = |outcome: &LinkOutcome| {
            format_outcome_lines(outcome)
                .into_iter()
                .find(|line| line.starts_with("    status"))
                .unwrap()
        };
        // Pinned to a project the check would not choose.
        assert_eq!(status(&outcome), "    status      linked as you chose");
        assert!(format_outcome_lines(&outcome)[0].starts_with("✓ "));
        assert!(ends_linked(&outcome));
        // Named with --project-id just now, and not pinned.
        outcome.pinned = false;
        outcome.named = true;
        assert_eq!(status(&outcome), "    status      linked as you chose");
        // Neither pinned nor named: the check's own words.
        outcome.named = false;
        assert_eq!(status(&outcome), "    status      linked correctly");
        // Pinned to the project the check would choose too.
        outcome.pinned = true;
        outcome.check_disagrees = false;
        assert_eq!(status(&outcome), "    status      linked correctly");
    }

    #[test]
    fn agent_task_worktrees_are_recognised() {
        assert!(is_agent_worktree("/work/app/.claude/worktrees/agent-a1b2"));
        assert!(is_agent_worktree(
            "C:\\work\\app\\.claude\\worktrees\\agent-a1"
        ));
        assert!(!is_agent_worktree("/work/app-wt/feature"));
        assert!(!is_agent_worktree("/work/app/.claude"));
    }

    #[test]
    fn healthy_linked_outcome_prints_project_and_omits_unlinked_fallback_hint() {
        let project_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let workspace_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let healthy = LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/tmp/qa-r2-b2-proj"),
                repository: None,
                current: Some(mcp_session::project_link::CurrentLink {
                    workspace_id: Some(workspace_id),
                    project_id,
                    verified: true,
                    source: "checkout_config",
                }),
                status: LinkStatus::Correct,
                verdict: Verdict::NoMatch,
                ranked: Vec::new(),
            },
            linked_project: Some(LinkedProjectSummary {
                project_id,
                project_name: "qa-r2-b2-proj".to_string(),
                workspace_id,
                workspace_name: "Testing".to_string(),
            }),
            pinned: false,
            relinked_to: None,
            error: None,
            named: false,
            check_disagrees: false,
        };

        let rendered = format_outcome_lines(&healthy).join("\n");
        assert!(rendered.contains("✓ /tmp/qa-r2-b2-proj"), "{rendered}");
        assert!(
            rendered.contains("status      linked correctly"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "project     qa-r2-b2-proj in Testing (11111111-1111-4111-8111-111111111111)"
            ),
            "{rendered}"
        );
        assert!(
            !rendered.contains("best match  none"),
            "healthy link must not print unlinked fallback hint: {rendered}"
        );
        assert!(
            !rendered.contains("link it with --project-id"),
            "healthy link must not ask to relink: {rendered}"
        );

        let unlinked = LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/tmp/unlinked-proj"),
                repository: None,
                current: None,
                status: LinkStatus::Unlinked,
                verdict: Verdict::NoMatch,
                ranked: Vec::new(),
            },
            linked_project: None,
            pinned: false,
            relinked_to: None,
            error: None,
            named: false,
            check_disagrees: false,
        };
        let unlinked_rendered = format_outcome_lines(&unlinked).join("\n");
        assert!(
            unlinked_rendered.contains("best match  none; link it with --project-id <id>"),
            "{unlinked_rendered}"
        );
    }

    #[test]
    fn failed_relink_and_successful_relink_render_post_operation_state_accurately() {
        let project_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let workspace_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();

        let failed_on_linked = LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/tmp/acme-service"),
                repository: None,
                current: Some(mcp_session::project_link::CurrentLink {
                    workspace_id: Some(workspace_id),
                    project_id,
                    verified: true,
                    source: "checkout_config",
                }),
                status: LinkStatus::Correct,
                verdict: Verdict::NoMatch,
                ranked: Vec::new(),
            },
            linked_project: Some(LinkedProjectSummary {
                project_id,
                project_name: "acme-service".to_string(),
                workspace_id,
                workspace_name: "Testing".to_string(),
            }),
            pinned: false,
            relinked_to: None,
            error: Some("that project is not in any workspace this account can open".to_string()),
            named: false,
            check_disagrees: false,
        };
        let rendered_failed = format_outcome_lines(&failed_on_linked).join("\n");
        assert!(
            rendered_failed.starts_with("✗ /tmp/acme-service"),
            "{rendered_failed}"
        );
        assert!(
            rendered_failed.contains("status      re-link failed; existing link left unchanged"),
            "{rendered_failed}"
        );
        assert!(
            !rendered_failed.contains("status      linked correctly"),
            "{rendered_failed}"
        );
        assert!(
            rendered_failed
                .contains("error       that project is not in any workspace this account can open"),
            "{rendered_failed}"
        );

        let failed_on_unlinked = LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/tmp/unlinked-dir"),
                repository: None,
                current: None,
                status: LinkStatus::Unlinked,
                verdict: Verdict::NoMatch,
                ranked: Vec::new(),
            },
            linked_project: None,
            pinned: false,
            relinked_to: None,
            error: Some("that project is not in any workspace this account can open".to_string()),
            named: false,
            check_disagrees: false,
        };
        let rendered_unlinked_err = format_outcome_lines(&failed_on_unlinked).join("\n");
        assert!(
            rendered_unlinked_err.starts_with("✗ /tmp/unlinked-dir"),
            "{rendered_unlinked_err}"
        );
        assert!(
            rendered_unlinked_err.contains("status      link failed; not linked"),
            "{rendered_unlinked_err}"
        );

        let target = ScoredProject {
            project_id,
            project_name: "acme-service".to_string(),
            workspace_id,
            workspace_name: "Testing".to_string(),
            score: 105,
            reasons: vec!["tracks the same Git repository".to_string()],
            strong_evidence: true,
            isolated_workspace: false,
        };
        let relinked = LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/tmp/clone2"),
                repository: Some("https://github.com/example-org/acme-service".to_string()),
                current: Some(mcp_session::project_link::CurrentLink {
                    workspace_id: Some(workspace_id),
                    project_id,
                    verified: true,
                    source: "checkout_config",
                }),
                status: LinkStatus::Correct,
                verdict: Verdict::Confident {
                    best: target.clone(),
                },
                ranked: vec![target.clone()],
            },
            linked_project: Some(LinkedProjectSummary {
                project_id,
                project_name: "acme-service".to_string(),
                workspace_id,
                workspace_name: "Testing".to_string(),
            }),
            pinned: false,
            relinked_to: Some(target),
            error: None,
            named: false,
            check_disagrees: false,
        };
        let rendered_relinked = format_outcome_lines(&relinked).join("\n");
        assert!(
            rendered_relinked.starts_with("✓ /tmp/clone2"),
            "{rendered_relinked}"
        );
        assert!(
            rendered_relinked.contains("status      linked correctly"),
            "{rendered_relinked}"
        );
        assert!(
            rendered_relinked.contains(
                "re-linked   acme-service in Testing (11111111-1111-4111-8111-111111111111)"
            ),
            "{rendered_relinked}"
        );
        assert!(
            !rendered_relinked.contains("not linked"),
            "{rendered_relinked}"
        );
        assert!(
            !rendered_relinked.contains("best match"),
            "{rendered_relinked}"
        );
    }
}
