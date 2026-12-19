//! Whether ContextStream is on in a folder, and why.
//!
//! One function, [`resolve_active`], answers for the hooks, the local server,
//! the CLI and doctor. It reads a few small local files and never uses the
//! network or runs Git. The first rule that matches decides:
//!
//! 1. `CONTEXTSTREAM_ACTIVE` set to on or off.
//! 2. The checkout's own `.contextstream/config.json` says `"active": false`.
//!    `"active": true` there is ignored: a file a repository ships can turn
//!    ContextStream off, never on.
//! 3. This machine's list in `~/.contextstream/active.json`: the longest
//!    entry that covers the folder.
//! 4. The folder is linked to a project: on.
//! 5. The setting: `everywhere` is on, `projects` is off. It is this
//!    machine's own choice (`active` in its list); else the account's choice
//!    as this machine last saw it (`~/.contextstream/active-account.json`);
//!    else `everywhere`.
//!
//! The answer is for the checkout root, so a subfolder and its root agree.
//! `testing/on-off-by-folder/cases.json` holds the cases every implementation
//! must agree on (`tests/active_cases.rs` runs them).

use crate::auto_init::{exact_project_mapping, mapping_entry_paths};
use crate::checkout_identity::{
    checkout_repository_layout, safe_checkout_config_path, validate_checkout_binding,
    CheckoutIdentityError,
};
use mcp_client::json::parse_value_without_duplicate_keys;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Set to on or off, it decides for every folder the process works in.
pub const ACTIVE_ENV: &str = "CONTEXTSTREAM_ACTIVE";
/// The request header that carries the answer to the server. The
/// connect-time command sends it with the value `on`, `off` or `default`
/// (on only because this machine has never chosen).
pub use mcp_client::folder_active::ACTIVE_HEADER;
/// The machine's setting and list, in `~/.contextstream/`.
pub const ACTIVE_FILE_NAME: &str = "active.json";
/// The account's choice of the setting as this machine last saw it, in
/// `~/.contextstream/`. `contextstream-mcp` writes it after asking the API;
/// the rules only read it ([`read_account_file`]).
pub const ACCOUNT_FILE_NAME: &str = "active-account.json";
/// The `version` the account file is written with.
pub const ACCOUNT_FILE_VERSION: u32 = 1;

const ACTIVE_FILE_MAX_BYTES: u64 = 1024 * 1024;
const ACCOUNT_FILE_MAX_BYTES: u64 = 64 * 1024;
const CONFIG_FILE_MAX_BYTES: u64 = 1024 * 1024;

// ============================================================================
// Types
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveState {
    On,
    Off,
}

impl ActiveState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

/// The machine's setting: where ContextStream is on when nothing more
/// specific decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveSetting {
    /// On in every folder (the behaviour before the setting existed).
    Everywhere,
    /// On only in folders linked to a project.
    Projects,
}

impl ActiveSetting {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Everywhere => "everywhere",
            Self::Projects => "projects",
        }
    }
}

/// Whose choice the setting in effect is. The snake_case names are stable:
/// tools and other implementations compare them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingSource {
    /// This machine's own choice: `active` in its `active.json`.
    Machine,
    /// The account's choice as this machine last saw it
    /// ([`ACCOUNT_FILE_NAME`]): this machine has not chosen.
    Account,
    /// Neither: `everywhere`.
    Default,
}

impl SettingSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Machine => "machine",
            Self::Account => "account",
            Self::Default => "default",
        }
    }
}

/// The account's choice as this machine last saw it: what
/// [`ACCOUNT_FILE_NAME`] says. The rules only read it
/// ([`read_account_file`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AccountSetting {
    pub active: ActiveSetting,
    /// When it was read from the API (RFC 3339). Only shown, never compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
}

impl AccountSetting {
    /// The account file that keeps this choice:
    /// `{"version": 1, "active": …, "read_at": …}`.
    pub fn file_content(&self) -> Value {
        let mut file = serde_json::json!({
            "version": ACCOUNT_FILE_VERSION,
            "active": self.active,
        });
        if let Some(read_at) = &self.read_at {
            file["read_at"] = Value::String(read_at.clone());
        }
        file
    }
}

/// The account's choice in the text of the account file. `None` for any text
/// that does not state one: not JSON, not an object, `active` missing or not
/// `everywhere` or `projects`. Such a file counts as never read: this is a
/// copy of what the API said, so a broken copy is no reason for off.
/// `version` and every other key decide nothing, and a `read_at` that is not
/// text is left out.
pub fn parse_account_file(text: &str) -> Option<AccountSetting> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let active = match object.get("active")?.as_str()? {
        "everywhere" => ActiveSetting::Everywhere,
        "projects" => ActiveSetting::Projects,
        _ => return None,
    };
    Some(AccountSetting {
        active,
        read_at: object
            .get("read_at")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Read the account file at `path` ([`parse_account_file`]). `None` as well
/// when it is missing or cannot be read: never read, never off.
pub fn read_account_file(path: &Path) -> Option<AccountSetting> {
    let text = read_bounded(path, ACCOUNT_FILE_MAX_BYTES).ok()?;
    parse_account_file(&text)
}

/// Which rule decided. The snake_case names are stable: tools and other
/// implementations compare them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveReason {
    /// `CONTEXTSTREAM_ACTIVE` is set.
    Env,
    /// The checkout's `.contextstream/config.json` says `"active": false`.
    RepoFile,
    /// An entry of this machine's list covers the folder.
    MachineList,
    /// This machine's `active.json` exists but cannot be read, so its
    /// entries are unknown: off until it is fixed.
    ListUnreadable,
    /// The folder is linked to a project.
    LinkedProject,
    /// The setting is `everywhere` (or unset).
    SettingEverywhere,
    /// The setting is `projects` and the folder is not linked.
    SettingProjects,
}

impl ActiveReason {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::RepoFile => "repo_file",
            Self::MachineList => "machine_list",
            Self::ListUnreadable => "list_unreadable",
            Self::LinkedProject => "linked_project",
            Self::SettingEverywhere => "setting_everywhere",
            Self::SettingProjects => "setting_projects",
        }
    }
}

/// One entry of the machine's list: a folder (`path`) or a pattern (`glob`),
/// on or off. See the module documentation of the file format in
/// `testing/on-off-by-folder/README.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    pub state: ActiveState,
    /// Every other key of the entry (another program's note), kept as it is
    /// when the list is written again.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ActiveEntry {
    pub fn path(path: impl Into<String>, state: ActiveState) -> Self {
        Self {
            path: Some(path.into()),
            glob: None,
            state,
            extra: BTreeMap::new(),
        }
    }

    pub fn glob(glob: impl Into<String>, state: ActiveState) -> Self {
        Self {
            path: None,
            glob: Some(glob.into()),
            state,
            extra: BTreeMap::new(),
        }
    }

    /// The folder or pattern as written.
    pub fn target(&self) -> &str {
        self.path.as_deref().or(self.glob.as_deref()).unwrap_or("")
    }
}

fn default_version() -> u32 {
    1
}

/// `~/.contextstream/active.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveFile {
    #[serde(default = "default_version")]
    pub version: u32,
    /// This machine's own choice of the setting. Absent: it has not chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<ActiveSetting>,
    #[serde(default)]
    pub folders: Vec<ActiveEntry>,
    /// Every other top-level key, kept as it is when the file is written
    /// again: another program's or a later version's keys survive this
    /// one's `on`, `off` and `configure --active`. They decide nothing. An
    /// `account` key is one of them: the account's choice is kept in its own
    /// file ([`ACCOUNT_FILE_NAME`]).
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ActiveFile {
    /// The setting in effect and whose choice it is: this machine's own,
    /// else `account` (the account's choice as this machine last saw it),
    /// else `everywhere`.
    pub fn effective_setting(
        &self,
        account: Option<&AccountSetting>,
    ) -> (ActiveSetting, SettingSource) {
        match (self.active, account) {
            (Some(setting), _) => (setting, SettingSource::Machine),
            (None, Some(account)) => (account.active, SettingSource::Account),
            (None, None) => (ActiveSetting::Everywhere, SettingSource::Default),
        }
    }
}

impl Default for ActiveFile {
    fn default() -> Self {
        Self {
            version: default_version(),
            active: None,
            folders: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// How a folder is linked to a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkSource {
    /// A verified `.contextstream/config.json` at the root.
    LinkFile,
    /// The root is a Git worktree of a linked checkout.
    Worktree,
    /// A verified entry for the root in `~/.contextstream/mappings.json`.
    Mapping,
    /// The root has no checkout config, and the nearest folder above it
    /// that has one is linked: session start works in that folder's project.
    ParentFolder,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProjectLink {
    pub project_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub source: LinkSource,
    /// The folder that holds the link: the root, for a worktree the main
    /// checkout, or the linked folder the root is inside.
    pub linked_root: PathBuf,
}

/// What the files on disk say about a folder, before any rule is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderFacts {
    /// The checkout root the answer is for.
    pub root: PathBuf,
    /// The checkout config that says `"active": false`, when one does.
    pub repo_file_off: Option<PathBuf>,
    pub link: Option<ProjectLink>,
    /// The checkout config of the root (or, when the root has none, of the
    /// nearest folder above it), when it names a project and is not verified
    /// on this machine (so it is not a link).
    pub unverified_link: Option<PathBuf>,
}

/// The answer for a folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActiveDecision {
    pub state: ActiveState,
    pub reason: ActiveReason,
    /// The checkout root that was used.
    pub root: PathBuf,
    /// `reason = env`: the variable's value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_value: Option<String>,
    /// `reason = repo_file`: the config that says `"active": false`.
    /// `reason = list_unreadable`: the list that cannot be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// `reason = list_unreadable`: what is wrong with the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `reason = machine_list`: the entry that matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<ActiveEntry>,
    /// The project the folder is linked to, whichever rule decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<ProjectLink>,
    /// The `.contextstream/config.json` of the root (or, when the root has
    /// none, of the nearest folder above it), when it names a project and
    /// does not pass this machine's checks (another folder's file, a file
    /// that came with the repository, a missing fingerprint). The folder is
    /// not linked; `contextstream-mcp on` links it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unverified_link: Option<PathBuf>,
    /// The setting in effect. `None` (JSON `null`): not known, because this
    /// machine's `active.json` cannot be read (its own choice is unknown).
    pub setting: Option<ActiveSetting>,
    /// Whether this machine itself chose the setting (`setting_source` is
    /// `machine`). False when the account's choice or the default applies,
    /// and when the setting is not known.
    pub setting_explicit: bool,
    /// Whose choice `setting` is. `None` (JSON `null`) when it is not known.
    pub setting_source: Option<SettingSource>,
    /// The account's choice as this machine last saw it
    /// ([`ACCOUNT_FILE_NAME`]), whether or not it is the one in effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountSetting>,
}

impl ActiveDecision {
    pub const fn is_on(&self) -> bool {
        self.state.is_on()
    }
}

/// Where the process-level inputs come from. Tests and commands that must not
/// touch the real home folder pass their own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveContext {
    /// The value of [`ACTIVE_ENV`], when set.
    pub env_value: Option<String>,
    /// The home folder that holds `.contextstream/`.
    pub home: Option<PathBuf>,
}

impl ActiveContext {
    /// The process's environment and home folder.
    pub fn from_process() -> Self {
        Self {
            env_value: std::env::var(ACTIVE_ENV).ok(),
            home: dirs::home_dir(),
        }
    }

    pub fn contextstream_dir(&self) -> Option<PathBuf> {
        self.home.as_ref().map(|home| home.join(".contextstream"))
    }

    pub fn active_file_path(&self) -> Option<PathBuf> {
        self.contextstream_dir()
            .map(|dir| dir.join(ACTIVE_FILE_NAME))
    }

    pub fn account_file_path(&self) -> Option<PathBuf> {
        self.contextstream_dir()
            .map(|dir| dir.join(ACCOUNT_FILE_NAME))
    }

    /// The account's choice as this machine last saw it
    /// ([`read_account_file`]). Local files only.
    pub fn account_choice(&self) -> Option<AccountSetting> {
        self.account_file_path()
            .and_then(|path| read_account_file(&path))
    }

    /// The setting in effect on this machine and whose choice it is (rule
    /// 5). `Err` with what is wrong when this machine's list cannot be read:
    /// then its own choice, and so the setting, is not known. Local files
    /// only.
    pub fn effective_setting(&self) -> Result<(ActiveSetting, SettingSource), String> {
        let list = match self.active_file_path() {
            Some(path) => read_active_file(&path)?,
            None => ActiveFile::default(),
        };
        Ok(list.effective_setting(self.account_choice().as_ref()))
    }

    /// Whether this machine uses "off by folder": the setting in effect is
    /// `projects`, or this machine's list turns at least one folder or
    /// pattern off. Only then can a folder be off without anyone setting
    /// [`ACTIVE_ENV`] or a checkout's own file saying so. `Err` with what is
    /// wrong when the list cannot be read: then it is not known. Local files
    /// only.
    pub fn uses_off_by_folder(&self) -> Result<bool, String> {
        let list = match self.active_file_path() {
            Some(path) => read_active_file(&path)?,
            None => ActiveFile::default(),
        };
        let (setting, _) = list.effective_setting(self.account_choice().as_ref());
        Ok(setting == ActiveSetting::Projects
            || list
                .folders
                .iter()
                .any(|entry| entry.state == ActiveState::Off))
    }

    /// The home folder with its symbolic links resolved, in the form entries
    /// are compared in.
    pub fn normalized_home(&self) -> Option<NormalizedPath> {
        self.home
            .as_ref()
            .map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.clone()))
            .and_then(|home| NormalizedPath::from_path(&home))
    }
}

// ============================================================================
// The environment variable
// ============================================================================

/// Read a value of [`ACTIVE_ENV`]. Off takes the spellings
/// `CONTEXTSTREAM_HOOK_ENABLED` takes (`0`, `false`, `no`, `off`), on their
/// opposites (`1`, `true`, `yes`, `on`); case and surrounding spaces do not
/// matter. Anything else is not a decision and the next rule applies.
pub fn parse_active_env(raw: &str) -> Option<ActiveState> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => Some(ActiveState::Off),
        "1" | "true" | "yes" | "on" => Some(ActiveState::On),
        _ => None,
    }
}

// ============================================================================
// Paths and patterns
// ============================================================================

/// A path in the one form entries and folders are compared in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedPath {
    /// `/` for a POSIX path, a lower-case drive (`c:`) or `//` (a network
    /// share) for a Windows one.
    prefix: String,
    segments: Vec<String>,
}

impl NormalizedPath {
    /// Normalize `raw`. `\` is read as `/`; `~` and `~/…` expand to `home`;
    /// `.`, `..` and repeated separators are resolved as text; a Windows path
    /// (a drive letter or a network share) compares without regard to ASCII
    /// case. `None` for an empty or relative path, which matches nothing.
    pub fn parse(raw: &str, home: Option<&NormalizedPath>) -> Option<Self> {
        let mut text = raw.trim().replace('\\', "/");
        if text.is_empty() {
            return None;
        }
        // Windows verbatim paths, as `canonicalize` returns them.
        if let Some(rest) = text.strip_prefix("//?/UNC/") {
            text = format!("//{rest}");
        } else if let Some(rest) = text.strip_prefix("//?/") {
            text = rest.to_string();
        }

        let (mut normalized, rest, windows) = if text == "~" || text.starts_with("~/") {
            let home = home?.clone();
            let windows = home.prefix != "/";
            (home, text[1..].to_string(), windows)
        } else {
            let bytes = text.as_bytes();
            let drive = bytes.len() >= 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes.len() == 2 || bytes[2] == b'/');
            if drive {
                (
                    Self {
                        prefix: text[..2].to_ascii_lowercase(),
                        segments: Vec::new(),
                    },
                    text[2..].to_string(),
                    true,
                )
            } else if let Some(rest) = text.strip_prefix("//") {
                (
                    Self {
                        prefix: "//".to_string(),
                        segments: Vec::new(),
                    },
                    rest.to_string(),
                    true,
                )
            } else if text.starts_with('/') {
                (
                    Self {
                        prefix: "/".to_string(),
                        segments: Vec::new(),
                    },
                    text,
                    false,
                )
            } else {
                return None;
            }
        };

        for segment in rest.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    normalized.segments.pop();
                }
                segment if windows => normalized.segments.push(segment.to_ascii_lowercase()),
                segment => normalized.segments.push(segment.to_string()),
            }
        }
        Some(normalized)
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        Self::parse(&path.to_string_lossy(), None)
    }

    /// The path as text, with `/` between segments.
    pub fn display(&self) -> String {
        let joined = self.segments.join("/");
        match self.prefix.as_str() {
            "/" | "//" => format!("{}{joined}", self.prefix),
            drive => format!("{drive}/{joined}"),
        }
    }

    fn is_pattern(&self) -> bool {
        self.segments
            .iter()
            .any(|segment| segment.contains(['*', '?']))
    }

    fn is_same_or_above(&self, other: &NormalizedPath) -> bool {
        self.prefix == other.prefix && other.segments.starts_with(&self.segments)
    }
}

/// Whether `text` is a pattern (`*`, `**` or `?`) and not a plain path.
pub fn has_glob_characters(text: &str) -> bool {
    text.contains(['*', '?'])
}

fn segment_matches(pattern: &str, segment: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let segment: Vec<char> = segment.chars().collect();
    let (mut p, mut s) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while s < segment.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == segment[s]) {
            p += 1;
            s += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, s));
            p += 1;
        } else if let Some((star_p, star_s)) = star {
            p = star_p + 1;
            s = star_s + 1;
            star = Some((star_p, star_s + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

fn segments_match(pattern: &[String], segments: &[String]) -> bool {
    match pattern.split_first() {
        None => segments.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=segments.len()).any(|skipped| segments_match(rest, &segments[skipped..]))
        }
        Some((first, rest)) => segments.split_first().is_some_and(|(segment, remaining)| {
            segment_matches(first, segment) && segments_match(rest, remaining)
        }),
    }
}

/// How many segments of `root` a path entry covers, when it covers `root`.
/// An entry covers its folder and everything under it, except an entry for
/// the home folder or a folder above it (or the filesystem root): that one
/// covers only the folder itself, so it never reaches every project.
fn path_entry_depth(
    entry: &NormalizedPath,
    root: &NormalizedPath,
    home: Option<&NormalizedPath>,
) -> Option<usize> {
    if !entry.is_same_or_above(root) {
        return None;
    }
    let depth = entry.segments.len();
    if depth == root.segments.len() {
        return Some(depth);
    }
    let too_wide =
        entry.segments.is_empty() || home.is_some_and(|home| entry.is_same_or_above(home));
    (!too_wide).then_some(depth)
}

/// How many segments of `root` a pattern covers: the shortest leading part
/// of `root` the whole pattern matches (the folder the pattern names, with
/// everything under it).
fn glob_entry_depth(pattern: &NormalizedPath, root: &NormalizedPath) -> Option<usize> {
    if pattern.prefix != root.prefix {
        return None;
    }
    (0..=root.segments.len())
        .find(|depth| segments_match(&pattern.segments, &root.segments[..*depth]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    Glob,
    Path,
}

fn entry_shape(
    entry: &ActiveEntry,
    home: Option<&NormalizedPath>,
) -> Option<(EntryKind, NormalizedPath)> {
    match (&entry.path, &entry.glob) {
        (Some(path), None) => Some((EntryKind::Path, NormalizedPath::parse(path, home)?)),
        (None, Some(glob)) => {
            let pattern = NormalizedPath::parse(glob, home)?;
            // A pattern without wildcards names one folder: the same as a path.
            if pattern.is_pattern() {
                Some((EntryKind::Glob, pattern))
            } else {
                Some((EntryKind::Path, pattern))
            }
        }
        // Neither or both: not an entry this version understands.
        _ => None,
    }
}

/// The entry's folder with its symbolic links resolved, when that differs
/// from the text: for a pattern, the part before its first wildcard.
fn resolved_on_disk(shape: &NormalizedPath) -> Option<NormalizedPath> {
    let literal = shape
        .segments
        .iter()
        .position(|segment| segment.contains(['*', '?']))
        .unwrap_or(shape.segments.len());
    let literal_part = NormalizedPath {
        prefix: shape.prefix.clone(),
        segments: shape.segments[..literal].to_vec(),
    };
    let canonical = std::fs::canonicalize(literal_part.display()).ok()?;
    let mut resolved = NormalizedPath::from_path(&canonical)?;
    if resolved == literal_part {
        return None;
    }
    resolved
        .segments
        .extend(shape.segments[literal..].iter().cloned());
    Some(resolved)
}

/// The entry of `entries` that decides for `root`: the one that covers the
/// most of it. At the same length a path beats a pattern, then off beats on,
/// then the earlier entry wins.
///
/// `follow_links` also compares each entry with its symbolic links resolved
/// (it reads the disk); without it the comparison is on the text alone.
pub fn match_entries<'a>(
    entries: &'a [ActiveEntry],
    root: &NormalizedPath,
    home: Option<&NormalizedPath>,
    follow_links: bool,
) -> Option<&'a ActiveEntry> {
    let mut best: Option<((usize, bool, bool), &ActiveEntry)> = None;
    for entry in entries {
        let Some((kind, shape)) = entry_shape(entry, home) else {
            continue;
        };
        let depth_of = |shape: &NormalizedPath| match kind {
            EntryKind::Path => path_entry_depth(shape, root, home),
            EntryKind::Glob => glob_entry_depth(shape, root),
        };
        let depth = depth_of(&shape).or_else(|| {
            follow_links
                .then(|| resolved_on_disk(&shape))
                .flatten()
                .and_then(|resolved| depth_of(&resolved))
        });
        let Some(depth) = depth else {
            continue;
        };
        let rank = (
            depth,
            kind == EntryKind::Path,
            entry.state == ActiveState::Off,
        );
        if best.is_none_or(|(best_rank, _)| rank > best_rank) {
            best = Some((rank, entry));
        }
    }
    best.map(|(_, entry)| entry)
}

// ============================================================================
// The rules
// ============================================================================

/// Apply the rules to facts already gathered. No disk access unless
/// `follow_links` is set (see [`match_entries`]).
///
/// `list` is the machine's `active.json` (`Err` with what is wrong when it
/// exists and cannot be read) and `list_path` where it is, for the report.
/// `account` is the account's choice as this machine last saw it (`None`
/// when its file is missing or cannot be read: never read).
pub fn decide(
    env_value: Option<&str>,
    facts: &FolderFacts,
    list: &Result<ActiveFile, String>,
    list_path: Option<&Path>,
    account: Option<&AccountSetting>,
    home: Option<&NormalizedPath>,
    follow_links: bool,
) -> ActiveDecision {
    // Not known when the list cannot be read (this machine's own choice is
    // in it): rule 3 then answers off, and an earlier rule that answers
    // first must not report a setting either.
    let effective = list
        .as_ref()
        .ok()
        .map(|file| file.effective_setting(account));
    let mut decision = ActiveDecision {
        state: ActiveState::On,
        reason: ActiveReason::SettingEverywhere,
        root: facts.root.clone(),
        env_value: None,
        file: None,
        error: None,
        entry: None,
        link: facts.link.clone(),
        unverified_link: facts.unverified_link.clone(),
        setting: effective.map(|(setting, _)| setting),
        setting_explicit: matches!(effective, Some((_, SettingSource::Machine))),
        setting_source: effective.map(|(_, source)| source),
        account: account.cloned(),
    };

    // 1. The environment.
    if let Some((raw, state)) =
        env_value.and_then(|raw| parse_active_env(raw).map(|state| (raw, state)))
    {
        decision.state = state;
        decision.reason = ActiveReason::Env;
        decision.env_value = Some(raw.trim().to_string());
        return decision;
    }

    // 2. The checkout's own file: off only.
    if let Some(file) = &facts.repo_file_off {
        decision.state = ActiveState::Off;
        decision.reason = ActiveReason::RepoFile;
        decision.file = Some(file.clone());
        return decision;
    }

    // 3. This machine's list.
    match list {
        Err(error) => {
            decision.state = ActiveState::Off;
            decision.reason = ActiveReason::ListUnreadable;
            decision.file = list_path.map(Path::to_path_buf);
            decision.error = Some(error.clone());
            return decision;
        }
        Ok(file) => {
            let matched = NormalizedPath::from_path(&facts.root)
                .and_then(|root| match_entries(&file.folders, &root, home, follow_links));
            if let Some(entry) = matched {
                decision.state = entry.state;
                decision.reason = ActiveReason::MachineList;
                decision.entry = Some(entry.clone());
                return decision;
            }
        }
    }

    // 4. A linked project.
    if facts.link.is_some() {
        decision.state = ActiveState::On;
        decision.reason = ActiveReason::LinkedProject;
        return decision;
    }

    // 5. The setting: this machine's choice, else the account's as last
    // seen, else `everywhere`. (An unreadable file was answered by rule 3.)
    match decision.setting.unwrap_or(ActiveSetting::Everywhere) {
        ActiveSetting::Everywhere => {
            decision.state = ActiveState::On;
            decision.reason = ActiveReason::SettingEverywhere;
        }
        ActiveSetting::Projects => {
            decision.state = ActiveState::Off;
            decision.reason = ActiveReason::SettingProjects;
        }
    }
    decision
}

// ============================================================================
// Reading the disk
// ============================================================================

fn read_bounded(path: &Path, limit: u64) -> std::io::Result<String> {
    use std::io::Read;
    // A regular file only. Opening a named pipe waits for a writer that may
    // never come, and this answer is asked for on every hook and request.
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "it is not a regular file",
        ));
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the file is too large",
        ));
    }
    Ok(text)
}

/// Read the machine's `active.json`. A missing or empty file is the default
/// (no setting, no entries). `Err` says what is wrong with a file that is
/// there and cannot be understood.
pub fn read_active_file(path: &Path) -> Result<ActiveFile, String> {
    let text = match read_bounded(path, ACTIVE_FILE_MAX_BYTES) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ActiveFile::default())
        }
        Err(error) => return Err(error.to_string()),
    };
    if text.trim().is_empty() {
        return Ok(ActiveFile::default());
    }
    let value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    if !value.is_object() {
        return Err("it is not a JSON object".to_string());
    }
    serde_json::from_value(value).map_err(|error| error.to_string())
}

fn read_json(path: &Path) -> Option<Value> {
    let text = read_bounded(path, CONFIG_FILE_MAX_BYTES).ok()?;
    parse_value_without_duplicate_keys(&text).ok()
}

/// The entries of `~/.contextstream/mappings.json`.
fn read_mappings(context: &ActiveContext) -> Vec<Value> {
    let Some(path) = context
        .contextstream_dir()
        .map(|dir| dir.join("mappings.json"))
    else {
        return Vec::new();
    };
    let Some(parsed) = read_json(&path) else {
        return Vec::new();
    };
    parsed
        .get("mappings")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .cloned()
        .unwrap_or_default()
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn has_config_file(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".contextstream").join("config.json"))
        .is_ok_and(|metadata| metadata.is_file())
}

/// The project `dir` itself is linked to. A checkout config, when there is
/// one, decides alone and must pass the same checks as everywhere else (this
/// exact folder, a project, and the repository fingerprint kept in `.git`, or
/// the folder's own for a folder without Git); a file copied or cloned from
/// elsewhere does not. Without a config, a verified entry for exactly this
/// folder in `mappings.json` counts.
fn link_at(dir: &Path, mappings: &[Value]) -> Option<ProjectLink> {
    match safe_checkout_config_path(dir, false) {
        Ok(config_path) => {
            let config = read_json(&config_path)?;
            let project_id = config
                .get("project_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw.trim()).ok())?;
            let binding = validate_checkout_binding(dir, None, project_id).ok()?;
            Some(ProjectLink {
                project_id,
                workspace_id: Some(binding.workspace_id),
                project_name: config
                    .get("project_name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                source: LinkSource::LinkFile,
                linked_root: dir.to_path_buf(),
            })
        }
        Err(CheckoutIdentityError::MissingLocalConfig(_)) => {
            let mapping = exact_project_mapping(mappings, &dir.to_string_lossy())?;
            Some(ProjectLink {
                project_id: mapping.project_id?,
                workspace_id: Some(mapping.workspace_id),
                project_name: mapping.project_name,
                source: LinkSource::Mapping,
                linked_root: dir.to_path_buf(),
            })
        }
        // A symbolic link or another unreadable state: not a link.
        Err(_) => None,
    }
}

/// `dir`'s checkout config, when it names a project and is not a link (see
/// [`link_at`]).
fn unverified_link_at(dir: &Path) -> Option<PathBuf> {
    let config_path = safe_checkout_config_path(dir, false).ok()?;
    let project_id = read_json(&config_path)?
        .get("project_id")
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())?;
    validate_checkout_binding(dir, None, project_id)
        .is_err()
        .then_some(config_path)
}

fn config_says_off(dir: &Path) -> Option<PathBuf> {
    let path = dir.join(".contextstream").join("config.json");
    let config = read_json(&path)?;
    (config.get("active") == Some(&Value::Bool(false))).then_some(path)
}

/// Gather what the disk says about `folder`: its checkout root, whether the
/// checkout's own file turns ContextStream off, and its link.
///
/// The root is found the way `link` finds it, without running Git: inside a
/// Git checkout, the nearest folder from `folder` up to the repository root
/// that has a checkout config or a mapping of its own (a linked sub-package),
/// else the repository root. Outside Git, the nearest such folder below the
/// home folder, else `folder` itself.
pub fn gather_folder_facts(folder: &Path, context: &ActiveContext) -> FolderFacts {
    let start = std::fs::canonicalize(folder).unwrap_or_else(|_| absolute(folder));
    let start = if start.is_file() {
        start.parent().map(Path::to_path_buf).unwrap_or(start)
    } else {
        start
    };
    let home = context
        .home
        .as_ref()
        .map(|home| std::fs::canonicalize(home).unwrap_or_else(|_| home.clone()));
    let is_home_or_top = |dir: &Path| dir.parent().is_none() || home.as_deref() == Some(dir);

    let mappings = read_mappings(context);
    let mapped: Vec<NormalizedPath> = mapping_entry_paths(&mappings)
        .iter()
        .filter_map(|path| NormalizedPath::parse(path, None))
        .collect();
    let has_marker = |dir: &Path| {
        has_config_file(dir)
            || NormalizedPath::from_path(dir).is_some_and(|dir| mapped.contains(&dir))
    };

    // A repository whose root is the home folder (dotfiles kept in Git) or the
    // filesystem root holds every folder of the machine. It is not a
    // checkout: with it as the root, `off` in one loose folder would be off
    // in all of them. Folders under it are found as outside Git.
    let layout =
        checkout_repository_layout(&start).filter(|repo| !is_home_or_top(&repo.repository_root));
    let boundary = layout.as_ref().map(|repo| repo.repository_root.as_path());
    let mut marked: Option<PathBuf> = None;
    let mut current = Some(start.as_path());
    while let Some(dir) = current {
        if is_home_or_top(dir) || boundary.is_some_and(|boundary| !dir.starts_with(boundary)) {
            break;
        }
        if has_marker(dir) {
            marked = Some(dir.to_path_buf());
            break;
        }
        if boundary == Some(dir) {
            break;
        }
        current = dir.parent();
    }
    let root = marked
        .or_else(|| boundary.map(Path::to_path_buf))
        .unwrap_or_else(|| start.clone());

    // The folders whose files speak for this root: the root, the repository
    // root above a linked sub-package, and for a Git worktree the main
    // checkout it belongs to.
    let mut holders: Vec<&Path> = vec![root.as_path()];
    if let Some(repo) = &layout {
        for dir in [
            Some(repo.repository_root.as_path()),
            repo.main_checkout.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !holders.contains(&dir) {
                holders.push(dir);
            }
        }
    }
    // The home folder's `.contextstream` is this machine's own state, never a
    // checkout's.
    holders.retain(|dir| !is_home_or_top(dir));

    // Session start takes the nearest checkout config above a folder as its
    // scope, past a repository root and up to (not including) the home
    // folder. So for a root without a config of its own, the nearest folder
    // above it that has one speaks for it too, and decides alone.
    let scope_parent: Option<PathBuf> = if is_home_or_top(&root) || has_config_file(&root) {
        None
    } else {
        root.ancestors()
            .skip(1)
            .take_while(|dir| !is_home_or_top(dir))
            .find(|dir| has_config_file(dir))
            .map(Path::to_path_buf)
    };

    let repo_file_off = holders
        .iter()
        .find_map(|dir| config_says_off(dir))
        .or_else(|| scope_parent.as_deref().and_then(config_says_off));

    let main_checkout = layout
        .as_ref()
        .and_then(|repo| repo.main_checkout.as_deref())
        .filter(|main| *main != root.as_path() && !is_home_or_top(main));
    let link = if is_home_or_top(&root) {
        None
    } else {
        link_at(&root, &mappings)
            .or_else(|| {
                // Only a whole worktree inherits: a sub-package is linked itself
                // or not at all.
                let whole_checkout = boundary == Some(root.as_path());
                main_checkout
                    .filter(|_| whole_checkout)
                    .and_then(|main| link_at(main, &mappings))
                    .map(|link| ProjectLink {
                        source: LinkSource::Worktree,
                        ..link
                    })
            })
            // A mapping counts only for exactly the root, never for a parent.
            .or_else(|| {
                scope_parent
                    .as_deref()
                    .and_then(|parent| link_at(parent, &[]))
                    .map(|link| ProjectLink {
                        source: LinkSource::ParentFolder,
                        ..link
                    })
            })
    };

    let unverified_link = if link.is_none() && !is_home_or_top(&root) {
        unverified_link_at(&root).or_else(|| scope_parent.as_deref().and_then(unverified_link_at))
    } else {
        None
    };

    FolderFacts {
        root,
        repo_file_off,
        link,
        unverified_link,
    }
}

/// Whether ContextStream is on in `folder`, from the process's environment
/// and home folder. Local files only: no network, no Git process.
pub fn resolve_active(folder: impl AsRef<Path>) -> ActiveDecision {
    resolve_active_in(folder.as_ref(), &ActiveContext::from_process())
}

/// [`resolve_active`] with the environment value and home folder given.
pub fn resolve_active_in(folder: &Path, context: &ActiveContext) -> ActiveDecision {
    if mcp_client::local_files_denied() {
        // A hosted gateway cannot read the caller's disk: only the
        // environment can decide there.
        let facts = FolderFacts {
            root: absolute(folder),
            repo_file_off: None,
            link: None,
            unverified_link: None,
        };
        return decide(
            context.env_value.as_deref(),
            &facts,
            &Ok(ActiveFile::default()),
            None,
            None,
            None,
            false,
        );
    }
    let facts = gather_folder_facts(folder, context);
    let list_path = context.active_file_path();
    let list = match &list_path {
        Some(path) => read_active_file(path),
        None => Ok(ActiveFile::default()),
    };
    let account = context.account_choice();
    let home = context.normalized_home();
    decide(
        context.env_value.as_deref(),
        &facts,
        &list,
        list_path.as_deref(),
        account.as_ref(),
        home.as_ref(),
        true,
    )
}

// ============================================================================
// Changing the list
// ============================================================================

fn same_target(
    entry: &ActiveEntry,
    kind: EntryKind,
    target: &NormalizedPath,
    home: Option<&NormalizedPath>,
) -> bool {
    entry_shape(entry, home).is_some_and(|(entry_kind, shape)| {
        entry_kind == kind
            && (shape == *target
                || (kind == EntryKind::Path
                    && resolved_on_disk(&shape).is_some_and(|resolved| resolved == *target)))
    })
}

/// Put `entry` in the list in place of any entry for the same folder or
/// pattern. The keys another program kept on the entry it replaces (a note)
/// stay with it. Returns whether the list changed.
pub fn set_entry(
    file: &mut ActiveFile,
    mut entry: ActiveEntry,
    home: Option<&NormalizedPath>,
) -> bool {
    let Some((kind, target)) = entry_shape(&entry, home) else {
        return false;
    };
    let before = file.folders.clone();
    if entry.extra.is_empty() {
        if let Some(replaced) = file
            .folders
            .iter()
            .find(|existing| same_target(existing, kind, &target, home))
        {
            entry.extra = replaced.extra.clone();
        }
    }
    file.folders
        .retain(|existing| !same_target(existing, kind, &target, home));
    file.folders.push(entry);
    file.folders != before
}

/// Make the list say on for `root`: remove its own off entry, and when a
/// wider off entry (a parent folder or a pattern) still covers it, add an on
/// entry for `root` alone so the wider entry keeps covering the rest.
/// Returns whether the list changed.
pub fn turn_on_in_list(file: &mut ActiveFile, root: &Path, home: Option<&NormalizedPath>) -> bool {
    let Some(target) = NormalizedPath::from_path(root) else {
        return false;
    };
    let before = file.folders.clone();
    remove_own_off_entry(file, root, home);
    let still_off = match_entries(&file.folders, &target, home, true)
        .is_some_and(|entry| entry.state == ActiveState::Off);
    if still_off {
        file.folders.push(ActiveEntry::path(
            root.to_string_lossy().to_string(),
            ActiveState::On,
        ));
    }
    file.folders != before
}

/// Whether the list has an off entry for `root` itself: not a parent
/// folder's, nor a pattern's.
pub fn has_own_off_entry(file: &ActiveFile, root: &Path, home: Option<&NormalizedPath>) -> bool {
    NormalizedPath::from_path(root).is_some_and(|target| {
        file.folders.iter().any(|entry| {
            entry.state == ActiveState::Off && same_target(entry, EntryKind::Path, &target, home)
        })
    })
}

/// Remove the off entry for `root` itself, and nothing else: no on entry is
/// added where a wider entry still covers it. Returns whether the list
/// changed.
pub fn remove_own_off_entry(
    file: &mut ActiveFile,
    root: &Path,
    home: Option<&NormalizedPath>,
) -> bool {
    let Some(target) = NormalizedPath::from_path(root) else {
        return false;
    };
    let before = file.folders.len();
    file.folders.retain(|entry| {
        !(entry.state == ActiveState::Off && same_target(entry, EntryKind::Path, &target, home))
    });
    file.folders.len() != before
}

/// Remove the entries written exactly as the pattern `glob`. Returns whether
/// the list changed.
pub fn remove_glob_entries(
    file: &mut ActiveFile,
    glob: &str,
    home: Option<&NormalizedPath>,
) -> bool {
    let Some(target) = NormalizedPath::parse(glob, home) else {
        return false;
    };
    let before = file.folders.len();
    file.folders
        .retain(|entry| !same_target(entry, EntryKind::Glob, &target, home));
    file.folders.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(path: &str) -> NormalizedPath {
        NormalizedPath::parse(path, None).unwrap()
    }

    fn pick(entries: &[ActiveEntry], root: &str, home: Option<&str>) -> Option<String> {
        let home = home.map(norm);
        match_entries(entries, &norm(root), home.as_ref(), false)
            .map(|entry| format!("{}={}", entry.target(), entry.state.as_str()))
    }

    #[test]
    fn the_environment_value_takes_the_hook_switch_spellings() {
        for off in ["0", "false", "no", "off", " OFF ", "False"] {
            assert_eq!(parse_active_env(off), Some(ActiveState::Off), "{off}");
        }
        for on in ["1", "true", "yes", "on", " On "] {
            assert_eq!(parse_active_env(on), Some(ActiveState::On), "{on}");
        }
        for neither in ["", "  ", "maybe", "2", "projects"] {
            assert_eq!(parse_active_env(neither), None, "{neither}");
        }
    }

    #[test]
    fn paths_normalize_to_one_form() {
        assert_eq!(norm("/a//b/./c/../d/").display(), "/a/b/d");
        assert_eq!(norm(r"C:\Users\Ada\Dev").display(), "c:/users/ada/dev");
        assert_eq!(norm(r"\\?\C:\Users\Ada").display(), "c:/users/ada");
        assert_eq!(norm(r"\\server\Share\x").display(), "//server/share/x");
        assert_eq!(norm(r"\\?\UNC\server\share").display(), "//server/share");
        assert_eq!(norm("/").display(), "/");
        assert!(NormalizedPath::parse("relative/path", None).is_none());
        assert!(NormalizedPath::parse("", None).is_none());
        assert!(NormalizedPath::parse("~/x", None).is_none());
        let home = norm("/home/ada");
        assert_eq!(
            NormalizedPath::parse("~/dev", Some(&home))
                .unwrap()
                .display(),
            "/home/ada/dev"
        );
        assert_eq!(NormalizedPath::parse("~", Some(&home)).unwrap(), home);
    }

    #[test]
    fn segments_match_wildcards() {
        assert!(segment_matches("*", "anything"));
        assert!(segment_matches("client-*", "client-acme"));
        assert!(segment_matches("a?c", "abc"));
        assert!(!segment_matches("a?c", "ac"));
        assert!(segment_matches("*-tmp-*", "x-tmp-1"));
        assert!(!segment_matches("client-*", "clients"));
        assert!(segment_matches("**x", "abcx"));
    }

    #[test]
    fn an_entry_covers_its_folder_and_everything_under_it() {
        let entries = [ActiveEntry::path("/work/clients", ActiveState::Off)];
        assert!(pick(&entries, "/work/clients", None).is_some());
        assert!(pick(&entries, "/work/clients/acme/app", None).is_some());
        assert!(pick(&entries, "/work/clients-old", None).is_none());
        assert!(pick(&entries, "/work", None).is_none());
    }

    #[test]
    fn the_longest_match_wins_and_ties_break_the_same_way_every_time() {
        let entries = [
            ActiveEntry::path("/work", ActiveState::Off),
            ActiveEntry::path("/work/app", ActiveState::On),
            ActiveEntry::glob("/work/*", ActiveState::Off),
            ActiveEntry::glob("/work/**", ActiveState::Off),
        ];
        // The path for the folder beats the pattern of the same length.
        assert_eq!(
            pick(&entries, "/work/app/src", None).as_deref(),
            Some("/work/app=on")
        );
        assert_eq!(
            pick(&entries, "/work/other", None).as_deref(),
            Some("/work/*=off")
        );
        // Off beats on for the same folder.
        let same = [
            ActiveEntry::path("/work/app", ActiveState::On),
            ActiveEntry::path("/work/app", ActiveState::Off),
        ];
        assert_eq!(
            pick(&same, "/work/app", None).as_deref(),
            Some("/work/app=off")
        );
    }

    #[test]
    fn a_home_entry_does_not_reach_every_project_unless_a_pattern_says_so() {
        let home = Some("/home/ada");
        for wide in ["/home/ada", "~", "/home", "/", "~/"] {
            let entries = [ActiveEntry::path(wide, ActiveState::Off)];
            assert!(
                pick(&entries, "/home/ada/dev/app", home).is_none(),
                "{wide}"
            );
        }
        // The home folder itself is covered by its own entry.
        let entries = [ActiveEntry::path("~", ActiveState::Off)];
        assert!(pick(&entries, "/home/ada", home).is_some());
        // A pattern without wildcards is a path.
        let entries = [ActiveEntry::glob("/home/ada", ActiveState::Off)];
        assert!(pick(&entries, "/home/ada/dev/app", home).is_none());
        // A pattern that says so reaches them.
        for pattern in ["~/**", "/home/ada/*", "~/dev/*"] {
            let entries = [ActiveEntry::glob(pattern, ActiveState::Off)];
            assert!(
                pick(&entries, "/home/ada/dev/app", home).is_some(),
                "{pattern}"
            );
        }
        // Without a known home folder the filesystem root still covers only
        // itself.
        let entries = [ActiveEntry::path("/", ActiveState::Off)];
        assert!(pick(&entries, "/srv/app", None).is_none());
    }

    #[test]
    fn windows_paths_compare_without_case_and_with_either_separator() {
        let entries = [
            ActiveEntry::path(r"C:\Users\Ada\Clients", ActiveState::Off),
            ActiveEntry::glob(r"D:\scratch\*", ActiveState::Off),
        ];
        let home = Some(r"C:\Users\Ada");
        assert!(pick(&entries, r"c:\users\ada\clients\acme", home).is_some());
        assert!(pick(&entries, "C:/Users/Ada/Clients", home).is_some());
        assert!(pick(&entries, r"\\?\C:\Users\Ada\Clients\x", home).is_some());
        assert!(pick(&entries, r"C:\Users\Ada\dev", home).is_none());
        assert!(pick(&entries, r"d:\Scratch\Try1\src", home).is_some());
        assert!(pick(&entries, r"E:\Users\Ada\Clients", home).is_none());
        let wide = [ActiveEntry::path(r"C:\Users\Ada", ActiveState::Off)];
        assert!(pick(&wide, r"C:\Users\Ada\dev\app", home).is_none());
    }

    #[test]
    fn an_entry_with_neither_or_both_targets_is_ignored() {
        let entries = [
            ActiveEntry {
                path: None,
                glob: None,
                state: ActiveState::Off,
                extra: BTreeMap::new(),
            },
            ActiveEntry {
                path: Some("/work/app".to_string()),
                glob: Some("/work/*".to_string()),
                state: ActiveState::Off,
                extra: BTreeMap::new(),
            },
            ActiveEntry::path("relative", ActiveState::Off),
        ];
        assert!(pick(&entries, "/work/app", None).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_in_place_of_the_list_is_not_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.json");
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        if !made.is_ok_and(|status| status.success()) {
            // No `mkfifo` on this machine: nothing to check here.
            return;
        }
        // On a thread, so a read that waits fails the test and does not
        // hang it.
        let (done, answer) = std::sync::mpsc::channel();
        let read = path.clone();
        std::thread::spawn(move || {
            let _ = done.send(read_active_file(&read));
        });
        let result = answer
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the read waited on a pipe no one writes");
        assert_eq!(result, Err("it is not a regular file".to_string()));
    }

    #[test]
    fn the_list_file_reads_missing_and_empty_as_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.json");
        assert_eq!(read_active_file(&path), Ok(ActiveFile::default()));
        std::fs::write(&path, "  \n").unwrap();
        assert_eq!(read_active_file(&path), Ok(ActiveFile::default()));
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(read_active_file(&path), Ok(ActiveFile::default()));
        std::fs::write(
            &path,
            r#"{"version":1,"active":"projects","later":true,
                "folders":[{"path":"/a","state":"off","note":"x"},{"glob":"/b/*","state":"on"}]}"#,
        )
        .unwrap();
        let file = read_active_file(&path).unwrap();
        assert_eq!(file.active, Some(ActiveSetting::Projects));
        assert_eq!(file.folders.len(), 2);
        for broken in [
            "{",
            "[]",
            r#"{"active":"sometimes"}"#,
            r#"{"folders":[{"path":"/a","state":"paused"}]}"#,
        ] {
            std::fs::write(&path, broken).unwrap();
            assert!(read_active_file(&path).is_err(), "{broken}");
        }
    }

    #[test]
    fn the_list_file_round_trips() {
        let file = ActiveFile {
            active: Some(ActiveSetting::Projects),
            folders: vec![
                ActiveEntry::path("/a", ActiveState::Off),
                ActiveEntry::glob("/b/*", ActiveState::On),
            ],
            ..ActiveFile::default()
        };
        let text = serde_json::to_string(&file).unwrap();
        assert_eq!(
            text,
            r#"{"version":1,"active":"projects","folders":[{"path":"/a","state":"off"},{"glob":"/b/*","state":"on"}]}"#
        );
        assert_eq!(serde_json::from_str::<ActiveFile>(&text).unwrap(), file);
    }

    #[test]
    fn unknown_keys_survive_a_rewrite_and_an_account_key_there_decides_nothing() {
        let text = r#"{"version":1,"account":{"active":"projects","read_at":"2026-12-17T10:00:00Z"},"folders":[{"path":"/a","state":"off","note":"client"}],"offers":{"seen":["/a"]},"zeta":7}"#;
        let mut file: ActiveFile = serde_json::from_str(text).unwrap();
        // The account's choice is kept in its own file, not here.
        assert_eq!(
            file.effective_setting(None),
            (ActiveSetting::Everywhere, SettingSource::Default)
        );
        file.active = Some(ActiveSetting::Projects);
        file.folders.push(ActiveEntry::path("/b", ActiveState::Off));
        let written: Value = serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "version": 1,
                "active": "projects",
                "account": {"active": "projects", "read_at": "2026-12-17T10:00:00Z"},
                "folders": [
                    {"path": "/a", "state": "off", "note": "client"},
                    {"path": "/b", "state": "off"}
                ],
                "offers": {"seen": ["/a"]},
                "zeta": 7
            })
        );
        // Turning the noted folder off again keeps its note, and changes
        // nothing.
        let mut file: ActiveFile = serde_json::from_str(text).unwrap();
        assert!(!set_entry(
            &mut file,
            ActiveEntry::path("/a", ActiveState::Off),
            None
        ));
        assert_eq!(file.folders[0].extra["note"], "client");
    }

    #[test]
    fn the_setting_is_the_machines_else_the_accounts_else_everywhere() {
        use ActiveSetting::{Everywhere, Projects};
        let account = |active| AccountSetting {
            active,
            read_at: None,
        };
        let unset = ActiveFile::default();
        let chosen = ActiveFile {
            active: Some(Everywhere),
            ..ActiveFile::default()
        };
        assert_eq!(
            unset.effective_setting(None),
            (Everywhere, SettingSource::Default)
        );
        assert_eq!(
            unset.effective_setting(Some(&account(Projects))),
            (Projects, SettingSource::Account)
        );
        assert_eq!(
            unset.effective_setting(Some(&account(Everywhere))),
            (Everywhere, SettingSource::Account)
        );
        assert_eq!(
            chosen.effective_setting(Some(&account(Projects))),
            (Everywhere, SettingSource::Machine)
        );
    }

    /// Off by folder is in use when the setting in effect is `projects` or
    /// the list turns something off; an unreadable list says it is not
    /// known.
    #[test]
    fn off_by_folder_is_used_under_projects_or_with_an_off_entry() {
        let temp = tempfile::tempdir().unwrap();
        let context = ActiveContext {
            env_value: Some("on".to_string()),
            home: Some(temp.path().to_path_buf()),
        };
        let dir = context.contextstream_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let list = context.active_file_path().unwrap();
        let account = context.account_file_path().unwrap();

        // No file: everywhere, nothing off. The environment decides nothing
        // about the machine.
        assert_eq!(context.uses_off_by_folder(), Ok(false));
        let one_on = r#"{"version":1,"folders":[{"path":"/w","state":"on"}]}"#;
        std::fs::write(&list, one_on).unwrap();
        assert_eq!(context.uses_off_by_folder(), Ok(false));
        let one_off = r#"{"version":1,"folders":[{"glob":"/w/*","state":"off"}]}"#;
        std::fs::write(&list, one_off).unwrap();
        assert_eq!(context.uses_off_by_folder(), Ok(true));
        std::fs::write(&list, r#"{"version":1,"active":"projects"}"#).unwrap();
        assert_eq!(context.uses_off_by_folder(), Ok(true));
        // The account's choice counts when the machine has not chosen.
        std::fs::write(&list, r#"{"version":1}"#).unwrap();
        std::fs::write(&account, r#"{"version":1,"active":"projects"}"#).unwrap();
        assert_eq!(context.uses_off_by_folder(), Ok(true));
        std::fs::write(&list, r#"{"version":1,"active":"everywhere"}"#).unwrap();
        assert_eq!(context.uses_off_by_folder(), Ok(false));
        std::fs::write(&list, "{ not json").unwrap();
        assert!(context.uses_off_by_folder().is_err());
    }

    #[test]
    fn the_account_file_counts_only_when_it_states_a_choice() {
        assert_eq!(
            parse_account_file(
                r#"{"version":1,"active":"projects","read_at":"2026-12-17T10:00:00Z"}"#
            ),
            Some(AccountSetting {
                active: ActiveSetting::Projects,
                read_at: Some("2026-12-17T10:00:00Z".to_string()),
            })
        );
        // `version`, `read_at` and other keys decide nothing.
        for (text, active) in [
            (r#"{"active":"everywhere"}"#, ActiveSetting::Everywhere),
            (
                r#"{"version":7,"active":"projects","read_at":5,"later":[1]}"#,
                ActiveSetting::Projects,
            ),
        ] {
            assert_eq!(
                parse_account_file(text).map(|account| account.active),
                Some(active),
                "{text}"
            );
        }
        assert_eq!(
            parse_account_file(r#"{"active":"projects","read_at":5}"#).and_then(|a| a.read_at),
            None
        );
        // Anything else is never read: not off, and no error.
        for text in [
            "",
            "{ nope",
            "null",
            "[]",
            r#""projects""#,
            "{}",
            r#"{"active":null}"#,
            r#"{"active":"Projects"}"#,
            r#"{"active":"sometimes"}"#,
            r#"{"active":true}"#,
            r#"{"read_at":"2026-12-17T10:00:00Z"}"#,
        ] {
            assert_eq!(parse_account_file(text), None, "{text}");
        }
        // The file it writes is read back as it was written.
        let choice = AccountSetting {
            active: ActiveSetting::Everywhere,
            read_at: Some("2026-12-17T10:00:00Z".to_string()),
        };
        assert_eq!(
            choice.file_content(),
            serde_json::json!({"version": 1, "active": "everywhere", "read_at": "2026-12-17T10:00:00Z"})
        );
        assert_eq!(
            parse_account_file(&choice.file_content().to_string()),
            Some(choice)
        );
    }

    #[test]
    fn an_account_file_that_cannot_be_read_counts_as_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ACCOUNT_FILE_NAME);
        assert_eq!(read_account_file(&path), None);
        std::fs::create_dir(&path).unwrap();
        assert_eq!(read_account_file(&path), None);
        std::fs::remove_dir(&path).unwrap();
        let padding = " ".repeat(ACCOUNT_FILE_MAX_BYTES as usize);
        std::fs::write(&path, format!(r#"{{"active":"projects"}}{padding}"#)).unwrap();
        assert_eq!(read_account_file(&path), None);
        std::fs::write(&path, r#"{"active":"projects"}"#).unwrap();
        assert_eq!(
            read_account_file(&path).map(|account| account.active),
            Some(ActiveSetting::Projects)
        );
    }

    #[test]
    fn turning_on_removes_the_folders_off_entry_and_keeps_wider_ones() {
        let mut file = ActiveFile {
            folders: vec![
                ActiveEntry::path("/work/app", ActiveState::Off),
                ActiveEntry::path("/work/other", ActiveState::Off),
            ],
            ..ActiveFile::default()
        };
        assert!(turn_on_in_list(&mut file, Path::new("/work/app"), None));
        assert_eq!(
            file.folders,
            vec![ActiveEntry::path("/work/other", ActiveState::Off)]
        );
        assert!(!turn_on_in_list(&mut file, Path::new("/work/app"), None));

        let mut file = ActiveFile {
            folders: vec![ActiveEntry::glob("/work/*", ActiveState::Off)],
            ..ActiveFile::default()
        };
        assert!(turn_on_in_list(&mut file, Path::new("/work/app"), None));
        assert_eq!(
            file.folders,
            vec![
                ActiveEntry::glob("/work/*", ActiveState::Off),
                ActiveEntry::path("/work/app", ActiveState::On),
            ]
        );
        assert_eq!(
            pick(&file.folders, "/work/app", None).as_deref(),
            Some("/work/app=on")
        );
        assert_eq!(
            pick(&file.folders, "/work/other", None).as_deref(),
            Some("/work/*=off")
        );
    }

    #[test]
    fn a_folders_own_off_entry_is_taken_out_alone() {
        let mut file = ActiveFile {
            folders: vec![
                ActiveEntry::path("/work", ActiveState::Off),
                ActiveEntry::glob("/work/*", ActiveState::Off),
                ActiveEntry::path("/work/app/", ActiveState::Off),
                ActiveEntry::path("/work/tool", ActiveState::On),
            ],
            ..ActiveFile::default()
        };
        let app = Path::new("/work/app");
        assert!(has_own_off_entry(&file, app, None));
        // A parent folder's entry, a pattern and an on entry are not its own.
        assert!(!has_own_off_entry(&file, Path::new("/work/other"), None));
        assert!(!has_own_off_entry(&file, Path::new("/work/tool"), None));
        // Taken out, and no on entry added, though wider entries cover it.
        assert!(remove_own_off_entry(&mut file, app, None));
        assert!(!has_own_off_entry(&file, app, None));
        assert_eq!(
            file.folders,
            vec![
                ActiveEntry::path("/work", ActiveState::Off),
                ActiveEntry::glob("/work/*", ActiveState::Off),
                ActiveEntry::path("/work/tool", ActiveState::On),
            ]
        );
        assert!(!remove_own_off_entry(&mut file, app, None));
    }

    #[test]
    fn setting_an_entry_replaces_the_one_for_the_same_folder() {
        let mut file = ActiveFile {
            folders: vec![ActiveEntry::path("/work/app/", ActiveState::On)],
            ..ActiveFile::default()
        };
        assert!(set_entry(
            &mut file,
            ActiveEntry::path("/work/app", ActiveState::Off),
            None
        ));
        assert_eq!(
            file.folders,
            vec![ActiveEntry::path("/work/app", ActiveState::Off)]
        );
        assert!(!set_entry(
            &mut file,
            ActiveEntry::path("/work/app", ActiveState::Off),
            None
        ));
        assert!(set_entry(
            &mut file,
            ActiveEntry::glob("/work/*", ActiveState::Off),
            None
        ));
        assert_eq!(file.folders.len(), 2);
        assert!(remove_glob_entries(&mut file, "/work/*", None));
        assert!(!remove_glob_entries(&mut file, "/work/*", None));
        assert_eq!(file.folders.len(), 1);
    }
}
