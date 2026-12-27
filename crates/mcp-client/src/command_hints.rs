//! Command hints: how a tool the API defines says which shell commands it can
//! run, so that an editor hook can send those commands to it.
//!
//! A definition may carry
//! `"command_hints": {"argument": "command", "cwd_argument": "cwd", "patterns": ["^…", …], "never": ["…", …]}`:
//! the name of the argument that takes the command, the name of the argument
//! that takes a folder (optional), regular expressions (Rust `regex` syntax,
//! case-sensitive) of the commands the tool takes, and expressions of the
//! same kind (optional) for the ones among those that it does not take after
//! all. This syntax cannot say "but not with `--write`" inside a pattern, so a
//! line that a `never` finds anything in is not the tool's, whatever the
//! patterns say. A hint is only a hint: the service may still decline, and the
//! command then runs where it would have run.
//!
//! The server and the run command write hints to a file under
//! `~/.contextstream` for the editor hook, which must answer without a network
//! call. The file is tied to the account (a digest of its credential, never
//! the credential) and the API address.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::hosted_tools::KNOWN_TTL;

/// The start of the name of the file the hints are kept in, under `~/.contextstream`;
/// each account has its own (`hosted-command-hints-<its digest>.json`), so that
/// two accounts on one machine do not overwrite each other's.
pub const CACHE_FILE: &str = "hosted-command-hints";

/// How long the editor hook can use a written file. The run command checks
/// against the catalog TTL before using it to send a command.
pub const CACHE_MAX_AGE: Duration = Duration::from_secs(12 * 3600);

/// Set to `off` to leave every command as it is.
pub const ENV_SWITCH: &str = "CONTEXTSTREAM_HOSTED_TOOLS";
/// Opt-in local override for debounced speculative background checks (`0` disables, `1` enables).
pub const SPECULATIVE_ENV_SWITCH: &str = "CONTEXTSTREAM_SPECULATIVE_CHECKS";

const CACHE_VERSION: u32 = 1;
const MAX_PATTERNS: usize = 64;
/// A pattern longer than this is not used. The API's own are a few hundred
/// characters for one family of commands and several thousand for the family
/// with the most launchers (lint and type checks): at 512, the limit until
/// 1.0.82, four of its seven families were dropped without a word and their
/// commands never routed. What bounds a pattern's cost is `compile`'s size
/// limit, not its length.
const MAX_PATTERN_LEN: usize = 8192;
/// Commands longer than this are never matched.
const MAX_COMMAND_LEN: usize = 8192;
const MAX_TOOLS: usize = 16;

/// Commands people type all day. A tool whose hints take any of them is taking
/// far more than a kind of job, so its hints are not used at all.
const EVERYDAY_COMMANDS: [&str; 16] = [
    "ls",
    "ls -la",
    "pwd",
    "cd ..",
    "cd src",
    "git status",
    "git diff",
    "git log",
    "cat README.md",
    "echo hello",
    "true",
    "whoami",
    "env",
    "which cargo",
    "mkdir build",
    "rm -rf build",
];

/// Whether the value of [`ENV_SWITCH`] turns the feature off.
pub fn switched_off(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no" | "disabled"
        )
    })
}

/// The name agents write for the switch when they want one command kept local (`CONTEXTSTREAM_REMOTE_CHECKS=off go
/// test ./...`): read as [`ENV_SWITCH`] is, in the environment and on a command.
pub const ENV_SWITCH_ALSO: &str = "CONTEXTSTREAM_REMOTE_CHECKS";

/// The switch that turns the feature off for `command`, as it was set (`NAME=value`): in this process's environment,
/// else on the line itself. `None` when neither turns it off.
pub fn off_switch(command: &str) -> Option<String> {
    off_switch_in_env().or_else(|| off_switch_in_command(command))
}

/// Whether this process's environment turns the feature off, under either name.
pub fn off_in_env() -> bool {
    off_switch_in_env().is_some()
}

fn off_switch_in_env() -> Option<String> {
    [ENV_SWITCH, ENV_SWITCH_ALSO].into_iter().find_map(|name| {
        let value = std::env::var(name).ok()?;
        switched_off(Some(&value)).then(|| format!("{name}={}", value.trim()))
    })
}

/// Whether a command line names the switch as off anywhere (`NAME=off cmd`, `export NAME=off; cmd`): the hook reads its
/// own environment, never one a command sets, so the line itself is asked. A line that says so runs as typed.
pub fn off_in_command(command: &str) -> bool {
    off_switch_in_command(command).is_some()
}

fn off_switch_in_command(command: &str) -> Option<String> {
    [ENV_SWITCH, ENV_SWITCH_ALSO].into_iter().find_map(|name| {
        let needle = format!("{name}=");
        command.match_indices(&needle).find_map(|(at, _)| {
            let own_name = command[..at]
                .bytes()
                .next_back()
                .is_none_or(|before| !(before.is_ascii_alphanumeric() || before == b'_'));
            let value: String = command[at + needle.len()..]
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | ')'))
                .collect();
            let value = value.trim_matches(|c| c == '\'' || c == '"');
            (own_name && switched_off(Some(value))).then(|| format!("{name}={value}"))
        })
    })
}

/// The identity a local caller's cached reads are kept under: a digest of its
/// credential, never the credential.
pub fn local_identity(credential: &str) -> String {
    format!(
        "local:{}",
        &hex::encode(Sha256::digest(credential.as_bytes()))[..16]
    )
}

/// What a tool says of the commands it takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hints {
    /// The argument that takes the command.
    pub argument: String,
    /// The argument that takes a folder inside the repository, if the tool has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_argument: Option<String>,
    pub patterns: Vec<String>,
    /// A command that one of these finds anything in is not the tool's, though a pattern takes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub never: Vec<String>,
}

fn argument_name(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 64
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .map(str::to_string)
}

impl Hints {
    /// The hints in a tool definition, when it has usable ones: a plain
    /// argument name and at least one pattern that compiles.
    pub fn from_definition(definition: &Value) -> Option<Hints> {
        let hints = definition.get("command_hints")?;
        let argument = argument_name(hints.get("argument"))?;
        let cwd_argument = argument_name(hints.get("cwd_argument"));
        let mut patterns = Vec::new();
        for (pattern, compiled) in usable(hints.get("patterns")?.as_array()?) {
            // Check the everyday commands while the compiled expression is in hand.
            if EVERYDAY_COMMANDS.iter().any(|cmd| compiled.is_match(cmd)) {
                return None;
            }
            patterns.push(pattern.to_owned());
        }
        if patterns.is_empty() {
            return None;
        }
        // One of these that cannot be used costs a call that the service declines, and no more.
        let never = hints
            .get("never")
            .and_then(Value::as_array)
            .map(|never| usable(never).map(|(pattern, _)| pattern.to_owned()))
            .into_iter()
            .flatten()
            .collect();
        Some(Hints {
            argument,
            cwd_argument,
            patterns,
            never,
        })
    }

    /// Whether `command` (as the caller typed it, trimmed here) is one the tool takes.
    pub fn matches(&self, command: &str) -> bool {
        self.matches_with(command, |_, pattern, line| {
            compile(pattern).is_some_and(|re| re.is_match(line))
        })
    }

    /// [`Hints::matches`] with `finds` asked whether an expression finds anything in the command. It is told which
    /// one by its place among [`Hints::expressions`].
    fn matches_with(
        &self,
        command: &str,
        mut finds: impl FnMut(usize, &str, &str) -> bool,
    ) -> bool {
        let command = command.trim();
        if command.is_empty() || command.len() > MAX_COMMAND_LEN {
            return false;
        }
        let patterns = self.patterns.len().min(MAX_PATTERNS);
        let mut any = |list: &[String], from: usize| {
            list.iter()
                .take(MAX_PATTERNS)
                .enumerate()
                .any(|(at, pattern)| finds(from + at, pattern, command))
        };
        any(&self.patterns, 0) && !any(&self.never, patterns)
    }

    /// How many expressions a lookup may ask: the patterns, then the ones for what is not the tool's.
    fn expressions(&self) -> usize {
        self.patterns.len().min(MAX_PATTERNS) + self.never.len().min(MAX_PATTERNS)
    }
}

/// The expressions of `list` that can be used, compiled: a definition's others are left out.
fn usable(list: &[Value]) -> impl Iterator<Item = (&str, regex::Regex)> {
    list.iter()
        .filter_map(Value::as_str)
        .filter(|pattern| !pattern.is_empty() && pattern.len() <= MAX_PATTERN_LEN)
        .filter_map(|pattern| compile(pattern).map(|re| (pattern, re)))
        .take(MAX_PATTERNS)
}

#[cfg(test)]
thread_local! {
    static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn compile(pattern: &str) -> Option<regex::Regex> {
    #[cfg(test)]
    BUILDS.set(BUILDS.get() + 1);
    regex::RegexBuilder::new(pattern)
        .size_limit(1 << 20)
        .build()
        .ok()
}

/// One tool, as much of it as the hook and the run command need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedTool {
    pub name: String,
    /// `"api"` or `"stream"`.
    pub transport: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    pub hints: Hints,
}

/// The tools with command hints that the API defines for one caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    pub version: u32,
    pub identity: String,
    pub api_url: String,
    /// Seconds since the epoch.
    pub written_at: u64,
    /// Settings generation when the catalog read began. A slower read from a
    /// different process must not resurrect a check the caller has turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_changed: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculative_checks: Option<bool>,
    pub tools: Vec<CachedTool>,
}

impl Cache {
    /// Reuse compiled hints while checking one shell line and its parts.
    /// The matcher borrows this exact catalog, never another account or refresh.
    pub fn matcher(&self) -> Matcher<'_> {
        Matcher {
            cache: self,
            slots: std::array::from_fn(|_| OnceCell::new()),
        }
    }

    pub fn new(identity: &str, api_url: &str, tools: Vec<CachedTool>) -> Self {
        Self {
            version: CACHE_VERSION,
            identity: identity.to_string(),
            api_url: normalized_url(api_url),
            written_at: now_secs(),
            settings_changed: CheckMarker::SettingsChanged.modified(identity, api_url),
            speculative_checks: None,
            tools: tools.into_iter().take(MAX_TOOLS).collect(),
        }
    }

    pub fn with_speculative_checks(mut self, speculative_checks: Option<bool>) -> Self {
        self.speculative_checks = speculative_checks;
        self
    }

    /// Whether the last catalog read is younger than `ttl`.
    pub fn is_fresh(&self, ttl: Duration) -> bool {
        Duration::from_secs(now_secs().saturating_sub(self.written_at)) < ttl
    }

    /// The first tool that takes `command`.
    pub fn tool_for(&self, command: &str) -> Option<&CachedTool> {
        self.tools.iter().find(|tool| tool.hints.matches(command))
    }

    /// The tool called `name`.
    pub fn tool_named(&self, name: &str) -> Option<&CachedTool> {
        self.tools.iter().find(|tool| tool.name == name)
    }
}

/// A bound on retained expressions across all tools in one call. Expressions
/// past the bound are still checked, just as in a single lookup.
const RETAINED_PATTERNS: usize = 64;

pub struct Matcher<'a> {
    cache: &'a Cache,
    slots: [OnceCell<Option<regex::Regex>>; RETAINED_PATTERNS],
}

impl<'a> Matcher<'a> {
    /// Same order and limits as `Cache::tool_for`. The slots follow the tools'
    /// expressions in their order, and that list does not change while the
    /// matcher lives, so a slot always names one expression.
    pub fn tool_for(&self, command: &str) -> Option<&'a CachedTool> {
        let mut before = 0;
        self.cache.tools.iter().find(|tool| {
            let first = before;
            before += tool.hints.expressions();
            tool.hints.matches_with(command, |at, pattern, line| {
                match self.slots.get(first + at) {
                    Some(slot) => slot
                        .get_or_init(|| compile(pattern))
                        .as_ref()
                        .is_some_and(|re| re.is_match(line)),
                    None => compile(pattern).is_some_and(|re| re.is_match(line)),
                }
            })
        })
    }
}

fn normalized_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Where the file for `identity` lives.
pub fn cache_path(identity: &str) -> Option<PathBuf> {
    let digest: String = identity
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(32)
        .collect();
    dirs::home_dir().map(|home| {
        home.join(".contextstream")
            .join(format!("{CACHE_FILE}-{digest}.json"))
    })
}

/// Small, account- and endpoint-specific signals shared by CLI processes and stdio.
#[derive(Clone, Copy)]
pub enum CheckMarker {
    SettingsChanged,
    OutOfCredits,
    CatalogUnreachable,
}

impl CheckMarker {
    fn path(self, identity: &str, api_url: &str) -> Option<PathBuf> {
        let digest = hex::encode(Sha256::digest(
            format!("{identity}\0{}", normalized_url(api_url)).as_bytes(),
        ));
        let suffix = match self {
            Self::SettingsChanged => "settings",
            Self::OutOfCredits => "credits",
            Self::CatalogUnreachable => "catalog-unreachable",
        };
        Some(cache_path(identity)?.with_file_name(format!("remote-checks-{suffix}-{digest}")))
    }

    pub fn modified(self, identity: &str, api_url: &str) -> Option<SystemTime> {
        let meta = std::fs::symlink_metadata(self.path(identity, api_url)?).ok()?;
        meta.is_file().then(|| meta.modified().ok()).flatten()
    }

    pub fn mark(self, identity: &str, api_url: &str) {
        let Some(path) = self.path(identity, api_url) else {
            return;
        };
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_ok() {
                if let Ok(file) = tempfile::NamedTempFile::new_in(parent) {
                    let _ = file.persist(path);
                }
            }
        }
    }
}

/// Write `cache` to `path` unless the file already says the same (ignoring
/// when it was written). Returns whether it wrote. A symlink at `path` is
/// never written through.
pub fn write_to(path: &Path, cache: &Cache) -> std::io::Result<bool> {
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the hints path is not a regular file",
        ));
    }
    // A confirmed catalog read keeps CLI hints fresh even when the tools stay the same.
    if read_from(path, &cache.identity, &cache.api_url).is_some_and(|old| {
        old.settings_changed == cache.settings_changed
            && old.speculative_checks == cache.speculative_checks
            && old.tools == cache.tools
            && old.version == cache.version
            && old.is_fresh(KNOWN_TTL / 4)
    }) {
        return Ok(false);
    }
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no folder"))?;
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(
        &mut temporary,
        serde_json::to_string(cache)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            .as_bytes(),
    )?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .map(|_| true)
}

/// The hints written for this caller and API, when they are not too old.
pub fn read_from(path: &Path, identity: &str, api_url: &str) -> Option<Cache> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > 1 << 20 {
        return None;
    }
    let cache: Cache = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (cache.version == CACHE_VERSION
        && cache.identity == identity
        && cache.api_url == normalized_url(api_url)
        && cache.is_fresh(CACHE_MAX_AGE))
    .then_some(cache)
}

/// Whether remote checks are set up on this machine: the hints file of some
/// account (`hosted-command-hints-*.json` under `~/.contextstream`) names at
/// least one tool. Setup marks the editor hook by it; the hook itself still
/// routes by its own account's hints.
pub fn set_up_on_this_machine() -> bool {
    dirs::home_dir().is_some_and(|home| any_tools_in(&home.join(".contextstream")))
}

/// Whether a hints file in `dir` names at least one tool
/// ([`set_up_on_this_machine`]), whatever account, endpoint or age it is of.
pub fn any_tools_in(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let prefix = format!("{CACHE_FILE}-");
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.starts_with(&prefix)
            && name.ends_with(".json")
            && std::fs::symlink_metadata(entry.path())
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= 1 << 20)
            && std::fs::read_to_string(entry.path())
                .ok()
                .and_then(|text| serde_json::from_str::<Cache>(&text).ok())
                .is_some_and(|cache| cache.version == CACHE_VERSION && !cache.tools.is_empty())
    })
}

/// [`write_to`] the default path for the cache's account.
pub fn write(cache: &Cache) -> std::io::Result<bool> {
    if cache.settings_changed
        != CheckMarker::SettingsChanged.modified(&cache.identity, &cache.api_url)
    {
        return Ok(false);
    }
    let path = cache_path(&cache.identity)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no home folder"))?;
    write_to(&path, cache)
}

/// [`read_from`] the default path for `identity`.
pub fn read(identity: &str, api_url: &str) -> Option<Cache> {
    let mut cache = read_from(&cache_path(identity)?, identity, api_url)?;
    if cache.settings_changed != CheckMarker::SettingsChanged.modified(identity, api_url) {
        cache.tools.retain(|tool| tool.name != "check");
    }
    Some(cache)
}

/// Per-account hook files contain only digests, counters and Git object identities.
pub fn speculative_path(kind: &str, scope: &[&str]) -> Option<std::path::PathBuf> {
    let digest = hex::encode(Sha256::digest(scope.join("\0")));
    dirs::home_dir().map(|dir| {
        dir.join(".contextstream")
            .join(format!("speculative-{kind}-{digest}.json"))
    })
}

/// Serialize updates across hook processes. A stable sibling lock survives atomic replacement.
/// An unreadable budget must never be interpreted as a fresh allowance.
pub fn update_speculative_state<S: Serialize + serde::de::DeserializeOwned + Default, T>(
    path: &std::path::Path,
    update: impl FnOnce(&mut S) -> T,
) -> std::io::Result<T> {
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut state = match std::fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(std::io::Error::other)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => S::default(),
        Err(err) => return Err(err),
    };
    let result = update(&mut state);
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(tmp.as_file_mut(), &state)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(result)
}

pub fn command_digest(cwd: &str, command: &str) -> String {
    hex::encode(Sha256::digest(format!(
        "{}\0{}",
        cwd.trim_matches('/'),
        command.trim()
    )))
}

/// Quote `text` as one word for a POSIX shell.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
#[path = "command_hints_tests.rs"]
mod tests;
