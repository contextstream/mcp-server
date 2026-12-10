//! Where a check runs: on the hosted runner or on this machine.
//!
//! The rule, in one sentence: a check goes to the hosted runner only when this
//! machine cannot run it, has shown it is slow here, or has no warm build
//! cache for it yet; everything else runs here, and
//! `CONTEXTSTREAM_HOSTED_TOOLS=always` sends every supported check.
//!
//! Use the local toolchain and build cache for checks they can serve quickly.
//! Sending them to a remote runner adds a round trip and can repeat work
//! when the remote environment cannot run the check.
//!
//! The decision ([`decide`]) is made from evidence only, in this order:
//!
//! 1. the person forced the hosted runner: there;
//! 2. the command's program is not installed here: there;
//! 3. the command is a formatter: here;
//! 4. the host refused this command for a reason about the command itself
//!    (the gateway does not take it as written, or its tree stood in the
//!    way) in the last day: here. A busy machine, none to be had or the
//!    host's own trouble is not remembered, and the next call asks again;
//! 5. this command was timed in both places: where it was faster;
//! 6. timed here only: here when it took at most [`FAST_HERE`], else there;
//! 7. timed there only: here when it was small there and the build cache
//!    here is warm (it is then timed here), else there;
//! 8. never timed, but commands of its family were, in this checkout: here
//!    when every one of them was fast here (or small there, with a warm
//!    cache), else there;
//! 9. nothing known: here when the build cache here is warm, else there.
//!
//! Times are kept per checkout in `~/.contextstream/check-times.json`: the
//! wall time of the last run here and of the last hosted run (never one the
//! host answered from its cache). An entry older than a week is not evidence.
//! The file holds command lines and durations, and never leaves the machine.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::command_hints::ENV_SWITCH;

/// A check that took at most this long here stays here: the hosted runner's
/// own start (sending the changed files, the round trip) costs a second or
/// more, so there is little for it to win.
pub const FAST_HERE: Duration = Duration::from_secs(20);

/// How long a timing is evidence.
const EVIDENCE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// How long a command the host refused for a reason about the command itself is not sent again.
const REFUSAL_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// How recently a build cache must have been written to count as warm.
const WARM_CACHE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const STORE_FILE: &str = "check-times.json";
const STORE_VERSION: u32 = 1;
const MAX_CHECKOUTS: usize = 64;
const MAX_COMMANDS_PER_CHECKOUT: usize = 256;
const MAX_COMMAND_LEN: usize = 2048;

/// Commands that rewrite or list files by their formatting. They take a
/// moment here and need this machine's files as they are right now.
const FORMATTERS: &[&[&str]] = &[
    &["gofmt"],
    &["gofumpt"],
    &["goimports"],
    &["go", "fmt"],
    &["rustfmt"],
    &["cargo", "fmt"],
    &["prettier"],
    &["black"],
    &["isort"],
    &["ruff", "format"],
    &["clang-format"],
    &["shfmt"],
    &["stylua"],
    &["swiftformat"],
    &["terraform", "fmt"],
    &["dart", "format"],
    &["mix", "format"],
    &["deno", "fmt"],
    &["zig", "fmt"],
    &["biome", "format"],
    &["dotnet", "format"],
];

/// Local queue wrappers. On a machine several agents share, a heavy job is
/// typed behind one (`pool-heavy cargo test -p api`): it waits for one of the
/// machine's few slots, then runs the command that follows it, as it is. It
/// takes no options. The check is that command: it is matched, routed and
/// sent to the hosted runner without the wrapper, which has no queue to wait
/// in there and which the service would not take; where the line runs here,
/// it runs as typed, so it waits for its slot. Only a wrapper that is a
/// program on `PATH` is read past ([`without_queue_wrapper_in`]): a line with
/// any other word of that name is the person's shell's, as it always was.
pub const LOCAL_QUEUE_WRAPPERS: &[&str] = &["pool-heavy"];

/// Whether the switch asks for every supported check to go to the hosted runner.
pub fn forced_value(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "always" | "force" | "remote"
        )
    })
}

/// Whether this process's environment forces the hosted runner.
pub fn forced_in_env() -> bool {
    forced_value(std::env::var(ENV_SWITCH).ok().as_deref())
}

/// Whether a command line itself forces the hosted runner (`NAME=always cmd`).
pub fn forced_in_command(command: &str) -> bool {
    let needle = format!("{ENV_SWITCH}=");
    command.match_indices(&needle).any(|(at, _)| {
        let own_name = command[..at]
            .bytes()
            .next_back()
            .is_none_or(|before| !(before.is_ascii_alphanumeric() || before == b'_'));
        let value: String = command[at + needle.len()..]
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | ')'))
            .collect();
        own_name && forced_value(Some(value.trim_matches(|c| c == '\'' || c == '"')))
    })
}

/// The check inside a line a hosted tool takes whole: what follows a leading
/// `cd <folder> &&`, up to the first pipe, redirection or separator. Returns
/// the folder, if the line changes to one, and the check. Only the check's
/// first words are read from it (its program, its subcommand), so a `|`
/// inside a quoted argument cutting it short does no harm.
pub fn check_of(line: &str) -> (Option<&str>, &str) {
    let line = line.trim();
    let (folder, rest) = match line
        .strip_prefix("cd ")
        .and_then(|after| after.split_once("&&"))
    {
        Some((folder, rest))
            if !folder.trim().is_empty() && !folder.trim().contains(char::is_whitespace) =>
        {
            (Some(folder.trim()), rest.trim_start())
        }
        _ => (None, line),
    };
    let end = rest.find(['|', '>', '<', ';', '&']).unwrap_or(rest.len());
    let mut check = rest[..end].trim_end();
    // `2>&1`: the descriptor's digit belongs to the redirection.
    if rest[end..].starts_with('>') {
        if let Some(before) = check.strip_suffix(|c: char| c.is_ascii_digit()) {
            if before.is_empty() || before.ends_with(char::is_whitespace) {
                check = before.trim_end();
            }
        }
    }
    (folder, check)
}

/// Whether a word is a `NAME=value` assignment.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && !name.as_bytes()[0].is_ascii_digit()
    })
}

/// What makes the shell read a blank as part of a word, or a word as
/// something else: a quote, an escape, a substitution, a subshell.
const NOT_PLAIN: &[char] = &['\'', '"', '\\', '`', '$', '(', ')'];

/// The local queue wrapper ([`LOCAL_QUEUE_WRAPPERS`]) in front of a line's
/// check, after its assignments, when what follows it is a command: it runs
/// its first word as a program, so an option or an assignment there is not.
/// The words up to it and the wrapper itself are plain: a quote, an escape or
/// a substitution among them can make it part of another word
/// (`FOO="a pool-heavy b" cargo test` sets FOO to `a pool-heavy b`).
fn queue_wrapper(line: &str) -> Option<&str> {
    let check = check_of(line).1;
    let mut words = check
        .split_whitespace()
        .skip_while(|word| is_assignment(word));
    let wrapper = words
        .next()
        .filter(|word| LOCAL_QUEUE_WRAPPERS.contains(&program_name(word)))?;
    // The wrapper is a slice of the check: what stands before it, and it.
    let through = wrapper.as_ptr() as usize + wrapper.len() - check.as_ptr() as usize;
    if check[..through].contains(NOT_PLAIN) {
        return None;
    }
    words
        .next()
        .is_none_or(|next| !next.starts_with('-') && !is_assignment(next))
        .then_some(wrapper)
}

/// Whether the local queue wrapper in front of a line's check is a program
/// found from `cwd` (after the line's own `cd`) with `path_var`, as
/// [`installed_in`] finds one. One that is not may be a person's own shell
/// function or alias of that name, or nothing at all: what it does cannot be
/// told here.
pub fn queue_wrapper_found(line: &str, cwd: &Path, path_var: Option<&std::ffi::OsStr>) -> bool {
    let folder = check_of(line).0.map(|folder| cwd.join(folder));
    let run_in = folder.as_deref().unwrap_or(cwd);
    queue_wrapper(line).is_some_and(|wrapper| installed_in(wrapper, run_in, path_var))
}

/// [`without_queue_wrapper`] where the wrapper is found
/// ([`queue_wrapper_found`]); where it is not, the line as typed, read as it
/// was before wrappers were read past: it is the person's shell's to run.
pub fn without_queue_wrapper_in<'a>(
    line: &'a str,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Cow<'a, str> {
    if queue_wrapper_found(line, cwd, path_var) {
        without_queue_wrapper(line)
    } else {
        Cow::Borrowed(line)
    }
}

/// The line as the hosted runner is to be sent it, and as its hints are
/// matched: without the local queue wrapper in front of its check
/// (`cd api && pool-heavy cargo test` is `cd api && cargo test`). Any other
/// line is returned as it is. Where the line comes from a shell, see
/// [`without_queue_wrapper_in`].
pub fn without_queue_wrapper(line: &str) -> Cow<'_, str> {
    let Some(wrapper) = queue_wrapper(line) else {
        return Cow::Borrowed(line);
    };
    // The wrapper is a slice of the line: what stands before it, then what follows its blanks.
    let at = wrapper.as_ptr() as usize - line.as_ptr() as usize;
    let command = line[at + wrapper.len()..].trim_start_matches([' ', '\t']);
    // A newline after it ends the wrapper's own command: it runs nothing that follows.
    if command.is_empty() || command.starts_with(char::is_whitespace) {
        return Cow::Borrowed(line);
    }
    Cow::Owned(format!("{}{command}", &line[..at]))
}

/// The words of a line's check after its leading `NAME=value` assignments,
/// after a local queue wrapper and after a `timeout <duration>` put in front
/// of it: the check is what the wrapper and `timeout` run.
fn words(command: &str) -> Vec<&str> {
    let wrapped = queue_wrapper(command).is_some();
    let mut words: Vec<&str> = check_of(command)
        .1
        .split_whitespace()
        .skip_while(|word| is_assignment(word))
        .skip(usize::from(wrapped))
        .collect();
    if words.first().map(|word| program_name(word)) == Some("timeout") {
        let mut at = 1;
        while at < words.len() && words[at].starts_with('-') {
            at += match words[at] {
                "-k" | "-s" | "--kill-after" | "--signal" => 2,
                _ => 1,
            };
        }
        // The duration, then the command.
        words = words.split_off((at + 1).min(words.len()));
    }
    words
}

/// The program a simple command runs: its first word after any assignments.
pub fn program(command: &str) -> Option<&str> {
    words(command)
        .first()
        .copied()
        .filter(|word| !word.is_empty())
}

/// The name a program is compared by: its file name, without a path.
fn program_name(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

/// The command's family: its program and, where it has one, its subcommand
/// (`go test`, `cargo clippy`, `npm test`, `pytest`). Commands of one family
/// use the same toolchain and the same cache.
pub fn family(command: &str) -> Option<String> {
    let words = words(command);
    let program = program_name(words.first()?);
    if program.is_empty() {
        return None;
    }
    let subcommand = words
        .iter()
        .skip(1)
        .find(|word| !word.starts_with('-') && !word.starts_with('+'))
        .filter(|word| {
            word.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':'))
        });
    Some(match subcommand {
        Some(subcommand) => format!("{program} {subcommand}"),
        None => program.to_string(),
    })
}

/// Whether the command is a formatter (see [`FORMATTERS`]).
pub fn is_formatter(command: &str) -> bool {
    let words = words(command);
    let Some(program) = words.first().map(|word| program_name(word)) else {
        return false;
    };
    let subcommand = words
        .iter()
        .skip(1)
        .find(|word| !word.starts_with('-') && !word.starts_with('+'))
        .copied();
    FORMATTERS.iter().any(|formatter| match formatter {
        [name] => *name == program,
        [name, sub] => *name == program && subcommand == Some(*sub),
        _ => false,
    })
}

/// Whether `program` can be run from here: a path that exists, or a name some
/// folder of `path_var` holds.
pub fn installed_in(program: &str, cwd: &Path, path_var: Option<&std::ffi::OsStr>) -> bool {
    if program.contains('/') || program.contains('\\') {
        let path = Path::new(program);
        return if path.is_absolute() {
            path.is_file()
        } else {
            cwd.join(path).is_file()
        };
    }
    let Some(path_var) = path_var else {
        return false;
    };
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    std::env::split_paths(path_var).any(|folder| {
        extensions
            .iter()
            .any(|extension| folder.join(format!("{program}{extension}")).is_file())
    })
}

fn modified_within(path: &Path, age: Duration, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| now.duration_since(modified).unwrap_or_default() <= age)
}

/// Whether this machine holds a recent build cache for the command's
/// toolchain: `Some(true)` when one was written in the last week,
/// `Some(false)` when the toolchain keeps one and it is absent or old, and
/// `None` for a toolchain this does not know.
pub fn warm_cache(
    command: &str,
    cwd: &Path,
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<PathBuf>,
    now: SystemTime,
) -> Option<bool> {
    let program = program_name(program(command)?);
    let recent = |path: &Path| modified_within(path, WARM_CACHE_MAX_AGE, now);
    // A folder of that name in `cwd` or above it, no higher than the
    // repository's own folder.
    let above = |name: &str| {
        for folder in cwd.ancestors().take(12) {
            let candidate = folder.join(name);
            if candidate.is_dir() {
                return Some(candidate);
            }
            if folder.join(".git").exists() {
                break;
            }
        }
        None
    };
    match program {
        "go" | "gotestsum" | "golangci-lint" | "staticcheck" => {
            let cache = env("GOCACHE").or_else(|| {
                let home = home?;
                [
                    home.join(".cache").join("go-build"),
                    home.join("Library").join("Caches").join("go-build"),
                    home.join("AppData").join("Local").join("go-build"),
                ]
                .into_iter()
                .find(|path| path.is_dir())
            })?;
            Some(cache.is_dir() && (recent(&cache) || recent(&cache.join("trim.txt"))))
        }
        "cargo" => {
            let target = env("CARGO_TARGET_DIR").or_else(|| above("target"));
            Some(target.is_some_and(|target| {
                ["debug", "release"]
                    .iter()
                    .any(|profile| recent(&target.join(profile)))
            }))
        }
        "npm" | "npx" | "pnpm" | "yarn" | "bun" | "node" | "tsc" | "eslint" | "jest" | "vitest" => {
            Some(above("node_modules").is_some())
        }
        // An interpreter with no build step: what is installed is all it needs.
        "pytest" | "python" | "python3" | "ruff" | "mypy" | "pyright" | "ruby" | "rspec"
        | "rubocop" | "php" | "phpunit" => Some(true),
        _ => None,
    }
}

/// What is known about a command when its route is decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    /// The person asked for every supported check to go to the hosted runner.
    pub forced: bool,
    /// The command's program can be run here, and so can the local queue
    /// wrapper in front of it, if it has one.
    pub installed: bool,
    pub formatter: bool,
    /// The host refused this command, for a reason about the command itself, lately.
    pub refused_lately: bool,
    /// The last run of this command here.
    pub here: Option<Duration>,
    /// The last hosted run of this command (never an answer from its cache).
    pub there: Option<Duration>,
    /// The slowest recent run here of any command of its family in this checkout.
    pub family_here: Option<Duration>,
    /// The slowest recent hosted run of any command of its family in this checkout.
    pub family_there: Option<Duration>,
    /// See [`warm_cache`].
    pub warm_cache: Option<bool>,
}

/// Why a command runs where it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Forced,
    NotInstalledHere,
    Formatter,
    HostRefusedIt,
    FasterHere,
    FasterThere,
    FastHere,
    SlowHere,
    SmallThereAndCacheWarm,
    FamilyFastHere,
    FamilySlowHere,
    CacheWarm,
    NothingKnown,
}

/// Where a command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Here(Why),
    Hosted(Why),
}

impl Route {
    pub fn is_hosted(self) -> bool {
        matches!(self, Route::Hosted(_))
    }
}

/// Where a command runs, given what is known about it (the module's rule).
pub fn decide(evidence: &Evidence) -> Route {
    let warm = evidence.warm_cache == Some(true);
    if evidence.forced {
        return Route::Hosted(Why::Forced);
    }
    if !evidence.installed {
        return Route::Hosted(Why::NotInstalledHere);
    }
    if evidence.formatter {
        return Route::Here(Why::Formatter);
    }
    if evidence.refused_lately {
        return Route::Here(Why::HostRefusedIt);
    }
    match (evidence.here, evidence.there) {
        (Some(here), Some(there)) if here <= there => return Route::Here(Why::FasterHere),
        (Some(here), _) if here <= FAST_HERE => return Route::Here(Why::FastHere),
        (Some(_), Some(_)) => return Route::Hosted(Why::FasterThere),
        (Some(_), None) => return Route::Hosted(Why::SlowHere),
        (None, Some(there)) if there <= FAST_HERE && warm => {
            return Route::Here(Why::SmallThereAndCacheWarm)
        }
        (None, Some(_)) => return Route::Hosted(Why::SlowHere),
        (None, None) => {}
    }
    match (evidence.family_here, evidence.family_there) {
        (Some(here), _) if here <= FAST_HERE => Route::Here(Why::FamilyFastHere),
        (Some(_), _) => Route::Hosted(Why::FamilySlowHere),
        (None, Some(there)) if there <= FAST_HERE && warm => {
            Route::Here(Why::SmallThereAndCacheWarm)
        }
        (None, Some(_)) => Route::Hosted(Why::FamilySlowHere),
        (None, None) if warm => Route::Here(Why::CacheWarm),
        (None, None) => Route::Hosted(Why::NothingKnown),
    }
}

/// What the store keeps for one command in one checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Timing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    here_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    here_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    there_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    there_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_at: Option<u64>,
}

impl Timing {
    fn touched_at(&self) -> u64 {
        [self.here_at, self.there_at, self.refused_at]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(0)
    }
}

/// The timings of every checkout on this machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    checkouts: std::collections::BTreeMap<String, std::collections::BTreeMap<String, Timing>>,
}

fn unix_secs(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn fresh(at: Option<u64>, max_age: Duration, now: u64) -> bool {
    at.is_some_and(|at| now.saturating_sub(at) <= max_age.as_secs())
}

/// A command as the store names it: trimmed, its runs of blanks made one.
pub fn command_key(command: &str) -> Option<String> {
    let key = command.split_whitespace().collect::<Vec<_>>().join(" ");
    (!key.is_empty() && key.len() <= MAX_COMMAND_LEN).then_some(key)
}

/// A checkout as the store names it.
pub fn checkout_key(cwd: &Path) -> String {
    let folder = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    // The folder of the repository, so a command run from a subfolder and one
    // run from the root are timed as the same checkout's.
    folder
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(folder.as_path())
        .to_string_lossy()
        .into_owned()
}

/// What happened to a command, to remember.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It ran here and took this long.
    RanHere(Duration),
    /// The hosted runner ran it (not from its cache) and the whole call took this long.
    RanHosted(Duration),
    /// The host refused it for a reason about the command itself (the gateway
    /// does not take it as written, or its tree stood in the way): the next
    /// call would be refused the same way. A refusal for now (a busy machine,
    /// none to be had, the host's own trouble) is not one.
    HostRefused,
}

impl Store {
    /// The store at `path`; an absent or unreadable one is empty.
    pub fn read(path: &Path) -> Store {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).ok())
            .filter(|store| store.version == STORE_VERSION)
            .unwrap_or_default()
    }

    /// Remember `outcome` for `command` in `checkout`.
    pub fn record(&mut self, checkout: &str, command: &str, outcome: Outcome, now: SystemTime) {
        let Some(key) = command_key(command) else {
            return;
        };
        let now = unix_secs(now);
        self.version = STORE_VERSION;
        let commands = self.checkouts.entry(checkout.to_string()).or_default();
        let timing = commands.entry(key).or_default();
        let millis = |elapsed: Duration| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        match outcome {
            Outcome::RanHere(elapsed) => {
                timing.here_ms = Some(millis(elapsed));
                timing.here_at = Some(now);
            }
            Outcome::RanHosted(elapsed) => {
                timing.there_ms = Some(millis(elapsed));
                timing.there_at = Some(now);
                timing.refused_at = None;
            }
            Outcome::HostRefused => timing.refused_at = Some(now),
        }
        // Bounded: the entries touched longest ago go first.
        while commands.len() > MAX_COMMANDS_PER_CHECKOUT {
            let Some(oldest) = commands
                .iter()
                .min_by_key(|(_, timing)| timing.touched_at())
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            commands.remove(&oldest);
        }
        while self.checkouts.len() > MAX_CHECKOUTS {
            let Some(oldest) = self
                .checkouts
                .iter()
                .min_by_key(|(_, commands)| {
                    commands.values().map(Timing::touched_at).max().unwrap_or(0)
                })
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.checkouts.remove(&oldest);
        }
    }

    /// What the store knows of `command` in `checkout`: its own times, its
    /// family's, and whether the host refused it lately. The rest of
    /// [`Evidence`] is left as it was.
    pub fn fill(&self, evidence: &mut Evidence, checkout: &str, command: &str, now: SystemTime) {
        let now = unix_secs(now);
        let Some(commands) = self.checkouts.get(checkout) else {
            return;
        };
        let recent = |at: Option<u64>| fresh(at, EVIDENCE_MAX_AGE, now);
        if let Some(timing) = command_key(command).and_then(|key| commands.get(&key)) {
            evidence.here = timing
                .here_ms
                .filter(|_| recent(timing.here_at))
                .map(Duration::from_millis);
            evidence.there = timing
                .there_ms
                .filter(|_| recent(timing.there_at))
                .map(Duration::from_millis);
            evidence.refused_lately = fresh(timing.refused_at, REFUSAL_MAX_AGE, now);
        }
        let Some(own_family) = family(command) else {
            return;
        };
        let (mut slowest_here, mut slowest_there) = (None, None);
        for (other, timing) in commands {
            if family(other).as_deref() != Some(own_family.as_str()) {
                continue;
            }
            if recent(timing.here_at) {
                slowest_here = slowest_here.max(timing.here_ms);
            }
            if recent(timing.there_at) {
                slowest_there = slowest_there.max(timing.there_ms);
            }
        }
        evidence.family_here = slowest_here.map(Duration::from_millis);
        evidence.family_there = slowest_there.map(Duration::from_millis);
    }

    /// Write the store to `path`, through a temporary file beside it.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let folder = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(folder)?;
        let temporary = folder.join(format!(".{STORE_FILE}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, serde_json::to_vec(self)?)?;
        std::fs::rename(&temporary, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
    }
}

/// Where the timings are kept: `~/.contextstream/check-times.json`.
pub fn store_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream").join(STORE_FILE))
}

/// Remember `outcome` for `command` run in `cwd`. Best effort: a store that
/// cannot be written loses one timing, nothing else.
pub fn remember(cwd: &Path, command: &str, outcome: Outcome) {
    let Some(path) = store_path() else {
        return;
    };
    remember_at(&path, cwd, command, outcome, SystemTime::now());
}

/// [`remember`], with the store's path and the time given.
pub fn remember_at(path: &Path, cwd: &Path, command: &str, outcome: Outcome, now: SystemTime) {
    let mut store = Store::read(path);
    store.record(&checkout_key(cwd), command, outcome, now);
    let _ = store.write(path);
}

/// Where `command`, run in `cwd`, goes, from everything this machine knows.
pub fn route(command: &str, cwd: &Path) -> Route {
    let store = store_path()
        .map(|path| Store::read(&path))
        .unwrap_or_default();
    decide(&evidence_with(
        &store,
        command,
        cwd,
        std::env::var_os("PATH").as_deref(),
        dirs::home_dir().as_deref(),
        |name| std::env::var_os(name).map(PathBuf::from),
        forced_in_env(),
        SystemTime::now(),
    ))
}

/// The evidence for `command` run in `cwd`, with the machine's state given.
#[allow(clippy::too_many_arguments)]
pub fn evidence_with(
    store: &Store,
    command: &str,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<PathBuf>,
    forced: bool,
    now: SystemTime,
) -> Evidence {
    // A line that changes folder first runs its check there.
    let folder = check_of(command).0.map(|folder| cwd.join(folder));
    let run_in = folder.as_deref().unwrap_or(cwd);
    let here = |program: &str| installed_in(program, run_in, path_var);
    let mut evidence = Evidence {
        forced: forced || forced_in_command(command),
        // The line as typed runs its queue wrapper first.
        installed: program(command).is_some_and(here) && queue_wrapper(command).is_none_or(here),
        formatter: is_formatter(command),
        warm_cache: warm_cache(command, run_in, home, env, now),
        ..Evidence::default()
    };
    store.fill(&mut evidence, &checkout_key(cwd), command, now);
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(seconds: u64) -> Option<Duration> {
        Some(Duration::from_secs(seconds))
    }

    fn installed() -> Evidence {
        Evidence {
            installed: true,
            ..Evidence::default()
        }
    }

    #[test]
    fn a_check_goes_to_the_hosted_runner_only_when_the_evidence_says_it_helps() {
        use Route::{Here, Hosted};
        let cases: Vec<(&str, Evidence, Route)> = vec![
            (
                "the program is not on this machine",
                Evidence {
                    warm_cache: Some(true),
                    here: secs(1),
                    ..Evidence::default()
                },
                Hosted(Why::NotInstalledHere),
            ),
            (
                "nothing known and no build cache here",
                Evidence {
                    warm_cache: Some(false),
                    ..installed()
                },
                Hosted(Why::NothingKnown),
            ),
            (
                "nothing known about a toolchain whose cache cannot be judged",
                installed(),
                Hosted(Why::NothingKnown),
            ),
            (
                "nothing timed yet, but the build cache here is warm",
                Evidence {
                    warm_cache: Some(true),
                    ..installed()
                },
                Here(Why::CacheWarm),
            ),
            (
                "a formatter, whatever else is known",
                Evidence {
                    formatter: true,
                    here: secs(300),
                    there: secs(1),
                    ..installed()
                },
                Here(Why::Formatter),
            ),
            (
                "it ran here in a few seconds",
                Evidence {
                    here: secs(4),
                    ..installed()
                },
                Here(Why::FastHere),
            ),
            (
                "fast here, even where the hosted run was faster still",
                Evidence {
                    here: secs(5),
                    there: secs(3),
                    ..installed()
                },
                Here(Why::FastHere),
            ),
            (
                "slow here and never timed there",
                Evidence {
                    here: secs(240),
                    warm_cache: Some(true),
                    ..installed()
                },
                Hosted(Why::SlowHere),
            ),
            (
                "slow here, faster there",
                Evidence {
                    here: secs(240),
                    there: secs(70),
                    ..installed()
                },
                Hosted(Why::FasterThere),
            ),
            (
                "slow in both places, slower there",
                Evidence {
                    here: secs(90),
                    there: secs(140),
                    ..installed()
                },
                Here(Why::FasterHere),
            ),
            (
                "small on the hosted runner, and the cache here is warm: timed here next",
                Evidence {
                    there: secs(6),
                    warm_cache: Some(true),
                    ..installed()
                },
                Here(Why::SmallThereAndCacheWarm),
            ),
            (
                "small on the hosted runner, but no cache here",
                Evidence {
                    there: secs(6),
                    warm_cache: Some(false),
                    ..installed()
                },
                Hosted(Why::SlowHere),
            ),
            (
                "a new command of a family that is fast here",
                Evidence {
                    family_here: secs(5),
                    ..installed()
                },
                Here(Why::FamilyFastHere),
            ),
            (
                "a new command of a family with a slow run here, warm cache or not",
                Evidence {
                    family_here: secs(200),
                    warm_cache: Some(true),
                    ..installed()
                },
                Hosted(Why::FamilySlowHere),
            ),
            (
                "the host refused it lately",
                Evidence {
                    refused_lately: true,
                    here: secs(200),
                    ..installed()
                },
                Here(Why::HostRefusedIt),
            ),
            (
                "the person forced the hosted runner",
                Evidence {
                    forced: true,
                    formatter: true,
                    refused_lately: true,
                    here: secs(1),
                    ..installed()
                },
                Hosted(Why::Forced),
            ),
        ];
        for (case, evidence, expected) in cases {
            assert_eq!(decide(&evidence), expected, "{case}: {evidence:?}");
        }
    }

    #[test]
    fn the_switch_forces_the_hosted_runner_in_the_environment_or_on_the_line() {
        for value in ["always", "ALWAYS", " force ", "remote"] {
            assert!(forced_value(Some(value)), "{value}");
        }
        for value in ["on", "1", "true", "off", ""] {
            assert!(!forced_value(Some(value)), "{value}");
        }
        assert!(!forced_value(None));
        assert!(forced_in_command(
            "CONTEXTSTREAM_HOSTED_TOOLS=always go test ./..."
        ));
        assert!(forced_in_command(
            "cd api && CONTEXTSTREAM_HOSTED_TOOLS='force' cargo test"
        ));
        assert!(!forced_in_command(
            "CONTEXTSTREAM_HOSTED_TOOLS=off go test ./..."
        ));
        assert!(!forced_in_command(
            "MY_CONTEXTSTREAM_HOSTED_TOOLS=always go test ./..."
        ));
        assert!(!forced_in_command("go test ./..."));
    }

    #[test]
    fn a_command_is_read_for_its_program_family_and_kind() {
        assert_eq!(
            check_of("cd crates/api && RUSTFLAGS=-Dwarnings cargo test -p api 2>&1 | tail -5"),
            (Some("crates/api"), "RUSTFLAGS=-Dwarnings cargo test -p api")
        );
        assert_eq!(check_of("go vet ./... > vet.txt"), (None, "go vet ./..."));
        assert_eq!(
            check_of("go test -run \"A|B\" ./models/git/"),
            (None, "go test -run \"A")
        );
        assert_eq!(check_of("cd one two && make"), (None, "cd one two"));
        assert_eq!(
            program("cd crates/api && RUSTFLAGS=-Dwarnings cargo test -p api 2>&1 | tail -5"),
            Some("cargo")
        );
        assert_eq!(
            family("cd crates/api && cargo test -p api 2>&1 | tail -5").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            program("timeout 560 go test ./tests/integration"),
            Some("go")
        );
        assert_eq!(
            family("GOFLAGS=-mod=mod timeout -k 5 10m go test ./...").as_deref(),
            Some("go test")
        );
        assert!(is_formatter("timeout 30 gofmt -l ."));
        assert_eq!(program("timeout 30"), None);
        assert_eq!(program("go test ./models/git/ -run X"), Some("go"));
        assert_eq!(
            program("GOFLAGS=-mod=mod CGO_ENABLED=0 go vet ./..."),
            Some("go")
        );
        assert_eq!(program("  ./gradlew test"), Some("./gradlew"));
        assert_eq!(program(""), None);

        assert_eq!(
            family("go test ./models/git/ -run X").as_deref(),
            Some("go test")
        );
        assert_eq!(family("go test -count=1 ./...").as_deref(), Some("go test"));
        assert_eq!(
            family("cargo +nightly clippy --workspace").as_deref(),
            Some("cargo clippy")
        );
        assert_eq!(
            family("/usr/local/go/bin/go build ./...").as_deref(),
            Some("go build")
        );
        assert_eq!(
            family("pytest tests/unit/test_a.py").as_deref(),
            Some("pytest")
        );
        assert_eq!(family("pytest").as_deref(), Some("pytest"));
        assert_eq!(family("npm run lint").as_deref(), Some("npm run"));
        assert_eq!(family("FOO=1"), None);

        for formatter in [
            "gofmt -l services models",
            "gofmt -d a.go",
            "go fmt ./...",
            "cargo fmt --all -- --check",
            "cargo +nightly fmt",
            "prettier --check .",
            "ruff format --check src",
            "/usr/bin/black --check .",
            "terraform fmt -check",
        ] {
            assert!(is_formatter(formatter), "{formatter}");
        }
        for other in [
            "go test ./...",
            "go vet ./...",
            "cargo clippy",
            "ruff check src",
            "npm test",
            "format-all",
        ] {
            assert!(!is_formatter(other), "{other}");
        }
    }

    /// A program's name is no reason to read past it. Unless
    /// `CONTEXTSTREAM_QUEUE_WRAPPERS` names it, `pool-heavy` (a real wrapper's
    /// name, used here on purpose) is a program like any other, and a line
    /// behind it is read as typed, as it was before wrappers were read past.
    #[test]
    fn with_no_queue_wrapper_named_a_line_behind_one_is_read_as_typed() {
        let line = "pool-heavy cargo test -p api";
        assert_eq!(program(line), Some("pool-heavy"));
        assert_eq!(family(line).as_deref(), Some("pool-heavy cargo"));
        assert!(!is_formatter("pool-heavy cargo fmt --all -- --check"));
        assert_eq!(program("pool-heavy"), Some("pool-heavy"));
    }

    /// On a shared machine a heavy check waits for a local slot (`pool-heavy
    /// cargo test`): the check is the command the wrapper runs, as it is the
    /// command `timeout` runs. The wrapper stands after the assignments and
    /// may run a `timeout`; it takes no options and runs its first word, so a
    /// line with an option or an assignment after it, or with it after a
    /// `timeout`, is read as it always was.
    #[test]
    fn a_check_behind_a_local_queue_wrapper_is_read_as_the_check_it_runs() {
        assert_eq!(
            program("pool-heavy cargo test --locked -p api"),
            Some("cargo")
        );
        assert_eq!(
            family("pool-heavy cargo test --locked -p api").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            program("/usr/local/bin/pool-heavy cargo clippy --workspace"),
            Some("cargo")
        );
        assert_eq!(
            family(
                "cd crates/api && RUSTFLAGS=-Dwarnings pool-heavy cargo test -p api 2>&1 | tail -5"
            )
            .as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            family("pool-heavy timeout 560 go test ./tests/integration").as_deref(),
            Some("go test")
        );
        assert!(is_formatter("pool-heavy cargo fmt --all -- --check"));
        assert!(!is_formatter("pool-heavy cargo test"));
        assert_eq!(program("pool-heavy"), None);
        for line in [
            "timeout 560 pool-heavy go test ./tests/integration",
            "pool-heavy FOO=1 cargo test",
            "pool-heavy -n 2 cargo test",
        ] {
            assert_eq!(program(line), Some("pool-heavy"), "{line}");
        }
        assert_eq!(program("pool-heavier cargo test"), Some("pool-heavier"));
        assert_eq!(program("echo pool-heavy cargo test"), Some("echo"));
    }

    /// The hosted runner is sent the line without the wrapper and its blanks,
    /// the rest as typed; a line this does not read past is sent as it is.
    #[test]
    fn the_hosted_runner_is_sent_the_check_without_its_queue_wrapper() {
        for (line, sent) in [
            (
                "pool-heavy cargo test --locked -p api",
                "cargo test --locked -p api",
            ),
            (
                "cd crates/api && FOO=1 /usr/local/bin/pool-heavy \ttimeout 560 cargo test -p api 2>&1 | tail -5",
                "cd crates/api && FOO=1 timeout 560 cargo test -p api 2>&1 | tail -5",
            ),
        ] {
            assert_eq!(without_queue_wrapper(line), sent, "{line}");
        }
        for line in [
            "cargo test --locked -p api",
            "timeout 560 pool-heavy go test ./tests/integration",
            "pool-heavy FOO=1 cargo test",
            "pool-heavy -n 2 cargo test",
            "pool-heavy",
            "pool-heavy\ncargo test",
            "echo pool-heavy cargo test",
        ] {
            assert!(
                matches!(without_queue_wrapper(line), Cow::Borrowed(same) if same == line),
                "{line:?}"
            );
        }
    }

    /// The wrapper is the word the shell runs, and the line is cut at it: a
    /// `pool-heavy` the shell reads as part of another word (in a quoted or
    /// escaped value, in a substitution, glued to an escape) is no wrapper.
    /// Cut there, the line sent would set another value, or run something
    /// else, than the line typed: it is sent, and read, as typed.
    #[test]
    fn a_wrapper_word_the_shell_reads_inside_another_word_is_no_wrapper() {
        for (line, first) in [
            // FOO is `a pool-heavy b`.
            (r#"FOO="a pool-heavy b" cargo test -p api"#, "pool-heavy"),
            // A is `'`, B is ` pool-heavy x`.
            (r#"A="'" B=' pool-heavy x' cargo test -p api"#, "pool-heavy"),
            // FOO is `a pool-heavy`, and the command is `cargo test`.
            ("FOO=a\\ pool-heavy cargo test -p api", "pool-heavy"),
            (
                "FOO=$( pool-heavy cargo build) cargo test -p api",
                "pool-heavy",
            ),
            (
                "FOO=` pool-heavy cargo build` cargo test -p api",
                "pool-heavy",
            ),
            // The program is `xpool-heavy`.
            ("x\\pool-heavy cargo test -p api", "x\\pool-heavy"),
        ] {
            assert!(
                matches!(without_queue_wrapper(line), Cow::Borrowed(same) if same == line),
                "{line:?} was sent as {:?}",
                without_queue_wrapper(line)
            );
            // Read as it was before wrappers were read past.
            assert_eq!(program(line), Some(first), "{line:?}");
        }
    }

    /// A line comes from a shell, which runs the wrapper by name or by path.
    /// Only a wrapper that is a program found there is read past; any other
    /// (a person's own function or alias of that name, or none) leaves the
    /// line as typed, as it was before wrappers were read past.
    #[test]
    fn only_a_wrapper_found_on_path_is_read_past() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(repo.join("tools")).unwrap();
        let path_var = std::env::join_paths([&bin]).unwrap();
        let read = |line: &str| without_queue_wrapper_in(line, &repo, Some(&path_var)).into_owned();
        let absolute = format!("{}/pool-heavy cargo test", bin.display());
        let lines = [
            "pool-heavy cargo test",
            "cd tools && ./pool-heavy cargo test",
            absolute.as_str(),
        ];

        // Nowhere: each is as typed.
        for line in lines {
            assert_eq!(read(line), line);
            assert!(!queue_wrapper_found(line, &repo, Some(&path_var)), "{line}");
        }
        assert_eq!(
            without_queue_wrapper_in("pool-heavy cargo test", &repo, None),
            "pool-heavy cargo test"
        );

        // On PATH, by its path, and in the folder the line changes to.
        std::fs::write(bin.join("pool-heavy"), "").unwrap();
        std::fs::write(repo.join("tools/pool-heavy"), "").unwrap();
        assert_eq!(read(lines[0]), "cargo test");
        assert_eq!(read(lines[1]), "cd tools && cargo test");
        assert_eq!(read(lines[2]), "cargo test");
        // A line with no wrapper, found or not, is as typed.
        assert_eq!(read("cargo test -p api"), "cargo test -p api");
        assert_eq!(
            read(r#"FOO="a pool-heavy b" cargo test"#),
            r#"FOO="a pool-heavy b" cargo test"#
        );
    }

    /// A queued check needs its wrapper and its program here, and its build
    /// cache is its program's. Its timings are kept under the line as typed,
    /// as a `timeout` line's are, and count for its family: a queued run here
    /// that waited for a slot says checks of its family are slow here.
    #[test]
    fn a_check_behind_a_local_queue_wrapper_is_routed_as_the_check_it_runs() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        let bin = temp.path().join("bin");
        for folder in [
            home.clone(),
            repo.join(".git"),
            repo.join("target/debug"),
            bin.clone(),
        ] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(bin.join("pool-heavy"), "").unwrap();
        let path_var = std::env::join_paths([&bin]).unwrap();
        let now = SystemTime::now();
        let evidence = |store: &Store, command: &str| {
            evidence_with(
                store,
                command,
                &repo,
                Some(&path_var),
                Some(&home),
                |_| None,
                false,
                now,
            )
        };
        let queued = "pool-heavy cargo test --locked -p api";

        // The wrapper is here and cargo is not: the check cannot run here.
        assert!(!evidence(&Store::default(), queued).installed);
        std::fs::write(bin.join("cargo"), "").unwrap();
        let both = evidence(&Store::default(), queued);
        assert!(both.installed && both.warm_cache == Some(true), "{both:?}");
        // Cargo is here and the wrapper is not: the line as typed cannot start here.
        std::fs::remove_file(bin.join("pool-heavy")).unwrap();
        assert_eq!(
            decide(&evidence(&Store::default(), queued)),
            Route::Hosted(Why::NotInstalledHere)
        );
        std::fs::write(bin.join("pool-heavy"), "").unwrap();

        let mut store = Store::default();
        store.record(
            &checkout_key(&repo),
            queued,
            Outcome::RanHere(Duration::from_secs(400)),
            now,
        );
        assert_eq!(
            decide(&evidence(&store, queued)),
            Route::Hosted(Why::SlowHere)
        );
        let bare = evidence(&store, "cargo test --locked -p api");
        assert_eq!(bare.here, None, "the bare line is timed on its own");
        assert_eq!(decide(&bare), Route::Hosted(Why::FamilySlowHere));
    }

    #[test]
    fn a_program_is_installed_when_the_path_or_the_folder_holds_it() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("go"), "").unwrap();
        std::fs::write(temp.path().join("gradlew"), "").unwrap();
        let path_var = std::env::join_paths([bin.clone(), temp.path().join("absent")]).unwrap();

        assert!(installed_in("go", temp.path(), Some(&path_var)));
        assert!(!installed_in("cargo", temp.path(), Some(&path_var)));
        assert!(!installed_in("go", temp.path(), None));
        assert!(installed_in("./gradlew", temp.path(), Some(&path_var)));
        assert!(!installed_in("./mvnw", temp.path(), Some(&path_var)));
        assert!(installed_in(
            bin.join("go").to_str().unwrap(),
            temp.path(),
            None
        ));
    }

    #[test]
    fn a_build_cache_is_warm_only_when_it_was_written_lately() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join("crates/api")).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let now = SystemTime::now();
        let later = now + Duration::from_secs(30 * 24 * 3600);
        let no_env = |_: &str| None;
        let warm = |command: &str, cwd: &Path, at: SystemTime| {
            warm_cache(command, cwd, Some(&home), no_env, at)
        };

        // Go: its build cache in the home folder.
        assert_eq!(
            warm("go test ./...", &repo, now),
            None,
            "no cache folder at all"
        );
        std::fs::create_dir_all(home.join(".cache/go-build")).unwrap();
        assert_eq!(warm("go test ./...", &repo, now), Some(true));
        assert_eq!(
            warm("go test ./...", &repo, later),
            Some(false),
            "a month old"
        );
        let elsewhere = temp.path().join("gocache");
        assert_eq!(
            warm_cache(
                "go build ./...",
                &repo,
                Some(&home),
                |name| (name == "GOCACHE").then(|| elsewhere.clone()),
                now
            ),
            Some(false),
            "GOCACHE names a folder that is not there"
        );

        // Cargo: the target folder of the workspace, from any folder inside it.
        assert_eq!(
            warm("cargo test -p api", &repo.join("crates/api"), now),
            Some(false)
        );
        std::fs::create_dir_all(repo.join("target/debug")).unwrap();
        assert_eq!(
            warm("cargo test -p api", &repo.join("crates/api"), now),
            Some(true)
        );
        assert_eq!(
            warm("cargo test -p api", &repo.join("crates/api"), later),
            Some(false)
        );

        // A line that changes folder first is judged in that folder.
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo"), "").unwrap();
        let path_var = std::env::join_paths([bin]).unwrap();
        let evidence = evidence_with(
            &Store::default(),
            "cd crates/api && cargo test -p api 2>&1 | tail -5",
            &repo,
            Some(&path_var),
            Some(&home),
            no_env,
            false,
            now,
        );
        assert!(
            evidence.installed && evidence.warm_cache == Some(true),
            "{evidence:?}"
        );

        // Node: installed packages.
        assert_eq!(warm("npm test", &repo, now), Some(false));
        std::fs::create_dir_all(repo.join("node_modules")).unwrap();
        assert_eq!(warm("npm test", &repo.join("crates"), now), Some(true));

        // An interpreter needs no cache; an unknown tool is not judged.
        assert_eq!(warm("pytest tests", &repo, now), Some(true));
        assert_eq!(warm("make test", &repo, now), None);
        assert_eq!(warm("./gradlew test", &repo, now), None);
    }

    #[test]
    fn timings_are_kept_per_checkout_and_age_out() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("models/git")).unwrap();
        let other = temp.path().join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        let path = temp.path().join("state").join(STORE_FILE);
        let now = SystemTime::now();
        let unit = "go test ./models/git/ -run TestBranch -count=1";

        // Timed from a subfolder, read from the root: one checkout.
        remember_at(
            &path,
            &repo.join("models/git"),
            "go  test ./models/git/   -run TestBranch -count=1",
            Outcome::RanHere(Duration::from_millis(2300)),
            now,
        );
        remember_at(
            &path,
            &repo,
            unit,
            Outcome::RanHosted(Duration::from_millis(3700)),
            now,
        );
        remember_at(
            &path,
            &repo,
            "go test ./tests/integration",
            Outcome::HostRefused,
            now,
        );
        let store = Store::read(&path);

        let mut evidence = Evidence::default();
        store.fill(&mut evidence, &checkout_key(&repo), unit, now);
        assert_eq!(evidence.here, Some(Duration::from_millis(2300)));
        assert_eq!(evidence.there, Some(Duration::from_millis(3700)));
        assert!(!evidence.refused_lately);
        assert_eq!(evidence.family_here, Some(Duration::from_millis(2300)));

        // A command not yet timed takes its family's evidence.
        let mut new = Evidence::default();
        store.fill(
            &mut new,
            &checkout_key(&repo),
            "go test ./services/pull/",
            now,
        );
        assert_eq!((new.here, new.there), (None, None));
        assert_eq!(new.family_here, Some(Duration::from_millis(2300)));
        // Another family, and another checkout, know nothing of it.
        let mut build = Evidence::default();
        store.fill(&mut build, &checkout_key(&repo), "go build ./...", now);
        assert_eq!(build, Evidence::default());
        let mut elsewhere = Evidence::default();
        store.fill(&mut elsewhere, &checkout_key(&other), unit, now);
        assert_eq!(elsewhere, Evidence::default());

        // The refusal lasts a day; the timings a week.
        let mut refused = Evidence::default();
        store.fill(
            &mut refused,
            &checkout_key(&repo),
            "go test ./tests/integration",
            now,
        );
        assert!(refused.refused_lately);
        let mut next_day = Evidence::default();
        store.fill(
            &mut next_day,
            &checkout_key(&repo),
            "go test ./tests/integration",
            now + Duration::from_secs(25 * 3600),
        );
        assert!(!next_day.refused_lately);
        let mut next_month = Evidence::default();
        store.fill(
            &mut next_month,
            &checkout_key(&repo),
            unit,
            now + Duration::from_secs(30 * 24 * 3600),
        );
        assert_eq!(next_month, Evidence::default());

        // A hosted run that worked clears the refusal.
        remember_at(
            &path,
            &repo,
            "go test ./tests/integration",
            Outcome::RanHosted(Duration::from_secs(9)),
            now,
        );
        let mut cleared = Evidence::default();
        Store::read(&path).fill(
            &mut cleared,
            &checkout_key(&repo),
            "go test ./tests/integration",
            now,
        );
        assert!(!cleared.refused_lately);
    }

    #[test]
    fn the_store_is_bounded_and_a_broken_file_is_an_empty_store() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(STORE_FILE);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Store::read(&path), Store::default());

        let mut store = Store::default();
        let start = SystemTime::now();
        for index in 0..(MAX_COMMANDS_PER_CHECKOUT as u64 + 20) {
            store.record(
                "/repo",
                &format!("go test ./pkg{index}"),
                Outcome::RanHere(Duration::from_secs(1)),
                start + Duration::from_secs(index),
            );
        }
        let commands = &store.checkouts["/repo"];
        assert_eq!(commands.len(), MAX_COMMANDS_PER_CHECKOUT);
        assert!(
            !commands.contains_key("go test ./pkg0"),
            "the oldest went first"
        );
        assert!(commands.contains_key(&format!("go test ./pkg{}", MAX_COMMANDS_PER_CHECKOUT + 19)));
        // A command too long to name is not kept.
        store.record(
            "/repo",
            &"x".repeat(MAX_COMMAND_LEN + 1),
            Outcome::RanHere(Duration::from_secs(1)),
            start,
        );
        assert_eq!(store.checkouts["/repo"].len(), MAX_COMMANDS_PER_CHECKOUT);
    }

    #[test]
    fn the_film_three_session_keeps_its_fast_checks_here() {
        // A Go repository whose toolchain and build cache are on the machine.
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("gitea");
        let bin = temp.path().join("bin");
        for folder in [home.join(".cache/go-build"), repo.join(".git"), bin.clone()] {
            std::fs::create_dir_all(folder).unwrap();
        }
        for program in ["go", "gofmt", "make"] {
            std::fs::write(bin.join(program), "").unwrap();
        }
        let path_var = std::env::join_paths([bin]).unwrap();
        let now = SystemTime::now();
        let route = |store: &Store, command: &str, forced: bool| {
            decide(&evidence_with(
                store,
                command,
                &repo,
                Some(&path_var),
                Some(&home),
                |_| None,
                forced,
                now,
            ))
        };
        let mut store = Store::default();

        // A local Go toolchain can serve these checks from the warm checkout.
        for command in [
            "gofmt -l models services routers modules",
            "go build ./...",
            "go test ./models/git/ -run TestProtectedBranchRequiredLinearHistory -count=1 -v",
            "go test ./models/git/ ./services/pull/ ./services/mergequeue/",
        ] {
            assert!(!route(&store, command, false).is_hosted(), "{command}");
        }
        // A machine without Go sends them all, the formatter too.
        let empty = std::env::join_paths([temp.path().join("nothing")]).unwrap();
        for command in ["gofmt -l models", "go build ./...", "go test ./models/git/"] {
            let evidence = evidence_with(
                &store,
                command,
                &repo,
                Some(&empty),
                Some(&home),
                |_| None,
                false,
                now,
            );
            assert_eq!(
                decide(&evidence),
                Route::Hosted(Why::NotInstalledHere),
                "{command}"
            );
        }
        // A tool whose cache cannot be judged goes there until it has been timed here.
        assert_eq!(
            route(&store, "make test-backend", false),
            Route::Hosted(Why::NothingKnown)
        );

        // The whole suite turns out slow here: it goes to the hosted runner
        // from then on, and so does a new command of its family, while the
        // unit test timed fast stays here.
        let checkout = checkout_key(&repo);
        store.record(
            &checkout,
            "go test ./...",
            Outcome::RanHere(Duration::from_secs(400)),
            now,
        );
        store.record(
            &checkout,
            "go test ./models/git/",
            Outcome::RanHere(Duration::from_secs(3)),
            now,
        );
        assert_eq!(
            route(&store, "go test ./...", false),
            Route::Hosted(Why::SlowHere)
        );
        assert_eq!(
            route(&store, "go test ./services/...", false),
            Route::Hosted(Why::FamilySlowHere)
        );
        assert_eq!(
            route(&store, "go test ./models/git/", false),
            Route::Here(Why::FastHere)
        );
        // And the person can still send everything.
        assert_eq!(
            route(&store, "go test ./models/git/", true),
            Route::Hosted(Why::Forced)
        );
        assert_eq!(
            route(
                &store,
                "CONTEXTSTREAM_HOSTED_TOOLS=always go test ./models/git/",
                false
            ),
            Route::Hosted(Why::Forced)
        );
    }
}
