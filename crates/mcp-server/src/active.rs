//! `contextstream-mcp on`, `off`, `where` and `configure --active`: turn
//! ContextStream on or off for a folder on this machine, and see which it is
//! and why.
//!
//! The decision itself is `mcp_session::active::resolve_active`. These
//! commands change what it reads: the machine's setting and list in
//! `~/.contextstream/active.json`, and for `on` the folder's link to a
//! project. Every change to the file is recorded with the file's previous
//! content in `~/.contextstream/active-audit.json`.

use crate::link::{audit_folders, LinkOutcome, RepairMode};
use anyhow::{anyhow, Result};
use mcp_session::active::{
    has_glob_characters, has_own_off_entry, read_active_file, remove_glob_entries,
    remove_own_off_entry, resolve_active_in, set_entry, turn_on_in_list, ActiveContext,
    ActiveDecision, ActiveEntry, ActiveFile, ActiveReason, ActiveSetting, ActiveState, LinkSource,
    ProjectLink, SettingSource, ACTIVE_ENV,
};
use mcp_session::project_link::{load_candidates, ProjectCandidate, ScoredProject, Verdict};
use mcp_types::api::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const AUDIT_FILE_NAME: &str = "active-audit.json";
const MAX_AUDIT_ENTRIES: usize = 500;
/// What the setting `projects` leaves: every project, and the memory of each.
const PROJECTS_STAY: &str =
    "Nothing was deleted: your projects and their memory stay, and other machines are not affected.";

// ============================================================================
// The file and its record of changes
// ============================================================================

/// One change to `active.json`. `previous` is the whole file before the
/// change (`null` when there was none), so writing it back undoes the change.
#[derive(Debug, Serialize, Deserialize)]
struct AuditEntry {
    at: String,
    actor: String,
    command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    previous: Value,
    current: Value,
}

/// Write `value` to `path` whole: to a new file beside it, then renamed into
/// place, so a reader finds the old file or the new one and never half of
/// one. On Unix the file is the person's alone (mode 0600), as ContextCode
/// writes these files.
/// Make the file at `path` readable by the person alone (0600 on Unix), when
/// it is a file that others may read: for a file written in place, which
/// keeps the mode it was made with. A link is left as it is.
pub(crate) fn keep_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.is_file() && meta.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

fn record_audit(context: &ActiveContext, entry: AuditEntry) {
    let Some(path) = context
        .contextstream_dir()
        .map(|dir| dir.join(AUDIT_FILE_NAME))
    else {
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

/// The machine's file as it is now, for a command that is about to change it.
struct LoadedList {
    path: PathBuf,
    /// The file's content before the change: `null` when it did not exist.
    previous: Value,
    file: ActiveFile,
}

fn load_list(context: &ActiveContext) -> Result<LoadedList> {
    let path = context
        .active_file_path()
        .ok_or_else(|| anyhow!("no home folder to keep the setting in"))?;
    let file = read_active_file(&path).map_err(|error| {
        anyhow!(
            "{} cannot be read ({error}). Fix or delete it, then run the command again.",
            path.display()
        )
    })?;
    let previous = if path.exists() {
        serde_json::to_value(&file)?
    } else {
        Value::Null
    };
    Ok(LoadedList {
        path,
        previous,
        file,
    })
}

fn save_list(
    context: &ActiveContext,
    loaded: &LoadedList,
    command: &str,
    target: Option<&str>,
) -> Result<()> {
    write_json_file(&loaded.path, &loaded.file)?;
    record_audit(
        context,
        AuditEntry {
            at: chrono::Utc::now().to_rfc3339(),
            actor: "cli".to_string(),
            command: command.to_string(),
            target: target.map(str::to_string),
            previous: loaded.previous.clone(),
            current: serde_json::to_value(&loaded.file)?,
        },
    );
    Ok(())
}

// ============================================================================
// Words
// ============================================================================

/// `text` as one shell word.
pub(crate) fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:+@,=".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn on_command(root: &Path) -> String {
    format!(
        "contextstream-mcp on {}",
        shell_word(&root.to_string_lossy())
    )
}

fn off_command(root: &Path) -> String {
    format!(
        "contextstream-mcp off {}",
        shell_word(&root.to_string_lossy())
    )
}

fn entry_words(entry: &ActiveEntry) -> String {
    let kind = if entry.glob.is_some() {
        "the pattern"
    } else {
        "the folder"
    };
    format!("{kind} {} {}", entry.target(), entry.state.as_str())
}

fn link_words(decision: &ActiveDecision) -> String {
    let Some(link) = &decision.link else {
        return "a project".to_string();
    };
    let project = match &link.project_name {
        Some(name) => format!("the project {name} ({})", link.project_id),
        None => format!("the project {}", link.project_id),
    };
    match link.source {
        LinkSource::LinkFile => project,
        LinkSource::Worktree => format!(
            "{project}, as a Git worktree of {}",
            link.linked_root.display()
        ),
        LinkSource::Mapping => format!("{project} in ~/.contextstream/mappings.json"),
        LinkSource::ParentFolder => project,
    }
}

/// What `where` says: the state and the reason in one line, and the command
/// that changes it in another.
#[derive(Clone, Debug, Serialize)]
pub struct WhereReport {
    #[serde(flatten)]
    pub decision: ActiveDecision,
    /// The state and the reason, as a sentence.
    pub summary: String,
    /// How to change it, as a sentence.
    pub hint: String,
    /// The setting and whose choice it is (this machine's, the account's, or
    /// the default), as a sentence; for the account's, when it was last
    /// read. Says that it is not known when the list cannot be read.
    pub setting_summary: String,
    /// The command that changes it, when one command does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_command: Option<String>,
}

/// What `where` says of `decision`, a folder's decision on this machine.
pub fn where_report(decision: &ActiveDecision) -> WhereReport {
    report_in(decision, &ActiveContext::from_process())
}

/// Whether `root` holds a person's files or other folders rather than one
/// project, by setup's rules (`crate::project_folder::broad_folder`): the
/// home folder and every folder that holds it, the filesystem root, a
/// temporary folder itself, and Downloads, Desktop and Documents themselves.
/// `on` never links one or turns it on, and `where` does not offer to. A
/// folder inside one may be a project.
fn never_a_project(root: &Path, context: &ActiveContext) -> bool {
    crate::project_folder::broad_folder(
        &crate::project_folder::canonical(root),
        &crate::project_folder::Places::of(context),
    )
    .is_some()
}

/// What `on` says in a folder [`never_a_project`], in setup's words, and
/// what to do instead.
fn too_broad_line(root: &Path) -> String {
    format!(
        "{} is too broad to link as a project, so `on` changes nothing there. Open a project folder and run `contextstream-mcp on` in it.",
        root.display()
    )
}

/// Whether `on` in a folder [`never_a_project`] turns it on: there it only
/// takes out the off entry `off` wrote for the folder itself, and that entry
/// is all that keeps it off.
fn on_undoes_off(decision: &ActiveDecision, context: &ActiveContext) -> bool {
    decision.reason == ActiveReason::MachineList
        && (decision.link.is_some() || decision.setting == Some(ActiveSetting::Everywhere))
        && context
            .active_file_path()
            .and_then(|path| read_active_file(&path).ok())
            .is_some_and(|list| {
                has_own_off_entry(&list, &decision.root, context.normalized_home().as_ref())
            })
}

/// [`where_report`] with the home folder of `context`.
fn report_in(decision: &ActiveDecision, context: &ActiveContext) -> WhereReport {
    let root = decision.root.display();
    let state = decision.state.as_str();
    // Who has ContextStream on everywhere or only in projects: this machine,
    // or the account it follows.
    let follows_account = decision.setting_source == Some(SettingSource::Account);
    let only_in_projects = if follows_account {
        "your account has ContextStream on only in projects, and this machine follows it"
    } else {
        "this machine has ContextStream on only in projects"
    };
    let (because, hint, change_command) = match decision.reason {
        ActiveReason::Env => (
            format!(
                "{ACTIVE_ENV}={} is set in this session's environment",
                decision.env_value.as_deref().unwrap_or(state)
            ),
            format!("Unset {ACTIVE_ENV} to let the folder's own settings decide."),
            None,
        ),
        ActiveReason::RepoFile => (
            format!(
                "{} says \"active\": false",
                decision
                    .file
                    .as_deref()
                    .map(|file| file.display().to_string())
                    .unwrap_or_else(|| "the checkout's .contextstream/config.json".to_string())
            ),
            format!(
                "Remove that line to turn it on: `contextstream-mcp on` does not override a checkout's own file. For one session, set {ACTIVE_ENV}=on."
            ),
            None,
        ),
        ActiveReason::MachineList => {
            let because = format!(
                "this machine's list has {}",
                decision
                    .entry
                    .as_ref()
                    .map(entry_words)
                    .unwrap_or_else(|| format!("it {state}"))
            );
            if decision.is_on() {
                let command = off_command(&decision.root);
                (because, format!("Turn it off: {command}"), Some(command))
            } else {
                let command = on_command(&decision.root);
                (because, format!("Turn it on: {command}"), Some(command))
            }
        }
        ActiveReason::ListUnreadable => (
            format!(
                "{} cannot be read ({}), so the folders it turns off are unknown",
                decision
                    .file
                    .as_deref()
                    .map(|file| file.display().to_string())
                    .unwrap_or_else(|| "~/.contextstream/active.json".to_string()),
                decision.error.as_deref().unwrap_or("unreadable")
            ),
            "Fix or delete that file.".to_string(),
            None,
        ),
        ActiveReason::LinkedProject => {
            let command = off_command(&decision.root);
            (
                match &decision.link {
                    Some(link) if link.source == LinkSource::ParentFolder => format!(
                        "it is inside {}, which is linked to {}",
                        link.linked_root.display(),
                        link_words(decision)
                    ),
                    _ => format!("it is linked to {}", link_words(decision)),
                },
                format!("Turn it off: {command}"),
                Some(command),
            )
        }
        ActiveReason::SettingEverywhere => {
            let command = off_command(&decision.root);
            (
                if decision.setting_explicit {
                    "this machine has ContextStream on everywhere".to_string()
                } else if follows_account {
                    "your account has ContextStream on everywhere, and this machine follows it"
                        .to_string()
                } else {
                    "this machine has ContextStream on everywhere (the default)".to_string()
                },
                format!(
                    "Turn it off here: {command}  (or on only in your projects: contextstream-mcp configure --active projects)"
                ),
                Some(command),
            )
        }
        ActiveReason::SettingProjects => {
            let command = on_command(&decision.root);
            match &decision.unverified_link {
                // The file of a folder the root is inside.
                Some(file) if !file.starts_with(&decision.root) => (
                    format!(
                        "the link file of the folder it is inside ({}) is not verified on this machine, so it does not count as linked to a project, and {only_in_projects}",
                        file.display()
                    ),
                    format!("Turn it on: {command}"),
                    Some(command),
                ),
                // The person sees a link file: say why it does not count.
                Some(file) => (
                    format!(
                        "its link file ({}) is not verified on this machine, so it does not count as linked to a project, and {only_in_projects}",
                        file.display()
                    ),
                    format!("Verify the link and turn it on: {command}"),
                    Some(command),
                ),
                None => (
                    format!("it is not linked to a project, and {only_in_projects}"),
                    format!("Turn it on: {command}"),
                    Some(command),
                ),
            }
        }
    };
    // A folder that is never a project is not turned on with `on`, which
    // says so there: it is offered only to take out the folder's own off
    // entry, `off`'s Undo, when that turns it on.
    let (hint, change_command) = if change_command.is_some()
        && !decision.is_on()
        && never_a_project(&decision.root, context)
        && !on_undoes_off(decision, context)
    {
        (
            format!(
                "{root} is too broad to link as a project. Open a project folder and run `contextstream-mcp on` in it."
            ),
            None,
        )
    } else {
        (hint, change_command)
    };
    WhereReport {
        decision: decision.clone(),
        summary: format!("ContextStream is {state} in {root}: {because}."),
        hint,
        setting_summary: crate::active_account::setting_words(
            decision.setting,
            decision.setting_source,
            decision.account.as_ref(),
        ),
        change_command,
    }
}

// ============================================================================
// where
// ============================================================================

fn folder_or_current(path: Option<PathBuf>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path),
        None => Ok(std::env::current_dir()?),
    }
}

/// Run `contextstream-mcp where [path] [--json]`.
pub async fn run_where(path: Option<PathBuf>, json: bool) -> Result<()> {
    let folder = folder_or_current(path)?;
    // The account's choice first, so the answer is the one in effect now.
    // Silent and bounded: with no credentials nothing is asked.
    crate::active_account::refresh().await;
    let context = ActiveContext::from_process();
    let report = where_report(&resolve_active_in(&folder, &context));
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", report.summary);
        println!("{}", report.hint);
        println!("{}", report.setting_summary);
    }
    Ok(())
}

// ============================================================================
// configure --active
// ============================================================================

/// What `configure --active` and `setup --active` take: a setting of this
/// machine's own, or none (`account`), so the machine follows its account's
/// choice, else `everywhere`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveChoice {
    /// `everywhere` or `projects`.
    Setting(ActiveSetting),
    /// `account`: no setting of this machine's own.
    Account,
}

impl ActiveChoice {
    /// As the command line writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setting(setting) => setting.as_str(),
            Self::Account => "account",
        }
    }
}

/// Take this machine's own setting out of its list, so it follows its
/// account's choice (else `everywhere`). The folders and every key this
/// version does not know stay as they are. Returns the setting before, and
/// whether the file changed: a machine with no setting of its own is left
/// as it is, and no file is made for it.
pub fn follow_account(context: &ActiveContext) -> Result<(Option<ActiveSetting>, bool)> {
    let mut loaded = load_list(context)?;
    let previous = loaded.file.active;
    if previous.is_none() {
        return Ok((None, false));
    }
    loaded.file.active = None;
    save_list(
        context,
        &loaded,
        "configure",
        Some(ActiveChoice::Account.as_str()),
    )?;
    Ok((previous, true))
}

/// The setting in words, as the lines of `configure --active` say it.
fn setting_words(setting: ActiveSetting) -> &'static str {
    match setting {
        ActiveSetting::Everywhere => "on everywhere",
        ActiveSetting::Projects => "on only in your projects",
    }
}

/// What `configure --active account` says when it took this machine's own
/// setting (`previous`) away. `now` is the setting in effect after it, and
/// `account` the account's choice as this machine knows it.
fn follow_account_lines(
    previous: ActiveSetting,
    now: ActiveSetting,
    account: Option<ActiveSetting>,
) -> Vec<String> {
    let mut lines = vec![match account {
        Some(account) => format!(
            "This machine now follows your account's choice: ContextStream is {}.",
            setting_words(account)
        ),
        None => "This machine now follows your account's choice. None is known here, so ContextStream is on everywhere, the default.".to_string(),
    }];
    if now != previous {
        lines.extend(
            setting_lines(now, Some(now))
                .into_iter()
                .filter(|line| !line.starts_with("See a folder's state")),
        );
    }
    lines.push(format!(
        "Undo: contextstream-mcp configure --active {}",
        previous.as_str()
    ));
    lines.push("See a folder's state: contextstream-mcp where [path]".to_string());
    lines
}

/// What `configure --active account` says when this machine had no setting
/// of its own.
fn already_following_line(account: Option<ActiveSetting>) -> String {
    match account {
        Some(account) => format!(
            "Already set: this machine follows your account's choice, so ContextStream is {}.",
            setting_words(account)
        ),
        None => "Already set: this machine follows your account's choice. None is known here, so ContextStream is on everywhere, the default.".to_string(),
    }
}

/// Run `contextstream-mcp configure --active account`.
async fn run_follow_account() -> Result<()> {
    let context = ActiveContext::from_process();
    // The account's choice first, while this machine's own setting is still
    // in effect: a new read of it changes nothing here then, so no notice
    // of the change is left for the next session start. This command says
    // it now.
    crate::active_account::refresh().await;
    let (previous, changed) = follow_account(&context)?;
    let account = context.account_choice().map(|account| account.active);
    match previous.filter(|_| changed) {
        Some(previous) => {
            let now = account.unwrap_or(ActiveSetting::Everywhere);
            let _ = crate::watch::request_active_recheck();
            for line in follow_account_lines(previous, now, account) {
                println!("{line}");
            }
            // Under `projects` a session start matches the folders that are
            // off against the account's projects: kept now, when this change
            // made the setting `projects` (under this machine's own
            // `projects` they were kept already, by the read above).
            crate::known_projects::refresh_if_turned_to_projects(Some(previous)).await;
            crate::setup::mcp_config::relay::refresh_and_say();
        }
        None => println!("{}", already_following_line(account)),
    }
    if let Err(error) = crate::setup::update_rules_scoped("global", None, None, None, true).await {
        eprintln!(
            "Could not refresh the global rules: {error:#}\nRun: contextstream-mcp update-rules --scope global"
        );
    }
    Ok(())
}

/// Write the machine's setting. Returns the setting before, and whether the
/// file changed.
pub fn set_setting(
    context: &ActiveContext,
    setting: ActiveSetting,
) -> Result<(Option<ActiveSetting>, bool)> {
    let mut loaded = load_list(context)?;
    let previous = loaded.file.active;
    if previous == Some(setting) {
        return Ok((previous, false));
    }
    loaded.file.active = Some(setting);
    save_list(context, &loaded, "configure", Some(setting.as_str()))?;
    Ok((previous, true))
}

fn setting_lines(setting: ActiveSetting, previous: Option<ActiveSetting>) -> Vec<String> {
    // Back to what this machine had: its own setting before, or none, so it
    // follows its account's choice again (else the default).
    let undo = previous.map_or(ActiveChoice::Account, ActiveChoice::Setting);
    let mut lines = match setting {
        ActiveSetting::Everywhere => vec![
            "ContextStream is now on in every folder on this machine, except the folders you turned off."
                .to_string(),
        ],
        ActiveSetting::Projects => vec![
            "ContextStream is now on only in your projects on this machine: folders linked to a project, and folders you turn on with `contextstream-mcp on`."
                .to_string(),
            PROJECTS_STAY.to_string(),
        ],
    };
    if undo != ActiveChoice::Setting(setting) {
        lines.push(format!(
            "Undo: contextstream-mcp configure --active {}",
            undo.as_str()
        ));
    }
    lines.push("See a folder's state: contextstream-mcp where [path]".to_string());
    lines
}

/// Run `contextstream-mcp configure --active everywhere|projects|account`.
pub async fn run_configure_active(choice: ActiveChoice) -> Result<()> {
    let setting = match choice {
        ActiveChoice::Setting(setting) => setting,
        ActiveChoice::Account => return run_follow_account().await,
    };
    let context = ActiveContext::from_process();
    let (previous, changed) = set_setting(&context, setting)?;
    // After this machine's own choice is saved: the account's choice is kept
    // beside it for `where` and `doctor` to show, and changes nothing here.
    // Under `projects` the account's projects are read with it, once
    // (`crate::known_projects`), so the first session start in a checkout of
    // one of them links it.
    crate::active_account::refresh().await;
    if changed {
        let _ = crate::watch::request_active_recheck();
        for line in setting_lines(setting, previous) {
            println!("{line}");
        }
        // Codex and Antigravity keep ContextStream off by folder only through
        // `contextstream-mcp relay`.
        crate::setup::mcp_config::relay::refresh_and_say();
    } else {
        println!(
            "Already set: ContextStream is on {} on this machine.",
            match setting {
                ActiveSetting::Everywhere => "everywhere",
                ActiveSetting::Projects => "only in your projects",
            }
        );
    }
    // The global rules follow it: under `projects` an editor with no
    // session-start hook has no global block, and under `everywhere` it has
    // one again. The setting is saved either way, so a rules file that
    // cannot be changed is reported and does not fail the command.
    if let Err(error) = crate::setup::update_rules_scoped("global", None, None, None, true).await {
        eprintln!(
            "Could not refresh the global rules: {error:#}\nRun: contextstream-mcp update-rules --scope global"
        );
    }
    Ok(())
}

/// What [`apply_setting`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingApplied {
    /// This machine's own setting before.
    pub previous: Option<ActiveSetting>,
    /// Whether the list changed (false: it already said so).
    pub changed: bool,
    /// The line that names the clients that need a new session, when the
    /// relay entries changed form.
    pub new_session: Option<String>,
    /// Why the global rules could not be written again, when they could not.
    pub rules_error: Option<String>,
}

/// Write this machine's setting and bring along what follows it, as
/// `configure --active` does: the sync bridge decides again, the entries of
/// the clients the relay serves take the form the setting needs, and the
/// global rules of the editors set up here are written again. Nothing is
/// printed: setup says what it did in its own words. Never the account's
/// setting.
pub async fn apply_setting(
    context: &ActiveContext,
    setting: ActiveSetting,
) -> Result<SettingApplied> {
    let (previous, changed) = set_setting(context, setting)?;
    Ok(follow_the_change(previous, changed).await)
}

/// [`apply_setting`] for `setup --active account`: this machine's own
/// setting is taken away ([`follow_account`]), so it follows its account's
/// choice, and what follows the setting comes along. Nothing is printed.
pub async fn apply_follow_account(context: &ActiveContext) -> Result<SettingApplied> {
    let (previous, changed) = follow_account(context)?;
    Ok(follow_the_change(previous, changed).await)
}

/// What follows a change of this machine's setting, for setup: the sync
/// bridge, the relay entries and the global rules.
async fn follow_the_change(previous: Option<ActiveSetting>, changed: bool) -> SettingApplied {
    let mut applied = SettingApplied {
        previous,
        changed,
        ..SettingApplied::default()
    };
    if !changed {
        return applied;
    }
    let _ = crate::watch::request_active_recheck();
    applied.new_session = crate::setup::mcp_config::relay::refresh_line();
    let was_quiet = crate::setup::ui::is_quiet();
    crate::setup::ui::set_quiet(true);
    applied.rules_error = crate::setup::update_rules_scoped("global", None, None, None, true)
        .await
        .err()
        .map(|error| format!("{error:#}"));
    crate::setup::ui::set_quiet(was_quiet);
    applied
}

/// `path` with the home folder written `~`.
fn home_relative(path: &Path, context: &ActiveContext) -> String {
    let home = context
        .home
        .as_ref()
        .map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.clone()));
    match home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// What the end of setup says about where ContextStream is on, in two lines:
/// where it is on (and, for the folder setup ran for, whether it is on
/// there), and the command that turns it on in another folder. `folder` is
/// the project setup linked, else the folder it ran in.
pub fn setup_summary_lines(context: &ActiveContext, folder: &Path) -> Vec<String> {
    let decision = resolve_active_in(folder, context);
    let report = where_report(&decision);
    let place = home_relative(&decision.root, context);
    let broad = is_home_or_above(&decision.root, context)
        || !crate::setup::where_on::looks_like_a_project(&decision.root);
    let elsewhere = "Turn it on in another folder: run `contextstream-mcp on` in that folder.";
    match decision.setting {
        // The list cannot be read: off everywhere until it is fixed.
        None => vec![report.summary, report.hint],
        Some(ActiveSetting::Projects) if decision.is_on() => vec![
            format!(
                "ContextStream is on in {place} and in your other projects, and off in other folders."
            ),
            elsewhere.to_string(),
        ],
        Some(ActiveSetting::Projects) if broad => vec![
            "ContextStream is on only in your projects: folders linked to a project, and folders you turn on."
                .to_string(),
            "Turn it on in a folder: run `contextstream-mcp on` in that folder.".to_string(),
        ],
        Some(ActiveSetting::Projects) => vec![
            report.summary,
            format!(
                "Turn it on here: {}  (in another folder: run `contextstream-mcp on` there)",
                on_command(&decision.root)
            ),
        ],
        Some(ActiveSetting::Everywhere) if decision.is_on() => {
            let turned_off = context
                .active_file_path()
                .and_then(|path| read_active_file(&path).ok())
                .map(|list| {
                    list.folders
                        .iter()
                        .filter(|entry| entry.state == ActiveState::Off)
                        .count()
                })
                .unwrap_or(0);
            vec![
                match turned_off {
                    0 => "ContextStream is on in every folder on this machine.".to_string(),
                    1 => "ContextStream is on in every folder on this machine, except one you turned off.".to_string(),
                    count => format!(
                        "ContextStream is on in every folder on this machine, except {count} you turned off."
                    ),
                },
                "Turn it off in a folder: `contextstream-mcp off` there (`contextstream-mcp on` turns it back on). Only in your projects: contextstream-mcp configure --active projects".to_string(),
            ]
        }
        Some(ActiveSetting::Everywhere) => vec![report.summary, report.hint],
    }
}

// ============================================================================
// off
// ============================================================================

/// What `off` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffOutcome {
    /// The entry now in the list.
    pub entry: ActiveEntry,
    /// Whether the list changed (false: the entry was already there).
    pub changed: bool,
    /// For a folder: its state now.
    pub decision: Option<ActiveDecision>,
    /// Whether the entry covers its folder alone: one for the home folder, a
    /// folder above it, or the filesystem root never reaches the folders
    /// under it.
    pub folder_alone: bool,
    /// Things the person should know about what the entry covers.
    pub notes: Vec<String>,
}

fn expand_home(text: &str, context: &ActiveContext) -> PathBuf {
    let rest = text
        .strip_prefix("~/")
        .or_else(|| text.strip_prefix("~\\"))
        .or_else(|| (text == "~").then_some(""));
    match (rest, &context.home) {
        (Some(""), Some(home)) => home.clone(),
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(text),
    }
}

fn absolute_from(path: PathBuf, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// A path that is not on disk and has `*` or `?` in it is a pattern.
fn pattern_argument(target: &str, cwd: &Path, context: &ActiveContext) -> Option<String> {
    if !has_glob_characters(target) || absolute_from(expand_home(target, context), cwd).exists() {
        return None;
    }
    // `~/…` is kept as written: it means the same on every machine.
    Some(if target.starts_with('~') {
        target.to_string()
    } else {
        absolute_from(PathBuf::from(target), cwd)
            .to_string_lossy()
            .to_string()
    })
}

fn is_home_or_above(root: &Path, context: &ActiveContext) -> bool {
    let home = context
        .home
        .as_ref()
        .map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.clone()));
    root.parent().is_none() || home.is_some_and(|home| home.starts_with(root))
}

/// Add the off entry for `target` (a folder, a pattern, or the current
/// folder). Nothing else changes: the link, the project and its memory stay.
pub fn turn_off(context: &ActiveContext, target: Option<&str>, cwd: &Path) -> Result<OffOutcome> {
    let mut loaded = load_list(context)?;
    let home = context.normalized_home();
    let mut notes = Vec::new();

    if let Some(pattern) = target.and_then(|target| pattern_argument(target, cwd, context)) {
        let entry = ActiveEntry::glob(pattern.clone(), ActiveState::Off);
        let changed = set_entry(&mut loaded.file, entry.clone(), home.as_ref());
        if changed {
            save_list(context, &loaded, "off", Some(&pattern))?;
        }
        return Ok(OffOutcome {
            entry,
            changed,
            decision: None,
            folder_alone: false,
            notes,
        });
    }

    let folder = match target {
        Some(target) => absolute_from(expand_home(target, context), cwd),
        None => cwd.to_path_buf(),
    };
    let root = resolve_active_in(&folder, context).root;
    let given = std::fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone());
    if given != root {
        notes.push(format!(
            "{} is inside the checkout {}: the entry is for the whole checkout.",
            given.display(),
            root.display()
        ));
    }
    let folder_alone = is_home_or_above(&root, context);
    if folder_alone {
        notes.push(format!(
            "This entry covers {} itself, not the folders under it. For those, use a pattern: contextstream-mcp off {}",
            root.display(),
            shell_word(&format!("{}/**", root.to_string_lossy().trim_end_matches('/')))
        ));
    }
    let root_text = root.to_string_lossy().to_string();
    let entry = ActiveEntry::path(root_text.clone(), ActiveState::Off);
    let changed = set_entry(&mut loaded.file, entry.clone(), home.as_ref());
    if changed {
        save_list(context, &loaded, "off", Some(&root_text))?;
    }
    let decision = resolve_active_in(&root, context);
    Ok(OffOutcome {
        entry,
        changed,
        decision: Some(decision),
        folder_alone,
        notes,
    })
}

fn off_lines(outcome: &OffOutcome) -> Vec<String> {
    let target = outcome.entry.target();
    let mut lines = Vec::new();
    match &outcome.decision {
        // Only the environment comes before the list and can say on.
        Some(decision) if decision.is_on() => {
            lines.push(format!(
                "{target} is now off in this machine's list, but ContextStream stays on in this session: {ACTIVE_ENV}={} is set.",
                decision.env_value.as_deref().unwrap_or("on")
            ));
        }
        Some(decision) if decision.reason != ActiveReason::MachineList => {
            lines.push(where_report(decision).summary);
            lines.push(format!("{target} is also off in this machine's list now."));
        }
        Some(_) if outcome.folder_alone => lines.push(format!(
            "ContextStream is off in {target} itself, on this machine."
        )),
        Some(_) => lines.push(format!(
            "ContextStream is off in {target} and everything under it, on this machine."
        )),
        None => lines.push(format!(
            "ContextStream is off in every folder that matches {target}, on this machine."
        )),
    }
    if !outcome.changed {
        lines.push("It was already off there: nothing changed.".to_string());
    }
    lines.extend(outcome.notes.iter().cloned());
    lines.push(nothing_deleted(
        outcome
            .decision
            .as_ref()
            .and_then(|decision| decision.link.as_ref()),
    ));
    lines.push(format!("Undo: contextstream-mcp on {}", shell_word(target)));
    lines
}

/// What `off` leaves: everything. The project is named only for a folder
/// linked to one; a folder linked to none has no project to keep, and a
/// pattern names no folder.
fn nothing_deleted(link: Option<&ProjectLink>) -> String {
    let Some(link) = link else {
        return "Nothing was deleted, and other machines are not affected.".to_string();
    };
    let project = match &link.project_name {
        Some(name) => format!("the project {name} ({})", link.project_id),
        None => format!("the project {}", link.project_id),
    };
    format!(
        "Nothing was deleted: {project} and its memory stay, and other machines are not affected."
    )
}

/// Remove `root`'s `.contextstream/` folder when it is empty: what `on`
/// wrote there (the rules file Gemini CLI and Aider read) is gone with
/// `off`, and an empty folder left in the checkout is of no use. A
/// `.contextstream/` that holds anything (the folder's link among them), or
/// that is a link itself, stays. `on` makes the folder again for what it
/// puts back. Whether it was removed.
fn remove_empty_contextstream_folder(root: &Path) -> bool {
    let folder = root.join(".contextstream");
    let is_folder = std::fs::symlink_metadata(&folder).is_ok_and(|metadata| metadata.is_dir());
    let empty =
        is_folder && std::fs::read_dir(&folder).is_ok_and(|mut entries| entries.next().is_none());
    // `remove_dir` removes only an empty folder: a file written there since
    // keeps it.
    empty && std::fs::remove_dir(&folder).is_ok()
}

/// Run `contextstream-mcp off [path-or-glob]`.
pub fn run_off(target: Option<String>) -> Result<()> {
    let context = ActiveContext::from_process();
    let outcome = turn_off(&context, target.as_deref(), &std::env::current_dir()?)?;
    // The running sync bridge drops the folder now, not at its next
    // re-enumeration up to two minutes later.
    let _ = crate::watch::request_active_recheck();
    for line in off_lines(&outcome) {
        println!("{line}");
    }
    // The first folder turned off on a machine that is on everywhere: Codex
    // and Antigravity keep it off only through `contextstream-mcp relay`.
    crate::setup::mcp_config::relay::refresh_and_say();
    // The folder's own rules files go with it: an editor that reads them
    // would still be told to call tools that are refused here. `off` has
    // already taken effect, so a file that cannot be changed is reported and
    // does not fail the command.
    if let Some(decision) = outcome
        .decision
        .as_ref()
        .filter(|decision| !decision.is_on())
    {
        match crate::setup::remove_local_project_rules_for(&decision.root) {
            Ok(removal) => {
                // Kept for `on`, which puts back exactly what was taken out.
                remember_rules_turned_off(&context, &decision.root, &removal);
                for line in rules_removal_lines(&removal) {
                    println!("{line}");
                }
            }
            Err(error) => eprintln!("Could not remove this folder's rules: {error:#}"),
        }
        // The folder's own hosted entry of a client the relay serves
        // (Antigravity's `.agents/mcp_config.json`) would reach ContextStream
        // here past the relay.
        match crate::setup::mcp_config::relay_project_entries_for(&decision.root) {
            Ok(done) => {
                for line in project_entries_lines(&done) {
                    println!("{line}");
                }
            }
            Err(error) => eprintln!("Could not change this folder's own MCP entries: {error:#}"),
        }
        remove_empty_contextstream_folder(&decision.root);
    }
    Ok(())
}

/// What `off` says about the folder's own entries of the clients the relay
/// serves.
fn project_entries_lines(done: &crate::setup::mcp_config::ProjectEntriesRelayed) -> Vec<String> {
    let mut lines: Vec<String> = done
        .relayed
        .iter()
        .map(|(editor, path)| {
            format!(
                "{} now starts `contextstream-mcp relay` from {}, with no key in it, so ContextStream stays off here. Start a new {} session.",
                editor.display_name(),
                path.display(),
                editor.display_name()
            )
        })
        .collect();
    for (editor, path) in &done.left_tracked {
        lines.push(format!(
            "Left {} as it is: Git tracks it, so it is the whole team's. {} in this folder still reaches ContextStream through it.",
            path.display(),
            editor.display_name()
        ));
    }
    for (editor, path) in &done.left_unknown {
        lines.push(format!(
            "Left {} as it is: Git could not say whether it tracks it, so it may be the whole team's. {} in this folder still reaches ContextStream through it.",
            path.display(),
            editor.display_name()
        ));
    }
    lines
}

/// What `off` says about the folder's rules files.
fn rules_removal_lines(removal: &crate::setup::ProjectRulesRemoval) -> Vec<String> {
    let mut lines: Vec<String> = removal
        .removed
        .iter()
        .map(|path| format!("Removed ContextStream's rules from {}", path.display()))
        .collect();
    for path in &removal.left_tracked {
        lines.push(format!(
            "Left {} as it is: Git tracks it, so it is the whole team's. It still holds ContextStream's rules; its tools answer that ContextStream is off here.",
            path.display()
        ));
    }
    for path in &removal.left_unknown {
        lines.push(format!(
            "Left {} as it is: Git could not say whether it tracks it, so it may be the whole team's. It still holds ContextStream's rules; its tools answer that ContextStream is off here.",
            path.display()
        ));
    }
    lines
}

// ============================================================================
// The rules files `off` took out, for `on` to put back
// ============================================================================

/// The file, in `~/.contextstream`, of the rules files `off` took out of
/// folders: each file's text before and after, so that `on` puts back
/// exactly what was there. Readable by the person alone; no other program
/// reads it.
const RULES_TURNED_OFF_FILE_NAME: &str = "rules-turned-off.json";

/// How many folders it keeps; the oldest go first.
const MAX_RULES_TURNED_OFF: usize = 200;

/// A file larger than this is not kept (a rules file is a few kilobytes).
const MAX_RULES_FILE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default, Serialize, Deserialize)]
struct RulesTurnedOff {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    folders: Vec<FolderRulesTurnedOff>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FolderRulesTurnedOff {
    root: String,
    at: String,
    files: Vec<RulesFileTurnedOff>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RulesFileTurnedOff {
    path: String,
    /// The file before `off`.
    before: String,
    /// The file as `off` left it: `null` when it removed it.
    after: Option<String>,
    /// Setup's copy of a person's rules file, not a rules file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    backup: bool,
}

fn rules_turned_off_path(context: &ActiveContext) -> Option<PathBuf> {
    context
        .contextstream_dir()
        .map(|dir| dir.join(RULES_TURNED_OFF_FILE_NAME))
}

fn read_rules_turned_off(context: &ActiveContext) -> RulesTurnedOff {
    rules_turned_off_path(context)
        .filter(|path| path.is_file())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_rules_turned_off(context: &ActiveContext, record: &RulesTurnedOff) {
    let Some(path) = rules_turned_off_path(context) else {
        return;
    };
    if record.folders.is_empty() {
        let _ = std::fs::remove_file(path);
    } else {
        let _ = write_json_file(&path, record);
    }
}

/// Keep what `off` changed in the rules files of `root`, for `on`. A file
/// changed again replaces what was kept of it.
fn remember_rules_turned_off(
    context: &ActiveContext,
    root: &Path,
    removal: &crate::setup::ProjectRulesRemoval,
) {
    let files: Vec<RulesFileTurnedOff> = removal
        .changes
        .iter()
        .filter_map(|change| {
            let before = change.before.clone()?;
            (before.len() <= MAX_RULES_FILE_BYTES).then(|| RulesFileTurnedOff {
                path: change.path.to_string_lossy().into_owned(),
                before,
                after: change.after.clone(),
                backup: change.backup,
            })
        })
        .collect();
    if files.is_empty() {
        return;
    }
    let mut record = read_rules_turned_off(context);
    record.version = 1;
    let root_text = root.to_string_lossy().into_owned();
    let mut folder = match record
        .folders
        .iter()
        .position(|folder| folder.root == root_text)
    {
        Some(index) => record.folders.remove(index),
        None => FolderRulesTurnedOff {
            root: root_text,
            at: String::new(),
            files: Vec::new(),
        },
    };
    folder.at = chrono::Utc::now().to_rfc3339();
    for file in files {
        folder.files.retain(|kept| kept.path != file.path);
        folder.files.push(file);
    }
    record.folders.push(folder);
    if record.folders.len() > MAX_RULES_TURNED_OFF {
        let excess = record.folders.len() - MAX_RULES_TURNED_OFF;
        record.folders.drain(..excess);
    }
    write_rules_turned_off(context, &record);
}

/// What `on` did with the rules files `off` took out of a folder.
#[derive(Debug, Default, PartialEq, Eq)]
struct RulesPutBack {
    /// Rules files put back as they were before `off`.
    put_back: Vec<PathBuf>,
    /// Rules files left as they are: they changed after `off`.
    changed_since: Vec<PathBuf>,
    /// Files that could not be written, with why.
    failed: Vec<(PathBuf, String)>,
}

/// Put back the rules files `off` took out of `root`, exactly as they were:
/// each one that is still as `off` left it. One that changed since is the
/// person's now, and is left as it is. Nothing is added to the checkout's
/// `.git/info/exclude`: a file that Git did not show before `off` was kept
/// out of it there already, and one it showed is shown again, so `git
/// status` is what it was before `off`. What was kept for the folder is
/// dropped.
fn put_rules_back(context: &ActiveContext, root: &Path) -> RulesPutBack {
    let mut done = RulesPutBack::default();
    let mut record = read_rules_turned_off(context);
    let root_text = root.to_string_lossy();
    let Some(index) = record
        .folders
        .iter()
        .position(|folder| folder.root == root_text)
    else {
        return done;
    };
    let folder = record.folders.remove(index);
    for file in &folder.files {
        let path = PathBuf::from(&file.path);
        let now = std::fs::read_to_string(&path).ok();
        if now.as_deref() == Some(file.before.as_str()) {
            continue;
        }
        if now != file.after {
            if !file.backup {
                done.changed_since.push(path);
            }
            continue;
        }
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, &file.before));
        match written {
            Ok(()) if !file.backup => done.put_back.push(path),
            Ok(()) => {}
            Err(error) => done.failed.push((path, error.to_string())),
        }
    }
    write_rules_turned_off(context, &record);
    done
}

/// What `on` says about the folder's rules files: those put back, those
/// written for the editors that need them, and those left as they are, each
/// with why (`left`).
fn rules_put_back_lines(
    put_back: &RulesPutBack,
    written: &[PathBuf],
    left: &[(PathBuf, &str)],
) -> Vec<String> {
    let mut lines: Vec<String> = put_back
        .put_back
        .iter()
        .map(|path| format!("Put ContextStream's rules back in {}", path.display()))
        .collect();
    lines.extend(
        written
            .iter()
            .map(|path| format!("Wrote ContextStream's rules to {}", path.display())),
    );
    for path in &put_back.changed_since {
        lines.push(format!(
            "Left {} as it is: it changed after ContextStream was turned off here. To write ContextStream's rules to it again: contextstream-mcp update-rules --scope project",
            path.display()
        ));
    }
    for (path, why) in left {
        lines.push(format!(
            "Left {} as it is: {why}. To write ContextStream's rules to it anyway: contextstream-mcp update-rules --scope project",
            path.display()
        ));
    }
    for (path, error) in &put_back.failed {
        lines.push(format!(
            "Could not put ContextStream's rules back in {} ({error}). Run: contextstream-mcp update-rules --scope project",
            path.display()
        ));
    }
    lines
}

/// The rules files of `root`, a folder `on` turned on: what `off` took out,
/// put back exactly as it was ([`put_rules_back`]); then, for the editors
/// set up here that get no global block under the setting `projects`, the
/// files they need, written so that the checkout's `git status --porcelain`
/// stays as it was, as when a folder is linked by itself
/// (`crate::setup::write_held_back_project_rules_automatically`). What to
/// say about them.
fn rules_for_a_folder_turned_on(
    context: &ActiveContext,
    root: &Path,
    workspace_id: Option<Uuid>,
) -> Vec<String> {
    use crate::setup::AutomaticProjectRules;
    let put_back = put_rules_back(context, root);
    let (mut written, mut left) = (Vec::new(), Vec::new());
    for (_, done) in crate::setup::write_held_back_project_rules_automatically(root, workspace_id) {
        match done {
            AutomaticProjectRules::Written(paths) => written.extend(paths),
            AutomaticProjectRules::Skipped(path) => {
                let why = crate::setup::why_rules_left(root, &path);
                left.push((path, why));
            }
        }
    }
    rules_put_back_lines(&put_back, &written, &left)
}

// ============================================================================
// on
// ============================================================================

pub struct OnCommand {
    /// A folder (default: the current one), or a pattern given to `off`.
    pub target: Option<String>,
    pub project_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub yes: bool,
}

/// The part of `on` that needs no account: make this machine's list say on
/// for the folder's checkout. Returns the state after, and whether the list
/// changed.
pub fn turn_on_locally(context: &ActiveContext, folder: &Path) -> Result<(ActiveDecision, bool)> {
    let mut loaded = load_list(context)?;
    let root = resolve_active_in(folder, context).root;
    let changed = turn_on_in_list(&mut loaded.file, &root, context.normalized_home().as_ref());
    if changed {
        save_list(context, &loaded, "on", Some(&root.to_string_lossy()))?;
    }
    Ok((resolve_active_in(&root, context), changed))
}

/// Put an on entry for `root` in this machine's list: what `on` does for a
/// folder that is still off under the `projects` setting because it could
/// not be linked yet. Returns the state after.
pub fn keep_on_unlinked(context: &ActiveContext, root: &Path) -> Result<ActiveDecision> {
    let mut loaded = load_list(context)?;
    let root_text = root.to_string_lossy().to_string();
    let entry = ActiveEntry::path(root_text.clone(), ActiveState::On);
    if set_entry(&mut loaded.file, entry, context.normalized_home().as_ref()) {
        save_list(context, &loaded, "on", Some(&root_text))?;
    }
    Ok(resolve_active_in(root, context))
}

/// Remove the pattern `off` added. Returns whether the list changed.
pub fn turn_pattern_on(context: &ActiveContext, pattern: &str) -> Result<bool> {
    let mut loaded = load_list(context)?;
    let changed = remove_glob_entries(
        &mut loaded.file,
        pattern,
        context.normalized_home().as_ref(),
    );
    if changed {
        save_list(context, &loaded, "on", Some(pattern))?;
    }
    Ok(changed)
}

/// What to do about a folder that is not linked, from the link check.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LinkPlan {
    /// Link to this project without asking.
    Link(ScoredProject),
    /// A confident match on names alone: ask first (or `--yes`).
    Ask(ScoredProject),
    /// Several projects fit: the person chooses one. What to run.
    Choose(Vec<String>),
    /// None of the person's projects fits: make one for the folder
    /// ([`create_and_link`]).
    Create,
}

fn project_words(project: &ScoredProject) -> String {
    format!(
        "{} in {} ({})",
        project.project_name, project.workspace_name, project.project_id
    )
}

/// The command that makes a project for `root` and links the folder to it:
/// `on --yes`, in the workspace given (`--workspace-id`), else in the one
/// `on` finds itself ([`new_project_workspace`]).
fn create_command(root: &Path, workspace_id: Option<Uuid>) -> String {
    let mut command = format!("{} --yes", on_command(root));
    if let Some(workspace_id) = workspace_id {
        command.push_str(&format!(" --workspace-id {workspace_id}"));
    }
    command
}

/// Choose from the link check's outcome for an unlinked folder. A project
/// the Git repository itself names (or another linked checkout of it) links
/// without asking; a match on names asks; when several fit, the person
/// chooses; when none fits, a project is made for the folder.
fn link_plan(outcome: &LinkOutcome, root: &Path) -> LinkPlan {
    let assessment = &outcome.assessment;
    match &assessment.verdict {
        Verdict::Confident { best } if best.strong_evidence && !best.isolated_workspace => {
            LinkPlan::Link(best.clone())
        }
        Verdict::Confident { best } => LinkPlan::Ask(best.clone()),
        Verdict::Ambiguous { candidates } => {
            let mut lines = vec!["Several projects fit this folder. Choose one:".to_string()];
            lines.extend(candidates.iter().map(|candidate| {
                format!(
                    "  {} --project-id {}   # {} in {}",
                    on_command(root),
                    candidate.project_id,
                    candidate.project_name,
                    candidate.workspace_name
                )
            }));
            // Another project beside several that fit is rarely the right
            // one, so `on` never makes it: setup asks for its name.
            lines.push(format!(
                "Or create a new project for it: contextstream-mcp setup --project-path {}",
                shell_word(&root.to_string_lossy())
            ));
            LinkPlan::Choose(lines)
        }
        Verdict::NoMatch => {
            // A link that only lost its verification: establish it again.
            let current = assessment.current.as_ref().and_then(|current| {
                assessment
                    .ranked
                    .iter()
                    .find(|scored| scored.project_id == current.project_id)
                    .cloned()
            });
            match current {
                Some(project) => LinkPlan::Link(project),
                None => LinkPlan::Create,
            }
        }
    }
}

/// Whether `on` may put a question: stdin and stdout are a terminal.
fn can_ask() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn confirm_link(project: &ScoredProject, root: &Path) -> bool {
    if !can_ask() {
        return false;
    }
    dialoguer::Confirm::new()
        .with_prompt(format!(
            "Link {} to the project {}?",
            root.display(),
            project_words(project)
        ))
        .default(true)
        .interact()
        .unwrap_or(false)
}

fn confirm_create(root: &Path) -> bool {
    if !can_ask() {
        return false;
    }
    dialoguer::Confirm::new()
        .with_prompt(format!("Create a project for {}?", root.display()))
        .default(true)
        .interact()
        .unwrap_or(false)
}

/// Where a project `on` makes goes.
#[derive(Clone, Debug)]
enum NewProjectWorkspace {
    /// The workspace given with `--workspace-id`, else the one this
    /// machine's setup chose, else the account's only workspace.
    Known(Workspace),
    /// Several workspaces, and none of them known: the person chooses.
    Choose(Vec<Workspace>),
    /// No workspace to make it in, and why.
    Missing(String),
}

/// The workspace for a project `on` makes, among the account's
/// `workspaces`: `named` (`--workspace-id`), else `saved` (the one this
/// machine's setup chose, [`machine_workspace`]) when the account can open
/// it, else the only one.
fn new_project_workspace(
    named: Option<Uuid>,
    saved: Option<Uuid>,
    workspaces: Vec<Workspace>,
) -> NewProjectWorkspace {
    if let Some(named) = named {
        return match workspaces
            .into_iter()
            .find(|workspace| workspace.id == named)
        {
            Some(workspace) => NewProjectWorkspace::Known(workspace),
            None => NewProjectWorkspace::Missing(format!(
                "The workspace {named} is not one this account can open."
            )),
        };
    }
    if let Some(workspace) = saved.and_then(|saved| {
        workspaces
            .iter()
            .find(|workspace| workspace.id == saved)
            .cloned()
    }) {
        return NewProjectWorkspace::Known(workspace);
    }
    match <[Workspace; 1]>::try_from(workspaces) {
        Ok([only]) => NewProjectWorkspace::Known(only),
        Err(workspaces) if workspaces.is_empty() => NewProjectWorkspace::Missing(
            "This account has no workspace yet: `contextstream-mcp setup` makes one.".to_string(),
        ),
        Err(workspaces) => NewProjectWorkspace::Choose(workspaces),
    }
}

/// The workspace this machine's setup chose: the one it saved in
/// `~/.contextstream/installation.json`, else the one the ContextStream
/// entries of Claude Code, Codex and Antigravity carry when they agree (a
/// setup before that file held it kept it only there).
fn machine_workspace() -> Option<Uuid> {
    if let Ok(Some(saved)) = mcp_client::activation::machine_workspace() {
        return Some(saved);
    }
    let mut carried = crate::hook_handlers::mid_run_notices::configured_mcp_workspaces();
    carried.sort();
    carried.dedup();
    match carried.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// What to run instead when `on` makes no project for `root`: one command
/// per workspace when the workspace is the person's choice, and the command
/// that links an existing project.
fn create_lines(root: &Path, workspace: &NewProjectWorkspace, named: Option<Uuid>) -> Vec<String> {
    let mut lines = vec!["None of your projects matches this folder.".to_string()];
    match workspace {
        NewProjectWorkspace::Known(known) => lines.push(format!(
            "Create a project for it in {}: {}",
            known.name,
            create_command(root, named)
        )),
        NewProjectWorkspace::Choose(workspaces) => {
            lines.push("Create a project for it in one of your workspaces:".to_string());
            lines.extend(workspaces.iter().map(|workspace| {
                format!(
                    "  {}   # {}",
                    create_command(root, Some(workspace.id)),
                    workspace.name
                )
            }));
        }
        NewProjectWorkspace::Missing(why) => lines.push(why.clone()),
    }
    lines.push(format!(
        "Or link it to an existing one: {} --project-id <UUID>",
        on_command(root)
    ));
    lines
}

/// Ask which of `workspaces` a project for `root` goes in. `None` without a
/// terminal, or when the person does not choose.
fn choose_workspace(root: &Path, workspaces: &[Workspace]) -> Option<Workspace> {
    if !can_ask() {
        return None;
    }
    let names: Vec<String> = workspaces
        .iter()
        .map(|workspace| format!("{} ({})", workspace.name, workspace.id))
        .collect();
    dialoguer::Select::new()
        .with_prompt(format!(
            "Which workspace should the project for {} be in?",
            root.display()
        ))
        .items(&names)
        .default(0)
        .interact_opt()
        .ok()
        .flatten()
        .and_then(|index| workspaces.get(index).cloned())
}

/// Make the project for `root` in `workspace` as `setup --project-path`
/// makes one (`crate::setup::gather_project_candidates`): named after the
/// folder, with its Git repository's credential-free address, and with the
/// folder's path, which the link then records as its `checkout_root`. A
/// project with neither a repository nor a path would be a scratch workspace
/// hosted on ContextStream. A project of that name in the workspace, which
/// the link check did not find to be this folder's, is not made a second
/// time: the person links it, or makes one with another name.
async fn create_project_for(
    client: &mcp_client::ContextStreamClient,
    candidates: &[ProjectCandidate],
    root: &Path,
    workspace: &Workspace,
) -> std::result::Result<mcp_types::api::Project, Vec<String>> {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    if let Some(same) = candidates.iter().find(|candidate| {
        candidate.workspace.id == workspace.id && candidate.project.name.eq_ignore_ascii_case(name)
    }) {
        return Err(vec![
            format!(
                "The workspace {} has a project named {} already ({}), and nothing shows that it is this folder's, so no other is made.",
                workspace.name, same.project.name, same.project.id
            ),
            format!(
                "Link the folder to it: {} --project-id {}",
                on_command(root),
                same.project.id
            ),
            format!(
                "Or create one with another name: contextstream-mcp setup --yes --project-path {} --workspace-id {} --project-name <NAME>",
                shell_word(&root.to_string_lossy()),
                workspace.id
            ),
        ]);
    }
    let repository = crate::setup::checkout_repository_identity(root)
        .map_err(|error| vec![format!("No project was created: {error:#}.")])?
        .map(|identity| identity.canonical_https_url());
    client
        .create_project_for_folder(name, None, Some(workspace.id), repository.as_deref(), root)
        .await
        .map_err(|error| vec![format!("The project could not be created: {error}.")])
}

/// Make a project for `root`, which none of the person's projects fits, and
/// link the folder to it as `on` links one it found. In a terminal `on`
/// asks first, and which workspace when that is the person's choice; with
/// `--yes` it asks nothing. Otherwise, and when the person says no, it says
/// what to run. `Ok(lines)` once linked, as [`link_to_project`].
async fn create_and_link(
    command: &OnCommand,
    client: &mcp_client::ContextStreamClient,
    api_url: &str,
    mut candidates: Vec<ProjectCandidate>,
    root: &Path,
) -> std::result::Result<Vec<String>, Vec<String>> {
    let workspaces = client
        .list_all_workspaces()
        .await
        .map_err(|error| vec![error.reach_message(api_url)])?;
    let choice = new_project_workspace(command.workspace_id, machine_workspace(), workspaces);
    if matches!(choice, NewProjectWorkspace::Missing(_)) || !command.yes && !confirm_create(root) {
        return Err(create_lines(root, &choice, command.workspace_id));
    }
    let workspace = match &choice {
        NewProjectWorkspace::Known(workspace) => workspace.clone(),
        NewProjectWorkspace::Choose(workspaces) if !command.yes => {
            match choose_workspace(root, workspaces) {
                Some(workspace) => workspace,
                None => return Err(create_lines(root, &choice, command.workspace_id)),
            }
        }
        _ => return Err(create_lines(root, &choice, command.workspace_id)),
    };
    let project = create_project_for(client, &candidates, root, &workspace).await?;
    let project_id = project.id;
    let mut lines = vec![format!(
        "Created the project {} in {} ({project_id}).",
        project.name, workspace.name
    )];
    candidates.push(ProjectCandidate { project, workspace });
    // Linked as a project `on` found, not pinned as one the person named:
    // the background link check moves a link only to a project the folder's
    // Git repository names, and none did when this one was made.
    lines.extend(link_to_project(&candidates, root, project_id, false).await?);
    Ok(lines)
}

/// Link `root` to a project, and when none of the person's projects fits,
/// make one for it ([`create_and_link`]): only when `may_create`, as when
/// ContextStream is on in the folder afterwards. `Ok(lines)` to print when it
/// is linked; `Err(lines)` when it is not, with the next command.
async fn link_folder(
    command: &OnCommand,
    root: &Path,
    may_create: bool,
) -> std::result::Result<Vec<String>, Vec<String>> {
    let config = crate::config::load_config().map_err(|error| {
        vec![
            format!("There are no ContextStream credentials to link it with ({error})."),
            "Run `contextstream-mcp setup` first.".to_string(),
        ]
    })?;
    let api_url = config.api_url.clone();
    let client = mcp_client::ContextStreamClient::new(config);
    let mut candidates: Vec<ProjectCandidate> = load_candidates(&client)
        .await
        .map_err(|error| vec![error.reach_message(&api_url)])?;
    if let Some(workspace_id) = command.workspace_id {
        candidates.retain(|candidate| candidate.workspace.id == workspace_id);
        // Without --project-id, a workspace with no project yet is where
        // the folder's project is made.
        if candidates.is_empty() && command.project_id.is_some() {
            return Err(vec![format!(
                "The workspace {workspace_id} has no project this account can open."
            )]);
        }
    }
    let folders = [root.to_path_buf()];

    let project_id = match command.project_id {
        Some(project_id) => project_id,
        None => {
            let checked =
                audit_folders(&candidates, &folders, RepairMode::Check, None, "cli_on").await;
            let Some(outcome) = checked.first() else {
                return Err(vec!["The folder could not be checked.".to_string()]);
            };
            match link_plan(outcome, root) {
                LinkPlan::Link(project) => project.project_id,
                LinkPlan::Ask(project) if command.yes || confirm_link(&project, root) => {
                    project.project_id
                }
                LinkPlan::Ask(project) => {
                    return Err(vec![
                        format!(
                            "The best match is the project {} ({}).",
                            project_words(&project),
                            project.reasons.join("; ")
                        ),
                        format!(
                            "Link it: {} --project-id {}",
                            on_command(root),
                            project.project_id
                        ),
                    ]);
                }
                LinkPlan::Choose(lines) => return Err(lines),
                LinkPlan::Create if may_create => {
                    return create_and_link(command, &client, &api_url, candidates, root).await;
                }
                // The folder stays off: what keeps it off is what to fix.
                LinkPlan::Create => return Err(Vec::new()),
            }
        }
    };

    link_to_project(&candidates, root, project_id, command.project_id.is_some()).await
}

/// Link `root` to the project `project_id` among `candidates`, as `on` does
/// once it knows the project. A project the person named (`named`:
/// `--project-id`) is theirs to choose: the folder is pinned to it, so the
/// background link check and `link --fix` leave the link as chosen, however
/// well another project matches; `on --project-id` with another project
/// moves the pin. `Ok(lines)` to print; `Err(lines)` when it is not linked.
async fn link_to_project(
    candidates: &[ProjectCandidate],
    root: &Path,
    project_id: Uuid,
    named: bool,
) -> std::result::Result<Vec<String>, Vec<String>> {
    let folders = [root.to_path_buf()];
    let linked = audit_folders(
        candidates,
        &folders,
        RepairMode::Confident,
        Some(project_id),
        "cli_on",
    )
    .await;
    let Some(outcome) = linked.first() else {
        return Err(vec!["The folder could not be linked.".to_string()]);
    };
    if let Some(error) = &outcome.error {
        return Err(vec![format!("It could not be linked: {error}.")]);
    }
    let mut lines = Vec::new();
    if let Some(target) = &outcome.relinked_to {
        let _ = crate::watch::request_sync_bridge_reload();
        lines.push(format!(
            "Linked {} to the project {}. The link is recorded in ~/.contextstream/link-audit.json.",
            root.display(),
            project_words(target)
        ));
    }
    if named {
        lines.push(
            match crate::link::pin_folder(&outcome.assessment.root, project_id) {
                Ok(()) => "The background link check leaves this link as you chose it.".to_string(),
                Err(error) => format!(
                    "The background link check may change this link later: it could not be kept as you chose it ({error:#})."
                ),
            },
        );
        // The person chose the project, so it is linked. One that tracks
        // another repository than the folder's is likely the wrong one: they
        // are told so, with their project that tracks it.
        lines.extend(crate::link::other_repository_warning(
            candidates,
            outcome,
            project_id,
            |other| format!("{} --project-id {other}", on_command(root)),
        ));
    }
    Ok(lines)
}

/// `on` in a folder [`never_a_project`]: it is never linked or turned on as
/// one. Only the off entry `off` wrote for the folder itself is taken out,
/// so that `off`'s Undo works, and what `off` took out of its rules files is
/// put back. Without such an entry nothing changes: where ContextStream is
/// on already, `on` says so; elsewhere, and always with `--project-id`
/// (`named`), the person is told what to do instead. Returns whether `on`
/// did what it was asked: ContextStream is on there, or `off`'s entry was
/// taken back, which leaves the folder as it was before `off`, even off.
fn on_in_a_broad_folder(context: &ActiveContext, root: &Path, named: bool) -> Result<bool> {
    let taken_out = !named && take_own_off_entry_out(context, root)?;
    if !taken_out {
        let decision = resolve_active_in(root, context);
        if !named && decision.is_on() {
            println!("{}", report_in(&decision, context).summary);
            return Ok(true);
        }
        eprintln!("{}", too_broad_line(root));
        return Ok(false);
    }
    let _ = crate::watch::request_active_recheck();
    let relay_line = crate::setup::mcp_config::relay::refresh_line();
    let decision = resolve_active_in(root, context);
    let report = report_in(&decision, context);
    println!("{}", report.summary);
    println!(
        "{} is no longer off in this machine's list.",
        root.display()
    );
    if decision.is_on() {
        for line in rules_put_back_lines(&put_rules_back(context, root), &[], &[]) {
            println!("{line}");
        }
    } else {
        println!("{}", report.hint);
    }
    println!("Undo: {}", off_command(root));
    if let Some(line) = relay_line {
        println!("{line}");
    }
    Ok(true)
}

/// Take the off entry for `root` itself out of this machine's list, and
/// nothing else. Returns whether the list changed.
fn take_own_off_entry_out(context: &ActiveContext, root: &Path) -> Result<bool> {
    let mut loaded = load_list(context)?;
    let changed = remove_own_off_entry(&mut loaded.file, root, context.normalized_home().as_ref());
    if changed {
        save_list(context, &loaded, "on", Some(&root.to_string_lossy()))?;
    }
    Ok(changed)
}

/// Run `contextstream-mcp on [path]`. Returns whether ContextStream is on in
/// the folder afterwards, or, in a folder too broad to be a project, whether
/// `on` did what it was asked there (see `on_in_a_broad_folder`).
pub async fn run_on(command: OnCommand) -> Result<bool> {
    let context = ActiveContext::from_process();
    let cwd = std::env::current_dir()?;
    // What `on` has to do depends on the setting in effect: the account's
    // choice is read first.
    crate::active_account::refresh().await;

    if let Some(pattern) = command
        .target
        .as_deref()
        .and_then(|target| pattern_argument(target, &cwd, &context))
    {
        if turn_pattern_on(&context, &pattern)? {
            let _ = crate::watch::request_active_recheck();
            println!("Removed the pattern {pattern} from this machine's list.");
            println!(
                "Each folder it covered now follows its own settings: contextstream-mcp where <path>"
            );
            println!("Undo: contextstream-mcp off {}", shell_word(&pattern));
            crate::setup::mcp_config::relay::refresh_and_say();
            return Ok(true);
        }
        eprintln!("This machine's list has no pattern {pattern}.");
        return Ok(false);
    }

    let folder = match &command.target {
        Some(target) => absolute_from(expand_home(target, &context), &cwd),
        None => cwd,
    };
    if !folder.is_dir() {
        return Err(anyhow!("{} is not a folder", folder.display()));
    }
    let root = resolve_active_in(&folder, &context).root;
    if never_a_project(&root, &context) {
        return on_in_a_broad_folder(&context, &root, command.project_id.is_some());
    }

    let (mut decision, list_changed) = turn_on_locally(&context, &folder)?;
    let root = decision.root.clone();
    let mut lines = Vec::new();
    if list_changed {
        lines.push(format!(
            "{} is no longer off in this machine's list.",
            root.display()
        ));
    }

    let mut next = Vec::new();
    if decision.link.is_none() || command.project_id.is_some() {
        // A project is made only for a folder `on` leaves on: one that a rule
        // above this machine's list keeps off (the environment, the
        // checkout's own file) gets none.
        let may_create = decision.is_on() || decision.reason == ActiveReason::SettingProjects;
        match link_folder(&command, &root, may_create).await {
            Ok(linked) => lines.extend(linked),
            Err(why) => next = why,
        }
        decision = resolve_active_in(&root, &context);
    }
    // `on` ends on whenever this machine's own settings can say so: a folder
    // that could not be linked yet gets an on entry of its own. Only a rule
    // above the list keeps it off (the environment, the checkout's own
    // file, a list that cannot be read).
    if !decision.is_on() && decision.reason == ActiveReason::SettingProjects {
        decision = keep_on_unlinked(&context, &root)?;
    }

    let report = where_report(&decision);
    // Whatever changed, the running sync bridge decides again now.
    let _ = crate::watch::request_active_recheck();
    // The last folder that was off is on again: Codex and Antigravity go back
    // to the hosted entry (`contextstream-mcp relay`).
    let relay_line = crate::setup::mcp_config::relay::refresh_line();
    if decision.is_on() {
        // The folder's own rules files: what `off` took out, put back as it
        // was, and the files of the editors that get no global block under
        // `projects`, where their rules live. Nothing is written for an
        // editor that has its global block, and `git status` stays as it was
        // before `off`.
        lines.extend(rules_for_a_folder_turned_on(
            &context,
            &root,
            decision.link.as_ref().and_then(|link| link.workspace_id),
        ));
        println!("{}", report.summary);
        for line in &lines {
            println!("{line}");
        }
        // A session there cannot be relied on to make its project (the
        // hosted gateway and the relay cannot read the folder), so `on`
        // promises none: what to run is said now.
        if decision.link.is_none() {
            println!("It is not linked to a project yet.");
            for line in &next {
                println!("  {line}");
            }
        }
        println!("Undo: {}", off_command(&root));
        if let Some(line) = relay_line {
            println!("{line}");
        }
        return Ok(true);
    }

    // Still off. With `-q` stdout is discarded, and the command exits 1:
    // the reason goes to stderr.
    if let Some(line) = relay_line {
        eprintln!("{line}");
    }
    eprintln!("{}", report.summary);
    for line in &lines {
        eprintln!("{line}");
    }
    if next.is_empty() {
        eprintln!("{}", report.hint);
    } else {
        for line in &next {
            eprintln!("{line}");
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_session::project_link::{CurrentLink, LinkAssessment, LinkStatus};

    const FINGERPRINT: &str = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
    const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
    const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

    /// A temporary home and work area. Nothing here reads the real home
    /// folder: every call takes this context.
    struct Machine {
        _temp: tempfile::TempDir,
        base: PathBuf,
        context: ActiveContext,
    }

    impl Machine {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(temp.path()).unwrap();
            let home = base.join("home");
            std::fs::create_dir_all(&home).unwrap();
            Self {
                _temp: temp,
                context: ActiveContext {
                    env_value: None,
                    home: Some(home),
                },
                base,
            }
        }

        fn dir(&self, path: &str) -> PathBuf {
            let dir = self.base.join(path);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.base.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        /// A Git checkout at `path`, linked to a project on this machine.
        fn linked_checkout(&self, path: &str) -> PathBuf {
            let root = self.dir(path);
            self.dir(&format!("{path}/.git"));
            self.write(
                &format!("{path}/.git/contextstream/repository-id"),
                FINGERPRINT,
            );
            self.write(
                &format!("{path}/.contextstream/config.json"),
                &serde_json::json!({
                    "workspace_id": WORKSPACE,
                    "project_id": PROJECT,
                    "project_name": "app",
                    "checkout_root": root,
                    "repository_fingerprint": FINGERPRINT,
                })
                .to_string(),
            );
            root
        }

        fn checkout(&self, path: &str) -> PathBuf {
            self.dir(&format!("{path}/.git"));
            self.dir(path)
        }

        fn list(&self) -> ActiveFile {
            read_active_file(&self.context.active_file_path().unwrap()).unwrap()
        }

        fn audit(&self) -> Vec<AuditEntry> {
            let path = self.base.join("home/.contextstream").join(AUDIT_FILE_NAME);
            std::fs::read_to_string(path)
                .ok()
                .map(|raw| serde_json::from_str(&raw).unwrap())
                .unwrap_or_default()
        }

        fn state(&self, folder: &Path) -> ActiveDecision {
            resolve_active_in(folder, &self.context)
        }
    }

    #[test]
    fn where_names_the_reason_in_each_case() {
        let machine = Machine::new();
        let linked = machine.linked_checkout("work/app");
        let plain = machine.checkout("work/tool");

        // setting_everywhere, by default.
        let report = where_report(&machine.state(&plain));
        assert_eq!(report.decision.reason, ActiveReason::SettingEverywhere);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is on in {}: this machine has ContextStream on everywhere (the default).",
                plain.display()
            )
        );
        assert_eq!(report.change_command, Some(off_command(&plain)));
        assert!(report
            .hint
            .contains("contextstream-mcp configure --active projects"));

        // linked_project.
        let report = where_report(&machine.state(&linked.join(".git")));
        assert_eq!(report.decision.reason, ActiveReason::LinkedProject);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is on in {}: it is linked to the project app ({PROJECT}).",
                linked.display()
            )
        );
        assert_eq!(report.change_command, Some(off_command(&linked)));

        // setting_projects.
        set_setting(&machine.context, ActiveSetting::Projects).unwrap();
        let report = where_report(&machine.state(&plain));
        assert_eq!(report.decision.reason, ActiveReason::SettingProjects);
        assert!(report.summary.starts_with(&format!(
            "ContextStream is off in {}: it is not linked to a project",
            plain.display()
        )));
        assert_eq!(report.hint, format!("Turn it on: {}", on_command(&plain)));
        assert_eq!(report.change_command, Some(on_command(&plain)));

        // setting_projects, with a link file this machine has not verified.
        let cloned = machine.checkout("work/cloned");
        machine.write(
            "work/cloned/.contextstream/config.json",
            &serde_json::json!({
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "checkout_root": cloned,
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        );
        let report = where_report(&machine.state(&cloned));
        assert_eq!(report.decision.reason, ActiveReason::SettingProjects);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is off in {0}: its link file ({0}/.contextstream/config.json) is not verified on this machine, so it does not count as linked to a project, and this machine has ContextStream on only in projects.",
                cloned.display()
            )
        );
        assert_eq!(
            report.hint,
            format!("Verify the link and turn it on: {}", on_command(&cloned))
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap()["unverified_link"],
            format!("{}/.contextstream/config.json", cloned.display())
        );

        // machine_list, off and on.
        turn_off(
            &machine.context,
            Some(linked.to_str().unwrap()),
            &machine.base,
        )
        .unwrap();
        let report = where_report(&machine.state(&linked));
        assert_eq!(report.decision.reason, ActiveReason::MachineList);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is off in {0}: this machine's list has the folder {0} off.",
                linked.display()
            )
        );
        assert_eq!(report.change_command, Some(on_command(&linked)));
        let mut loaded = load_list(&machine.context).unwrap();
        loaded.file.folders = vec![ActiveEntry::glob(
            format!("{}/work/*", machine.base.display()),
            ActiveState::On,
        )];
        save_list(&machine.context, &loaded, "test", None).unwrap();
        let report = where_report(&machine.state(&plain));
        assert_eq!(report.decision.reason, ActiveReason::MachineList);
        assert!(report.summary.contains("has the pattern"));
        assert!(report.summary.ends_with("/work/* on."));
        assert_eq!(report.change_command, Some(off_command(&plain)));

        // repo_file.
        machine.write(
            "work/tool/.contextstream/config.json",
            r#"{"active":false}"#,
        );
        let report = where_report(&machine.state(&plain));
        assert_eq!(report.decision.reason, ActiveReason::RepoFile);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is off in {0}: {0}/.contextstream/config.json says \"active\": false.",
                plain.display()
            )
        );
        assert_eq!(report.change_command, None);

        // env.
        let mut with_env = machine.context.clone();
        with_env.env_value = Some("on".to_string());
        let report = where_report(&resolve_active_in(&plain, &with_env));
        assert_eq!(report.decision.reason, ActiveReason::Env);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is on in {}: CONTEXTSTREAM_ACTIVE=on is set in this session's environment.",
                plain.display()
            )
        );
        assert_eq!(report.change_command, None);

        // list_unreadable.
        machine.write("home/.contextstream/active.json", "{ nope");
        let report = where_report(&machine.state(&linked));
        assert_eq!(report.decision.reason, ActiveReason::ListUnreadable);
        assert!(report.summary.contains("active.json cannot be read"));
        assert_eq!(report.hint, "Fix or delete that file.");
    }

    #[test]
    fn where_offers_on_only_in_a_folder_that_can_be_a_project() {
        let machine = Machine::new();
        let home = machine.base.join("home");
        let too_broad = |folder: &Path| {
            format!(
                "{} is too broad to link as a project. Open a project folder and run `contextstream-mcp on` in it.",
                folder.display()
            )
        };
        set_setting(&machine.context, ActiveSetting::Projects).unwrap();

        // The home folder, a folder that holds it, and Downloads itself: off,
        // and no command turns them on.
        let downloads = machine.dir("home/Downloads");
        for folder in [&home, &machine.base, &downloads] {
            let report = report_in(&machine.state(folder), &machine.context);
            assert_eq!(report.decision.reason, ActiveReason::SettingProjects);
            assert_eq!(report.hint, too_broad(folder));
            assert_eq!(report.change_command, None);
        }
        // A folder inside Downloads may be a project.
        let tool = machine.checkout("home/Downloads/tool");
        let report = report_in(&machine.state(&tool), &machine.context);
        assert_eq!(report.change_command, Some(on_command(&tool)));

        // `off` in the home folder, under `everywhere`: `on` there takes the
        // entry out, which turns it on, so it is offered.
        set_setting(&machine.context, ActiveSetting::Everywhere).unwrap();
        turn_off(
            &machine.context,
            Some(home.to_str().unwrap()),
            &machine.base,
        )
        .unwrap();
        let report = report_in(&machine.state(&home), &machine.context);
        assert_eq!(report.decision.reason, ActiveReason::MachineList);
        assert_eq!(report.hint, format!("Turn it on: {}", on_command(&home)));
        // Under `projects` it would stay off: not offered.
        set_setting(&machine.context, ActiveSetting::Projects).unwrap();
        let report = report_in(&machine.state(&home), &machine.context);
        assert_eq!(report.decision.reason, ActiveReason::MachineList);
        assert_eq!(report.hint, too_broad(&home));
        assert_eq!(report.change_command, None);

        // What `on` there takes out: that entry alone.
        assert!(take_own_off_entry_out(&machine.context, &home).unwrap());
        assert!(machine.list().folders.is_empty());
        assert!(!take_own_off_entry_out(&machine.context, &home).unwrap());
        assert_eq!(
            too_broad_line(&home),
            format!(
                "{} is too broad to link as a project, so `on` changes nothing there. Open a project folder and run `contextstream-mcp on` in it.",
                home.display()
            )
        );
    }

    #[test]
    fn where_says_a_repository_is_inside_a_linked_folder() {
        let machine = Machine::new();
        let clients = machine.dir("work/clients");
        let acme = machine.checkout("work/clients/acme");
        let config = serde_json::json!({
            "workspace_id": WORKSPACE,
            "project_id": PROJECT,
            "project_name": "clients",
            "checkout_root": clients,
            "checkout_identity_kind": "folder",
            "repository_fingerprint": FINGERPRINT,
        })
        .to_string();
        machine.write("work/clients/.contextstream/config.json", &config);
        set_setting(&machine.context, ActiveSetting::Projects).unwrap();

        // Not verified on this machine: the folder's fingerprint is missing.
        let report = where_report(&machine.state(&acme));
        assert_eq!(report.decision.reason, ActiveReason::SettingProjects);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is off in {}: the link file of the folder it is inside ({}/.contextstream/config.json) is not verified on this machine, so it does not count as linked to a project, and this machine has ContextStream on only in projects.",
                acme.display(),
                clients.display()
            )
        );

        machine.write("work/clients/.contextstream/folder-id", FINGERPRINT);
        let report = where_report(&machine.state(&acme));
        assert_eq!(report.decision.reason, ActiveReason::LinkedProject);
        assert_eq!(
            report.summary,
            format!(
                "ContextStream is on in {}: it is inside {}, which is linked to the project clients ({PROJECT}).",
                acme.display(),
                clients.display()
            )
        );
        assert_eq!(report.change_command, Some(off_command(&acme)));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["link"]["source"], "parent_folder");
        assert_eq!(json["link"]["linked_root"], clients.to_str().unwrap());
    }

    #[test]
    fn where_json_carries_the_stable_fields() {
        let machine = Machine::new();
        let linked = machine.linked_checkout("work/app");
        let json = serde_json::to_value(where_report(&machine.state(&linked))).unwrap();
        assert_eq!(json["state"], "on");
        assert_eq!(json["reason"], "linked_project");
        assert_eq!(json["root"], linked.to_str().unwrap());
        assert_eq!(json["link"]["project_id"], PROJECT);
        assert_eq!(json["link"]["workspace_id"], WORKSPACE);
        assert_eq!(json["link"]["source"], "link_file");
        assert_eq!(json["setting"], "everywhere");
        assert_eq!(json["setting_explicit"], false);
        assert_eq!(json["change_command"], off_command(&linked));
        assert!(json["summary"].is_string() && json["hint"].is_string());

        turn_off(&machine.context, None, &linked).unwrap();
        let json = serde_json::to_value(where_report(&machine.state(&linked))).unwrap();
        assert_eq!(json["state"], "off");
        assert_eq!(json["reason"], "machine_list");
        assert_eq!(json["entry"]["path"], linked.to_str().unwrap());
        assert_eq!(json["entry"]["state"], "off");
    }

    #[test]
    fn off_adds_an_entry_for_the_checkout_and_deletes_nothing() {
        let machine = Machine::new();
        let linked = machine.linked_checkout("work/app");
        let sub = machine.dir("work/app/src");
        let config = std::fs::read_to_string(linked.join(".contextstream/config.json")).unwrap();

        let outcome = turn_off(&machine.context, None, &sub).unwrap();
        assert!(outcome.changed);
        assert_eq!(
            outcome.entry,
            ActiveEntry::path(linked.to_str().unwrap(), ActiveState::Off)
        );
        assert_eq!(machine.list().folders, vec![outcome.entry.clone()]);
        let decision = outcome.decision.clone().unwrap();
        assert_eq!(
            (decision.state, decision.reason),
            (ActiveState::Off, ActiveReason::MachineList)
        );
        // The link stays.
        assert!(decision.link.is_some());
        assert_eq!(
            std::fs::read_to_string(linked.join(".contextstream/config.json")).unwrap(),
            config
        );
        let lines = off_lines(&outcome);
        assert!(lines[0].starts_with("ContextStream is off in"));
        assert!(lines
            .iter()
            .any(|line| line.contains("is inside the checkout")));
        // The project the folder is linked to is named.
        assert!(
            lines.contains(&format!(
                "Nothing was deleted: the project app ({PROJECT}) and its memory stay, and other machines are not affected."
            )),
            "{lines:?}"
        );
        assert_eq!(
            lines.last().unwrap(),
            &format!("Undo: {}", on_command(&linked))
        );

        // Again: nothing changes, nothing is recorded twice.
        let again = turn_off(&machine.context, Some("."), &linked).unwrap();
        assert!(!again.changed);
        assert_eq!(machine.list().folders.len(), 1);
        assert_eq!(machine.audit().len(), 1);
        assert!(off_lines(&again)
            .iter()
            .any(|line| line.contains("already off")));
    }

    /// A folder linked to no project has no project to keep, and a pattern
    /// names no folder: `off` says only that nothing was deleted.
    #[test]
    fn off_names_a_project_only_for_a_folder_linked_to_one() {
        let machine = Machine::new();
        let plain = machine.checkout("work/notes");
        let outcome = turn_off(&machine.context, None, &plain).unwrap();
        assert!(outcome.decision.as_ref().unwrap().link.is_none());
        let lines = off_lines(&outcome);
        assert!(
            lines
                .contains(&"Nothing was deleted, and other machines are not affected.".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("project")),
            "{lines:?}"
        );

        let pattern = format!("{}/work/client-*", machine.base.display());
        let lines = off_lines(&turn_off(&machine.context, Some(&pattern), &machine.base).unwrap());
        assert!(
            lines
                .contains(&"Nothing was deleted, and other machines are not affected.".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("project")),
            "{lines:?}"
        );
    }

    /// `off` takes out the rules file `on` wrote in `.contextstream/`: the
    /// folder left empty goes too, and one that holds anything stays.
    #[test]
    fn off_removes_a_contextstream_folder_only_when_it_is_left_empty() {
        let machine = Machine::new();
        let app = machine.checkout("work/app");
        // None there: nothing to do.
        assert!(!remove_empty_contextstream_folder(&app));

        machine.dir("work/app/.contextstream");
        assert!(remove_empty_contextstream_folder(&app));
        assert!(!app.join(".contextstream").exists());

        // Something of the person's, or the folder's link, keeps it.
        for kept in ["notes.txt", "config.json"] {
            machine.write(&format!("work/app/.contextstream/{kept}"), "kept");
            assert!(!remove_empty_contextstream_folder(&app));
            assert_eq!(
                std::fs::read_to_string(app.join(".contextstream").join(kept)).unwrap(),
                "kept"
            );
            std::fs::remove_file(app.join(".contextstream").join(kept)).unwrap();
        }
        let nested = machine.dir("work/app/.contextstream/cache");
        assert!(!remove_empty_contextstream_folder(&app));
        assert!(nested.is_dir());
        std::fs::remove_dir(&nested).unwrap();

        // A link named `.contextstream` is not this folder's own: it stays,
        // and so does the empty folder it points at.
        #[cfg(unix)]
        {
            std::fs::remove_dir(app.join(".contextstream")).unwrap();
            let elsewhere = machine.dir("elsewhere");
            std::os::unix::fs::symlink(&elsewhere, app.join(".contextstream")).unwrap();
            assert!(!remove_empty_contextstream_folder(&app));
            assert!(elsewhere.is_dir());
            assert!(std::fs::symlink_metadata(app.join(".contextstream")).is_ok());
        }
    }

    #[test]
    fn off_in_the_home_folder_says_its_entry_covers_that_folder_alone() {
        let machine = Machine::new();
        let home = machine.base.join("home");
        let home_text = home.to_str().unwrap();
        let outcome = turn_off(&machine.context, Some(home_text), &machine.base).unwrap();
        assert!(outcome.folder_alone);
        let target = outcome.entry.target();
        let expected = format!("ContextStream is off in {target} itself, on this machine.");
        let lines = off_lines(&outcome);
        assert_eq!(lines[0], expected);
        assert!(!lines
            .iter()
            .any(|line| line.contains("everything under it")));
        assert!(lines
            .iter()
            .any(|line| line.contains("not the folders under it")));

        // A project folder's entry covers everything under it.
        let app = machine.checkout("home/code/app");
        let app_text = app.to_str().unwrap();
        let outcome = turn_off(&machine.context, Some(app_text), &machine.base).unwrap();
        assert!(!outcome.folder_alone);
        assert!(off_lines(&outcome)[0].ends_with("and everything under it, on this machine."));
    }

    #[test]
    fn off_takes_a_pattern_and_on_removes_it() {
        let machine = Machine::new();
        let client = machine.checkout("work/client-acme");
        let pattern = format!("{}/work/client-*", machine.base.display());

        let outcome = turn_off(&machine.context, Some(&pattern), &machine.base).unwrap();
        assert_eq!(outcome.entry, ActiveEntry::glob(&pattern, ActiveState::Off));
        assert!(outcome.decision.is_none());
        assert_eq!(machine.state(&client).reason, ActiveReason::MachineList);
        assert!(!machine.state(&client).is_on());
        let lines = off_lines(&outcome);
        assert!(lines[0].contains("every folder that matches"));
        assert!(lines
            .last()
            .unwrap()
            .starts_with("Undo: contextstream-mcp on '"));

        // A relative pattern is taken from the current folder; `~/…` is kept.
        let relative = turn_off(&machine.context, Some("work/tmp-*"), &machine.base).unwrap();
        assert_eq!(
            relative.entry.glob.as_deref(),
            Some(format!("{}/work/tmp-*", machine.base.display()).as_str())
        );
        let tilde = turn_off(&machine.context, Some("~/scratch/**"), &machine.base).unwrap();
        assert_eq!(tilde.entry.glob.as_deref(), Some("~/scratch/**"));
        let scratch = machine.dir("home/scratch/a/b");
        assert!(!machine.state(&scratch).is_on());

        assert!(turn_pattern_on(&machine.context, &pattern).unwrap());
        assert!(!turn_pattern_on(&machine.context, &pattern).unwrap());
        assert!(machine.state(&client).is_on());
    }

    #[test]
    fn off_for_the_home_folder_says_it_does_not_reach_the_projects_under_it() {
        let machine = Machine::new();
        let project = machine.checkout("home/dev/app");
        let outcome = turn_off(&machine.context, Some("~"), &machine.base).unwrap();
        assert!(outcome
            .notes
            .iter()
            .any(|note| note.contains("not the folders under it") && note.contains("/**")));
        assert!(machine.state(&project).is_on());
        assert!(!machine.state(&machine.base.join("home")).is_on());
    }

    #[test]
    fn on_removes_the_off_entry_and_keeps_a_wider_one() {
        let machine = Machine::new();
        let linked = machine.linked_checkout("work/app");
        let other = machine.checkout("work/other");
        set_setting(&machine.context, ActiveSetting::Projects).unwrap();

        turn_off(&machine.context, None, &linked).unwrap();
        assert!(!machine.state(&linked).is_on());
        let (decision, changed) = turn_on_locally(&machine.context, &linked.join(".git")).unwrap();
        assert!(changed);
        assert_eq!(
            (decision.state, decision.reason),
            (ActiveState::On, ActiveReason::LinkedProject)
        );
        assert!(machine.list().folders.is_empty());
        // Nothing to do the second time.
        assert!(!turn_on_locally(&machine.context, &linked).unwrap().1);

        // Under a wider off entry, only this folder turns on.
        let wide = format!("{}/work/*", machine.base.display());
        turn_off(&machine.context, Some(&wide), &machine.base).unwrap();
        let (decision, changed) = turn_on_locally(&machine.context, &linked).unwrap();
        assert!(changed);
        assert_eq!(
            (decision.state, decision.reason),
            (ActiveState::On, ActiveReason::MachineList)
        );
        assert!(!machine.state(&other).is_on());

        // An unlinked folder under `projects` has no off entry to remove;
        // `on` then gives it an on entry of its own.
        machine.write(
            "home/.contextstream/active.json",
            r#"{"active":"projects"}"#,
        );
        let (decision, changed) = turn_on_locally(&machine.context, &other).unwrap();
        assert!(!changed);
        assert_eq!(
            (decision.state, decision.reason),
            (ActiveState::Off, ActiveReason::SettingProjects)
        );
        let decision = keep_on_unlinked(&machine.context, &other).unwrap();
        assert_eq!(
            (decision.state, decision.reason),
            (ActiveState::On, ActiveReason::MachineList)
        );
        assert!(decision.link.is_none());
        assert_eq!(
            machine.list().folders,
            vec![ActiveEntry::path(other.to_str().unwrap(), ActiveState::On)]
        );
        assert_eq!(machine.audit().last().unwrap().command, "on");
        // The same answer with a wider off entry in the list.
        let wide = format!("{}/work/**", machine.base.display());
        turn_off(&machine.context, Some(&wide), &machine.base).unwrap();
        assert!(machine.state(&other).is_on());
        assert!(!machine.state(&machine.checkout("work/third")).is_on());
    }

    #[test]
    fn every_change_is_recorded_with_the_file_before_it() {
        let machine = Machine::new();
        let app = machine.checkout("work/app");

        assert_eq!(
            set_setting(&machine.context, ActiveSetting::Projects).unwrap(),
            (None, true)
        );
        assert_eq!(
            set_setting(&machine.context, ActiveSetting::Projects).unwrap(),
            (Some(ActiveSetting::Projects), false)
        );
        turn_off(&machine.context, None, &app).unwrap();
        turn_on_locally(&machine.context, &app).unwrap();
        assert_eq!(
            set_setting(&machine.context, ActiveSetting::Everywhere).unwrap(),
            (Some(ActiveSetting::Projects), true)
        );

        let audit = machine.audit();
        let commands: Vec<&str> = audit.iter().map(|entry| entry.command.as_str()).collect();
        assert_eq!(commands, ["configure", "off", "on", "configure"]);
        // No file before the first change.
        assert_eq!(audit[0].previous, Value::Null);
        assert_eq!(audit[0].current["active"], "projects");
        // Each change starts from where the one before ended.
        for pair in audit.windows(2) {
            assert_eq!(pair[1].previous, pair[0].current);
        }
        assert_eq!(audit[1].target.as_deref(), app.to_str());
        assert_eq!(audit[1].current["folders"][0]["state"], "off");
        assert_eq!(audit[2].previous["folders"][0]["state"], "off");
        assert_eq!(audit[2].current["folders"], serde_json::json!([]));
        assert_eq!(audit[3].previous["active"], "projects");
        // Writing `previous` back undoes the change.
        let undone: ActiveFile = serde_json::from_value(audit[3].previous.clone()).unwrap();
        assert_eq!(undone.active, Some(ActiveSetting::Projects));
        assert_eq!(machine.list().active, Some(ActiveSetting::Everywhere));
    }

    #[test]
    fn the_setting_lines_say_what_changed_and_how_to_undo_it() {
        let lines = setting_lines(ActiveSetting::Projects, Some(ActiveSetting::Everywhere));
        assert!(lines[0].contains("only in your projects"));
        assert!(lines.contains(&PROJECTS_STAY.to_string()));
        assert!(
            lines.contains(&"Undo: contextstream-mcp configure --active everywhere".to_string())
        );
        let lines = setting_lines(ActiveSetting::Everywhere, Some(ActiveSetting::Projects));
        assert!(lines.contains(&"Undo: contextstream-mcp configure --active projects".to_string()));
        // A machine with no setting of its own followed its account's
        // choice: the undo hands the choice back to the account.
        for setting in [ActiveSetting::Everywhere, ActiveSetting::Projects] {
            let lines = setting_lines(setting, None);
            assert!(
                lines.contains(&"Undo: contextstream-mcp configure --active account".to_string()),
                "{lines:?}"
            );
        }
        // The lines `configure --active account` borrows say no undo.
        let lines = setting_lines(ActiveSetting::Projects, Some(ActiveSetting::Projects));
        assert!(!lines.iter().any(|line| line.starts_with("Undo:")));
    }

    #[test]
    fn account_takes_this_machines_setting_away_and_keeps_everything_else() {
        let machine = Machine::new();
        let app = machine.checkout("work/app");
        let path = machine.context.active_file_path().unwrap();

        // A machine with no setting of its own: nothing to take away, and no
        // file is made for it.
        assert_eq!(follow_account(&machine.context).unwrap(), (None, false));
        assert!(!path.exists());
        assert!(machine.audit().is_empty());

        // Its own setting, a folder turned off, and keys this version does
        // not know.
        set_setting(&machine.context, ActiveSetting::Projects).unwrap();
        turn_off(&machine.context, None, &app).unwrap();
        let mut raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw["synced_at"] = Value::from("2026-12-17T10:00:00Z");
        raw["folders"][0]["note"] = Value::from("client");
        std::fs::write(&path, raw.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        assert_eq!(
            follow_account(&machine.context).unwrap(),
            (Some(ActiveSetting::Projects), true)
        );
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(after.get("active").is_none(), "{after}");
        assert_eq!(after["synced_at"], "2026-12-17T10:00:00Z");
        assert_eq!(after["folders"][0]["path"], app.to_str().unwrap());
        assert_eq!(after["folders"][0]["state"], "off");
        assert_eq!(after["folders"][0]["note"], "client");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Recorded like every other change, with the file before it.
        let audit = machine.audit();
        let last = audit.last().unwrap();
        assert_eq!(last.command, "configure");
        assert_eq!(last.target.as_deref(), Some("account"));
        assert_eq!(last.previous["active"], "projects");
        assert!(last.current.get("active").is_none());
        // The setting is the default's now (no account's choice is known
        // here), and the folder turned off stays off.
        let other = machine.checkout("work/other");
        let decision = machine.state(&other);
        assert_eq!(decision.reason, ActiveReason::SettingEverywhere);
        assert_eq!(decision.setting_source, Some(SettingSource::Default));
        assert!(!decision.setting_explicit);
        assert_eq!(machine.state(&app).reason, ActiveReason::MachineList);

        // A second time: nothing to do.
        assert_eq!(follow_account(&machine.context).unwrap(), (None, false));
        assert_eq!(machine.audit().len(), audit.len());

        // A list that cannot be read is left as it is.
        machine.write("home/.contextstream/active.json", "{ nope");
        assert!(follow_account(&machine.context)
            .unwrap_err()
            .to_string()
            .contains("cannot be read"));
    }

    #[test]
    fn the_lines_of_account_say_whose_choice_it_is_now_and_how_to_undo_it() {
        use ActiveSetting::{Everywhere, Projects};
        let lines = follow_account_lines(Everywhere, Projects, Some(Projects));
        assert_eq!(
            lines[0],
            "This machine now follows your account's choice: ContextStream is on only in your projects."
        );
        assert!(lines.contains(&PROJECTS_STAY.to_string()), "{lines:?}");
        assert!(lines[1].starts_with("ContextStream is now on only in your projects"));
        assert_eq!(
            lines[lines.len() - 2],
            "Undo: contextstream-mcp configure --active everywhere"
        );
        assert_eq!(
            lines.last().unwrap(),
            "See a folder's state: contextstream-mcp where [path]"
        );
        // The same setting as before: only whose choice it is changed.
        let lines = follow_account_lines(Projects, Projects, Some(Projects));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(
            lines[1],
            "Undo: contextstream-mcp configure --active projects"
        );
        // No account's choice known: the default.
        let lines = follow_account_lines(Projects, Everywhere, None);
        assert_eq!(
            lines[0],
            "This machine now follows your account's choice. None is known here, so ContextStream is on everywhere, the default."
        );
        assert!(lines[1].starts_with("ContextStream is now on in every folder"));
        assert_eq!(
            already_following_line(None),
            "Already set: this machine follows your account's choice. None is known here, so ContextStream is on everywhere, the default."
        );
        assert_eq!(
            already_following_line(Some(Projects)),
            "Already set: this machine follows your account's choice, so ContextStream is on only in your projects."
        );
    }

    #[test]
    fn on_puts_back_what_off_took_out_and_leaves_a_file_changed_since() {
        use crate::setup::{ProjectRulesRemoval, RemovedProjectRules};
        let machine = Machine::new();
        let root = machine.dir("work/app");
        let agents = root.join("AGENTS.md");
        let claude = root.join(".claude/rules/contextstream.md");
        let copy = root.join(".git/contextstream-backups/AGENTS.md.bak");
        let with_block = "# Team notes\n\n<contextstream>\nrules\n</contextstream>\n";
        // As `off` left the folder: the block taken out of AGENTS.md, Claude
        // Code's file and setup's copy of AGENTS.md removed.
        std::fs::write(&agents, "# Team notes\n").unwrap();
        let removal = ProjectRulesRemoval {
            changes: vec![
                RemovedProjectRules {
                    path: agents.clone(),
                    before: Some(with_block.to_string()),
                    after: Some("# Team notes\n".to_string()),
                    backup: false,
                },
                RemovedProjectRules {
                    path: claude.clone(),
                    before: Some("<contextstream>\nrules\n</contextstream>\n".to_string()),
                    after: None,
                    backup: false,
                },
                RemovedProjectRules {
                    path: copy.clone(),
                    before: Some("# Team notes\n".to_string()),
                    after: None,
                    backup: true,
                },
            ],
            ..ProjectRulesRemoval::default()
        };
        remember_rules_turned_off(&machine.context, &root, &removal);
        let record = machine
            .base
            .join("home/.contextstream")
            .join(RULES_TURNED_OFF_FILE_NAME);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&record).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // The person wrote Claude Code's file again since: it is theirs.
        machine.write("work/app/.claude/rules/contextstream.md", "my own rules\n");

        let done = put_rules_back(&machine.context, &root);
        assert_eq!(done.put_back, vec![agents.clone()]);
        assert_eq!(done.changed_since, vec![claude.clone()]);
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!(std::fs::read_to_string(&agents).unwrap(), with_block);
        assert_eq!(std::fs::read_to_string(&claude).unwrap(), "my own rules\n");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "# Team notes\n");
        assert_eq!(
            rules_put_back_lines(&done, &[], &[]),
            vec![
                format!("Put ContextStream's rules back in {}", agents.display()),
                format!(
                    "Left {} as it is: it changed after ContextStream was turned off here. To write ContextStream's rules to it again: contextstream-mcp update-rules --scope project",
                    claude.display()
                ),
            ]
        );
        // What was kept for the folder is gone: a second `on` does nothing.
        assert!(!record.exists());
        assert_eq!(
            put_rules_back(&machine.context, &root),
            RulesPutBack::default()
        );
    }

    #[test]
    fn an_unreadable_list_stops_a_change_and_is_left_as_it_is() {
        let machine = Machine::new();
        let app = machine.checkout("work/app");
        machine.write("home/.contextstream/active.json", "{ nope");
        for error in [
            turn_off(&machine.context, None, &app).unwrap_err(),
            turn_on_locally(&machine.context, &app).unwrap_err(),
            set_setting(&machine.context, ActiveSetting::Projects).unwrap_err(),
        ] {
            assert!(error.to_string().contains("cannot be read"), "{error}");
        }
        assert_eq!(
            std::fs::read_to_string(machine.base.join("home/.contextstream/active.json")).unwrap(),
            "{ nope"
        );
        assert!(machine.audit().is_empty());
    }

    #[test]
    fn shell_words_are_quoted_when_they_need_it() {
        assert_eq!(shell_word("/home/ada/dev/app"), "/home/ada/dev/app");
        assert_eq!(shell_word("/home/ada/my app"), "'/home/ada/my app'");
        assert_eq!(shell_word("~/clients/**"), "'~/clients/**'");
        assert_eq!(shell_word("/a/it's"), "'/a/it'\\''s'");
    }

    /// `on --project-id` pins the folder to the project named: the
    /// background link check (and `link --fix`) leave it there, however well
    /// another project matches. Without the pin the same check moves it.
    #[test]
    fn a_project_named_with_on_stays_linked_whatever_the_background_check_prefers() {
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
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _home = Home(std::env::var_os("HOME"));
        std::env::set_var("HOME", &home);

        // A fork's checkouts. The team's project tracks the upstream
        // repository; the person's own project tracks the fork, has indexed
        // files and is recent: the link check prefers it by far.
        let checkout = |name: &str| {
            let root = base.join("code").join(name);
            std::fs::create_dir_all(&root).unwrap();
            for args in [
                &["init", "-q"][..],
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/ada/billing.git",
                ][..],
            ] {
                let status = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?}");
            }
            root
        };
        let now = chrono::Utc::now().to_rfc3339();
        let candidate =
            |name: &str, repository: &str, workspace: &str, team: bool| ProjectCandidate {
                project: serde_json::from_value(serde_json::json!({
                    "id": Uuid::new_v4(),
                    "name": name,
                    "repository_url": repository,
                    "file_count": 40,
                    "updated_at": now,
                }))
                .unwrap(),
                workspace: serde_json::from_value(serde_json::json!({
                    "id": Uuid::new_v4(),
                    "name": workspace,
                    "visibility": if team { "team" } else { "private" },
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                }))
                .unwrap(),
            };
        let team = candidate(
            "acme-billing",
            "https://github.com/acme/billing.git",
            "Acme",
            true,
        );
        let fork = candidate(
            "billing-fork",
            "git@github.com:ada/billing.git",
            "Ada",
            false,
        );
        let (team_id, fork_id) = (team.project.id, fork.project.id);
        let candidates = vec![team, fork];
        let linked_to = |root: &Path| {
            let raw = std::fs::read_to_string(root.join(".contextstream/config.json")).unwrap();
            serde_json::from_str::<Value>(&raw).unwrap()["project_id"]
                .as_str()
                .map(str::to_string)
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // `on --project-id <team>`.
        let billing = checkout("billing");
        let lines = runtime
            .block_on(link_to_project(&candidates, &billing, team_id, true))
            .unwrap();
        assert!(
            lines.contains(
                &"The background link check leaves this link as you chose it.".to_string()
            ),
            "{lines:?}"
        );
        assert!(
            lines.contains(&format!(
                "Warning: this folder's Git repository is github.com/ada/billing, and the project acme-billing tracks github.com/acme/billing. It is linked as you asked. Your project billing-fork tracks this folder's repository: contextstream-mcp on {} --project-id {fork_id}",
                billing.display()
            )),
            "{lines:?}"
        );
        assert_eq!(linked_to(&billing), Some(team_id.to_string()));

        // The background link check, then `link --fix`: the link stays as
        // chosen, and `link` says so.
        for mode in [RepairMode::Automatic, RepairMode::Confident] {
            let outcomes = runtime.block_on(audit_folders(
                &candidates,
                std::slice::from_ref(&billing),
                mode,
                None,
                "sync_bridge",
            ));
            assert!(outcomes[0].relinked_to.is_none(), "{mode:?}");
            assert!(outcomes[0].pinned, "{mode:?}");
            assert!(outcomes[0].linked_as_chosen(), "{mode:?}");
            assert_eq!(linked_to(&billing), Some(team_id.to_string()), "{mode:?}");
        }

        // The same link not pinned, as `on` without --project-id or
        // `link --project-id` without --pin leaves it: the background check
        // moves it to the project it prefers.
        let second = checkout("billing-second");
        let lines = runtime
            .block_on(link_to_project(&candidates, &second, team_id, false))
            .unwrap();
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("background link check")),
            "{lines:?}"
        );
        assert_eq!(linked_to(&second), Some(team_id.to_string()));
        let outcomes = runtime.block_on(audit_folders(
            &candidates,
            std::slice::from_ref(&second),
            RepairMode::Automatic,
            None,
            "sync_bridge",
        ));
        assert_eq!(
            outcomes[0]
                .relinked_to
                .as_ref()
                .map(|target| target.project_id),
            Some(fork_id)
        );
        assert_eq!(linked_to(&second), Some(fork_id.to_string()));

        // `on --project-id` with another project moves the pin.
        let lines = runtime
            .block_on(link_to_project(&candidates, &billing, fork_id, true))
            .unwrap();
        assert!(
            !lines.iter().any(|line| line.starts_with("Warning:")),
            "{lines:?}"
        );
        let pins: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".contextstream/link-pins.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            pins["folders"][billing.to_string_lossy().as_ref()],
            fork_id.to_string()
        );
        assert_eq!(linked_to(&billing), Some(fork_id.to_string()));
    }

    fn scored(name: &str, strong: bool, isolated: bool) -> ScoredProject {
        ScoredProject {
            project_id: Uuid::new_v4(),
            project_name: name.to_string(),
            workspace_id: Uuid::new_v4(),
            workspace_name: "Engineering".to_string(),
            score: 100,
            reasons: vec!["tracks the same repository".to_string()],
            strong_evidence: strong,
            isolated_workspace: isolated,
        }
    }

    fn outcome(
        verdict: Verdict,
        current: Option<&ScoredProject>,
        ranked: Vec<ScoredProject>,
    ) -> LinkOutcome {
        LinkOutcome {
            assessment: LinkAssessment {
                root: PathBuf::from("/work/app"),
                repository: None,
                current: current.map(|project| CurrentLink {
                    workspace_id: Some(project.workspace_id),
                    project_id: project.project_id,
                    verified: false,
                    source: "checkout_config",
                }),
                status: if current.is_some() {
                    LinkStatus::Unverified
                } else {
                    LinkStatus::Unlinked
                },
                verdict,
                ranked,
            },
            linked_project: None,
            pinned: false,
            relinked_to: None,
            error: None,
            named: false,
            check_disagrees: false,
        }
    }

    #[test]
    fn on_links_without_asking_only_when_the_repository_names_the_project() {
        let root = Path::new("/work/app");
        let strong = scored("app", true, false);
        assert_eq!(
            link_plan(
                &outcome(
                    Verdict::Confident {
                        best: strong.clone()
                    },
                    None,
                    vec![strong.clone()]
                ),
                root,
            ),
            LinkPlan::Link(strong.clone())
        );
        // A match on names, or in a benchmark workspace: ask.
        for best in [scored("app", false, false), scored("app", true, true)] {
            assert_eq!(
                link_plan(
                    &outcome(
                        Verdict::Confident { best: best.clone() },
                        None,
                        vec![best.clone()]
                    ),
                    root,
                ),
                LinkPlan::Ask(best)
            );
        }
        // Several fit: the exact command for each, and setup, which asks
        // for the name of a new one. `on` makes none beside them.
        let (first, second) = (scored("app", false, false), scored("app-old", false, false));
        let LinkPlan::Choose(lines) = link_plan(
            &outcome(
                Verdict::Ambiguous {
                    candidates: vec![first.clone(), second.clone()],
                },
                None,
                vec![first.clone(), second],
            ),
            root,
        ) else {
            panic!("expected the choice to be left to the person");
        };
        assert!(lines.iter().any(|line| line.contains(&format!(
            "contextstream-mcp on /work/app --project-id {}",
            first.project_id
        ))));
        assert_eq!(
            lines.last().unwrap(),
            "Or create a new project for it: contextstream-mcp setup --project-path /work/app"
        );
        assert!(
            !lines.iter().any(|line| line.contains("--yes")),
            "{lines:?}"
        );
        // None fits: a project is made for the folder.
        assert_eq!(
            link_plan(&outcome(Verdict::NoMatch, None, Vec::new()), root),
            LinkPlan::Create
        );
        // A link that lost its verification is established again.
        assert_eq!(
            link_plan(
                &outcome(Verdict::NoMatch, Some(&strong), vec![strong.clone()]),
                root,
            ),
            LinkPlan::Link(strong)
        );
    }

    fn workspace(name: &str) -> Workspace {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(),
            "name": name,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    /// The workspace of a project `on` makes: the one named, else the one
    /// this machine's setup chose, else the only one; with several and none
    /// known, the person's choice.
    #[test]
    fn a_new_project_goes_in_the_named_then_the_saved_then_the_only_workspace() {
        let (personal, team) = (workspace("Personal"), workspace("Team"));
        let both = || vec![personal.clone(), team.clone()];
        let known = |choice: NewProjectWorkspace| match choice {
            NewProjectWorkspace::Known(workspace) => Some(workspace.id),
            _ => None,
        };
        assert_eq!(
            known(new_project_workspace(
                Some(team.id),
                Some(personal.id),
                both()
            )),
            Some(team.id)
        );
        assert_eq!(
            known(new_project_workspace(None, Some(team.id), both())),
            Some(team.id)
        );
        assert_eq!(
            known(new_project_workspace(None, None, vec![personal.clone()])),
            Some(personal.id)
        );
        // A saved workspace the account cannot open is no choice.
        let NewProjectWorkspace::Choose(listed) =
            new_project_workspace(None, Some(Uuid::new_v4()), both())
        else {
            panic!("expected the person to choose");
        };
        assert_eq!(listed.len(), 2);
        let NewProjectWorkspace::Missing(why) =
            new_project_workspace(Some(Uuid::new_v4()), Some(personal.id), both())
        else {
            panic!("expected no workspace");
        };
        assert!(why.contains("is not one this account can open"), "{why}");
        assert!(matches!(
            new_project_workspace(None, None, Vec::new()),
            NewProjectWorkspace::Missing(_)
        ));
    }

    /// What `on` prints when it makes no project: the commands that make
    /// one (with `--yes`, which makes it) and the one that links one.
    #[test]
    fn without_a_question_on_says_how_to_make_the_project() {
        let root = Path::new("/work/my app");
        let (personal, team) = (workspace("Personal"), workspace("Team"));
        assert_eq!(
            create_lines(root, &NewProjectWorkspace::Known(personal.clone()), None),
            [
                "None of your projects matches this folder.".to_string(),
                "Create a project for it in Personal: contextstream-mcp on '/work/my app' --yes"
                    .to_string(),
                "Or link it to an existing one: contextstream-mcp on '/work/my app' --project-id <UUID>"
                    .to_string(),
            ]
        );
        assert!(create_lines(
            root,
            &NewProjectWorkspace::Known(team.clone()),
            Some(team.id)
        )[1]
        .ends_with(&format!("--yes --workspace-id {}", team.id)));
        let lines = create_lines(
            root,
            &NewProjectWorkspace::Choose(vec![personal.clone(), team.clone()]),
            None,
        );
        assert_eq!(
            lines[1],
            "Create a project for it in one of your workspaces:"
        );
        assert_eq!(
            lines[2],
            format!(
                "  contextstream-mcp on '/work/my app' --yes --workspace-id {}   # Personal",
                personal.id
            )
        );
        assert_eq!(
            lines[3],
            format!(
                "  contextstream-mcp on '/work/my app' --yes --workspace-id {}   # Team",
                team.id
            )
        );
        for lines in [
            create_lines(root, &NewProjectWorkspace::Known(personal), None),
            lines,
        ] {
            assert!(
                !lines.iter().any(|line| line.contains("first session")),
                "{lines:?}"
            );
        }
    }

    /// A project `on` made is linked as a project it found, not as one the
    /// person named: no pin. The background link check (and `link --fix`)
    /// keep the link, with the new project in the list of projects they read
    /// or not yet in it (a list read just before the project was made).
    #[test]
    fn the_background_check_keeps_the_link_to_a_project_on_made() {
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
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _home = Home(std::env::var_os("HOME"));
        std::env::set_var("HOME", &home);

        // A Git checkout with a remote, and a plain folder.
        let checkout = base.join("code").join("notes");
        std::fs::create_dir_all(&checkout).unwrap();
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "git@github.com:ada/notes.git"][..],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&checkout)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        let plain = base.join("code").join("plain");
        std::fs::create_dir_all(&plain).unwrap();

        let workspace: Workspace = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(),
            "name": "Ada",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        let candidate = |name: &str, repository: Option<&str>| ProjectCandidate {
            project: serde_json::from_value(serde_json::json!({
                "id": Uuid::new_v4(),
                "name": name,
                "repository_url": repository,
                "workspace_id": workspace.id,
            }))
            .unwrap(),
            workspace: workspace.clone(),
        };
        let other = candidate("billing", Some("https://github.com/ada/billing.git"));
        let linked_to = |root: &Path| {
            let raw = std::fs::read_to_string(root.join(".contextstream/config.json")).unwrap();
            serde_json::from_str::<Value>(&raw).unwrap()["project_id"]
                .as_str()
                .map(str::to_string)
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        for (folder, repository) in [
            (&checkout, Some("https://github.com/ada/notes.git")),
            (&plain, None),
        ] {
            let name = folder.file_name().unwrap().to_str().unwrap();
            let made = candidate(name, repository);
            let made_id = made.project.id;
            let before = vec![other.clone()];
            let after = vec![other.clone(), made];
            let lines = runtime
                .block_on(link_to_project(&after, folder, made_id, false))
                .unwrap();
            assert_eq!(
                lines,
                [format!(
                    "Linked {} to the project {name} in Ada ({made_id}). The link is recorded in ~/.contextstream/link-audit.json.",
                    folder.display()
                )]
            );
            assert!(!home.join(".contextstream/link-pins.json").exists());
            for candidates in [&after, &before] {
                for mode in [RepairMode::Automatic, RepairMode::Confident] {
                    let outcomes = runtime.block_on(audit_folders(
                        candidates,
                        std::slice::from_ref(folder),
                        mode,
                        None,
                        "sync_bridge",
                    ));
                    assert!(
                        outcomes[0].relinked_to.is_none(),
                        "{name} {mode:?} {}",
                        candidates.len()
                    );
                    assert_eq!(linked_to(folder), Some(made_id.to_string()), "{mode:?}");
                }
            }
        }
    }
}
