//! The builds typed in a checkout, for the checks that need what they leave.
//!
//! A browser suite whose web server serves `dist/` needs the build that was
//! run before it. Git ignores `dist/`, so it does not go to the service with
//! the checkout, and a build that takes a few seconds here is run here. Such
//! a suite finds nothing to serve on the service's machine, comes back, and
//! runs here after all.
//!
//! What it lacks is no secret of this machine: it is a build that somebody
//! typed a moment ago, for the code as it is. So the builds typed in a
//! checkout are noted here, each with the state of the code it was made of,
//! and when the service says that a check lacks something, those builds are
//! run there first and the check once more.
//!
//! What this never does:
//! - It makes up no build. One goes along only as it was typed in this
//!   checkout, and only while the code is what it was then
//!   ([`code_of`]). Of older code there is no build to send.
//! - It keeps and sends no line that sets a variable whose name or value
//!   tells of a secret ([`names_a_secret`]). The public prefixes of the web
//!   frameworks (`NEXT_PUBLIC_…`, `VITE_…`) are no secrets: their values are
//!   in every page that is built.
//! - It does not try for ever. A check that comes back although its builds
//!   ran there rests for a day ([`Want::rests`]).
//!
//! The notes are in `~/.contextstream/typed-builds.json`: per checkout the
//! last builds (their lines, folders and a digest of the code), per repository
//! the checks that came back for want of something. The file never leaves
//! this machine. `CONTEXTSTREAM_TYPED_BUILDS=off` keeps and sends nothing.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::check_routing::{checkout_key, is_assignment, unix_secs, without_queue_wrapper};
use crate::checkout_snapshot::CheckoutSnapshot;
use crate::checkouts::repository_of;
use crate::frames::{has_login_in_url, tells_of_a_secret};
use crate::shell_line;

/// Set to `off` to note no build and to send none along.
pub const ENV_SWITCH: &str = "CONTEXTSTREAM_TYPED_BUILDS";

/// The most builds that go along with one check: the last ones that were typed.
pub const MOST_ALONG: usize = 3;

const STORE_FILE: &str = "typed-builds.json";
const STORE_VERSION: u32 = 1;
const MAX_CHECKOUTS: usize = 64;
const MAX_BUILDS: usize = 16;
const MAX_REPOSITORIES: usize = 64;
const MAX_WANTS: usize = 64;
const MAX_LINE_LEN: usize = 2000;
const DAY: Duration = Duration::from_secs(24 * 3600);
/// How long a build, and what was learned of a check, is remembered.
const KEPT: Duration = Duration::from_secs(7 * 24 * 3600);

/// Whether a value of [`ENV_SWITCH`] switches this off.
pub fn off(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no" | "disabled"
        )
    })
}

/// Whether this process's environment switches it off.
pub fn off_in_env() -> bool {
    off(std::env::var(ENV_SWITCH).ok().as_deref())
}

// ---------------------------------------------------------------------------
// What a line runs
// ---------------------------------------------------------------------------

/// Names of scripts and subcommands that make something, by their parts.
const MAKES: &[&str] = &[
    "build", "compile", "bundle", "export", "generate", "codegen", "tsc", "tsup",
];
/// A script whose name begins so checks, serves or publishes, whatever comes
/// after it (`typecheck:build`, `lint:export`).
const NO_MAKER: &[&str] = &[
    "lint",
    "typecheck",
    "type",
    "types",
    "check",
    "format",
    "fmt",
    "verify",
    "validate",
    "start",
    "dev",
    "serve",
    "preview",
    "watch",
    "clean",
    "analyze",
    "size",
    "publish",
    "deploy",
    "release",
];
/// What a tool is told to do when it makes something (`vite build`,
/// `svelte-kit sync`, `next typegen`).
const MAKING: &[&str] = &[
    "build", "compile", "bundle", "export", "generate", "codegen", "sync", "prepare", "typegen",
];
/// Tools that do nothing else than make something.
const MAKERS: &[&str] = &[
    "tsc",
    "vue-tsc",
    "tsgo",
    "tsup",
    "tsdown",
    "rollup",
    "webpack",
    "esbuild",
    "unbuild",
    "microbundle",
];
/// Tools that make something when they are told to, by the names they have
/// without a launcher too (`vite build`). Of any other program a word such as
/// `build` says nothing: `ls build`, `echo build $?`.
const BUILDERS: &[&str] = &[
    "vite",
    "next",
    "nuxt",
    "nuxi",
    "astro",
    "svelte-kit",
    "react-router",
    "remix",
    "storybook",
    "ng",
    "expo",
    "gatsby",
    "parcel",
    "rspack",
    "rsbuild",
    "prisma",
    "bun",
];
/// Tools that check, however they are launched: the word after them is what
/// they look at (`npx eslint build`).
const CHECKERS: &[&str] = &[
    "playwright",
    "vitest",
    "jest",
    "mocha",
    "ava",
    "cypress",
    "eslint",
    "biome",
    "prettier",
    "oxlint",
    "stylelint",
    "knip",
    "publint",
];
/// What a runner of other packages' tasks is told before the task's name.
const RUNNERS: &[&str] = &["turbo", "nx", "lerna"];
/// Options of the package managers that take the next word as their value.
const VALUED: &[&str] = &[
    "--loglevel",
    "--script-shell",
    "--cache",
    "--userconfig",
    "--registry",
    "--node-options",
    "--reporter",
    "--workspace-concurrency",
    "--env-file",
    "--package",
];
/// What the managers do themselves under these words.
const OWN: &[&str] = &[
    "install",
    "i",
    "ci",
    "add",
    "remove",
    "rm",
    "uninstall",
    "un",
    "update",
    "up",
    "upgrade",
    "link",
    "unlink",
    "rebuild",
    "prune",
    "dedupe",
    "audit",
    "outdated",
    "list",
    "ls",
    "why",
    "info",
    "view",
    "config",
    "set",
    "get",
    "cache",
    "store",
    "import",
    "patch",
    "publish",
    "pack",
    "init",
    "create",
    "login",
    "logout",
    "whoami",
    "version",
    "help",
    "root",
    "bin",
    "env",
    "node",
    "plugin",
    "global",
    "setup",
    "fetch",
    "deploy",
    "pm",
];
/// Commands that read what another one printed, or say something: no part of
/// what a line checks.
const READERS: &[&str] = &[
    "tail", "head", "grep", "egrep", "fgrep", "rg", "cat", "tee", "cut", "sort", "uniq", "wc",
    "tr", "sed", "awk", "less", "more", "column", "jq", "echo", "printf", "true", ":",
];
/// What a tool is told to do when it checks: a part of the check's name.
const VERBS: &[&str] = &["test", "run", "related", "check", "verify", "build"];
/// Programs that run the file they are given: its name is the check's.
const INTERPRETERS: &[&str] = &[
    "node", "tsx", "ts-node", "deno", "python", "python3", "sh", "bash", "zsh", "ruby", "php",
];
const PUBLIC_PREFIXES: &[&str] = &[
    "NEXT_PUBLIC_",
    "NUXT_PUBLIC_",
    "REACT_APP_",
    "EXPO_PUBLIC_",
    "GATSBY_",
    "PUBLIC_",
    "VITE_",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A script of a package's manifest (`npm run build`).
    Script,
    /// A tool of a package, typed with a launcher (`npx vite build`).
    Tool,
    /// Any program.
    Program,
}

/// What a command runs, past the package manager or the launcher it was typed
/// with.
#[derive(Debug, PartialEq, Eq)]
struct Runs<'a> {
    kind: Kind,
    name: &'a str,
    words: &'a [&'a str],
    /// The folder the manager was told to work in (`pnpm --dir web`).
    folder: Option<&'a str>,
    /// The package it was told to work on (`--filter web`).
    package: Option<&'a str>,
}

impl<'a> Runs<'a> {
    fn of(words: &'a [&'a str]) -> Option<Self> {
        let words = match words {
            ["corepack", rest @ ..] => rest,
            all => all,
        };
        let (manager, rest) = words.split_first()?;
        let mut runs = Self {
            kind: Kind::Program,
            name: manager,
            words: rest,
            folder: None,
            package: None,
        };
        match *manager {
            "npm" | "pnpm" | "yarn" | "bun" => runs.managed(manager, rest)?,
            "npx" | "pnpx" | "bunx" => runs.tool(manager, rest)?,
            _ => {}
        }
        Some(runs)
    }

    /// A package manager's words: a script, a tool of a package, or something
    /// of its own.
    fn managed(&mut self, manager: &str, words: &'a [&'a str]) -> Option<()> {
        let words = self.options(manager, words);
        let (word, rest) = words.split_first()?;
        match *word {
            "run" | "run-script" => {
                let (name, rest) = self.options(manager, rest).split_first()?;
                (self.kind, self.name, self.words) = (Kind::Script, name, rest);
            }
            "exec" | "x" | "dlx" => return self.tool(manager, rest),
            "workspace" if manager == "yarn" => {
                let (package, rest) = rest.split_first()?;
                self.package = Some(package);
                return self.managed(manager, rest);
            }
            // Bun's own runner and bundler, not a script of these names.
            "test" | "build" if manager == "bun" => self.words = words,
            "test" | "t" | "tst" => {
                (self.kind, self.name, self.words) = (Kind::Script, "test", rest);
            }
            word if manager == "npm" || OWN.contains(&word) => self.words = words,
            word => (self.kind, self.name, self.words) = (Kind::Script, word, rest),
        }
        if manager == "npm" && self.kind == Kind::Script {
            // npm reads its own options after the script's name as well.
            let words = self.words;
            let own = words.iter().position(|word| *word == "--");
            let mut left = &words[..own.unwrap_or(words.len())];
            while !left.is_empty() {
                let after = self.options(manager, left);
                left = if after.len() == left.len() {
                    &left[1..]
                } else {
                    after
                };
            }
        }
        Some(())
    }

    /// A tool that a launcher runs (`npx vite build`, `pnpm exec tsc -b`).
    fn tool(&mut self, manager: &str, words: &'a [&'a str]) -> Option<()> {
        let (name, rest) = self.options(manager, words).split_first()?;
        // `vite@5` is vite, and `@scope/tool@1` is `@scope/tool`.
        let version = name.char_indices().skip(1).find(|(_, c)| *c == '@');
        self.name = &name[..version.map_or(name.len(), |(at, _)| at)];
        self.name = self.name.rsplit('/').next().unwrap_or(self.name);
        (self.kind, self.words) = (Kind::Tool, rest);
        Some(())
    }

    /// Past the manager's own options, of which it keeps the folder and the
    /// package.
    fn options(&mut self, manager: &str, mut words: &'a [&'a str]) -> &'a [&'a str] {
        while let [option, rest @ ..] = words {
            if !option.starts_with('-') {
                break;
            }
            words = rest;
            if *option == "--" {
                break;
            }
            let (option, mut value) = match option.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (*option, None),
            };
            let keeps = match option {
                "-C" | "--dir" | "--prefix" | "--cwd" => Some(&mut self.folder),
                "-F" | "--filter" | "--workspace" => Some(&mut self.package),
                // pnpm's `-w` is the workspace's root, and takes no value.
                "-w" if manager != "pnpm" => Some(&mut self.package),
                "-p" if manager != "bun" => None,
                option if VALUED.contains(&option) => None,
                _ => continue,
            };
            if value.is_none() {
                let Some((next, rest)) = words.split_first() else {
                    break;
                };
                (value, words) = (Some(*next), rest);
            }
            if let Some(kept) = keeps {
                *kept = value;
            }
        }
        words
    }

    fn told(&self, option: &str) -> bool {
        self.words.iter().any(|word| {
            word.strip_prefix(option)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
        })
    }

    /// The first word after it that is no option.
    fn verb(&self) -> Option<&'a str> {
        let verb = self.words.iter().find(|word| !word.starts_with('-'));
        verb.copied()
    }

    /// Whether it makes files that a later command may read.
    fn makes(&self) -> bool {
        let looks_only = ["--watch", "--serve", "--help", "--version"];
        if looks_only.iter().any(|option| self.told(option)) || self.checks_types_only() {
            return false;
        }
        if self.kind == Kind::Script {
            return names_a_maker(self.name);
        }
        if RUNNERS.contains(&self.name) {
            let mut words = self.words.iter().filter(|word| !word.starts_with('-'));
            let task = match words.next() {
                Some(&"run") => words.next(),
                first => first,
            };
            return task.is_some_and(|task| names_a_maker(task));
        }
        let verb = self.verb();
        if MAKERS.contains(&self.name) {
            let short = ["-w", "-h", "-v", "--init", "--showConfig"];
            return !short.iter().any(|option| self.told(option))
                && !matches!(verb, Some("serve" | "watch" | "dev"));
        }
        let told = match self.kind {
            Kind::Tool => !CHECKERS.contains(&self.name),
            _ => BUILDERS.contains(&self.name),
        };
        // `remix vite:build` names what it does as a script would.
        let making = |verb| MAKING.contains(&verb) || verb.contains(':') && names_a_maker(verb);
        told && verb.is_some_and(making)
    }

    /// `tsc --noEmit`, and not `--noEmit false`.
    fn checks_types_only(&self) -> bool {
        self.words.iter().enumerate().any(|(at, word)| {
            word.eq_ignore_ascii_case("--noemit") && self.words.get(at + 1) != Some(&"false")
        })
    }

    /// One name for all the ways it is typed: `npx playwright test a.spec.ts`
    /// and `pnpm exec playwright test --workers 2` are one check.
    fn key(&self) -> String {
        let mut key = String::new();
        if let Some(package) = self.package {
            key.push_str(&format!("[{package}] "));
        }
        if self.kind == Kind::Script {
            key.push_str("run ");
        }
        key.push_str(self.name);
        let verb = self
            .verb()
            .filter(|verb| VERBS.contains(verb) || INTERPRETERS.contains(&self.name));
        if let Some(verb) = verb.filter(|_| self.kind != Kind::Script) {
            key.push(' ');
            key.push_str(verb);
        }
        let mut words = self.words.iter();
        while let Some(word) = words.next() {
            let config = match *word {
                "--config" | "-c" => words.next().copied(),
                word => word.strip_prefix("--config="),
            };
            if let Some(config) = config {
                key.push_str(" --config ");
                key.push_str(config);
            }
        }
        key
    }
}

/// Whether the name of a script or a task says that it makes something.
fn names_a_maker(name: &str) -> bool {
    let parts: Vec<&str> = name.split([':', '/', '_', '.', '-']).collect();
    let makes = |part: &&str| MAKES.contains(part);
    match parts[0] {
        // `e2e:build` makes what the suite needs, `test:export` tests the export.
        "test" | "tests" | "e2e" => matches!(parts.last(), Some(&("build" | "compile" | "bundle"))),
        first if NO_MAKER.contains(&first) => false,
        _ => parts.iter().any(makes),
    }
}

/// Whether a line tells a secret, as far as can be seen: it sets a variable or
/// gives an option whose name says so, or holds a login in an address.
fn names_a_secret(line: &str) -> bool {
    let public = |name: &str| PUBLIC_PREFIXES.iter().any(|start| name.starts_with(start));
    has_login_in_url(line)
        || line.split(' ').any(|word| {
            let name = word.split('=').next().unwrap_or_default();
            let given = is_assignment(word) || name.starts_with('-');
            given && tells_of_a_secret(name) && !public(name)
        })
}

/// The folder that `changes` (`cd web && cd ../api && `) lead to from `cwd`.
/// `None` where only the shell can say.
fn folder_after(cwd: &Path, mut changes: &str) -> Option<PathBuf> {
    let mut folder = cwd.to_path_buf();
    while !changes.is_empty() {
        let (to, rest) = changes.strip_prefix("cd ")?.split_once(" && ")?;
        if to.starts_with('-') || to.contains([' ', '\'', '"', '\\', '$', '`', '~', '*', '?', '['])
        {
            return None;
        }
        (folder, changes) = (folder.join(to), rest);
    }
    Some(folder)
}

/// A command as it is read: its line and its plain words, both without a local
/// queue wrapper (`check_routing::QUEUE_WRAPPERS_ENV`) in front.
fn past_wrapper<'a>(
    command: &'a shell_line::Command,
    wrappers: &[String],
) -> (Cow<'a, str>, Vec<&'a str>) {
    let mut words: Vec<&str> = command.plain.split(' ').collect();
    if words.len() > 1 && wrappers.iter().any(|name| name == words[0]) {
        words.remove(0);
        words[0] = words[0].rsplit('/').next().unwrap_or_default();
        return (without_queue_wrapper(&command.text, wrappers), words);
    }
    (Cow::Borrowed(&command.text), words)
}

/// A build as somebody typed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    /// Its line, without what only runs it (`timeout 60`) and without where
    /// its output goes.
    pub line: String,
    /// The folder it was typed in, or that its line changed to.
    pub folder: PathBuf,
    /// How it ended, where that is known.
    pub ok: Option<bool>,
}

/// The builds of a shell line typed in `cwd`, in their order. `ok`: how the
/// line ended, where that is known. Left out is one that tells of a secret
/// ([`names_a_secret`]), and one of which only the shell can say where it ran.
pub fn builds_in(line: &str, ok: Option<bool>, cwd: &Path, wrappers: &[String]) -> Vec<Build> {
    let commands = shell_line::commands(line, ok).unwrap_or_default();
    // `pushd` changes the folder in a way the line's reader does not follow,
    // and what `ssh` was given ran on another machine.
    let elsewhere = |command: &shell_line::Command| {
        ["pushd", "popd", "ssh", "chroot"].contains(&first_word(&command.plain))
    };
    if commands.iter().any(elsewhere) {
        return Vec::new();
    }
    commands
        .iter()
        .filter(|command| !command.script)
        .filter_map(|command| {
            let (line, words) = past_wrapper(command, wrappers);
            let one_line = line.len() <= MAX_LINE_LEN && !line.contains('\n');
            if !Runs::of(&words)?.makes() || !one_line || names_a_secret(&line) {
                return None;
            }
            Some(Build {
                line: line.into_owned(),
                folder: folder_after(cwd, &command.folder)?,
                ok: command.ok,
            })
        })
        .collect()
}

fn first_word(plain: &str) -> &str {
    plain.split(' ').next().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// What a command has to do with a build's files
// ---------------------------------------------------------------------------

/// The words with which other languages' tools make something.
const COMPILES: &[(&[&str], &[&str])] = &[
    (&["cargo"], &["build", "install"]),
    (&["cmake"], &["--build"]),
    (&["dotnet"], &["build", "publish", "pack"]),
    (
        &["flutter", "hatch", "maturin", "poetry", "uv", "wasm-pack"],
        &["build"],
    ),
    (&["mvn", "mvnw"], &["compile", "package", "install"]),
    (&["swift"], &["build"]),
    (&["zig"], &["build", "build-exe", "build-lib"]),
];
/// Programs that make what they are told by the name of a target.
const BY_TARGET: &[&str] = &["make", "just", "task", "rake", "ninja"];
/// Programs that read sources and say what is wrong with them.
const LINTERS: &[&str] = &[
    "actionlint",
    "biome",
    "black",
    "cspell",
    "eslint",
    "flake8",
    "gofmt",
    "goimports",
    "golangci-lint",
    "hadolint",
    "isort",
    "ktlint",
    "markdownlint",
    "markdownlint-cli2",
    "mypy",
    "oxfmt",
    "oxlint",
    "phpstan",
    "prettier",
    "pylint",
    "rubocop",
    "ruff",
    "rustfmt",
    "shellcheck",
    "staticcheck",
    "stylelint",
    "swiftlint",
    "yamllint",
];
/// How the scripts are named that run them, by their first part (`lint:css`).
const LINT_SCRIPTS: &[&str] = &["lint", "format", "fmt", "spell", "spellcheck"];
/// Programs that start a tool of another language's package.
const STARTERS: &[(&[&str], &str)] = &[
    (
        &["uv", "poetry", "pdm", "pipenv", "hatch", "rye", "pipx"],
        "run",
    ),
    (&["python", "python3"], "-m"),
    (&["bundle"], "exec"),
];
/// Tools that run several of a package's scripts, which they are given by name.
const SCRIPT_RUNNERS: &[&str] = &["npm-run-all", "npm-run-all2", "run-s", "run-p"];
/// How many scripts are read to see what one of them runs.
const MOST_SCRIPTS: usize = 32;
const MANIFEST_MOST_BYTES: u64 = 1 << 20;

/// Whether a line runs a build that leaves files, as its own words tell: what
/// [`builds_in`] finds, whatever else the line holds.
pub fn builds(line: &str) -> bool {
    let commands = shell_line::commands(line, None).unwrap_or_default();
    commands.iter().any(|command| {
        let words: Vec<&str> = command.plain.split(' ').collect();
        Runs::of(&words).is_some_and(|runs| runs.makes())
    })
}

/// Whether a line typed in `folder` may leave files that a later command looks
/// for: a build as [`builds`] knows them, one of another language's tools, or
/// a script of the package there that runs one (`npm test` with a `pretest`).
pub fn may_leave_files(line: &str, folder: &Path) -> bool {
    runs_one(line, folder, &|words, runs, folder| {
        runs.is_some_and(Runs::makes) || compiles(words, folder)
    })
}

/// Whether a line typed in `folder` leaves pictures, traces or a report of
/// its tests: a Playwright suite, or tests that are asked for their coverage.
pub fn leaves_a_report(line: &str, folder: &Path) -> bool {
    runs_one(line, folder, &|words, runs, _| {
        let a_suite = |runs: &Runs| {
            runs.name == "playwright" && runs.verb() == Some("test") && !runs.told("--list")
        };
        let coverage =
            |word: &&str| ["--coverage", "--cov"].contains(word) || word.starts_with("--cov=");
        runs.is_some_and(a_suite) || words.iter().any(coverage)
    })
}

/// What a line typed in `folder` left on the machine it ran on, when that was
/// another one: only its output comes back. A build that failed left nothing
/// anybody looks for.
pub fn stays_there(line: &str, folder: &Path, passed: bool) -> Option<&'static str> {
    if passed && builds(line) {
        Some("the files it built")
    } else if leaves_a_report(line, folder) {
        Some("the files of its report")
    } else {
        None
    }
}

/// What is asked of a command: its words, what they run, and its folder.
type Asked<'q> = dyn Fn(&[&str], Option<&Runs>, Option<&Path>) -> bool + 'q;

/// Whether `is_so` holds for a command of a line typed in `folder`, or for one
/// that a script of the package there runs in turn.
fn runs_one(line: &str, folder: &Path, is_so: &Asked<'_>) -> bool {
    let mut open = vec![(line.to_owned(), Some(folder.to_path_buf()))];
    let mut read: Vec<(PathBuf, String)> = Vec::new();
    while let Some((line, folder)) = open.pop() {
        for command in shell_line::commands(&line, None).unwrap_or_default() {
            let words: Vec<&str> = command.plain.split(' ').collect();
            let runs = Runs::of(&words);
            let folder = folder.as_deref();
            let folder = folder.and_then(|folder| folder_after(folder, &command.folder));
            if is_so(&words, runs.as_ref(), folder.as_deref()) {
                return true;
            }
            let (Some(runs), Some(folder)) = (runs, folder) else {
                continue;
            };
            let Some(package) = Package::of(&runs, &folder) else {
                continue;
            };
            for name in package.scripts_run_by(&runs) {
                let this = (package.folder.clone(), name);
                if read.len() < MOST_SCRIPTS && !read.contains(&this) {
                    let text = package.scripts[&this.1].clone();
                    open.push((text, Some(package.folder.clone())));
                    read.push(this);
                }
            }
        }
    }
    false
}

/// Whether a check has no use for the files that `build` left on its line: a
/// linter or a formatter reads sources, and the compiler that made them goes
/// by its own folder wherever it runs.
pub fn has_no_use_for(build: &str, line: &str) -> bool {
    let commands = |line| shell_line::commands(line, None).unwrap_or_default();
    let made_by: Vec<String> = commands(build)
        .iter()
        .map(|command| first_word(&command.plain).to_owned())
        .filter(|name| !READERS.contains(&name.as_str()))
        .collect();
    // What reads a check's output is none itself: `cat dist/index.html` reads a file.
    let checks = commands(line);
    let mut own = checks
        .iter()
        .filter(|command| !READERS.contains(&first_word(&command.plain)))
        .peekable();
    own.peek().is_some()
        && own.all(|command| {
            let words: Vec<&str> = command.plain.split(' ').collect();
            let again = |name: &&str| *name == words[0] && made_by.iter().all(|one| one == name);
            reads_sources(&words) || ["cargo", "go"].iter().any(again)
        })
}

/// Whether a line puts a project's packages in place and does nothing else.
/// `npm install -g .` is not one of them: it wants what was built.
pub fn installs(line: &str) -> bool {
    let commands = shell_line::commands(line, None).unwrap_or_default();
    !commands.is_empty()
        && commands.iter().all(|command| {
            let words: Vec<&str> = command.plain.split(' ').collect();
            let own = matches!(
                words[..],
                ["yarn"]
                    | ["npm", "ci" | "i" | "install" | "add", ..]
                    | ["pnpm" | "yarn" | "bun", "i" | "install" | "add", ..]
                    | [
                        "pip" | "pip3" | "poetry" | "bundle" | "composer",
                        "install",
                        ..
                    ]
                    | ["uv", "sync", ..]
                    | ["cargo", "fetch", ..]
                    | ["go", "mod", ..]
            );
            let a_file = |word: &&str| {
                [".tgz", ".whl", ".tar.gz"]
                    .iter()
                    .any(|end| word.ends_with(end))
                    || word.starts_with('.')
                    || word.starts_with("file:")
            };
            own && !words.iter().skip(1).any(a_file)
        })
}

/// Whether a line clears away what was built, by the name of its script or
/// target (`npm run clean`, `make clean`), or by a tool that does nothing else.
pub fn cleans(line: &str) -> bool {
    let commands = shell_line::commands(line, None).unwrap_or_default();
    let named = |name: &str| {
        name.split([':', '/', '_', '.', '-'])
            .any(|part| part == "clean")
    };
    commands.iter().any(|command| {
        let words: Vec<&str> = command.plain.split(' ').collect();
        let Some(runs) = Runs::of(&words) else {
            return false;
        };
        let by_target = BY_TARGET.contains(&runs.name)
            || RUNNERS.contains(&runs.name)
            || ["gradle", "gradlew", "mvn", "mvnw"].contains(&runs.name);
        match runs.kind {
            Kind::Script => named(runs.name),
            _ if by_target => runs.words.iter().any(|word| named(word)),
            _ => false,
        }
    })
}

/// Whether a command of another language's tools makes something, or a file it
/// runs is named after what it does (`node build.mjs`, `./scripts/build.sh`).
fn compiles(words: &[&str], folder: Option<&Path>) -> bool {
    let (name, rest) = (words[0], &words[1..]);
    let mut plain = rest.iter().filter(|word| !word.starts_with('-'));
    let file_makes = |file: &str| {
        let file = file.rsplit('/').next().unwrap_or(file);
        let (stem, ending) = file.rsplit_once('.').unwrap_or((file, ""));
        let runs = matches!(
            ending,
            "sh" | "bash" | "js" | "mjs" | "cjs" | "ts" | "mts" | "py"
        );
        let a_test = stem
            .split(['.', '_', '-'])
            .any(|part| matches!(part, "test" | "spec"));
        runs && !a_test && names_a_maker(stem)
    };
    match name {
        "go" => {
            let to_a_file = rest.iter().any(|word| word.starts_with("-o"));
            let packages: Vec<_> = plain.skip(1).collect();
            // Of several packages, and of one that is no program, it only says
            // whether they compile.
            let a_program = match packages[..] {
                [] => is_a_go_program(".", folder),
                [one] => is_a_go_program(one, folder),
                _ => false,
            };
            rest.first() == Some(&"build") && (to_a_file || a_program)
        }
        name if BY_TARGET.contains(&name) => {
            let mut targets = Vec::new();
            let mut words = rest.iter();
            while let Some(word) = words.next() {
                match *word {
                    "-C" | "-f" | "-I" => drop(words.next()),
                    "-h" | "-n" | "-t" | "-v" | "--dry-run" | "--help" | "--version" => {
                        return false
                    }
                    word if word.starts_with('-') || word.contains('=') => {}
                    word => targets.push(word),
                }
            }
            // Told nothing they make the first target; of the others only the project knows.
            targets.is_empty() && matches!(name, "make" | "ninja")
                || targets.iter().any(|target| names_a_maker(target))
        }
        // `assembleDebug`, `:app:bundleRelease`
        "gradle" | "gradlew" => plain.any(|task| {
            let task = task.rsplit(':').next().unwrap_or(task);
            ["build", "assemble", "compile", "bundle", "install", "jar"]
                .iter()
                .any(|made| task.starts_with(made))
        }),
        "deno" if matches!(rest.first(), Some(&("compile" | "bundle"))) => true,
        "deno" if rest.first() == Some(&"task") => {
            rest.get(1).is_some_and(|task| names_a_maker(task))
        }
        "python" | "python3" if rest.first() == Some(&"-m") => rest.get(1) == Some(&"build"),
        name if INTERPRETERS.contains(&name) => plain.next().is_some_and(|file| file_makes(file)),
        name if file_makes(name) => true,
        name => COMPILES.iter().any(|(names, told)| {
            names.contains(&name) && plain.next().is_some_and(|word| told.contains(word))
                || names.contains(&name) && rest.contains(&"--build")
        }),
    }
}

/// Whether a Go package is a program: its files say so. Where they can't be
/// read, one in a `cmd` folder is.
fn is_a_go_program(package: &str, folder: Option<&Path>) -> bool {
    let files = folder.and_then(|folder| std::fs::read_dir(folder.join(package)).ok());
    let mut sources = files.into_iter().flatten().flatten().filter(|file| {
        let name = file.file_name();
        let name = name.to_string_lossy();
        name.ends_with(".go") && !name.ends_with("_test.go")
    });
    match sources.next() {
        Some(source) => std::fs::read_to_string(source.path()).is_ok_and(|text| {
            let named = text.lines().find_map(|line| line.strip_prefix("package "));
            named.is_some_and(|name| name.split_whitespace().next() == Some("main"))
        }),
        None => package.split('/').any(|part| part == "cmd"),
    }
}

/// Whether a command reads sources and nothing that was made of them.
fn reads_sources(words: &[&str]) -> bool {
    if let [starter, rest @ ..] = words {
        let starts =
            |(names, told): &(&[&str], &str)| names.contains(starter) && rest.first() == Some(told);
        if STARTERS.iter().any(starts) {
            let tool = rest[1..].iter().position(|word| !word.starts_with('-'));
            return tool.is_some_and(|at| reads_sources(&rest[1 + at..]));
        }
    }
    let Some(runs) = Runs::of(words) else {
        return false;
    };
    let told = |verbs: &[&str]| runs.verb().is_some_and(|verb| verbs.contains(&verb));
    match runs.name {
        name if runs.kind == Kind::Script => {
            let first = name.split([':', '/', '_', '.', '-']).next();
            first.is_some_and(|first| LINT_SCRIPTS.contains(&first) || LINTERS.contains(&first))
        }
        "cargo" | "dart" => told(&["fmt", "format"]),
        "deno" => told(&["fmt", "lint"]),
        "next" => told(&["lint"]),
        name => LINTERS.contains(&name),
    }
}

/// The scripts of the package that a command works in.
struct Package {
    folder: PathBuf,
    scripts: BTreeMap<String, String>,
}

impl Package {
    /// The package whose script `runs`, typed in `folder`, runs. `None` for any
    /// other command, and where the words name a package that only the
    /// manager finds.
    fn of(runs: &Runs, folder: &Path) -> Option<Self> {
        let runs_scripts = runs.kind == Kind::Script || SCRIPT_RUNNERS.contains(&runs.name);
        if !runs_scripts || runs.package.is_some() {
            return None;
        }
        let from = folder.join(runs.folder.unwrap_or_default());
        let folder = from
            .ancestors()
            .find(|folder| folder.join("package.json").is_file())?;
        let manifest = folder.join("package.json");
        if manifest.metadata().ok()?.len() > MANIFEST_MOST_BYTES {
            return None;
        }
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest).ok()?).ok()?;
        let scripts = manifest.get("scripts")?.as_object()?;
        let text = |(name, script): (&String, &serde_json::Value)| {
            Some((name.clone(), script.as_str()?.to_owned()))
        };
        Some(Self {
            folder: folder.to_path_buf(),
            scripts: scripts.iter().filter_map(text).collect(),
        })
    }

    /// Its scripts that a command runs, those before and after them too.
    fn scripts_run_by(&self, runs: &Runs) -> Vec<String> {
        let asked: Vec<&str> = match runs.kind {
            Kind::Script => vec![runs.name],
            _ => runs
                .words
                .iter()
                .copied()
                .filter(|word| !word.starts_with('-'))
                .collect(),
        };
        let meant = |name: &str| {
            asked.iter().any(|asked| match asked.split_once('*') {
                Some((start, _)) => name.starts_with(start),
                None => ["", "pre", "post"]
                    .iter()
                    .any(|when| name.strip_prefix(when) == Some(asked)),
            })
        };
        let names = self.scripts.keys().filter(|name| meant(name));
        names.cloned().collect()
    }
}

/// A check that may need a build, by the names its notes go under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case {
    checkout: String,
    repository: String,
    /// Its folder in the checkout and what it runs, whatever it was typed with.
    name: String,
    /// The folder it works in, from the checkout's root.
    folder: String,
}

impl Case {
    /// The check of `line`, typed in `cwd`. `None` where it makes its build
    /// itself, where the line can't be read, or where its folder is in no
    /// checkout.
    pub fn of(line: &str, cwd: &Path) -> Option<Self> {
        let commands = shell_line::commands(line, None)?;
        let (mut keys, mut place) = (Vec::new(), None);
        for command in &commands {
            let words: Vec<&str> = command.plain.split(' ').collect();
            if READERS.contains(&words[0]) {
                continue;
            }
            let runs = Runs::of(&words)?;
            if runs.makes() {
                return None;
            }
            if place.is_none() {
                let folder = folder_after(cwd, &command.folder)?;
                place = Some(folder.join(runs.folder.unwrap_or_default()));
            }
            keys.push(runs.key());
        }
        let place = place?;
        let checkout = checkout_key(&place);
        let folder = inside(&checkout, &place)?;
        let name = format!("{folder}\n{}", keys.join(" && "));
        (name.len() <= MAX_LINE_LEN).then(|| Self {
            repository: repository_name(&checkout),
            checkout,
            name,
            folder,
        })
    }
}

/// The folder of a build in its checkout, as it works there: `pnpm --dir web
/// build` works in `web`.
fn works_in(typed: &Typed) -> String {
    let plain = shell_line::commands(&typed.line, None)
        .and_then(|commands| commands.first().map(|command| command.plain.clone()))
        .unwrap_or_default();
    let words: Vec<&str> = plain.split(' ').collect();
    match Runs::of(&words).and_then(|runs| runs.folder.map(str::to_owned)) {
        Some(told) => tidy(&format!("{}/{told}", typed.folder)),
        None => typed.folder.clone(),
    }
}

/// A path below a checkout's root without `.` and `..` in it.
fn tidy(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// `folder` from the root of `checkout`, with `/` between its parts: `""` for
/// the root itself. `None` where it is not in it, or does not exist.
fn inside(checkout: &str, folder: &Path) -> Option<String> {
    let folder = folder.canonicalize().ok()?;
    let below = folder.strip_prefix(checkout).ok()?;
    let parts = below.components().map(|part| part.as_os_str().to_str());
    Some(parts.collect::<Option<Vec<_>>>()?.join("/"))
}

/// One name for all checkouts of a repository.
fn repository_name(checkout: &str) -> String {
    repository_of(Path::new(checkout))
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_else(|| checkout.to_owned())
}

// ---------------------------------------------------------------------------
// The state of the code
// ---------------------------------------------------------------------------

/// Files of tests that are read for whether they are the tests' alone, and
/// their bytes, one and together. The code of a checkout with more of them is
/// told by all of the rest, so that it changes with them.
const MOST_READ: usize = 2000;
const MOST_BYTES: u64 = 16 << 20;
const MOST_BYTES_EACH: u64 = 256 << 10;

// People build once, then change a test and run it, change it and run it. No
// build reads a test, so the one made before is still the build of this code.
// The service goes by the same rule: a file is the tests' own by its name, or
// in a folder of tests by loading Playwright's runner.
static TEST_FILE: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?:\A|/)(?:[^/]+\.(?:spec|test)\.[cm]?[jt]sx?(?:\.snap|-snapshots/.+)?",
        r"|playwright(?:[.-][\w.-]+)?\.config\.[cm]?[jt]s)\z"
    ))
});
static TEST_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?:\A|/)(?:__tests__|playwright|(?:[A-Za-z0-9.]+[-_]+)*(?:tests?|specs?|e2e)(?:[-_]+[A-Za-z0-9.]+)*)",
        r"/(?:.*/)?[^/]+\.[cm]?[jt]sx?\z"
    ))
});
static TEST_RUNNER: LazyLock<Regex> = LazyLock::new(|| {
    fixed(concat!(
        r"(?:\bfrom|\bimport|\brequire\s*\(|\bimport\s*\()\s*",
        r#"["'](?:@playwright/test|playwright/test)["']"#
    ))
});

fn fixed(pattern: &str) -> Regex {
    Regex::new(pattern).expect("fixed pattern")
}

/// The state of the code in a snapshot: a digest of every file that is not the
/// tests' own. `None` where git can't list it.
pub async fn code_of(snapshot: &CheckoutSnapshot) -> Option<String> {
    let listing = snapshot.target_listing().await.ok()?;
    let root = snapshot.root.clone();
    let digest = move || code_digest(&listing, |path| small_text(&root.join(path)));
    tokio::task::spawn_blocking(digest).await.ok()
}

/// The state of the code in the checkout around `folder`, where that can be
/// told within `within`.
pub async fn code_in(folder: &Path, within: Duration) -> Option<String> {
    let told = async {
        let snapshot = CheckoutSnapshot::capture(folder).await.ok()?;
        code_of(&snapshot).await
    };
    tokio::time::timeout(within, told).await.ok()?
}

/// The digest of a listing of git's (`<mode> <type> <id>\t<path>`, each ended
/// by a zero byte) without the tests' own files.
fn code_digest(listing: &[u8], mut text: impl FnMut(&str) -> Option<(String, u64)>) -> String {
    let mut digest = Sha256::new();
    let (mut files, mut bytes) = (0, 0);
    for record in listing.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|byte| *byte == b'\t');
        let (facts, path) = record.split_at(tab.unwrap_or(record.len()));
        let path = String::from_utf8_lossy(path.strip_prefix(b"\t").unwrap_or(path));
        let of_the_tests = TEST_FILE.is_match(&path)
            || (facts.starts_with(b"100")
                && files < MOST_READ
                && bytes < MOST_BYTES
                && TEST_FOLDER.is_match(&path)
                && text(&path).is_some_and(|(text, read)| {
                    (files, bytes) = (files + 1, bytes + read);
                    TEST_RUNNER.is_match(&text)
                }));
        if !of_the_tests {
            digest.update(record);
            digest.update([0]);
        }
    }
    hex::encode(digest.finalize())
}

/// What a small regular file holds, and how many bytes that is.
fn small_text(path: &Path) -> Option<(String, u64)> {
    use std::io::Read;
    let facts = std::fs::symlink_metadata(path).ok()?;
    if !facts.is_file() || facts.len() > MOST_BYTES_EACH {
        return None;
    }
    let mut held = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    let read = file.take(MOST_BYTES_EACH).read_to_end(&mut held).ok()?;
    Some((String::from_utf8_lossy(&held).into_owned(), read as u64))
}

// ---------------------------------------------------------------------------
// What the service said a check lacks
// ---------------------------------------------------------------------------

/// How sure it is that a check came back for want of something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lack {
    /// The service said so: the suite's web server did not start there, or the
    /// run read a file that git ignores.
    Said,
    /// It might be: a test failed there that never passed there.
    Perhaps,
}

/// What a refusal of the service says a check lacks, by the refusal's code and
/// its words. `None` where no build would help.
pub fn lack(code: &str, words: &str) -> Option<Lack> {
    match code {
        "web_server_failed" | "suite_lacks" => Some(Lack::Said),
        // A file of settings that git ignores is this machine's own, and no
        // build makes one.
        "ignored_file_needed" => {
            let settings = words
                .split([' ', ',', '\'', '"', '`'])
                .filter_map(|word| word.rsplit('/').next())
                .any(|name| name.starts_with(".env"));
            (!settings).then_some(Lack::Said)
        }
        "suite_unproven" | "suite_empty" => Some(Lack::Perhaps),
        _ => None,
    }
}

/// What is known of a check that came back for want of something.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Want {
    /// When it was last told, or learned.
    #[serde(default)]
    at: u64,
    /// The service said so ([`Lack::Said`]).
    #[serde(default, skip_serializing_if = "is_false")]
    said: bool,
    /// It stood there once its builds had run there.
    #[serde(default, skip_serializing_if = "is_false")]
    proven: bool,
    /// How often in a row it came back although they had.
    #[serde(default, skip_serializing_if = "is_zero")]
    vain: u8,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &u8) -> bool {
    *value == 0
}

impl Want {
    fn sure(&self) -> bool {
        self.said || self.proven
    }

    fn within(&self, age: Duration, now: u64) -> bool {
        now.saturating_sub(self.at) <= age.as_secs()
    }

    fn kept(&self, now: u64) -> bool {
        self.within(if self.proven { KEPT } else { DAY }, now)
    }

    /// Whether its builds have been sent often enough in vain. For a day none
    /// goes along with it.
    pub fn rests(&self, now: SystemTime) -> bool {
        let most = if self.sure() { 2 } else { 1 };
        self.vain >= most && self.within(DAY, unix_secs(now))
    }
}

/// What became of a check that was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lesson {
    /// It came back for want of something, and nothing had gone along with it.
    CameBack(Lack),
    /// It came back although its builds had run there, or they did not run
    /// there.
    InVain,
    /// It stood there, and its builds were there.
    Stood,
    /// It stood there without a build.
    StoodAlone,
}

// ---------------------------------------------------------------------------
// The notes
// ---------------------------------------------------------------------------

/// Where a build ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Here,
    There,
}

/// A build as the notes keep it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Typed {
    /// From the checkout's root.
    folder: String,
    line: String,
    /// The state of the code it was made of ([`code_of`]).
    code: String,
    at: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    here: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    there: bool,
}

/// A build of the code as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub build: Build,
    /// Whether it ran on this machine.
    pub here: bool,
    /// Whether it ran on the service's.
    pub there: bool,
    /// Whether it works in the check's own folder.
    near: bool,
}

/// What this machine knows of builds and of the checks that need them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    version: u32,
    /// By checkout, the builds typed in it, the last one last.
    #[serde(default)]
    checkouts: BTreeMap<String, Vec<Typed>>,
    /// By repository, the checks that came back.
    #[serde(default)]
    repositories: BTreeMap<String, BTreeMap<String, Want>>,
}

impl Store {
    /// The notes at `path`: none where there is no such file, or no whole one.
    pub fn read(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|store| store.version == STORE_VERSION)
            .unwrap_or_default()
    }

    /// Write them to `path`, through a file of this process beside it.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let folder = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(folder)?;
        let own = folder.join(format!(".{STORE_FILE}.{}.tmp", std::process::id()));
        std::fs::write(&own, serde_json::to_vec(self)?)?;
        std::fs::rename(&own, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&own);
        })
    }

    /// Note that `build` ran at `place`, made of `code`.
    pub fn note(&mut self, build: &Build, code: &str, place: Place, now: SystemTime) {
        let checkout = checkout_key(&build.folder);
        let Some(folder) = inside(&checkout, &build.folder) else {
            return;
        };
        let now = unix_secs(now);
        self.version = STORE_VERSION;
        let typed = self.checkouts.entry(checkout).or_default();
        let before = typed
            .iter()
            .position(|one| one.folder == folder && one.line == build.line);
        let same = before.filter(|at| typed[*at].code == code);
        let (here, there) = (place == Place::Here, place == Place::There);
        if let (Some(at), true) = (same, there) {
            // What was sent from here keeps its place among what was typed.
            (typed[at].there, typed[at].at) = (true, now);
            return;
        }
        let was_there = same.is_some_and(|at| typed[at].there);
        if let Some(at) = before {
            typed.remove(at);
        }
        typed.push(Typed {
            folder,
            line: build.line.clone(),
            code: code.to_owned(),
            at: now,
            here,
            there: there || was_there,
        });
        self.tidy(now);
    }

    /// Only what is not old, and not too much of it.
    fn tidy(&mut self, now: u64) {
        let fresh = |at: u64| now.saturating_sub(at) <= KEPT.as_secs();
        self.checkouts.retain(|_, typed| {
            typed.retain(|one| fresh(one.at));
            typed.drain(..typed.len().saturating_sub(MAX_BUILDS));
            !typed.is_empty()
        });
        while self.checkouts.len() > MAX_CHECKOUTS {
            let last = |typed: &[Typed]| typed.iter().map(|one| one.at).max();
            let oldest = self.checkouts.iter().min_by_key(|(_, typed)| last(typed));
            let Some(oldest) = oldest.map(|(name, _)| name.clone()) else {
                break;
            };
            self.checkouts.remove(&oldest);
        }
        self.repositories.retain(|_, wants| {
            wants.retain(|_, want| want.kept(now));
            while wants.len() > MAX_WANTS {
                let oldest = wants.iter().min_by_key(|(_, want)| want.at);
                let Some(oldest) = oldest.map(|(name, _)| name.clone()) else {
                    break;
                };
                wants.remove(&oldest);
            }
            !wants.is_empty()
        });
        while self.repositories.len() > MAX_REPOSITORIES {
            let last = |wants: &BTreeMap<String, Want>| wants.values().map(|want| want.at).max();
            let oldest = self
                .repositories
                .iter()
                .min_by_key(|(_, wants)| last(wants));
            let Some(oldest) = oldest.map(|(name, _)| name.clone()) else {
                break;
            };
            self.repositories.remove(&oldest);
        }
    }

    /// What is known of `case`, where that is not too old.
    pub fn want(&self, case: &Case, now: SystemTime) -> Option<&Want> {
        let wants = self.repositories.get(&case.repository)?;
        wants
            .get(&case.name)
            .filter(|want| want.kept(unix_secs(now)))
    }

    /// Whether a check of the repository around `folder` is known to need a
    /// build: then its builds are worth a note.
    pub fn is_wanted_around(&self, folder: &Path, now: SystemTime) -> bool {
        let now = unix_secs(now);
        let wants = self
            .repositories
            .get(&repository_name(&checkout_key(folder)));
        wants.is_some_and(|wants| wants.values().any(|want| want.kept(now)))
    }

    /// Whether any build typed in the checkout of `case` is noted. Without
    /// one the state of its code need not be asked for.
    pub fn has_builds(&self, case: &Case) -> bool {
        self.checkouts.contains_key(&case.checkout)
    }

    /// The builds typed in the checkout of `case` for `code`, in their order.
    pub fn builds(&self, case: &Case, code: &str, now: SystemTime) -> Vec<Ready> {
        let now = unix_secs(now);
        let fresh = |one: &&Typed| now.saturating_sub(one.at) <= KEPT.as_secs();
        self.checkouts
            .get(&case.checkout)
            .into_iter()
            .flatten()
            .filter(|one| one.code == code)
            .filter(fresh)
            .map(|one| Ready {
                build: Build {
                    line: one.line.clone(),
                    folder: Path::new(&case.checkout).join(&one.folder),
                    ok: None,
                },
                here: one.here,
                there: one.there,
                near: works_in(one) == case.folder,
            })
            .collect()
    }

    /// Learn from what became of `case`.
    pub fn learn(&mut self, case: &Case, lesson: Lesson, now: SystemTime) {
        self.version = STORE_VERSION;
        let now = unix_secs(now);
        let wants = self.repositories.entry(case.repository.clone());
        let wants = wants.or_default();
        if lesson == Lesson::StoodAlone {
            wants.remove(&case.name);
            return self.tidy(now);
        }
        let want = wants.entry(case.name.clone()).or_default();
        if !want.kept(now) {
            *want = Want::default();
        }
        want.at = now;
        match lesson {
            Lesson::CameBack(lack) => want.said |= lack == Lack::Said,
            Lesson::InVain => want.vain = want.vain.saturating_add(1),
            Lesson::Stood => (want.proven, want.vain) = (true, 0),
            Lesson::StoodAlone => {}
        }
        self.tidy(now);
    }
}

/// Where the notes are: `~/.contextstream/typed-builds.json`.
pub fn store_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream").join(STORE_FILE))
}

/// Change the notes of this machine. Best effort: where they can't be written
/// a build does not go along, and nothing else is lost.
pub fn change(how: impl FnOnce(&mut Store)) {
    if let Some(path) = store_path() {
        let mut store = Store::read(&path);
        how(&mut store);
        let _ = store.write(&path);
    }
}

// ---------------------------------------------------------------------------
// What is done with them
// ---------------------------------------------------------------------------

/// How a check that a tool of the service takes is begun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum First {
    /// As it is.
    Alone,
    /// There, once these builds have run there.
    After(Vec<Ready>),
    /// On this machine: it is known to need a build there, and none was typed
    /// for the code as it is.
    Here,
}

/// How a check begins, by what is known of it and the builds of the code as it
/// is. `only_there`: the person wants it on the service, so it is never kept.
pub fn first(want: Option<&Want>, builds: &[Ready], only_there: bool, now: SystemTime) -> First {
    let Some(want) = want.filter(|want| want.sure()) else {
        return First::Alone;
    };
    let mut here = want.rests(now);
    if !here {
        let unsent = unsent(own_of(Some(want), builds));
        if !unsent.is_empty() {
            return First::After(unsent);
        }
        // Once a day it is sent as it is all the same: its config may make
        // the build by now.
        here = builds.is_empty() && want.within(DAY, unix_secs(now));
    }
    match here && !only_there {
        true => First::Here,
        false => First::Alone,
    }
}

/// The builds to run there before a check that came back for want of something
/// is sent once more. None where that would not help.
pub fn once_more(lack: Lack, want: Option<&Want>, builds: &[Ready], now: SystemTime) -> Vec<Ready> {
    if want.is_some_and(|want| want.rests(now)) {
        return Vec::new();
    }
    let all: Vec<&Ready> = builds.iter().collect();
    let mut chosen = unsent(own_of(want, builds));
    if chosen.is_empty() {
        chosen = unsent(all.clone());
    }
    if chosen.is_empty() && lack == Lack::Said {
        // All of it was there: the machine may be another one by now.
        chosen = last_of(all);
    }
    chosen
}

/// The builds that work in the check's own folder where there are any, and all
/// of them once those were sent in vain.
fn own_of<'a>(want: Option<&Want>, builds: &'a [Ready]) -> Vec<&'a Ready> {
    let near = want.is_none_or(|want| want.vain == 0) && builds.iter().any(|one| one.near);
    builds.iter().filter(|one| one.near || !near).collect()
}

/// Those of `builds` that are not known to be there, and what was typed after
/// the first of them.
fn unsent(mut builds: Vec<&Ready>) -> Vec<Ready> {
    let first = builds.iter().position(|one| !one.there);
    last_of(builds.split_off(first.unwrap_or(builds.len())))
}

fn last_of(builds: Vec<&Ready>) -> Vec<Ready> {
    let from = builds.len().saturating_sub(MOST_ALONG);
    builds[from..].iter().map(|one| (*one).clone()).collect()
}

#[cfg(test)]
#[path = "typed_builds_tests.rs"]
mod tests;
