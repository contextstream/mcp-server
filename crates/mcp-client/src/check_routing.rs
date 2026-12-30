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
//! 3. the host refused this command for a reason about the command itself
//!    (the gateway does not take it as written, or its tree stood in the
//!    way) in the last day, or ran it and could not stand by the run, for a
//!    reason that will still be there the next time: here. The same where such
//!    runs in the repository's checkouts say so together
//!    ([`Store::refused_elsewhere`]) and no run there of this one's own has
//!    counted within a week. A busy machine, none to be had or the host's own
//!    trouble is not remembered, and the next call asks again;
//! 4. the command is a formatter: here;
//! 5. this command was timed in both places: where it was faster;
//! 6. timed here only: here when it took at most [`FAST_HERE`], else there;
//! 7. timed there only: here when it was small there and the build cache
//!    here is warm (it is then timed here), else there;
//! 8. never timed, but commands of its family were, in this checkout: here
//!    when every one of them was fast here (or small there, with a warm
//!    cache), else there;
//! 9. nothing known in this checkout, and no warm build cache here: there;
//! 10. with a warm one: here, unless it (or, where it never ran, a command of
//!     its family) took longer than [`FAST_HERE`] in another checkout of the
//!     same repository: then there. A new worktree is so judged by what the
//!     others know, from its first check on.
//!
//! Times are kept per checkout in `~/.contextstream/check-times.json`: the
//! wall time of the last run here and of the last hosted run (never one the
//! host answered from its cache). An entry older than a week is not evidence.
//! A command is named as it would be typed at the checkout's top: `npm test`
//! in `packages/db` is another check than in `packages/ui`. What happens in
//! any checkout is also kept once for the whole repository, named by its git
//! folder, for the worktrees to come: agents make one for each task and remove
//! it afterwards.
//! A command that ended here in a moment, with a status that says it did not
//! get to run, leaves no time ([`tells_how_long`]): that moment is not how long
//! the check takes.
//! The file holds command lines and durations, and never leaves the machine.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::checkouts::repository_of;
use crate::command_hints::ENV_SWITCH;
use crate::line_programs::{missing_program_in, names_a_program};

/// A check that took at most this long here stays here: the hosted runner's
/// own start (sending the changed files, the round trip) costs a second or
/// more, so there is little for it to win.
pub const FAST_HERE: Duration = Duration::from_secs(20);

/// How long a timing is evidence.
pub const EVIDENCE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// How long a command the host refused for a reason about the command itself is not sent again.
const REFUSAL_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// How recently a build cache must have been written to count as warm.
const WARM_CACHE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const STORE_FILE: &str = "check-times.json";
const STORE_VERSION: u32 = 1;
/// How many checkouts are kept, each repository counting as one more.
const MAX_CHECKOUTS: usize = 256;
const MAX_COMMANDS_PER_CHECKOUT: usize = 256;
const MAX_COMMAND_LEN: usize = 2048;
/// How long a process waits for another one that is writing the store, which takes it a moment.
const LOCK_WAIT: Duration = Duration::from_millis(500);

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

/// Names the local queue wrappers of this machine: program names, separated
/// by commas (`CONTEXTSTREAM_QUEUE_WRAPPERS=queue-slot`). On a machine
/// several agents share, a heavy job may be typed behind one (`queue-slot
/// cargo test -p api`): it waits for one of the machine's few slots, then runs
/// the command that follows it, as it is. It takes no options. The check is
/// that command: it is matched, routed and sent to the hosted runner without
/// the wrapper, which has no queue to wait in there and which the service
/// would not take; where the line runs here, it runs as typed, so it waits for
/// its slot. Only a named wrapper that is a program on `PATH` is read past
/// ([`without_queue_wrapper_in`]): any other word is the person's shell's, as
/// it always was. Unset or empty, no wrapper is known.
pub const QUEUE_WRAPPERS_ENV: &str = "CONTEXTSTREAM_QUEUE_WRAPPERS";

/// Never a queue wrapper, whatever the list says: programs this client reads
/// itself (`env`, `timeout`), shells (they read their first word as a
/// script), programs that run as another user, and `xargs` (it adds its input
/// to the command). Read past, any of them would leave the hosted runner a
/// line that means something else than the line typed.
const NOT_QUEUE_WRAPPERS: &[&str] = &[
    "env", "timeout", "sh", "bash", "dash", "zsh", "ksh", "fish", "sudo", "doas", "su", "runuser",
    "pkexec", "xargs",
];

/// The local queue wrappers a value of [`QUEUE_WRAPPERS_ENV`] names: its
/// entries, without the blanks around them, that are plain program names
/// (ASCII letters, digits, `.`, `_`, `-`). Any other entry is ignored: a path,
/// a name with a blank or a quote in it is no program name to compare a word
/// by. So is an entry that names a program that is never a queue wrapper
/// ([`NOT_QUEUE_WRAPPERS`]).
pub fn queue_wrappers(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
        .filter(|name| !NOT_QUEUE_WRAPPERS.contains(name))
        .map(str::to_string)
        .collect()
}

/// The local queue wrappers this process's environment names.
pub fn queue_wrappers_in_env() -> Vec<String> {
    queue_wrappers(std::env::var(QUEUE_WRAPPERS_ENV).ok().as_deref())
}

/// The local queue wrappers that apply to `line`, a line a tool's hints take
/// as typed: `wrappers` without the line's own program. Such a line is the
/// check already, so its program is no wrapper even where the list names it
/// (with `cargo` named, `cargo clippy` is not a `clippy` program behind a
/// wrapper), while a wrapper in front of another line is read past as before.
pub fn queue_wrappers_of_check(line: &str, wrappers: &[String]) -> Vec<String> {
    let own = program(line).map(program_name);
    wrappers
        .iter()
        .filter(|name| Some(name.as_str()) != own)
        .cloned()
        .collect()
}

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

/// The word a line begins with when it changes to a folder first.
const CD: &str = "cd";

/// The folder a line changes to first (`cd <folder> &&`), if it does, and the rest of the line. One
/// in quotes is read without them, with the blanks in it. Another one with blanks is the shell's
/// alone to read (a substitution, an escape): the line then has no folder here.
fn folder_of(line: &str) -> (Option<&str>, &str) {
    let (folder, rest) = folder_as_typed(line);
    (folder.map(|(folder, _)| folder), rest)
}

/// What [`folder_of`] reads, and whether the folder stands in quotes there.
fn folder_as_typed(line: &str) -> (Option<(&str, bool)>, &str) {
    let line = line.trim();
    let after = line
        .strip_prefix(CD)
        .and_then(|after| after.strip_prefix(' '))
        .unwrap_or_default()
        .trim_start();
    // What the shell still makes something else of between the quotes.
    for (quote, read) in [('\'', &[][..]), ('"', &['$', '`', '\\'][..])] {
        let quoted = after
            .strip_prefix(quote)
            .and_then(|after| after.split_once(quote))
            .and_then(|(folder, rest)| Some((folder, rest.trim_start().strip_prefix("&&")?)));
        match quoted {
            Some((folder, rest)) if !folder.contains(read) => {
                return (Some((folder, true)), rest.trim_start());
            }
            _ => {}
        }
    }
    match after.split_once("&&") {
        Some((folder, rest))
            if !folder.trim().is_empty() && !folder.trim().contains(char::is_whitespace) =>
        {
            (Some((folder.trim(), false)), rest.trim_start())
        }
        _ => (None, line),
    }
}

/// The check inside a line a hosted tool takes whole: what follows a leading
/// `cd <folder> &&`, up to the first pipe, redirection or separator. Returns
/// the folder, if the line changes to one, and the check. Only the check's
/// first words are read from it (its program, its subcommand), so a `|`
/// inside a quoted argument cutting it short does no harm.
pub fn check_of(line: &str) -> (Option<&str>, &str) {
    let (folder, rest) = folder_of(line);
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
pub(crate) fn is_assignment(word: &str) -> bool {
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

/// The local queue wrapper in front of a line's check: a word, after the
/// check's assignments, whose program name is one of `wrappers` (see
/// [`QUEUE_WRAPPERS_ENV`]), when what follows it is a command: it runs its
/// first word as a program, so an option or an assignment there is not.
/// The words up to it and the wrapper itself are plain: a quote, an escape or
/// a substitution among them can make it part of another word
/// (`FOO="a queue-slot b" cargo test` sets FOO to `a queue-slot b`).
fn queue_wrapper<'a>(line: &'a str, wrappers: &[String]) -> Option<&'a str> {
    let check = check_of(line).1;
    let mut words = check
        .split_whitespace()
        .skip_while(|word| is_assignment(word));
    let wrapper = words.next().filter(|word| {
        wrappers
            .iter()
            .any(|name| name.as_str() == program_name(word))
    })?;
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
pub fn queue_wrapper_found(
    line: &str,
    wrappers: &[String],
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> bool {
    let folder = check_of(line).0.map(|folder| cwd.join(folder));
    let run_in = folder.as_deref().unwrap_or(cwd);
    queue_wrapper(line, wrappers).is_some_and(|wrapper| installed_in(wrapper, run_in, path_var))
}

/// [`without_queue_wrapper`] where the wrapper is found
/// ([`queue_wrapper_found`]); where it is not, the line as typed, read as it
/// was before wrappers were read past: it is the person's shell's to run.
pub fn without_queue_wrapper_in<'a>(
    line: &'a str,
    wrappers: &[String],
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Cow<'a, str> {
    if queue_wrapper_found(line, wrappers, cwd, path_var) {
        without_queue_wrapper(line, wrappers)
    } else {
        Cow::Borrowed(line)
    }
}

/// The line as the hosted runner is to be sent it, and as its hints are
/// matched: without the local queue wrapper in front of its check
/// (`cd api && queue-slot cargo test` is `cd api && cargo test`). Any other
/// line is returned as it is. Where the line comes from a shell, see
/// [`without_queue_wrapper_in`].
pub fn without_queue_wrapper<'a>(line: &'a str, wrappers: &[String]) -> Cow<'a, str> {
    let Some(wrapper) = queue_wrapper(line, wrappers) else {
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

/// What the local queue wrapper in front of a line's check runs: the rest of
/// the line after it, which the check's program, family and kind are read
/// from. A line with no wrapper is returned whole.
fn behind_queue_wrapper<'a>(line: &'a str, wrappers: &[String]) -> &'a str {
    match queue_wrapper(line, wrappers) {
        // The wrapper is a slice of the line.
        Some(wrapper) => {
            &line[wrapper.as_ptr() as usize + wrapper.len() - line.as_ptr() as usize..]
        }
        None => line,
    }
}

/// The words of a line's check after its leading `NAME=value` assignments,
/// and after a `time` or a `timeout <duration>` put in front of it: the check
/// is what they run.
fn words(command: &str) -> Vec<&str> {
    let mut words: Vec<&str> = check_of(command)
        .1
        .split_whitespace()
        .skip_while(|word| is_assignment(word))
        .collect();
    if words.first() == Some(&"time") {
        words = words
            .into_iter()
            .skip(1)
            .skip_while(|word| *word == "-p" || is_assignment(word))
            .collect();
    }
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
/// use the same toolchain and the same cache. None behind a word of the
/// shell's own (`export`, a `cd` that only the shell can read): what stands
/// there is some check or other.
pub fn family(command: &str) -> Option<String> {
    let words = words(command);
    let first = words.first().filter(|word| names_a_program(word))?;
    let program = program_name(first);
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
    /// The host refused this command, for a reason about the command itself, lately, or did not
    /// stand by its run of it ([`Outcome::RunDidNotCount`]).
    pub refused_lately: bool,
    /// Its runs there did not count, as the repository's checkouts say together
    /// ([`Store::refused_elsewhere`]).
    pub refused_elsewhere: bool,
    /// The hosted tool that either is about, where it is known: another one may do what it cannot.
    pub refused_by: Option<String>,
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
    /// What other checkouts of the repository know of it ([`Store::elsewhere`]). Asked only
    /// where this one knows nothing and its build cache is warm.
    pub elsewhere: Option<Duration>,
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
    SlowElsewhere,
    NothingKnown,
}

impl Why {
    /// The reason in words, with the times in `evidence` it was decided on: for a person who
    /// asks why a command runs where it does (`run -v`).
    pub fn words(self, evidence: &Evidence) -> String {
        let took =
            |time: Option<Duration>| format!("{:.1} s", time.unwrap_or_default().as_secs_f64());
        match self {
            Why::Forced => "every supported check is sent to the service".to_string(),
            Why::NotInstalledHere => "its program is not installed here".to_string(),
            Why::Formatter => "it formats files, which is done here".to_string(),
            Why::HostRefusedIt => match evidence.refused_lately {
                true => "the service refused this command within the last day, or its run there did not count",
                false => "in one of the repository's checkouts, its run on the service did not count within the last day",
            }
            .to_string(),
            Why::FasterHere | Why::FasterThere => format!(
                "its last run took {} here and {} on the service",
                took(evidence.here),
                took(evidence.there)
            ),
            Why::FastHere => format!("its last run took {} here", took(evidence.here)),
            Why::SlowHere => match evidence.here {
                Some(_) => format!("its last run took {} here", took(evidence.here)),
                None => format!("its last run took {} on the service", took(evidence.there)),
            },
            Why::SmallThereAndCacheWarm => format!(
                "{} took {} on the service, and the build cache here is warm",
                match evidence.there {
                    Some(_) => "its last run",
                    None => "the slowest command like it",
                },
                took(evidence.there.or(evidence.family_there))
            ),
            Why::FamilyFastHere | Why::FamilySlowHere => match evidence.family_here {
                Some(_) => format!(
                    "the slowest command like it took {} here",
                    took(evidence.family_here)
                ),
                None => format!(
                    "the slowest command like it took {} on the service",
                    took(evidence.family_there)
                ),
            },
            Why::CacheWarm => "it was never timed, and the build cache here is warm".to_string(),
            Why::SlowElsewhere => format!(
                "it was never timed in this checkout, and in another one of the repository a check like it took {}",
                took(evidence.elsewhere)
            ),
            Why::NothingKnown => {
                "it was never timed, and there is no warm build cache here".to_string()
            }
        }
    }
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

    /// Whether the command may run on the hosted runner beside another one
    /// that goes there: if it is better run here, only the time says so.
    pub fn may_go_along(self) -> bool {
        !matches!(self, Route::Here(Why::Formatter | Why::HostRefusedIt))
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
    // Before what is always here: a tool that is named is asked all the same, but for this.
    if evidence.refused_lately || evidence.refused_elsewhere {
        return Route::Here(Why::HostRefusedIt);
    }
    if evidence.formatter {
        return Route::Here(Why::Formatter);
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
        (None, None) if !warm => Route::Hosted(Why::NothingKnown),
        (None, None) => match evidence.elsewhere {
            Some(slowest) if slowest > FAST_HERE => Route::Hosted(Why::SlowElsewhere),
            _ => Route::Here(Why::CacheWarm),
        },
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
    /// The hosted tool that refused it then, where it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_by: Option<String>,
}

impl Timing {
    /// How long ago the newest thing kept here was, by this clock: one that lies ahead was kept
    /// by a clock that was wrong, and is as far away as one that far back.
    fn age(&self, now: u64) -> u64 {
        [self.here_at, self.there_at, self.refused_at]
            .into_iter()
            .flatten()
            .map(|at| now.abs_diff(at))
            .min()
            .unwrap_or(u64::MAX)
    }

    /// Keep `outcome`, which is the hosted `tool`'s where it is known.
    fn keep(&mut self, outcome: Outcome, tool: Option<&str>, now: u64) {
        let millis = |elapsed: Duration| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        match outcome {
            Outcome::RanHere(elapsed) => {
                self.here_ms = Some(millis(elapsed));
                self.here_at = Some(now);
            }
            Outcome::RanHosted(elapsed) => {
                self.there_ms = Some(millis(elapsed));
                self.there_at = Some(now);
                // What one tool does takes nothing back of what another one refused.
                let of_another = tool.is_some_and(|tool| {
                    self.refused_by
                        .as_deref()
                        .is_some_and(|refused_by| refused_by != tool)
                });
                if !of_another {
                    self.refused_at = None;
                    self.refused_by = None;
                }
            }
            Outcome::HostRefused => self.refuse(tool, now),
            // A run there counted within the week, so this one may have been a slip (a test that
            // reached for the network once): only that run is forgotten, and the command is sent
            // once more. Another one that does not count finds nothing to forget.
            Outcome::RunDidNotCount if self.counted_there(now) => {
                self.there_ms = None;
                self.there_at = None;
            }
            Outcome::RunDidNotCount => self.refuse(tool, now),
        }
    }

    fn refuse(&mut self, tool: Option<&str>, now: u64) {
        self.refused_at = Some(now);
        self.refused_by = tool.map(str::to_string);
    }

    fn refused(&self, now: u64) -> bool {
        fresh(self.refused_at, REFUSAL_MAX_AGE, now)
    }

    fn counted_there(&self, now: u64) -> bool {
        fresh(self.there_at, EVIDENCE_MAX_AGE, now)
    }
}

/// The timings of every checkout on this machine, and of every repository, by its git folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    checkouts: std::collections::BTreeMap<String, std::collections::BTreeMap<String, Timing>>,
}

pub(crate) fn unix_secs(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Whether `at` is at most `max_age` away from `now`. A time further ahead than that was kept by a
/// clock that was wrong: it would be evidence until the right one had come to it.
fn fresh(at: Option<u64>, max_age: Duration, now: u64) -> bool {
    at.is_some_and(|at| now.abs_diff(at) <= max_age.as_secs())
}

/// A command as the store names it: trimmed, its runs of blanks made one.
pub fn command_key(command: &str) -> Option<String> {
    let key = command.split_whitespace().collect::<Vec<_>>().join(" ");
    (!key.is_empty() && key.len() <= MAX_COMMAND_LEN).then_some(key)
}

/// A folder's name, or a path, as one word of a line, as [`folder_of`] reads one. No two have the
/// same word: what would end or change the word, `%` itself and what is no text are written as `%`
/// and the byte.
fn one_word(name: &std::ffi::OsStr) -> String {
    let mut word = String::new();
    for chunk in name.as_encoded_bytes().utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch.is_whitespace() || matches!(ch, '&' | '%' | '\'' | '"') {
                for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                    word.push_str(&format!("%{byte:02X}"));
                }
            } else {
                word.push(ch);
            }
        }
        for byte in chunk.invalid() {
            word.push_str(&format!("%{byte:02X}"));
        }
    }
    word
}

/// A path as the store names it: as it is. One that is no text is named by its bytes, behind a
/// character that no path holds, so its name is no other's.
fn path_key(path: &Path) -> String {
    match path.to_str() {
        Some(text) => text.to_string(),
        None => format!("\0{}", one_word(path.as_os_str())),
    }
}

/// The folder of the repository that `cwd` is in, so a command run from a subfolder and one run
/// from the root are timed as the same checkout's; outside of any, the folder itself.
fn checkout_of(cwd: &Path) -> PathBuf {
    let folder = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    folder
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(folder.as_path())
        .to_path_buf()
}

/// A checkout as the store names it.
pub fn checkout_key(cwd: &Path) -> String {
    path_key(&checkout_of(cwd))
}

/// The repository of a checkout as the store names it: the one git folder that all its worktrees
/// share, which stays when one of them is removed.
fn repository_key(checkout: &str) -> Option<String> {
    repository_of(Path::new(checkout)).map(|folder| path_key(&folder))
}

/// A check as the store names it: the checkout it runs in, and its line as it would be typed at
/// the top of that one. The packages of a repository have the same words for checks of their own:
/// `npm test` in `packages/db` is `cd packages/db && npm test`. A folder that only the shell can
/// name goes by the word typed for it, behind `%%`, which no name has here: `$id` is not the folder
/// that is really called so.
pub fn check_key(cwd: &Path, command: &str) -> (String, String) {
    let (folder, line) = folder_as_typed(command);
    let (run_in, typed) = match folder {
        Some((word, false)) if read_by_the_shell(word) => (cwd.to_path_buf(), Some(word)),
        Some((folder, _)) => (cwd.join(folder), None),
        None => (cwd.to_path_buf(), None),
    };
    let checkout = checkout_of(&run_in);
    let run_in = run_in.canonicalize().unwrap_or(run_in);
    let below: Vec<String> = run_in
        .strip_prefix(&checkout)
        .unwrap_or(Path::new(""))
        .iter()
        .map(one_word)
        .chain(typed.map(|word| format!("%%{word}")))
        .collect();
    let line = match below.is_empty() {
        true => line.to_string(),
        false => format!("cd {} && {line}", below.join("/")),
    };
    (path_key(&checkout), line)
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
    /// The host ran it and does not stand by the run, since the command needs
    /// something that the host does not have and will not have the next time:
    /// a service on this machine, the network, a variable that is set here.
    /// The host's own trouble (its memory, its disk) is not one.
    RunDidNotCount,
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

    /// Remember `outcome` for `command` in `checkout` ([`check_key`]), and for its repository.
    /// Whether the command now stays here for a day, for the host refused it or its run there did
    /// not count.
    pub fn record(
        &mut self,
        checkout: &str,
        command: &str,
        outcome: Outcome,
        now: SystemTime,
    ) -> bool {
        self.record_of(None, checkout, command, outcome, now)
    }

    /// [`Store::record`], with the hosted `tool` that the outcome is of.
    fn record_of(
        &mut self,
        tool: Option<&str>,
        checkout: &str,
        command: &str,
        outcome: Outcome,
        now: SystemTime,
    ) -> bool {
        let Some(key) = command_key(command) else {
            return false;
        };
        let now = unix_secs(now);
        self.version = STORE_VERSION;
        self.keep(checkout, &key, outcome, tool, now);
        // What is refused with no run may be for what is in this checkout alone (a lock file behind
        // its manifest), and another one is told in a moment. A run that did not count is one for
        // nothing in each of them.
        let repository = repository_key(checkout).filter(|_| outcome != Outcome::HostRefused);
        if let Some(repository) = &repository {
            self.keep(repository, &key, outcome, tool, now);
        }
        let of = |place: &str| self.checkouts.get(place)?.get(&key);
        let own = of(checkout);
        own.is_some_and(|timing| timing.refused(now))
            || !own.is_some_and(|timing| timing.counted_there(now))
                && repository
                    .and_then(|repository| of(&repository))
                    .is_some_and(|timing| timing.refused(now))
    }

    /// Keep `outcome` for a command of `place`, a checkout or a repository. Bounded: what was
    /// touched longest ago goes first.
    fn keep(&mut self, place: &str, key: &str, outcome: Outcome, tool: Option<&str>, now: u64) {
        let commands = self.checkouts.entry(place.to_string()).or_default();
        commands
            .entry(key.to_string())
            .or_default()
            .keep(outcome, tool, now);
        while commands.len() > MAX_COMMANDS_PER_CHECKOUT {
            let Some(oldest) = commands
                .iter()
                .max_by_key(|(_, timing)| timing.age(now))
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
                .max_by_key(|(_, commands)| commands.values().map(|timing| timing.age(now)).min())
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.checkouts.remove(&oldest);
        }
    }

    /// What the store knows of `command` in `checkout`: its own times, its
    /// family's, and whether the host refused it lately. A command behind one
    /// of the local queue `wrappers` is of the family of what the wrapper
    /// runs. The rest of [`Evidence`] is left as it was.
    pub fn fill(
        &self,
        evidence: &mut Evidence,
        checkout: &str,
        command: &str,
        wrappers: &[String],
        now: SystemTime,
    ) {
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
            evidence.refused_lately = timing.refused(now);
            evidence.refused_by = timing
                .refused_by
                .clone()
                .filter(|_| evidence.refused_lately);
        }
        let Some(own_family) = family(behind_queue_wrapper(command, wrappers)) else {
            return;
        };
        let (mut slowest_here, mut slowest_there) = (None, None);
        for (other, timing) in commands {
            if family(behind_queue_wrapper(other, wrappers)).as_deref() != Some(own_family.as_str())
            {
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

    /// Whether the checkouts of the repository say together that the host cannot do `command`:
    /// within the last day it did not stand by a run of it in any of them, and that was the second
    /// time in a row, or none of their runs there had counted within a week. What a check needs,
    /// the repository's other checkouts need too, and agents work in many of them. Ask only for a
    /// checkout that has no run there of its own.
    pub fn refused_elsewhere(&self, checkout: &str, command: &str, now: SystemTime) -> bool {
        self.of_the_repository(checkout, command)
            .is_some_and(|timing| timing.refused(unix_secs(now)))
    }

    /// What is kept of `command` for the repository of `checkout`.
    fn of_the_repository(&self, checkout: &str, command: &str) -> Option<&Timing> {
        let key = command_key(command)?;
        self.checkouts.get(&repository_key(checkout)?)?.get(&key)
    }

    /// How long `command`, which `checkout` knows nothing of, took in the other checkouts of the
    /// same repository: the slowest recent run in any of them, also in one that is gone since, here
    /// or on the hosted runner; of a command of its family where none has run it. `None` where they
    /// know nothing either.
    pub fn elsewhere(
        &self,
        checkout: &str,
        command: &str,
        wrappers: &[String],
        now: SystemTime,
    ) -> Option<Duration> {
        let now = unix_secs(now);
        let own_key = command_key(command)?;
        let own_family = family(behind_queue_wrapper(command, wrappers))?;
        let repository = repository_of(Path::new(checkout))?;
        let slowest = |timing: &Timing| {
            [
                (timing.here_ms, timing.here_at),
                (timing.there_ms, timing.there_at),
            ]
            .into_iter()
            .filter(|(_, at)| fresh(*at, EVIDENCE_MAX_AGE, now))
            .filter_map(|(ms, _)| ms)
            .max()
        };
        let (mut of_it, mut of_family) = (None, None);
        for (other, commands) in &self.checkouts {
            let of_familys = commands
                .iter()
                .filter(|(line, _)| {
                    family(behind_queue_wrapper(line, wrappers)).as_ref() == Some(&own_family)
                })
                .filter_map(|(_, timing)| slowest(timing))
                .max();
            // Git's files are read only for a checkout that knows something.
            if of_familys.is_none()
                || other == checkout
                || Path::new(other) != repository
                    && repository_of(Path::new(other)).as_ref() != Some(&repository)
            {
                continue;
            }
            of_it = of_it.max(commands.get(&own_key).and_then(slowest));
            of_family = of_family.max(of_familys);
        }
        of_it.or(of_family).map(Duration::from_millis)
    }

    /// When the hosted runner last ran a command of `checkout` (as recorded:
    /// when the call ended), not after `not_after`, if the store knows of
    /// one. An answer the host gave from its cache is never recorded, so it
    /// never counts. A time after `not_after` (a damaged file, a clock set
    /// far back) is left out and hides no other: the times are compared in
    /// the seconds the store keeps, so none is ever out of range.
    pub fn last_hosted_run(&self, checkout: &str, not_after: SystemTime) -> Option<SystemTime> {
        let limit = unix_secs(not_after);
        let at = self
            .checkouts
            .get(checkout)?
            .values()
            .filter_map(|timing| timing.there_at)
            .filter(|at| *at <= limit)
            .max()?;
        UNIX_EPOCH.checked_add(Duration::from_secs(at))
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

/// Whether `exit`, a shell's status of a command that ran here, says that the
/// command did not get to run: it could not be found or started (127, 126), or
/// something in front of it turned it away for now (75, EX_TEMPFAIL) or as a
/// matter of set-up (78, EX_CONFIG).
fn did_not_run(exit: i32) -> bool {
    matches!(exit, 75 | 78 | 126 | 127)
}

/// Whether a run here that took `took` and ended with `exit` (`None` where
/// nothing names it) tells how long its command takes. One that did not get to
/// run ended in a moment, and that moment says nothing about the check. One
/// that took longer than [`FAST_HERE`] was at work whatever it ended with (a
/// suite whose last step is missing ends with 127 too), and its time counts:
/// left out, a check that is slow here would be taken for one never timed.
pub fn tells_how_long(exit: Option<i32>, took: Duration) -> bool {
    took > FAST_HERE || !exit.is_some_and(did_not_run)
}

/// The turn of this process to read the store at `path`, change it and write it: another one that
/// ends at the same moment would write back what it had read before. `None` where it cannot be had
/// (a file system without locks): what the other writes at that moment may then be lost.
fn turn_at(path: &Path) -> Option<std::fs::File> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    // A file beside the store, which is replaced as a whole each time.
    let turn = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .ok()?;
    let started = Instant::now();
    while let Err(error) = fs2::FileExt::try_lock_exclusive(&turn) {
        let held = error.raw_os_error() == fs2::lock_contended_error().raw_os_error();
        if !held || started.elapsed() >= LOCK_WAIT {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Some(turn)
}

/// Remember `outcome` for `command` run in `cwd`. Best effort: a store that
/// cannot be written loses one timing, nothing else. Whether the command now
/// stays here for a day ([`Store::record`]).
pub fn remember(cwd: &Path, command: &str, outcome: Outcome) -> bool {
    remember_of(None, cwd, command, outcome)
}

/// [`remember`], with the hosted `tool` that the outcome is of: one that is named later is asked
/// whatever another one refused ([`Evidence::refused_by`]).
pub fn remember_of(tool: Option<&str>, cwd: &Path, command: &str, outcome: Outcome) -> bool {
    let now = SystemTime::now();
    store_path().is_some_and(|path| remember_in(&path, tool, cwd, command, outcome, now))
}

/// [`remember`], with the store's path and the time given.
pub fn remember_at(
    path: &Path,
    cwd: &Path,
    command: &str,
    outcome: Outcome,
    now: SystemTime,
) -> bool {
    remember_in(path, None, cwd, command, outcome, now)
}

fn remember_in(
    path: &Path,
    tool: Option<&str>,
    cwd: &Path,
    command: &str,
    outcome: Outcome,
    now: SystemTime,
) -> bool {
    let (checkout, line) = check_key(cwd, command);
    let _turn = turn_at(path);
    let mut store = Store::read(path);
    let stays_here = store.record_of(tool, &checkout, &line, outcome, now);
    store.write(path).is_ok() && stays_here
}

/// Where `command`, run in `cwd`, goes, from everything this machine knows;
/// a check behind one of the local queue `wrappers` is read as what it runs.
pub fn route(command: &str, wrappers: &[String], cwd: &Path) -> Route {
    decide(&evidence(command, wrappers, cwd))
}

/// Whether the next call of `command` in `cwd` runs here because the service could not do it: what
/// `run` then says of that call. It is asked as that call will ask it, for more than a refusal
/// decides: every check may be sent whatever is known, or a program of the line is not here.
pub fn stays_here(command: &str, cwd: &Path) -> bool {
    route(command, &queue_wrappers_in_env(), cwd) == Route::Here(Why::HostRefusedIt)
}

/// Whether only the shell can say which folder a word names that stands without quotes.
fn read_by_the_shell(word: &str) -> bool {
    let made_something_else_of = [
        '$', '`', '*', '?', '[', '{', '\'', '"', '&', ';', '|', '<', '>', '(', ')',
    ];
    word.starts_with(['~', '-'])
        || word.contains(made_something_else_of)
        || !cfg!(windows) && word.contains('\\')
}

/// The folder where a line's check runs: `cwd`, or the one that the line changes to first. `None`
/// for one that only the shell can name (`$HERE`, `~someone`, `*-app`).
fn runs_in(command: &str, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let Some(folder) = check_of(command).0 else {
        return Some(cwd.to_path_buf());
    };
    let below_home = folder
        .strip_prefix("~/")
        .or_else(|| (folder == "~").then_some(""));
    if let Some(below) = below_home {
        return home.map(|home| home.join(below));
    }
    (!read_by_the_shell(folder)).then(|| cwd.join(folder))
}

/// Everything this machine knows about `command`, run in `cwd` (see [`route`]).
pub fn evidence(command: &str, wrappers: &[String], cwd: &Path) -> Evidence {
    let store = store_path()
        .map(|path| Store::read(&path))
        .unwrap_or_default();
    evidence_with(
        &store,
        command,
        wrappers,
        cwd,
        std::env::var_os("PATH").as_deref(),
        dirs::home_dir().as_deref(),
        |name| std::env::var_os(name).map(PathBuf::from),
        forced_in_env(),
        SystemTime::now(),
    )
}

/// The evidence for `command` run in `cwd`, with the machine's state given.
#[allow(clippy::too_many_arguments)]
pub fn evidence_with(
    store: &Store,
    command: &str,
    wrappers: &[String],
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
    env: impl Fn(&str) -> Option<PathBuf>,
    forced: bool,
    now: SystemTime,
) -> Evidence {
    // A line that changes folder first runs its check there.
    let known = runs_in(command, cwd, home);
    let run_in = known
        .clone()
        .unwrap_or_else(|| cwd.join(check_of(command).0.unwrap_or_default()));
    let here = |program: &str| match program.strip_prefix("~/") {
        Some(below) => home.is_none_or(|home| home.join(below).is_file()),
        // What is in a folder that only the shell can name is not known.
        None if known.is_none() && program.contains('/') && !program.starts_with('/') => true,
        None => installed_in(program, &run_in, path_var),
    };
    // The check is what a local queue wrapper in front of it runs.
    let check = behind_queue_wrapper(command, wrappers);
    let mut evidence = Evidence {
        forced: forced || forced_in_command(command),
        // The line as typed runs its queue wrapper first.
        installed: queue_wrapper(command, wrappers).is_none_or(here)
            && match program(check).filter(|word| names_a_program(word)) {
                Some(program) => here(program),
                // Behind the shell's own word (`export`, `set`), or one that only the shell can
                // read, stand the programs that the line runs.
                None => missing_program_in(command, wrappers, path_var).is_none(),
            },
        formatter: is_formatter(check),
        warm_cache: warm_cache(check, &run_in, home, env, now),
        ..Evidence::default()
    };
    let (checkout, line) = check_key(cwd, command);
    store.fill(&mut evidence, &checkout, &line, wrappers, now);
    evidence.refused_elsewhere = !evidence.refused_lately
        && evidence.there.is_none()
        && store.refused_elsewhere(&checkout, &line, now);
    if evidence.refused_elsewhere {
        evidence.refused_by = store
            .of_the_repository(&checkout, &line)
            .and_then(|timing| timing.refused_by.clone());
    }
    let nothing_known = [
        evidence.here,
        evidence.there,
        evidence.family_here,
        evidence.family_there,
    ]
    .iter()
    .all(Option::is_none);
    if nothing_known && evidence.warm_cache == Some(true) {
        evidence.elsewhere = store.elsewhere(&checkout, &line, wrappers, now);
    }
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
    fn only_a_reason_that_is_no_time_keeps_a_check_from_going_along() {
        for route in [
            Route::Hosted(Why::NothingKnown),
            Route::Here(Why::FastHere),
            Route::Here(Why::FasterHere),
            Route::Here(Why::SmallThereAndCacheWarm),
            Route::Here(Why::FamilyFastHere),
            Route::Here(Why::CacheWarm),
        ] {
            assert!(route.may_go_along(), "{route:?}");
        }
        for why in [Why::HostRefusedIt, Why::Formatter] {
            assert!(!Route::Here(why).may_go_along(), "{why:?}");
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

    /// What `run -v` says of a decision names the times it was made on.
    #[test]
    fn a_decision_is_said_in_words_with_its_times() {
        let secs = |s: u64| Some(Duration::from_secs(s));
        let installed = || Evidence {
            installed: true,
            ..Default::default()
        };
        for (evidence, words) in [
            (
                Evidence {
                    here: Some(Duration::from_millis(3140)),
                    ..installed()
                },
                "its last run took 3.1 s here",
            ),
            (
                Evidence {
                    here: secs(12),
                    there: secs(40),
                    ..installed()
                },
                "its last run took 12.0 s here and 40.0 s on the service",
            ),
            (
                Evidence {
                    there: secs(6),
                    warm_cache: Some(true),
                    ..installed()
                },
                "its last run took 6.0 s on the service, and the build cache here is warm",
            ),
            (
                Evidence {
                    family_there: secs(6),
                    warm_cache: Some(true),
                    ..installed()
                },
                "the slowest command like it took 6.0 s on the service, and the build cache here is warm",
            ),
            (
                Evidence {
                    family_here: secs(5),
                    ..installed()
                },
                "the slowest command like it took 5.0 s here",
            ),
            (
                Evidence {
                    there: secs(90),
                    ..installed()
                },
                "its last run took 90.0 s on the service",
            ),
            (
                Evidence {
                    formatter: true,
                    ..installed()
                },
                "it formats files, which is done here",
            ),
            (
                Evidence {
                    refused_lately: true,
                    ..installed()
                },
                "the service refused this command within the last day, or its run there did not count",
            ),
            (
                Evidence {
                    warm_cache: Some(true),
                    ..installed()
                },
                "it was never timed, and the build cache here is warm",
            ),
            (
                Evidence {
                    warm_cache: Some(true),
                    elsewhere: secs(45),
                    ..installed()
                },
                "it was never timed in this checkout, and in another one of the repository a check like it took 45.0 s",
            ),
            (Evidence::default(), "its program is not installed here"),
        ] {
            let (Route::Here(why) | Route::Hosted(why)) = decide(&evidence);
            assert_eq!(why.words(&evidence), words, "{evidence:?}");
        }
    }

    #[test]
    fn a_moment_that_ends_with_an_exit_that_says_nothing_ran_is_no_time_of_the_check() {
        for exit in [75, 78, 126, 127] {
            assert!(!tells_how_long(Some(exit), Duration::ZERO), "{exit}");
            assert!(!tells_how_long(Some(exit), FAST_HERE), "{exit}");
            // It was at work for longer than a command that is not there: slow, whatever its last step ended with.
            let slow = FAST_HERE + Duration::from_millis(1);
            assert!(tells_how_long(Some(exit), slow), "{exit}");
        }
        for exit in [0, 1, 2, 7, 74, 76, 101, 124, 125, 128, 137, 143] {
            assert!(tells_how_long(Some(exit), Duration::ZERO), "{exit}");
        }
        // A run whose exit nothing names is timed as ever.
        assert!(tells_how_long(None, Duration::ZERO));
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
        // In quotes, a folder is read as the shell reads it, unless that takes the shell.
        for (line, folder) in [
            ("cd 'my app' && make test", "my app"),
            (" cd \"my app\"&& make test", "my app"),
            ("cd  'api' && make test", "api"),
            ("cd 'a $b `c` && d' && make test", "a $b `c` && d"),
            ("cd '' && make test", ""),
        ] {
            assert_eq!(check_of(line), (Some(folder), "make test"), "{line}");
        }
        for (line, unread) in [
            ("cd \"$HERE/my app\" && make test", "cd \"$HERE/my app\""),
            ("cd \"a `b c`\" && make test", "cd \"a `b c`\""),
            ("cd \"my \\\" app\" && make test", "cd \"my \\\" app\""),
            ("cd my\\ app && make test", "cd my\\ app"),
            ("cd 'my app'/web && make test", "cd 'my app'/web"),
            ("cd 'my app' web && make test", "cd 'my app' web"),
            (
                "cd $(git rev-parse HEAD) && make test",
                "cd $(git rev-parse HEAD)",
            ),
        ] {
            assert_eq!(check_of(line), (None, unread), "{line}");
            assert_eq!(family(line), None, "{line}");
        }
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

    /// The list `CONTEXTSTREAM_QUEUE_WRAPPERS=queue-slot` names.
    fn slots() -> Vec<String> {
        queue_wrappers(Some("queue-slot"))
    }

    /// The wrappers are the person's to name: none unless named, any number,
    /// and only plain program names. A word on the line is compared by its
    /// program name, so a wrapper typed with its path is the named one.
    #[test]
    fn the_queue_wrappers_are_the_plain_program_names_the_person_lists() {
        for value in [None, Some(""), Some(" , ,")] {
            assert!(queue_wrappers(value).is_empty(), "{value:?}");
        }
        assert_eq!(
            queue_wrappers(Some(
                " queue-slot , big_slot.v2,/opt/bin/x,two words,q'x,$(x),*,ok-3"
            )),
            ["queue-slot", "big_slot.v2", "ok-3"]
        );
        let two = queue_wrappers(Some("queue-slot,gpu-slot"));
        for (line, sent) in [
            ("queue-slot cargo test -p api", "cargo test -p api"),
            ("gpu-slot cargo test -p api", "cargo test -p api"),
            ("/opt/bin/gpu-slot cargo test -p api", "cargo test -p api"),
            (
                "other-slot cargo test -p api",
                "other-slot cargo test -p api",
            ),
        ] {
            assert_eq!(without_queue_wrapper(line, &two), sent, "{line}");
        }
        // An entry that is a path names nothing.
        assert_eq!(
            without_queue_wrapper(
                "/opt/bin/gpu-slot cargo test",
                &queue_wrappers(Some("/opt/bin/gpu-slot"))
            ),
            "/opt/bin/gpu-slot cargo test"
        );
        assert_eq!(
            without_queue_wrapper("queue-slot cargo test -p api", &[]),
            "queue-slot cargo test -p api"
        );
    }

    /// Some programs are never queue wrappers, whatever the list says: read
    /// past, `env` and `timeout` are no longer read as this client reads
    /// them, a shell would have read its first word as a script, `sudo` and
    /// its like would have run the check as another user, and `xargs` would
    /// have added its input to it. An entry that names one is ignored, as a
    /// malformed entry is, alone or beside a wrapper; a longer name that only
    /// starts with one is a name like any other.
    #[test]
    fn a_program_that_is_no_queue_wrapper_is_never_named_as_one() {
        for name in [
            "env", "timeout", "sh", "bash", "dash", "zsh", "ksh", "fish", "sudo", "doas", "su",
            "runuser", "pkexec", "xargs",
        ] {
            assert!(queue_wrappers(Some(name)).is_empty(), "{name}");
            assert_eq!(
                queue_wrappers(Some(&format!(" {name} ,queue-slot,{name}"))),
                ["queue-slot"],
                "{name}"
            );
            let beside = queue_wrappers(Some(&format!("{name},queue-slot")));
            for line in [
                format!("{name} cargo test -p api"),
                format!("RUSTFLAGS=-Dwarnings {name} cargo test -p api"),
                format!("cd crates/api && /usr/bin/{name} cargo test -p api 2>&1 | tail -5"),
            ] {
                assert!(
                    matches!(without_queue_wrapper(&line, &beside), Cow::Borrowed(same) if same == line),
                    "{line:?} was sent as {:?}",
                    without_queue_wrapper(&line, &beside)
                );
                assert_eq!(behind_queue_wrapper(&line, &beside), line, "{line:?}");
            }
            // The wrapper named beside it is read past as before.
            assert_eq!(
                without_queue_wrapper("queue-slot cargo test -p api", &beside),
                "cargo test -p api",
                "{name}"
            );
        }
        assert_eq!(
            queue_wrappers(Some("sudo,bash,env,timeout,xargs,queue-slot")),
            ["queue-slot"]
        );
        assert_eq!(
            queue_wrappers(Some("sudo-slot,bash.v2,env_queue")),
            ["sudo-slot", "bash.v2", "env_queue"]
        );
    }

    /// A line a tool takes as typed is the check: its own program is no
    /// wrapper for it, wherever it is read (its family, whether it is a
    /// formatter, its build cache, whether its program is installed). A
    /// wrapper in front of another line is read past as before.
    #[test]
    fn a_check_taken_as_typed_is_read_as_typed_with_its_program_named() {
        let named = queue_wrappers(Some("cargo,queue-slot"));
        for (line, left) in [
            ("cargo clippy --workspace", &["queue-slot"][..]),
            (
                "RUSTFLAGS=-Dwarnings /usr/bin/cargo fmt --check",
                &["queue-slot"],
            ),
            (
                "cd api && timeout 60 cargo test 2>&1 | tail",
                &["queue-slot"],
            ),
            ("npm test", &["cargo", "queue-slot"]),
            ("queue-slot cargo test", &["cargo"]),
        ] {
            assert_eq!(queue_wrappers_of_check(line, &named), left, "{line}");
        }
        let of_check = queue_wrappers_of_check("cargo fmt --check", &named);
        assert_eq!(
            behind_queue_wrapper("cargo fmt --check", &of_check),
            "cargo fmt --check"
        );
        assert!(is_formatter(behind_queue_wrapper(
            "cargo fmt --check",
            &of_check
        )));
        assert_eq!(
            family(behind_queue_wrapper(
                "queue-slot cargo test -p api",
                &of_check
            ))
            .as_deref(),
            Some("cargo test")
        );
    }

    /// On a shared machine a heavy check waits for a local slot (`queue-slot
    /// cargo test`): the check is the command the wrapper runs, as it is the
    /// command `timeout` runs. The wrapper stands after the assignments and
    /// may run a `timeout`; it takes no options and runs its first word, so a
    /// line with an option or an assignment after it, or with it after a
    /// `timeout`, is read as it always was.
    #[test]
    fn a_check_behind_a_local_queue_wrapper_is_read_as_the_check_it_runs() {
        let slots = slots();
        let read = |line: &'static str| behind_queue_wrapper(line, &slots);
        assert_eq!(
            program(read("queue-slot cargo test --locked -p api")),
            Some("cargo")
        );
        assert_eq!(
            family(read("queue-slot cargo test --locked -p api")).as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            program(read("/usr/local/bin/queue-slot cargo clippy --workspace")),
            Some("cargo")
        );
        assert_eq!(
            family(read(
                "cd crates/api && RUSTFLAGS=-Dwarnings queue-slot cargo test -p api 2>&1 | tail -5"
            ))
            .as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            family(read("queue-slot timeout 560 go test ./tests/integration")).as_deref(),
            Some("go test")
        );
        assert!(is_formatter(read("queue-slot cargo fmt --all -- --check")));
        assert!(!is_formatter(read("queue-slot cargo test")));
        assert_eq!(program(read("queue-slot")), None);
        for line in [
            "timeout 560 queue-slot go test ./tests/integration",
            "queue-slot FOO=1 cargo test",
            "queue-slot -n 2 cargo test",
        ] {
            assert_eq!(program(read(line)), Some("queue-slot"), "{line}");
        }
        assert_eq!(program(read("queue-slots cargo test")), Some("queue-slots"));
        assert_eq!(program(read("echo queue-slot cargo test")), Some("echo"));
    }

    /// The hosted runner is sent the line without the wrapper and its blanks,
    /// the rest as typed; a line this does not read past is sent as it is.
    #[test]
    fn the_hosted_runner_is_sent_the_check_without_its_queue_wrapper() {
        let slots = slots();
        for (line, sent) in [
            (
                "queue-slot cargo test --locked -p api",
                "cargo test --locked -p api",
            ),
            (
                "cd crates/api && FOO=1 /usr/local/bin/queue-slot \ttimeout 560 cargo test -p api 2>&1 | tail -5",
                "cd crates/api && FOO=1 timeout 560 cargo test -p api 2>&1 | tail -5",
            ),
        ] {
            assert_eq!(without_queue_wrapper(line, &slots), sent, "{line}");
        }
        for line in [
            "cargo test --locked -p api",
            "timeout 560 queue-slot go test ./tests/integration",
            "queue-slot FOO=1 cargo test",
            "queue-slot -n 2 cargo test",
            "queue-slot",
            "queue-slot\ncargo test",
            "echo queue-slot cargo test",
        ] {
            assert!(
                matches!(without_queue_wrapper(line, &slots), Cow::Borrowed(same) if same == line),
                "{line:?}"
            );
        }
    }

    /// The wrapper is the word the shell runs, and the line is cut at it: a
    /// `queue-slot` the shell reads as part of another word (in a quoted or
    /// escaped value, in a substitution, glued to an escape) is no wrapper.
    /// Cut there, the line sent would set another value, or run something
    /// else, than the line typed: it is sent, and read, as typed.
    #[test]
    fn a_wrapper_word_the_shell_reads_inside_another_word_is_no_wrapper() {
        let slots = slots();
        for line in [
            // FOO is `a queue-slot b`.
            r#"FOO="a queue-slot b" cargo test -p api"#,
            // A is `'`, B is ` queue-slot x`.
            r#"A="'" B=' queue-slot x' cargo test -p api"#,
            // FOO is `a queue-slot`, and the command is `cargo test`.
            "FOO=a\\ queue-slot cargo test -p api",
            "FOO=$( queue-slot cargo build) cargo test -p api",
            "FOO=` queue-slot cargo build` cargo test -p api",
            // The program is `xqueue-slot`.
            "x\\queue-slot cargo test -p api",
        ] {
            assert!(
                matches!(without_queue_wrapper(line, &slots), Cow::Borrowed(same) if same == line),
                "{line:?} was sent as {:?}",
                without_queue_wrapper(line, &slots)
            );
            // Read as it was before wrappers were read past.
            assert_eq!(behind_queue_wrapper(line, &slots), line, "{line:?}");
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
        let slots = slots();
        let read = |line: &str| {
            without_queue_wrapper_in(line, &slots, &repo, Some(&path_var)).into_owned()
        };
        let absolute = format!("{}/queue-slot cargo test", bin.display());
        let lines = [
            "queue-slot cargo test",
            "cd tools && ./queue-slot cargo test",
            absolute.as_str(),
        ];

        // Nowhere: each is as typed.
        for line in lines {
            assert_eq!(read(line), line);
            assert!(
                !queue_wrapper_found(line, &slots, &repo, Some(&path_var)),
                "{line}"
            );
        }
        assert_eq!(
            without_queue_wrapper_in("queue-slot cargo test", &slots, &repo, None),
            "queue-slot cargo test"
        );

        // On PATH, by its path, and in the folder the line changes to.
        std::fs::write(bin.join("queue-slot"), "").unwrap();
        std::fs::write(repo.join("tools/queue-slot"), "").unwrap();
        assert_eq!(read(lines[0]), "cargo test");
        assert_eq!(read(lines[1]), "cd tools && cargo test");
        assert_eq!(read(lines[2]), "cargo test");
        // A line with no wrapper, found or not, is as typed.
        assert_eq!(read("cargo test -p api"), "cargo test -p api");
        assert_eq!(
            read(r#"FOO="a queue-slot b" cargo test"#),
            r#"FOO="a queue-slot b" cargo test"#
        );
        // Found, but not named: as typed.
        assert_eq!(
            without_queue_wrapper_in(lines[0], &[], &repo, Some(&path_var)),
            lines[0]
        );
    }

    /// A queued check needs its wrapper and its program here, and its build
    /// cache is its program's. Its timings are kept under the line as typed,
    /// as a `timeout` line's are, and count for its family: a queued run here
    /// that waited for a slot says checks of its family are slow here. With
    /// no wrapper named, the line is read as typed.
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
        std::fs::write(bin.join("queue-slot"), "").unwrap();
        let path_var = std::env::join_paths([&bin]).unwrap();
        let now = SystemTime::now();
        let slots = slots();
        let evidence_named = |store: &Store, command: &str, wrappers: &[String]| {
            evidence_with(
                store,
                command,
                wrappers,
                &repo,
                Some(&path_var),
                Some(&home),
                |_| None,
                false,
                now,
            )
        };
        let evidence = |store: &Store, command: &str| evidence_named(store, command, &slots);
        let queued = "queue-slot cargo test --locked -p api";

        // The wrapper is here and cargo is not: the check cannot run here.
        assert!(!evidence(&Store::default(), queued).installed);
        // Unless no wrapper is named: then the line runs `queue-slot`, which is here.
        assert!(evidence_named(&Store::default(), queued, &[]).installed);
        std::fs::write(bin.join("cargo"), "").unwrap();
        let both = evidence(&Store::default(), queued);
        assert!(both.installed && both.warm_cache == Some(true), "{both:?}");
        assert_eq!(
            evidence_named(&Store::default(), queued, &[]).warm_cache,
            None
        );
        // Cargo is here and the wrapper is not: the line as typed cannot start here.
        std::fs::remove_file(bin.join("queue-slot")).unwrap();
        assert_eq!(
            decide(&evidence(&Store::default(), queued)),
            Route::Hosted(Why::NotInstalledHere)
        );
        std::fs::write(bin.join("queue-slot"), "").unwrap();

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
        // With none named, the queued line is of another family.
        let unnamed = evidence_named(&store, "cargo test --locked -p api", &[]);
        assert_eq!(unnamed.family_here, None);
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
            &[],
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
        std::fs::create_dir_all(repo.join("models")).unwrap();
        let other = temp.path().join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        let path = temp.path().join("state").join(STORE_FILE);
        let now = SystemTime::now();
        let unit = "go test ./models/git/ -run TestBranch -count=1";

        remember_at(
            &path,
            &repo,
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
        store.fill(&mut evidence, &checkout_key(&repo), unit, &[], now);
        assert_eq!(evidence.here, Some(Duration::from_millis(2300)));
        assert_eq!(evidence.there, Some(Duration::from_millis(3700)));
        assert!(!evidence.refused_lately);
        assert_eq!(evidence.family_here, Some(Duration::from_millis(2300)));

        // The same words in another folder are another check, of the same checkout and family.
        let mut below = Evidence::default();
        let (checkout, line) = check_key(&repo.join("models"), unit);
        store.fill(&mut below, &checkout, &line, &[], now);
        assert_eq!((below.here, below.there), (None, None));
        assert_eq!(below.family_here, Some(Duration::from_millis(2300)));

        // A command not yet timed takes its family's evidence.
        let mut new = Evidence::default();
        store.fill(
            &mut new,
            &checkout_key(&repo),
            "go test ./services/pull/",
            &[],
            now,
        );
        assert_eq!((new.here, new.there), (None, None));
        assert_eq!(new.family_here, Some(Duration::from_millis(2300)));
        // Another family, and another checkout, know nothing of it.
        let mut build = Evidence::default();
        store.fill(&mut build, &checkout_key(&repo), "go build ./...", &[], now);
        assert_eq!(build, Evidence::default());
        let mut elsewhere = Evidence::default();
        store.fill(&mut elsewhere, &checkout_key(&other), unit, &[], now);
        assert_eq!(elsewhere, Evidence::default());

        // The refusal lasts a day; the timings a week.
        let mut refused = Evidence::default();
        store.fill(
            &mut refused,
            &checkout_key(&repo),
            "go test ./tests/integration",
            &[],
            now,
        );
        assert!(refused.refused_lately);
        let mut next_day = Evidence::default();
        store.fill(
            &mut next_day,
            &checkout_key(&repo),
            "go test ./tests/integration",
            &[],
            now + Duration::from_secs(25 * 3600),
        );
        assert!(!next_day.refused_lately);
        let mut next_month = Evidence::default();
        store.fill(
            &mut next_month,
            &checkout_key(&repo),
            unit,
            &[],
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
            &[],
            now,
        );
        assert!(!cleared.refused_lately);
    }

    /// A run there that did not count was forgotten: the command was sent again at every call. It
    /// stays here for a day now, unless a run there counted within the week. Then the first one that
    /// does not is taken for a slip, and the second is not.
    #[test]
    fn a_run_there_that_does_not_count_keeps_the_command_here_unless_it_may_be_a_slip() {
        use Outcome::{HostRefused, RanHere, RanHosted, RunDidNotCount};
        const HOUR: u64 = 3600;
        let start = SystemTime::now();
        let at = |hours: u64| start + Duration::from_secs(hours * HOUR);
        let took = Duration::from_secs(90);
        let suite = "npm test";
        let known = |store: &Store, hours: u64| {
            let mut evidence = Evidence::default();
            store.fill(&mut evidence, "/shop", suite, &[], at(hours));
            (evidence.refused_lately, evidence.there)
        };

        // Never seen there before: at once, for a day, and once more each day.
        let mut store = Store::default();
        assert!(store.record("/shop", suite, RunDidNotCount, at(0)));
        store.record("/shop", suite, RanHere(took), at(0));
        assert_eq!(known(&store, 24), (true, None));
        assert_eq!(known(&store, 25), (false, None));
        assert!(store.record("/shop", suite, RunDidNotCount, at(25)));
        assert_eq!(known(&store, 26), (true, None));
        // Another command, and another checkout, know nothing of it.
        let mut other = Evidence::default();
        store.fill(&mut other, "/shop", "npm run lint", &[], at(26));
        store.fill(&mut other, "/elsewhere", suite, &[], at(26));
        assert_eq!(other, Evidence::default());

        // A run there counts again: it is as if nothing had been.
        assert!(!store.record("/shop", suite, RanHosted(took), at(27)));
        assert_eq!(known(&store, 28), (false, Some(took)));
        // The first that does not is forgotten with the time before it, the second is remembered,
        // whatever ran here in between.
        assert!(!store.record("/shop", suite, RunDidNotCount, at(30)));
        assert_eq!(known(&store, 31), (false, None));
        store.record("/shop", suite, RanHere(took), at(31));
        assert!(store.record("/shop", suite, RunDidNotCount, at(32)));
        assert_eq!(known(&store, 33), (true, None));

        // One that counted between two of them starts it anew.
        store.record("/shop", suite, RanHosted(took), at(34));
        assert!(!store.record("/shop", suite, RunDidNotCount, at(35)));
        store.record("/shop", suite, RanHosted(took), at(36));
        assert!(!store.record("/shop", suite, RunDidNotCount, at(37)));

        // What counted days ago is reason enough to try again, more than a week ago it is none.
        for (days, tried_again) in [(1, true), (6, true), (8, false)] {
            let mut store = Store::default();
            store.record("/shop", suite, RanHosted(took), at(0));
            let stays_here = store.record("/shop", suite, RunDidNotCount, at(days * 24 + 1));
            assert_eq!(stays_here, !tried_again, "{days} days");
            assert_eq!(known(&store, days * 24 + 2), (!tried_again, None));
        }
        // A refusal is no run: it is remembered at once as before.
        let mut store = Store::default();
        store.record("/shop", suite, RanHosted(took), at(0));
        assert!(store.record("/shop", suite, HostRefused, at(1)));
        assert_eq!(known(&store, 2), (true, Some(took)));
        // A line too long to name is not remembered, and nobody says that it is.
        let long = "x".repeat(MAX_COMMAND_LEN + 1);
        assert!(!store.record("/shop", &long, RunDidNotCount, at(1)));
    }

    /// Files as git lays out a repository at `root/main`, another one at `root/other`, and linked
    /// worktrees of the first.
    fn repositories(root: &Path) {
        for name in ["main", "other"] {
            std::fs::create_dir_all(root.join(name).join(".git")).unwrap();
            std::fs::write(root.join(name).join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        }
    }

    fn worktree(root: &Path, name: &str) -> PathBuf {
        let own = format!("main/.git/worktrees/{name}");
        std::fs::create_dir_all(root.join(&own)).unwrap();
        std::fs::write(root.join(&own).join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(root.join(name)).unwrap();
        std::fs::write(root.join(name).join(".git"), format!("gitdir: ../{own}\n")).unwrap();
        root.join(name)
    }

    /// What the store keeps of random histories against the histories themselves, read by the
    /// rules' own words: three checkouts of one repository, two of them removed for a new one now
    /// and then, and one of another run one command in the same folder.
    #[test]
    fn what_is_kept_of_a_history_says_what_the_whole_history_says() {
        use Outcome::{HostRefused, RanHere, RanHosted, RunDidNotCount};
        const HOUR: u64 = 3600;
        const DAY: u64 = 24 * HOUR;
        let start = SystemTime::now();

        // Whether `history` has a run there that counts at `now`: within the week, and none that
        // did not count came after it.
        type Event = (u64, Outcome, &'static str);
        type History = Vec<Event>;
        let counted = |history: &[Event], now: u64| {
            history
                .iter()
                .rev()
                .find(|(_, outcome, _)| matches!(outcome, RanHosted(_) | RunDidNotCount))
                .is_some_and(|(at, outcome, _)| *outcome != RunDidNotCount && now - at <= 7 * DAY)
        };
        // The tool for which it keeps the command here: the last one that refused it, or whose run
        // of it did not count where none had before it, if that was within the day and no run of
        // that tool has counted since.
        let stays = |history: &[Event], now: u64| {
            let index = (0..history.len()).rev().find(|index| {
                let (at, outcome, _) = history[*index];
                match outcome {
                    HostRefused => true,
                    RunDidNotCount => !counted(&history[..*index], at),
                    _ => false,
                }
            })?;
            let (at, _, tool) = history[index];
            let done_since = history[index..]
                .iter()
                .any(|(_, outcome, by)| matches!(outcome, RanHosted(_)) && *by == tool);
            (!done_since && now - at <= DAY).then_some(tool)
        };

        let mut seen = [0_u32; 4];
        let mut others_word = 0;
        for seed in 1..=300_u64 {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            repositories(&root);
            let mut checkouts = [
                root.join("main"),
                worktree(&root, "one"),
                worktree(&root, "two"),
                root.join("other"),
            ];
            // xorshift: the same histories every time.
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut below = |most: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 11) % most
            };
            let mut store = Store::default();
            // Each checkout's own, and each repository's.
            let mut own: [History; 4] = Default::default();
            let mut together: [History; 2] = Default::default();
            let mut now = 0;
            for step in 0..40 {
                now += [0, HOUR, 5 * HOUR, 30 * HOUR, 4 * DAY][below(5) as usize];
                let time = start + Duration::from_secs(now);
                let at = below(4) as usize;
                if (1..=2).contains(&at) && below(4) == 0 {
                    std::fs::remove_dir_all(&checkouts[at]).unwrap();
                    checkouts[at] = worktree(&root, &format!("{at}-{step}"));
                    own[at].clear();
                }
                let took = Duration::from_secs(1 + below(300));
                let outcome = [
                    RanHere(took),
                    RanHosted(took),
                    HostRefused,
                    RunDidNotCount,
                    RunDidNotCount,
                ][below(5) as usize];
                let tool = ["check", "check", "check", "other"][below(4) as usize];
                own[at].push((now, outcome, tool));
                // What one checkout is refused without a run says nothing to the others.
                if outcome != HostRefused {
                    together[at / 3].push((now, outcome, tool));
                }
                let (checkout, line) = check_key(&checkouts[at].join("web"), "npm test");
                let kept = store.record_of(Some(tool), &checkout, &line, outcome, time);
                for asked in 0..4 {
                    let known = evidence_with(
                        &store,
                        "npm test",
                        &[],
                        &checkouts[asked].join("web"),
                        None,
                        None,
                        |_| None,
                        false,
                        time,
                    );
                    let (its_word, its_run) = (stays(&own[asked], now), counted(&own[asked], now));
                    assert_eq!(
                        (known.refused_lately, known.there.is_some()),
                        (its_word.is_some(), its_run),
                        "{seed}, {step}, checkout {asked}: {own:?}"
                    );
                    // The others are asked where its own runs there say nothing.
                    let all = stays(&together[asked / 3], now);
                    let theirs = all.filter(|_| its_word.is_none() && !its_run);
                    assert_eq!(
                        known.refused_elsewhere,
                        theirs.is_some(),
                        "{seed}, {step}, checkout {asked}: {together:?}"
                    );
                    // Whose word it is comes with it.
                    let word = its_word.or(theirs);
                    assert_eq!(known.refused_by.as_deref(), word, "{seed}, {step}, {asked}");
                    others_word += u32::from(word == Some("other"));
                    if asked == at && outcome != HostRefused {
                        // What whoever ran it is told is what the next call goes by.
                        let stays_here = its_word.is_some() || !its_run && all.is_some();
                        assert_eq!(kept, stays_here, "{seed}, {step}");
                    } else if asked == at {
                        assert!(kept, "{seed}, {step}");
                    }
                    seen[usize::from(its_word.is_some()) + 2 * usize::from(all.is_some())] += 1;
                }
            }
        }
        // Each answer came up often enough to be worth the walk.
        assert!(
            seen.iter().chain([&others_word]).all(|count| *count > 1000),
            "{seen:?}, {others_word}"
        );
    }

    /// The packages of a repository have the same words for checks of their own. One that needs a
    /// database here kept the other's off the service, and each good run of the other took its
    /// next one that did not count for a slip.
    #[test]
    fn a_check_is_named_by_the_folder_it_runs_in() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        repositories(&root);
        let (main, other) = (root.join("main"), root.join("other"));
        for folder in ["packages/db", "packages/my app & more", "packages/ui/src"] {
            std::fs::create_dir_all(main.join(folder)).unwrap();
        }
        let of = |checkout: &Path, line: &str| (checkout_key(checkout), line.to_string());
        for (folder, typed, named) in [
            ("", "npm test", "npm test"),
            ("packages/db", "npm test", "cd packages/db && npm test"),
            (
                "",
                "cd packages/db && npm test",
                "cd packages/db && npm test",
            ),
            (
                "",
                " cd ./packages/db/ &&npm test ",
                "cd packages/db && npm test",
            ),
            (
                "packages/ui",
                "cd ../db && npm test",
                "cd packages/db && npm test",
            ),
            ("packages/db", "cd ../.. && npm test", "npm test"),
            (
                "packages",
                "cd ui/src && npm test | tail -5",
                "cd packages/ui/src && npm test | tail -5",
            ),
            // As one word, so that what it runs is read from the line as from any other.
            (
                "packages/my app & more",
                "npm test",
                "cd packages/my%20app%20%26%20more && npm test",
            ),
            // A folder that is not there, and one that only the shell can name.
            (
                "",
                "cd packages/no && npm test",
                "cd packages/no && npm test",
            ),
            (
                "packages",
                "cd $HERE && npm test",
                "cd packages/%%$HERE && npm test",
            ),
            (
                "packages",
                "cd 'a b' && npm test",
                "cd packages/a%20b && npm test",
            ),
            (
                "",
                "cd \"packages/db\" && npm test",
                "cd packages/db && npm test",
            ),
            (
                "packages",
                "cd \"$HERE/a b\" && npm test",
                "cd packages && cd \"$HERE/a b\" && npm test",
            ),
        ] {
            assert_eq!(
                check_key(&main.join(folder), typed),
                of(&main, named),
                "{folder}: {typed}"
            );
        }
        assert_eq!(
            family("cd packages/my%20app%20%26%20more && npm test").as_deref(),
            Some("npm test")
        );
        // One that changes to another checkout is that one's; outside of any, the folder's.
        assert_eq!(
            check_key(&main, "cd ../other && npm test"),
            of(&other, "npm test")
        );
        assert_eq!(check_key(&root, "npm test"), of(&root, "npm test"));

        let path = root.join(STORE_FILE);
        let now = SystemTime::now();
        let known = |folder: &str| {
            let store = Store::read(&path);
            let evidence = evidence_with(
                &store,
                "npm test",
                &[],
                &main.join(folder),
                None,
                None,
                |_| None,
                false,
                now,
            );
            (
                evidence.refused_lately,
                evidence.refused_elsewhere,
                evidence.there.is_some(),
            )
        };
        let run = |folder: &str, outcome| {
            remember_at(&path, &main.join(folder), "npm test", outcome, now)
        };
        for round in 0..3 {
            assert!(run("packages/db", Outcome::RunDidNotCount), "{round}");
            assert!(
                !run("packages/ui", Outcome::RanHosted(FAST_HERE)),
                "{round}"
            );
            assert_eq!(known("packages/db"), (true, false, false), "{round}");
            assert_eq!(known("packages/ui"), (false, false, true), "{round}");
            assert_eq!(known(""), (false, false, false), "{round}");
        }

        // A new worktree asks what the others know of the check of that folder.
        let next = worktree(&root, "next");
        std::fs::create_dir(next.join("node_modules")).unwrap();
        run("packages/db", Outcome::RanHere(FAST_HERE * 4));
        for (folder, refused, slowest) in [
            ("packages/db", true, FAST_HERE * 4),
            ("packages/ui", false, FAST_HERE),
        ] {
            let evidence = evidence_with(
                &Store::read(&path),
                "npm test",
                &[],
                &next.join(folder),
                None,
                None,
                |_| None,
                false,
                now,
            );
            assert_eq!(
                (evidence.refused_elsewhere, evidence.elsewhere),
                (refused, Some(slowest)),
                "{folder}"
            );
        }
    }

    /// Folders whose names differ only in a blank, a `&` or a `?` had one name, and so one memory:
    /// what one of them learned kept the others' checks here, and their times were mixed.
    #[test]
    fn no_two_folders_have_one_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        repositories(&root);
        let main = root.join("main");
        // Those four first. Then the escapes themselves, and what else would end or change the word.
        let names = [
            "app ui",
            "app&ui",
            "app?ui",
            "app%20ui",
            "app%26ui",
            "app%2520ui",
            "app%ui",
            "app%",
            "app  ui",
            "app\tui",
            "app\nui",
            "app\u{a0}ui",
            "app\u{fffd}ui",
            "app&&ui",
            "app && ui",
            "app'ui",
            "'app ui'",
            "app\"ui",
            "app_ui",
            "app",
        ];
        let mut seen = std::collections::BTreeMap::new();
        for name in names {
            let folder = main.join(name);
            // Not every system takes each of these names; what they are called is the same.
            let there = std::fs::create_dir(&folder).is_ok();
            assert!(there || !cfg!(unix), "{name:?}");
            let (checkout, named) = check_key(&folder, "npm test");
            assert_eq!(checkout, checkout_key(&main), "{name:?}");
            for quote in ['\'', '"'] {
                if !name.contains(quote) {
                    let typed = format!("cd {quote}{name}{quote} && npm test");
                    assert_eq!(check_key(&main, &typed).1, named, "{typed:?}");
                }
            }
            // It is one word, and stays as it is when the store trims the line.
            let word = folder_of(&named).0.unwrap();
            assert!(!word.contains(char::is_whitespace), "{named:?}");
            assert_eq!(named, format!("cd {word} && npm test"));
            assert_eq!(command_key(&named).as_ref(), Some(&named), "{name:?}");
            assert_eq!(family(&named).as_deref(), Some("npm test"), "{name:?}");
            if let Some(other) = seen.insert(named.clone(), name.to_string()) {
                panic!("{name:?} and {other:?} are both {named:?}");
            }
        }
        // Without quotes the shell makes something else of such a word, so it is not the folder of
        // that name. What is typed for it is the same check the next time.
        for word in [
            "$id",
            "[id]",
            "app?ui",
            "*",
            "{a,b}",
            "~",
            "-",
            "app&ui",
            "app;ui",
            "app|ui",
            "app>ui",
            "`app`",
            "(app)",
            "'app'x",
            "\"app\"/ui",
            "%%$id",
            // Between two folders on Windows, where it is none of the shell's.
            #[cfg(not(windows))]
            "app\\ui",
        ] {
            let typed = format!("cd {word} && npm test");
            let (checkout, named) = check_key(&main, &typed);
            assert_eq!(checkout, checkout_key(&main), "{typed:?}");
            assert_eq!(check_key(&main, &format!(" {typed} ")).1, named);
            assert_eq!(family(&named).as_deref(), Some("npm test"), "{typed:?}");
            let named_so = check_key(&main.join(word), "npm test").1;
            assert_ne!(named, named_so, "{typed:?}");
            for (named, name) in [(named, typed), (named_so, format!("{word}, the folder"))] {
                let other = seen.insert(named.clone(), name.clone());
                assert!(
                    other.is_none_or(|other| name == format!("{other}, the folder")),
                    "{name:?} has the name of another: {named:?}"
                );
            }
        }

        // What one of the four learned is not known of the other three.
        let now = SystemTime::now();
        for (at, learned) in names[..4].iter().enumerate() {
            let path = root.join(format!("{at}-{STORE_FILE}"));
            for outcome in [Outcome::RanHere(FAST_HERE * 4), Outcome::RunDidNotCount] {
                remember_at(&path, &main.join(learned), "npm test", outcome, now);
            }
            for asked in &names[..4] {
                let evidence = evidence_with(
                    &Store::read(&path),
                    "npm test",
                    &[],
                    &main.join(asked),
                    None,
                    None,
                    |_| None,
                    false,
                    now,
                );
                assert_eq!(
                    (evidence.refused_lately, evidence.here.is_some()),
                    (learned == asked, learned == asked),
                    "{asked:?} after {learned:?}"
                );
            }
        }
    }

    /// Names that are no text: two of them had one name as well, and in a checkout whose own path
    /// is none, a check had no folder. (Other systems take no such names.)
    #[cfg(target_os = "linux")]
    #[test]
    fn no_two_folders_have_one_name_where_a_name_is_no_text() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let names: [&[u8]; 6] = [
            b"a\xff",
            b"a\xfe",
            b"a%FF",
            "a\u{fffd}".as_bytes(),
            b"a",
            b"%00a%FF",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for checkout in names {
            let checkout = root.join(OsStr::from_bytes(checkout));
            std::fs::create_dir_all(checkout.join(".git")).unwrap();
            for folder in names {
                let folder = checkout.join(OsStr::from_bytes(folder));
                std::fs::create_dir_all(&folder).unwrap();
                let key = check_key(&folder, "npm test");
                assert_eq!(key.0, checkout_key(&checkout));
                assert!(folder_of(&key.1).0.is_some(), "{key:?}");
                assert!(seen.insert(key.clone()), "{key:?} is another's");
            }
            assert!(seen.insert(check_key(&checkout, "npm test")));
        }
        // Text stays as it is: the file is shared with other versions.
        assert_eq!(
            checkout_key(&root.join("a%FF")),
            format!("{}/a%FF", root.display())
        );
    }

    /// Agents make a worktree for each task and remove it afterwards. What was learned in it went
    /// with it, so the next one learned it anew: a run there that does not count, for each task.
    #[test]
    fn what_a_worktree_learned_stays_when_it_is_removed_or_moved() {
        use Outcome::{RanHere, RanHosted, RunDidNotCount};
        let slow = FAST_HERE * 3;
        let now = SystemTime::now();
        // What each task's worktree learned, one after the other, and what the next one goes by:
        // whether the service cannot do it, and how long it took elsewhere.
        for (tasks, refused, elsewhere) in [
            (&[][..], false, None),
            (&[RunDidNotCount][..], true, None),
            (&[RanHere(slow)][..], false, Some(slow)),
            (&[RanHosted(slow)][..], false, Some(slow)),
            (&[RanHosted(slow), RunDidNotCount][..], false, None),
            (
                &[RanHosted(slow), RunDidNotCount, RunDidNotCount][..],
                true,
                None,
            ),
            (&[RunDidNotCount, RanHosted(slow)][..], false, Some(slow)),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            repositories(&root);
            let mut store = Store::default();
            for moved in [false, true] {
                for (index, outcome) in tasks.iter().enumerate() {
                    let task = worktree(&root, &format!("task-{index}-{moved}"));
                    store.record(&checkout_key(&task), "npm test", *outcome, now);
                    match moved {
                        true => std::fs::rename(&task, root.join(format!("was-{index}"))).unwrap(),
                        false => std::fs::remove_dir_all(&task).unwrap(),
                    }
                }
                let next = checkout_key(&worktree(&root, &format!("next-{moved}")));
                assert_eq!(
                    store.refused_elsewhere(&next, "npm test", now),
                    refused,
                    "{tasks:?}"
                );
                assert_eq!(
                    store.elsewhere(&next, "npm test", &[], now),
                    elsewhere,
                    "{tasks:?}"
                );
                // Another repository learns nothing of it.
                let other = checkout_key(&root.join("other"));
                assert!(
                    !store.refused_elsewhere(&other, "npm test", now),
                    "{tasks:?}"
                );
                assert_eq!(
                    store.elsewhere(&other, "npm test", &[], now),
                    None,
                    "{tasks:?}"
                );
                store = Store::default();
            }
        }
    }

    /// A clock that was a year ahead and is set right again: what was kept by it was evidence for
    /// that year.
    #[test]
    fn a_time_that_lies_far_ahead_is_no_evidence_and_the_first_to_go() {
        const HOUR: u64 = 3600;
        let now = SystemTime::now();
        let ahead = |hours: u64| now + Duration::from_secs(hours * HOUR);
        let hosted = Outcome::RanHosted(FAST_HERE * 2);
        for (hours, refused, timed) in [
            (0, true, true),
            (23, true, true),
            (25, false, true),
            (200, false, false),
            (24 * 365, false, false),
        ] {
            let mut store = Store::default();
            store.record("/shop", "npm test", Outcome::HostRefused, ahead(hours));
            store.record("/shop", "npm run e2e", hosted, ahead(hours));
            let mut evidence = Evidence::default();
            store.fill(&mut evidence, "/shop", "npm test", &[], now);
            assert_eq!(evidence.refused_lately, refused, "{hours}");
            store.fill(&mut evidence, "/shop", "npm run e2e", &[], now);
            assert_eq!(evidence.there.is_some(), timed, "{hours}");
        }
        // Full of such times, the store still learns.
        let mut store = Store::default();
        for index in 0..MAX_CHECKOUTS {
            store.record(
                &format!("/shop-{index}"),
                "npm test",
                hosted,
                ahead(24 * 365),
            );
        }
        for index in 0..MAX_COMMANDS_PER_CHECKOUT {
            store.record(
                "/shop-0",
                &format!("npm run {index}"),
                hosted,
                ahead(24 * 365),
            );
        }
        assert!(store.record("/shop-0", "npm test", Outcome::RunDidNotCount, now));
        assert!(store.record("/new", "npm test", Outcome::RunDidNotCount, now));
        assert_eq!(store.checkouts.len(), MAX_CHECKOUTS);
        for checkout in ["/shop-0", "/new"] {
            let mut evidence = Evidence::default();
            store.fill(&mut evidence, checkout, "npm test", &[], now);
            assert!(evidence.refused_lately, "{checkout}");
        }
    }

    /// Checks that end at the same moment: each read the store, and the last to write it wrote
    /// back what it had read, without what the others had learned.
    #[test]
    fn what_several_processes_learn_at_the_same_moment_is_all_kept() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state").join(STORE_FILE);
        let now = SystemTime::now();
        let ends = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for index in 0..8 {
                let (path, ends) = (&path, &ends);
                scope.spawn(move || {
                    for round in 0..20 {
                        ends.wait();
                        let line = format!("npm run check-{index}-{round}");
                        assert!(remember_at(
                            path,
                            Path::new("/shop"),
                            &line,
                            Outcome::RunDidNotCount,
                            now
                        ));
                    }
                });
            }
        });
        assert_eq!(Store::read(&path).checkouts["/shop"].len(), 160);

        // Whoever holds the turn for good keeps nobody from it for long.
        let held = turn_at(&path).expect("nobody holds it");
        let waits = Instant::now();
        assert!(turn_at(&path).is_none());
        assert!(remember_at(
            &path,
            Path::new("/shop"),
            "npm test",
            Outcome::HostRefused,
            now
        ));
        assert!(waits.elapsed() < LOCK_WAIT * 20, "{:?}", waits.elapsed());
        drop(held);
        assert!(turn_at(&path).is_some());
        assert_eq!(Store::read(&path).checkouts["/shop"].len(), 161);
    }

    /// Whoever remembers says whether it did: a store that cannot be written keeps nothing here.
    #[test]
    fn what_could_not_be_written_is_not_said_to_be_remembered() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let now = SystemTime::now();
        let kept = |path: &Path| {
            remember_at(path, &repo, "npm test", Outcome::RunDidNotCount, now)
                && Store::read(path).checkouts[&checkout_key(&repo)]["npm test"].refused_at
                    == Some(unix_secs(now))
        };
        assert!(kept(&temp.path().join("state").join(STORE_FILE)));
        // A file stands where the store's folder would be.
        std::fs::write(temp.path().join("taken"), "").unwrap();
        assert!(!kept(&temp.path().join("taken").join(STORE_FILE)));
    }

    /// `run -v` says which checkout it was that the service could do nothing for.
    #[test]
    fn a_command_that_stays_here_for_it_says_where_the_service_could_not_do_it() {
        let own = Evidence {
            refused_lately: true,
            ..installed()
        };
        let others = Evidence {
            refused_elsewhere: true,
            ..installed()
        };
        for (evidence, words) in [
            (own, "the service refused this command within the last day, or its run there did not count"),
            (others, "in one of the repository's checkouts, its run on the service did not count within the last day"),
        ] {
            assert_eq!(decide(&evidence), Route::Here(Why::HostRefusedIt));
            assert_eq!(Why::HostRefusedIt.words(&evidence), words);
        }
    }

    /// One tool could not do it, and another one that was named stayed unasked for a day. Each
    /// refusal holds for the tool it came from, also where only the repository knows of it. One of
    /// an older client's names none.
    #[test]
    fn a_refusal_names_the_tool_it_came_from() {
        use Outcome::{HostRefused, RanHere, RanHosted, RunDidNotCount};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        repositories(&root);
        let (main, task) = (root.join("main"), worktree(&root, "task"));
        let path = root.join(STORE_FILE);
        let now = SystemTime::now();
        let ran = RanHosted(FAST_HERE);
        let word_in = |checkout: &Path| {
            let store = Store::read(&path);
            let known = evidence_with(
                &store,
                "npm test",
                &[],
                checkout,
                None,
                None,
                |_| None,
                false,
                now,
            );
            let refused = known.refused_lately || known.refused_elsewhere;
            assert!(refused || known.refused_by.is_none(), "{known:?}");
            refused.then_some(known.refused_by)
        };
        let named = |tool: &str| Some(Some(tool.to_string()));
        for (tool, outcome, here, there) in [
            (
                Some("check"),
                RunDidNotCount,
                named("check"),
                named("check"),
            ),
            // Another one's good run is no answer to that, and neither is one here.
            (Some("other"), ran, named("check"), named("check")),
            (None, RanHere(FAST_HERE), named("check"), named("check")),
            // Its own is.
            (Some("check"), ran, None, None),
            (Some("check"), HostRefused, named("check"), None),
            (Some("other"), HostRefused, named("other"), None),
            (Some("other"), ran, None, None),
            // Nobody said whose word it is, or whose run.
            (None, HostRefused, Some(None), None),
            (Some("other"), ran, None, None),
            (Some("check"), HostRefused, named("check"), None),
            (None, ran, None, None),
        ] {
            remember_in(&path, tool, &main, "npm test", outcome, now);
            assert_eq!(word_in(&main), here, "{tool:?} {outcome:?}");
            assert_eq!(word_in(&task), there, "{tool:?} {outcome:?}");
        }
        // What is kept is as an older client reads it, with one field more.
        let kept: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let timing = &kept["checkouts"][&checkout_key(&main)]["npm test"];
        assert!(
            timing["there_at"].is_u64() && timing.get("refused_by").is_none(),
            "{timing}"
        );
        remember_in(&path, Some("check"), &main, "npm test", HostRefused, now);
        let kept = std::fs::read_to_string(&path).unwrap();
        assert!(kept.contains(r#""refused_by":"check""#), "{kept}");
    }

    /// `run` says that a line stays here for a day unless a program of it is not here. The next
    /// decision reads the line the same way: it took the shell's own word at its beginning, or the
    /// home folder's `~`, for something that is not here, and the line was sent again each time.
    #[test]
    fn a_line_is_kept_here_unless_a_program_of_it_is_not_here() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        let (repo, home, bin) = (top.join("repo"), top.join("home"), top.join("bin"));
        for folder in [
            &repo.join(".git"),
            &repo.join("api"),
            &home.join("app"),
            &bin,
        ] {
            std::fs::create_dir_all(folder).unwrap();
        }
        for program in [
            bin.join("present"),
            bin.join("queue-slot"),
            bin.join("a tool"),
            home.join("app/suite"),
            repo.join("api/unit"),
        ] {
            std::fs::write(program, "").unwrap();
        }
        let path_var = std::env::join_paths([&bin]).unwrap();
        let slots = vec!["queue-slot".to_string()];
        let now = SystemTime::now();
        let route = |store: &Store, line: &str| {
            decide(&evidence_with(
                store,
                line,
                &slots,
                &repo,
                Some(&path_var),
                Some(&home),
                |_| None,
                false,
                now,
            ))
        };
        let check = |line: &str, is_here: bool| {
            let mut store = Store::default();
            let (checkout, key) = check_key(&repo, line);
            store.record(&checkout, &key, Outcome::HostRefused, now);
            let kept = Route::Here(Why::HostRefusedIt);
            let wanted = match is_here {
                true => kept,
                false => Route::Hosted(Why::NotInstalledHere),
            };
            assert_eq!(route(&store, line), wanted, "{line}");
        };
        // What stands before the check, or about it.
        for (line, read) in [
            ("RUN", true),
            ("export X=1 && RUN", true),
            ("export X=1; RUN 2>&1 | present", true),
            ("set -e; RUN", true),
            (". ./env && RUN", true),
            ("source ./env; RUN", true),
            ("X=1 && RUN", true),
            ("X=1; Y=2 RUN", true),
            ("ulimit -n 4096 && queue-slot RUN", true),
            ("cd \"$X/my app\" && RUN", true),
            ("cd ~/app && RUN", true),
            ("cd ~ && RUN", true),
            ("cd $X && RUN", true),
            ("time RUN", true),
            ("time -p X=1 RUN", true),
            ("time timeout 60 RUN", true),
            ("queue-slot RUN", true),
            // Beyond a simple reading: nothing says that it cannot run here.
            ("(cd api && RUN)", false),
            ("if true; then RUN; fi", false),
            ("! RUN", false),
            ("$TOOL && RUN", false),
        ] {
            check(&line.replace("RUN", "present all"), true);
            check(&line.replace("RUN", "absent all"), !read);
        }
        // A program named by its place.
        for (line, is_here) in [
            ("cd ~/app && ./suite", true),
            ("cd ~/app && ./other", false),
            ("cd ~ && app/suite", true),
            ("cd ~ && app/other", false),
            ("~/app/suite --all", true),
            ("~/app/other --all", false),
            ("~someone/app/suite --all", true),
            ("a\\ tool --all", true),
            ("no\\ tool --all", false),
            ("cd api && ./unit", true),
            ("cd api && ./suite", false),
            ("./unit", false),
            ("cd $X && ./unit", true),
            ("cd ~someone/app && ./suite", true),
            ("cd $X && /no/such/program", false),
            ("'present' all", true),
            ("'absent' all", false),
            ("\"$TOOL\" all", true),
        ] {
            check(line, is_here);
        }
        // What stands behind the shell's own word is some check or other, and no family.
        for line in [
            "export X=1 && present all",
            "set -e; present all",
            ". ./env && present all",
            "X=1 && present all",
            "$TOOL all",
        ] {
            assert_eq!(family(line), None, "{line}");
        }
        for line in ["time cargo test", "time -p FOO=1 cargo test -p api"] {
            assert_eq!(family(line).as_deref(), Some("cargo test"), "{line}");
        }
    }

    /// A line whose `cd` only the shell can read was sent whatever was known of it: its program
    /// was taken for `cd`, which no folder holds. It goes by what is known of the whole line.
    #[test]
    fn a_line_with_a_folder_that_only_the_shell_can_name_goes_by_what_is_known_of_it() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for program in ["queue-slot", "npm"] {
            std::fs::write(bin.join(program), "").unwrap();
        }
        let path_var = std::env::join_paths([&bin]).unwrap();
        let slots = vec!["queue-slot".to_string()];
        let now = SystemTime::now();
        let line = "cd \"$HERE/my app\" && npm test";
        let route = |store: &Store, line: &str| {
            decide(&evidence_with(
                store,
                line,
                &slots,
                &repo,
                Some(&path_var),
                None,
                |_| None,
                false,
                now,
            ))
        };
        let after = |outcomes: &[(&str, Outcome)]| {
            let mut store = Store::default();
            for (line, outcome) in outcomes {
                let (checkout, key) = check_key(&repo, line);
                store.record(&checkout, &key, *outcome, now);
            }
            store
        };
        assert_eq!(
            route(&after(&[]), line),
            Route::Hosted(Why::NothingKnown),
            "nothing says that it cannot run here"
        );
        let refused = after(&[(line, Outcome::RunDidNotCount)]);
        assert_eq!(route(&refused, line), Route::Here(Why::HostRefusedIt));
        let fast = after(&[(line, Outcome::RanHere(FAST_HERE))]);
        assert_eq!(route(&fast, line), Route::Here(Why::FastHere));
        // It is no family's: another such line says nothing of this one.
        let other = "cd \"$THERE/my app\" && npm run lint";
        assert_eq!(
            route(&after(&[(other, Outcome::RanHere(FAST_HERE))]), line),
            Route::Hosted(Why::NothingKnown)
        );
        // Where the folder is read, so is the program: this machine has none of that name.
        let quoted = "cd 'my app' && cargo test";
        let refused = after(&[(quoted, Outcome::RunDidNotCount)]);
        assert_eq!(
            route(&refused, quoted),
            Route::Hosted(Why::NotInstalledHere)
        );
    }

    /// A new worktree has its packages at once and knows nothing of its checks. What the
    /// repository's other checkouts know of one says where it is better run.
    #[test]
    fn a_checkout_that_knows_nothing_of_a_check_asks_the_others_of_its_repository() {
        use Outcome::{HostRefused, RanHere, RanHosted, RunDidNotCount};
        use Route::{Here, Hosted};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let (main, stranger) = (root.join("main"), root.join("stranger"));
        for checkout in [&main, &stranger] {
            write(checkout.join(".git/HEAD"), "ref: refs/heads/main\n");
        }
        // Worktrees as git lays them out, one with a relative path.
        let worktree = |name: &str, git: &str| {
            let own = format!("main/.git/worktrees/{name}");
            write(root.join(&own).join("commondir"), "../..\n");
            let folder = root.join(name);
            write(folder.join(".git"), &format!("gitdir: {git}/{own}\n"));
            write(folder.join("node_modules/.package-lock.json"), "{}");
            folder
        };
        let new = worktree("new", &root.to_string_lossy());
        let old = worktree("old", "..");
        // Folders that are no checkouts: one never was, the other's is gone.
        let (loose, gone) = (root.join("loose"), root.join("gone"));
        write(loose.join("node_modules/.package-lock.json"), "{}");
        write(root.join("bin/npx"), "");
        let path_var = std::env::join_paths([root.join("bin")]).unwrap();

        let tsc = "npx tsc --noEmit";
        let now = SystemTime::now();
        let days_ago = |days: u64| now - Duration::from_secs(days * 24 * 3600);
        let evidence_in = |folder: &Path, known: &[(&Path, &str, Outcome, SystemTime)]| {
            let mut store = Store::default();
            for (checkout, line, outcome, at) in known {
                store.record(&checkout_key(checkout), line, *outcome, *at);
            }
            evidence_with(
                &store,
                tsc,
                &[],
                folder,
                Some(&path_var),
                None,
                |_| None,
                false,
                now,
            )
        };
        let (fast, slow) = (Duration::from_secs(9), Duration::from_secs(45));
        let there = Hosted(Why::SlowElsewhere);
        let stays = Here(Why::CacheWarm);
        let refused = Here(Why::HostRefusedIt);
        type Known<'a> = Vec<(&'a Path, &'a str, Outcome, SystemTime)>;
        let cases: Vec<(&str, Known, Route)> = vec![
            ("nobody knows it", vec![], stays),
            (
                "slow in another worktree",
                vec![(&old, tsc, RanHere(slow), now)],
                there,
            ),
            (
                "slow in the main checkout",
                vec![(&main, tsc, RanHere(slow), now)],
                there,
            ),
            (
                "slow on the hosted runner too",
                vec![(&old, tsc, RanHosted(slow), now)],
                there,
            ),
            (
                "slow in one of them",
                vec![
                    (&main, tsc, RanHere(slow), now),
                    (&old, tsc, RanHere(fast), now),
                ],
                there,
            ),
            (
                "fast in all of them",
                vec![
                    (&main, tsc, RanHosted(fast), now),
                    (&old, tsc, RanHere(fast), now),
                ],
                stays,
            ),
            (
                "never run there, and one like it was slow",
                vec![(&old, "npx tsc --build", RanHere(slow), now)],
                there,
            ),
            (
                "fast there, whatever one like it took",
                vec![
                    (&old, tsc, RanHere(fast), now),
                    (&main, "npx tsc --build", RanHere(slow), now),
                ],
                stays,
            ),
            (
                "only another check was slow there",
                vec![(&old, "npx vitest run", RanHere(slow), now)],
                stays,
            ),
            (
                "slow in another repository",
                vec![(&stranger, tsc, RanHere(slow), now)],
                stays,
            ),
            (
                "slow in a checkout that is gone",
                vec![(&gone, tsc, RanHere(slow), now)],
                stays,
            ),
            (
                "slow there more than a week ago",
                vec![(&old, tsc, RanHere(slow), days_ago(8))],
                stays,
            ),
            // For what is in that one, perhaps: this one asks for itself, and nothing runs for it.
            (
                "slow there, and the host refuses it there without a run",
                vec![
                    (&main, tsc, RanHere(slow), now),
                    (&old, tsc, HostRefused, now),
                ],
                there,
            ),
            (
                "slow there, and the host refuses it in this one without a run",
                vec![
                    (&main, tsc, RanHere(slow), now),
                    (&new, tsc, HostRefused, now),
                ],
                refused,
            ),
            (
                "slow there, and its run on the host did not count",
                vec![
                    (&main, tsc, RanHere(slow), now),
                    (&old, tsc, RunDidNotCount, now),
                ],
                refused,
            ),
            (
                "slow in this one too",
                vec![
                    (&new, tsc, RanHere(slow), now),
                    (&old, tsc, RunDidNotCount, now),
                ],
                refused,
            ),
            (
                "it did not count in one, and in a third one it did",
                vec![
                    (&main, tsc, RanHosted(slow), days_ago(6)),
                    (&old, tsc, RunDidNotCount, now),
                ],
                there,
            ),
            (
                "it did not count in one, and in a third one it did long ago",
                vec![
                    (&main, tsc, RanHosted(slow), days_ago(8)),
                    (&old, tsc, RunDidNotCount, now),
                ],
                refused,
            ),
            (
                "it did in a third one before, and did not count in two since",
                vec![
                    (&main, tsc, RanHosted(slow), days_ago(6)),
                    (&old, tsc, RunDidNotCount, days_ago(5)),
                    (&main, tsc, RunDidNotCount, now),
                ],
                refused,
            ),
            (
                "it did not count in one, and in this one it did",
                vec![
                    (&new, tsc, RanHosted(slow), now),
                    (&old, tsc, RunDidNotCount, now),
                ],
                Hosted(Why::SlowHere),
            ),
            (
                "it did not count there days ago",
                vec![(&old, tsc, RunDidNotCount, days_ago(2))],
                stays,
            ),
            (
                "it did not count in another repository",
                vec![(&stranger, tsc, RunDidNotCount, now)],
                stays,
            ),
            (
                "it did not count in a checkout that is gone",
                vec![(&gone, tsc, RunDidNotCount, now)],
                stays,
            ),
            (
                "another check did not count there",
                vec![(&old, "npx tsc --build", RunDidNotCount, now)],
                stays,
            ),
            (
                "slow there, and the host refused it in this one days ago",
                vec![
                    (&main, tsc, RanHere(slow), now),
                    (&new, tsc, HostRefused, days_ago(2)),
                ],
                there,
            ),
            (
                "slow there, and one like it is known to be fast in this one",
                vec![
                    (&old, tsc, RanHere(slow), now),
                    (&new, "npx tsc --build", RanHere(fast), now),
                ],
                Here(Why::FamilyFastHere),
            ),
        ];
        for (case, known, expected) in cases {
            let evidence = evidence_in(&new, &known);
            assert_eq!(decide(&evidence), expected, "{case}: {evidence:?}");
        }

        // Folders of no repository are not each other's.
        let slow_in_gone = [(gone.as_path(), tsc, RanHere(slow), now)];
        assert_eq!(decide(&evidence_in(&loose, &slow_in_gone)), stays);
        // With no packages here it goes there whatever the others say of its time: they are not asked.
        let cold = evidence_in(&main, &[(&old, tsc, RanHere(fast), now)]);
        assert_eq!(cold.elsewhere, None);
        assert_eq!(decide(&cold), Hosted(Why::NothingKnown));
        // Only that the host cannot do it counts then, and not between folders of no repository.
        let not_done = evidence_in(&main, &[(&old, tsc, RunDidNotCount, now)]);
        assert_eq!(decide(&not_done), refused);
        let not_done_in_gone = [(gone.as_path(), tsc, RunDidNotCount, now)];
        assert_eq!(decide(&evidence_in(&loose, &not_done_in_gone)), stays);
        // Nor are they where this one has a time of its own.
        let own = evidence_in(
            &new,
            &[
                (&old, tsc, RanHere(slow), now),
                (&new, tsc, RanHere(fast), now),
            ],
        );
        assert_eq!((own.here, own.elsewhere), (Some(fast), None));
    }

    #[test]
    fn the_last_hosted_run_is_the_checkouts_latest_and_never_a_run_here() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("crates/api")).unwrap();
        let other = temp.path().join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        let path = temp.path().join(STORE_FILE);
        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        let now = at(10_000);

        assert_eq!(
            Store::read(&path).last_hosted_run(&checkout_key(&repo), now),
            None
        );
        let hosted = Outcome::RanHosted(Duration::from_secs(5));
        remember_at(&path, &repo, "cargo test -p api", hosted, at(1_000));
        remember_at(
            &path,
            &repo.join("crates/api"),
            "cargo clippy",
            hosted,
            at(2_000),
        );
        let here = Outcome::RanHere(Duration::from_secs(1));
        remember_at(&path, &repo, "cargo check", here, at(3_000));
        remember_at(&path, &repo, "cargo doc", Outcome::HostRefused, at(4_000));
        remember_at(&path, &other, "go test ./...", hosted, at(5_000));

        let store = Store::read(&path);
        // Run from a subfolder, read from the root: the same checkout.
        assert_eq!(
            store.last_hosted_run(&checkout_key(&repo), now),
            Some(at(2_000))
        );
        assert_eq!(
            store.last_hosted_run(&checkout_key(&other), now),
            Some(at(5_000))
        );
        assert_eq!(store.last_hosted_run("/nowhere", now), None);
        // Not after the time asked for.
        assert_eq!(
            store.last_hosted_run(&checkout_key(&repo), at(1_500)),
            Some(at(1_000))
        );
    }

    /// A time out of `SystemTime`'s range made the read panic; one far
    /// ahead hid the good ones.
    #[test]
    fn a_damaged_hosted_run_time_is_left_out_and_hides_no_other() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(STORE_FILE);
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for damaged in [
            u64::MAX,
            i64::MAX as u64,
            1_800_000_000 + 100 * 365 * 86_400,
        ] {
            std::fs::write(
                &path,
                serde_json::json!({
                    "version": 1,
                    "checkouts": {
                        "/repo": {"cargo test": {"there_ms": 1, "there_at": damaged}},
                        "/other": {
                            "cargo test": {"there_ms": 1, "there_at": damaged},
                            "cargo clippy": {"there_ms": 1, "there_at": 1_799_990_000u64},
                        },
                    }
                })
                .to_string(),
            )
            .unwrap();
            let store = Store::read(&path);
            assert_eq!(store.last_hosted_run("/repo", now), None, "{damaged}");
            assert_eq!(
                store.last_hosted_run("/other", now),
                Some(UNIX_EPOCH + Duration::from_secs(1_799_990_000)),
                "{damaged}"
            );
            // Asked about a time before them all: none.
            assert!(store.last_hosted_run("/other", UNIX_EPOCH).is_none());
        }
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

        // A checkout goes by the last check that ran in it, not by its first.
        let mut store = Store::default();
        let mut ran = |checkout: &str, command: &str, seconds: usize| {
            let time = start + Duration::from_secs(seconds as u64);
            store.record(checkout, command, Outcome::RanHere(FAST_HERE), time);
        };
        ran("/in-use", "go test ./first", 0);
        for index in 1..MAX_CHECKOUTS {
            ran(&format!("/repo-{index}"), "go test", index);
        }
        ran("/in-use", "go test ./last", MAX_CHECKOUTS);
        ran("/new", "go test", MAX_CHECKOUTS + 1);
        assert_eq!(store.checkouts.len(), MAX_CHECKOUTS);
        assert!(!store.checkouts.contains_key("/repo-1"));
        assert_eq!(store.checkouts["/in-use"].len(), 2);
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
                &[],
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
                &[],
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
