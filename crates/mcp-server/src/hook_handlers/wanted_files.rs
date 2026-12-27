//! Whether what a line's build leaves is wanted on this machine.
//!
//! A build that the hosted runner takes leaves its files there: its answer
//! comes back, `dist/` does not. Whoever types `npm run build` alone gets what
//! they asked, whether it builds. `npm run build && npm run deploy` is
//! typed for the files: with the build there, the deploy finds the `dist/` of
//! an earlier build here, or none, and publishes that.
//!
//! So for the first command of a line that may leave files this asks whether
//! the rest of the line may use them on this machine:
//!
//! * what clears the way for it or for a check after it (`rm -rf dist`), or
//!   puts something there that a build needs: there that would not happen;
//! * what stands after it and runs here, when it may read files. In doubt it
//!   may: then the line runs as it always did. What only says something,
//!   waits, installs or looks at the sources does not.
//!
//! If so, the build stays here, and so does one that is better run here
//! anyway. The checks after it go where the files are: with a build that goes
//! there they go as well, also one that takes a moment here, and if one of
//! them can't, all of them stay. A check that has no use for the files (a
//! linter, `cargo clippy` after `cargo build`) goes where it is better run, as
//! it does without a build on the line, and so do the checks before the build.
//!
//! Tests that leave pictures or a report stay here when a later command of the
//! line looks at them (`npx playwright test; ls test-results`).

use std::ops::Range;
use std::path::{Path, PathBuf};

use mcp_client::check_routing::Route;
use mcp_client::typed_builds;

use super::command_rewrite::{
    scan_backticks, scan_parens, tokenize_shell, Token, TokenKind, LEADING_KEYWORDS,
    OPAQUE_KEYWORDS,
};

/// One pipeline of a line: what stands between two separators.
#[derive(Debug, Default)]
pub(super) struct Part<'a> {
    /// The folder it runs in.
    folder: PathBuf,
    /// The words of its commands as typed, without the ones the shell reads
    /// before a command (`then`, `time`).
    commands: Vec<Vec<&'a str>>,
    /// The words of a loop's head (`for file in dist/*.js`).
    head: Vec<&'a str>,
    /// The files it reads by a redirection, and what it reads as text (`<<<`).
    reads: Vec<&'a str>,
    /// The files it writes by a redirection.
    writes: Vec<&'a str>,
    /// Whether it reads a here-document whose text may run a line of its own
    /// (`<<EOF`, and a `$(…)` further on).
    runs_a_document: bool,
    /// Whether a loop ends with it, and whether one begins.
    ends_a_loop: bool,
    begins_a_loop: bool,
    /// Whether it is a function's name, whose commands come next (`check() {`).
    names_a_function: bool,
}

/// A check of the line that a tool takes: the first command of a part.
#[derive(Debug)]
pub(super) struct Check {
    pub part: usize,
    /// As a tool takes it, without a local queue wrapper.
    pub line: String,
    /// Where it is better run by itself.
    pub route: Route,
}

/// Which of `checks` go to the hosted runner, now that their line is read as a
/// whole.
pub(super) fn sent(parts: &[Part<'_>], checks: &[Check]) -> Vec<bool> {
    let mut sent: Vec<bool> = checks.iter().map(|check| check.route.is_hosted()).collect();
    if !sent.contains(&true) {
        return sent;
    }
    let mut may_go: Vec<bool> = checks
        .iter()
        .map(|check| check.route.may_go_along())
        .collect();
    for (at, check) in checks.iter().enumerate() {
        let mut later = runs_after(parts, check.part);
        if later.any(|part| part != check.part && parts[part].looks_at_reports())
            && typed_builds::leaves_a_report(&check.line, &parts[check.part].folder)
        {
            (sent[at], may_go[at]) = (false, false);
        }
    }

    let check_of = |part: usize| checks.iter().position(|check| check.part == part);
    let leaves_files = |part: &usize| match check_of(*part) {
        Some(at) => typed_builds::may_leave_files(&checks[at].line, &parts[*part].folder),
        None => parts[*part].may_leave_files(),
    };
    let Some(build) = (0..parts.len()).find(leaves_files) else {
        return sent;
    };
    let made_by = match check_of(build) {
        Some(at) => checks[at].line.clone(),
        None => parts[build].first_command(),
    };
    let after = runs_after(parts, build);
    // The build, where a tool takes it, and the checks after it that may want its files.
    let together: Vec<usize> = (0..checks.len())
        .filter(|at| {
            let check = &checks[*at];
            let wants = |line| !typed_builds::has_no_use_for(&made_by, line);
            check.part == build || after.contains(&check.part) && wants(&check.line)
        })
        .collect();
    let goes = |part: usize| check_of(part).is_some_and(|at| sent[at] || together.contains(&at));
    let rest = Rest {
        build: &made_by,
        written: parts.iter().flat_map(Part::files_written).collect(),
    };
    let runs_there_after = |part: usize| {
        let later = runs_after(parts, part);
        together.iter().any(|at| later.contains(&checks[*at].part))
    };
    let clears = |part: usize| parts[part].clears_the_way(goes(part));
    let wanted_here = || {
        (0..parts.len()).any(|part| clears(part) && runs_there_after(part))
            || after
                .clone()
                .any(|part| parts[part].may_read(&rest, goes(part)))
    };
    let all_go = check_of(build).is_some_and(|at| sent[at])
        && together.iter().all(|at| may_go[*at])
        && !wanted_here();
    for at in together {
        sent[at] = all_go;
    }
    sent
}

/// The parts that may run after `build`: the ones behind it, and before it the
/// loop it stands in, as that goes around again, and every function, as that is
/// called somewhere else.
fn runs_after(parts: &[Part<'_>], build: usize) -> Range<usize> {
    let before = &parts[..=build];
    let mut loops = Vec::new();
    for (at, part) in before.iter().enumerate() {
        if part.ends_a_loop {
            loops.pop();
        }
        if part.begins_a_loop {
            loops.push(at);
        }
    }
    let function = before.iter().position(|part| part.names_a_function);
    let first = loops.first().copied().into_iter().chain(function).min();
    first.unwrap_or(build)..parts.len()
}

/// What the commands after a build are held against.
struct Rest<'a> {
    /// The build's own command.
    build: &'a str,
    /// The files the line writes itself, as it names them: its own logs.
    written: Vec<String>,
}

impl<'a> Part<'a> {
    /// The pipeline that `tokens` of `line` are, which runs in `folder`;
    /// `separator` is what stands behind it.
    pub(super) fn read(
        line: &'a str,
        tokens: &[Token],
        separator: Option<&Token>,
        folder: &Path,
    ) -> Self {
        let mut part = Self {
            folder: folder.to_path_buf(),
            ..Self::default()
        };
        for piped in tokens.split(|token| token.kind == TokenKind::Pipe) {
            let mut words = Vec::new();
            let mut piped = piped.iter().peekable();
            while let Some(token) = piped.next() {
                let text = &line[token.start..token.end];
                if token.kind == TokenKind::Word {
                    words.push(text);
                    continue;
                }
                let sign = |c: char| c.is_ascii_digit() || matches!(c, '<' | '>' | '&' | '|');
                let mut target = text.trim_start_matches(sign);
                let to_come = target.is_empty() && token.kind != TokenKind::DupRedir;
                let next = piped.next_if(|next| to_come && next.kind == TokenKind::Word);
                if let Some(next) = next {
                    target = &line[next.start..next.end];
                }
                let text = text.trim_start_matches(|c: char| c.is_ascii_digit());
                match token.kind {
                    TokenKind::OutputRedir => part.writes.push(target),
                    TokenKind::InputRedir if !text.starts_with("<<") || text.starts_with("<<<") => {
                        part.reads.push(target)
                    }
                    // Its end word names no file. With a quote in it the text is only text.
                    TokenKind::InputRedir => {
                        let only_text = target.contains(['\'', '"', '\\']);
                        let further_on = &line[token.end..];
                        part.runs_a_document |=
                            !only_text && (further_on.contains("$(") || further_on.contains('`'));
                    }
                    _ => {}
                }
            }
            let leading = words
                .iter()
                .take_while(|word| LEADING_KEYWORDS.contains(word));
            let leading = leading.count();
            let of_a_loop = |word: &str| matches!(word, "while" | "until");
            part.begins_a_loop |= words.drain(..leading).any(of_a_loop);
            match words.first() {
                None => {}
                Some(first) if OPAQUE_KEYWORDS.contains(first) => {
                    part.begins_a_loop |= matches!(*first, "for" | "select");
                    part.ends_a_loop |= *first == "done";
                    part.names_a_function |= *first == "function";
                    part.head.append(&mut words);
                }
                Some(_) => part.commands.push(words),
            }
        }
        // One word right before a `(`.
        if separator.is_some_and(|token| line[token.start..].starts_with('(')) {
            let alone = |words: &Vec<&str>| words.len() == 1 && !is_assignment(words[0]);
            part.names_a_function |= part.commands.len() == 1 && alone(&part.commands[0]);
        }
        part
    }

    /// The pipelines of a line that stands inside another. `None`: it can't be read.
    fn all_of(line: &'a str, folder: &Path) -> Option<Vec<Self>> {
        if line.trim().is_empty() {
            return Some(Vec::new());
        }
        let tokens = tokenize_shell(line)?;
        let separates =
            |token: &Token| matches!(token.kind, TokenKind::ListSep | TokenKind::Background);
        let items = tokens.split(separates).filter(|item| !item.is_empty());
        let read = |item: &[Token]| Self::read(line, item, None, folder);
        Some(items.map(read).collect())
    }

    /// The lines that run inside it, in `$(…)` and in backticks: each as its
    /// pipelines, `None` for one that can't be read.
    fn inside(&self) -> impl Iterator<Item = Option<Vec<Self>>> + '_ {
        let words = self.commands.iter().flatten().chain(&self.head);
        let words = words.chain(&self.reads).chain(&self.writes);
        words
            .flat_map(|word| lines_in(word))
            .map(|line| Self::all_of(line, &self.folder))
    }

    fn first_command(&self) -> String {
        self.commands
            .first()
            .map(|words| words.join(" "))
            .unwrap_or_default()
    }

    /// Whether one of its commands, or one inside of it, may leave files.
    fn may_leave_files(&self) -> bool {
        let leaves = |words: &Vec<&str>| {
            // `$TOOLS/tsc` is somebody's own, whatever it is named after, and
            // `$WEB/node_modules/.bin/tsc` is not.
            let own = words
                .iter()
                .find(|word| !is_assignment(word))
                .is_some_and(|word| {
                    word.contains(['$', '`']) && !word.ends_with(".sh") && !word.contains("bin/")
                });
            !own && typed_builds::may_leave_files(&words.join(" "), &self.folder)
        };
        self.commands.iter().any(leaves)
            || self
                .inside()
                .flatten()
                .any(|parts| parts.iter().any(Self::may_leave_files))
    }

    /// The files it writes, as it names them.
    fn files_written(&self) -> Vec<String> {
        let teed = self.commands.iter().filter_map(|words| {
            let (name, rest) = program(words)?;
            (name == "tee").then_some(rest)
        });
        let named = teed.flatten().filter(|word| !word.starts_with('-'));
        named.chain(&self.writes).map(|word| bare(word)).collect()
    }

    /// Whether it clears the way for a build's files, or puts some of what a
    /// build needs there itself. A check that `goes` away does so there; what
    /// is written of its output, and what stands behind its pipe, is done here.
    fn clears_the_way(&self, goes: bool) -> bool {
        let mut here = self.commands.iter().skip(usize::from(goes));
        self.writes.iter().any(|file| prepares(file)) || here.any(|words| clears(words))
    }

    /// Whether it looks at the pictures or at the report that tests leave.
    fn looks_at_reports(&self) -> bool {
        self.commands.iter().any(|words| shows_a_report(words))
            || self
                .head
                .iter()
                .chain(&self.reads)
                .any(|word| names_a_report(word))
            || self
                .inside()
                .flatten()
                .any(|parts| parts.iter().any(Self::looks_at_reports))
    }

    /// Whether it may read a file that the build left, or put one there. Of a
    /// check that `goes` away only what stands behind its pipe runs here: that
    /// reads what the check prints, and a file if it names one.
    fn may_read(&self, rest: &Rest<'_>, goes: bool) -> bool {
        if self.writes.iter().any(|file| is_put_there(file)) {
            return true;
        }
        if goes {
            let mut behind = self.commands.iter().skip(1);
            return behind.any(|words| rest.is_named_by(words));
        }
        let mut head = self.head.iter();
        self.runs_a_document
            || head.any(|word| has_a_pattern(word))
            || self.reads.iter().any(|file| rest.may_be_built(file))
            || self.commands.iter().any(|words| rest.may_be_read_by(words))
            || self.inside().any(|parts| match parts {
                Some(parts) => parts.iter().any(|part| part.may_read(rest, false)),
                None => true,
            })
    }
}

/// Commands that look at no file of the project, whatever they are given: what
/// `ssh` runs, it runs on another machine.
const LOOK_AT_NOTHING: &[&str] = &[
    ":", "alias", "basename", "bg", "break", "clear", "continue", "date", "declare", "df",
    "dirname", "disown", "exit", "export", "expr", "false", "fg", "free", "fuser", "hash",
    "hostname", "id", "jobs", "kill", "killall", "let", "local", "lsof", "mktemp", "netstat",
    "nproc", "pgrep", "pkill", "popd", "printenv", "ps", "pwd", "read", "readonly", "reset",
    "return", "seq", "set", "setopt", "shift", "shopt", "sleep", "ss", "ssh", "stty", "tput", "tr",
    "trap", "true", "tty", "type", "typeset", "ulimit", "umask", "unalias", "uname", "unset",
    "uptime", "wait", "whereis", "which", "whoami", "yes",
];
/// Commands that read what a pipe gives them, or the files they are given.
const FILTERS: &[&str] = &[
    "awk", "cat", "column", "cut", "egrep", "fgrep", "fold", "grep", "head", "jq", "less", "more",
    "nl", "rg", "sed", "sort", "tail", "uniq", "wc",
];
/// The ones of them that are told what to look for before the first file.
const TOLD_A_PATTERN: &[&str] = &["awk", "egrep", "fgrep", "grep", "jq", "rg", "sed"];
/// Commands that look at the files they are given, or at the folder they are in.
const LISTS: &[&str] = &[
    "cmp",
    "diff",
    "du",
    "file",
    "find",
    "ls",
    "md5sum",
    "readlink",
    "realpath",
    "sha256sum",
    "stat",
    "tree",
];
/// Commands that put something where they are told.
const CHANGE_FILES: &[&str] = &["chmod", "chown", "mkdir", "tee", "touch"];

impl Rest<'_> {
    /// Whether a command after the build may read one of its files.
    fn may_be_read_by(&self, words: &[&str]) -> bool {
        // Only settings: `out=$(…)`, whose line is read by itself.
        let Some((name, rest)) = program(words) else {
            return false;
        };
        let built = |file: &&&str| self.may_be_built(file);
        match name.as_str() {
            name if LOOK_AT_NOTHING.contains(&name) => false,
            "echo" | "printf" => rest.iter().any(|word| has_a_pattern(word)),
            "cd" | "pushd" => rest.iter().any(|word| names_an_output(word)),
            "test" | "[" | "[[" => {
                rest.iter().any(|word| asks_for_a_file(word))
                    && operands(rest).any(|one| built(&one))
            }
            // Away with all of it: then nobody wants it.
            "rm" | "rmdir" => rest.iter().any(|word| is_in_an_output(word)),
            // Their line or file may do anything.
            "bash" | "dash" | "eval" | "sh" | "zsh" => true,
            name if CHANGE_FILES.contains(&name) => rest.iter().any(|word| is_put_there(word)),
            name if FILTERS.contains(&name) => files_of(name, rest).iter().any(|file| built(&file)),
            name if LISTS.contains(&name) => {
                let files = files_of(name, rest);
                files.is_empty() || files.iter().any(|file| built(&file))
            }
            "git" => git_reads(rest),
            "." | "source" => operands(rest).take(1).any(|file| built(&file)),
            "gh" => operands(rest).any(|word| names_an_output(word) || has_a_pattern(word)),
            "xargs" => given_to(rest).is_some_and(|name| {
                !matches!(name.as_str(), "echo" | "printf")
                    && !LOOK_AT_NOTHING.contains(&name.as_str())
            }),
            _ => {
                let line = words.join(" ");
                !typed_builds::installs(&line) && !typed_builds::has_no_use_for(self.build, &line)
            }
        }
    }

    /// Whether a command names one of its files, or puts one there.
    fn is_named_by(&self, words: &[&str]) -> bool {
        let named = |word: &&str| names_an_output(word) && self.may_be_built(word);
        match program(words) {
            Some((name, rest)) if CHANGE_FILES.contains(&name.as_str()) => {
                rest.iter().any(|word| is_put_there(word))
            }
            Some((name, rest)) if FILTERS.contains(&name.as_str()) => {
                files_of(&name, rest).iter().any(named)
            }
            Some((_, rest)) => rest.iter().any(named),
            None => false,
        }
    }

    /// Whether a file that a command is given may be one that the build left.
    fn may_be_built(&self, word: &str) -> bool {
        let file = bare(word);
        if self.written.contains(&file) || is_elsewhere(&file) {
            return false;
        }
        names_an_output(word) || !(is_a_log(&file) || is_a_source(&file))
    }
}

/// The program a command runs and the words after it, without the settings
/// and the commands that only run it. `None` where nothing is left.
fn program<'w, 'a>(mut words: &'w [&'a str]) -> Option<(String, &'w [&'a str])> {
    loop {
        let (first, rest) = words.split_first()?;
        let options = rest.iter().take_while(|word| word.starts_with('-')).count();
        let before = match *first {
            word if is_assignment(word) => 0,
            // `command -v npm` only says where it is.
            "command" if options > 0 => return Some(("which".to_owned(), rest)),
            "builtin" | "command" | "env" | "exec" | "nohup" | "sudo" | "time" => options,
            "timeout" | "gtimeout" => options + 1,
            _ => {
                let name = bare(first);
                let name = name.rsplit('/').next().unwrap_or_default().to_owned();
                return Some((name, rest));
            }
        };
        words = rest.get(before..)?;
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    })
}

/// A word without its quotes and backslashes.
fn bare(word: &str) -> String {
    word.replace(['\'', '"', '\\'], "")
}

/// The words of a command that are no options.
fn operands<'w, 'a>(rest: &'w [&'a str]) -> impl Iterator<Item = &'w &'a str> {
    rest.iter().filter(|word| !word.starts_with('-'))
}

/// The files that a filter or a listing is given.
fn files_of<'a>(name: &str, rest: &[&'a str]) -> Vec<&'a str> {
    // The options that take the next word as their value (`cut -d , -f 2`).
    let valued = match name {
        "awk" => "Fv",
        "column" => "os",
        "cut" => "bcdf",
        "du" => "d",
        "egrep" | "fgrep" | "grep" => "ABCm",
        "fold" => "w",
        "head" | "tail" => "cn",
        "rg" => "ABCTgmt",
        "sort" => "STkot",
        "stat" => "cf",
        "tree" => "IL",
        "uniq" => "fsw",
        _ => "",
    };
    let mut told = !TOLD_A_PATTERN.contains(&name);
    let mut everywhere = false;
    let mut files = Vec::new();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        match *word {
            // What comes after the first option of `find` is no folder.
            word if name == "find" && word.starts_with(['-', '(', '!', '\\']) => break,
            "-" => {}
            "-e" | "--regexp" if TOLD_A_PATTERN.contains(&name) => {
                told = true;
                words.next();
            }
            "-f" | "--file" | "--from-file" if TOLD_A_PATTERN.contains(&name) => {
                told = true;
                files.extend(words.next());
            }
            "--arg" | "--argjson" if name == "jq" => drop(words.nth(1)),
            word if word.starts_with("--") => everywhere |= word == "--recursive",
            // `-n 5`, and `-rnA 3`.
            word if word.starts_with('-') => {
                everywhere |= word.contains(['r', 'R']);
                if word.ends_with(|last| valued.contains(last)) {
                    words.next();
                }
            }
            _ if !told => told = true,
            word => files.push(word),
        }
    }
    if files.is_empty() && everywhere && name.ends_with("grep") {
        files.push(".");
    }
    files
}

/// The program that `xargs` hands its words to.
fn given_to(rest: &[&str]) -> Option<String> {
    const VALUED: &[&str] = &["-I", "-L", "-P", "-d", "-n", "-s", "-a", "-E"];
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        if VALUED.contains(word) {
            words.next();
        } else if !word.starts_with('-') {
            return Some(bare(word));
        }
    }
    None
}

/// Whether a git command has to do with files that git does not follow: those
/// it follows are the same on both sides, as a build that changes one of them
/// is run here after all.
fn git_reads(rest: &[&str]) -> bool {
    let mut words = rest.iter();
    let mut command = "";
    while let Some(word) = words.next() {
        match *word {
            "-C" | "-c" => drop(words.next()),
            word if word.starts_with('-') => {}
            word => {
                command = word;
                break;
            }
        }
    }
    let rest = words.as_slice();
    let told = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    match command {
        "add" if told(&["-f", "--force", "-Af", "-fA"]) => true,
        "stash" => told(&["-a", "--all"]),
        "status" | "ls-files" if told(&["--ignored", "-i", "-o", "--others"]) => true,
        // A message may speak of anything.
        "commit" | "tag" | "merge" | "notes" => false,
        _ => rest.iter().any(|word| names_an_output(word)),
    }
}

/// Whether a command clears away what was built, or puts something where a
/// build's files or its settings are.
fn clears(words: &[&str]) -> bool {
    let Some((name, rest)) = program(words) else {
        return false;
    };
    let line = words.join(" ");
    let removes = |rest: &[&str]| {
        let recursive = |word: &&str| {
            *word == "--recursive"
                || word.starts_with('-') && !word.starts_with("--") && word.contains(['r', 'R'])
        };
        let all = rest.iter().any(recursive);
        operands(rest).any(|word| names_an_output(word) || all && !is_scrap(&bare(word)))
    };
    match name.as_str() {
        "rm" => removes(rest),
        "rimraf" | "trash" | "del" | "del-cli" | "rmdir" => {
            operands(rest).any(|word| !is_scrap(&bare(word)))
        }
        // `npx rimraf dist`, `pnpm exec rimraf dist`
        "npx" | "pnpx" | "bunx" | "npm" | "pnpm" | "yarn" | "bun"
            if rest
                .iter()
                .any(|word| matches!(*word, "rimraf" | "del-cli" | "shx")) =>
        {
            rest.iter().any(|word| prepares(word))
        }
        "find" => {
            rest.iter()
                .any(|word| matches!(*word, "-delete" | "-exec" | "-execdir"))
                && files_of("find", rest)
                    .iter()
                    .any(|word| !is_scrap(&bare(word)))
        }
        "cp" | "install" | "ln" | "mkdir" | "mv" | "rsync" | "tar" | "tee" | "touch" | "unzip" => {
            rest.iter().any(|word| prepares(word))
        }
        "git" => {
            let all = |word: &&str| {
                word.starts_with('-') && !word.starts_with("--") && word.contains(['x', 'X'])
            };
            operands(rest).next() == Some(&"clean") && rest.iter().any(all)
        }
        _ => typed_builds::cleans(&line),
    }
}

/// Whether a part of a path is a folder, or a file, that builds write to.
fn is_an_output(part: &str) -> bool {
    const OUTPUTS: &[&str] = &[
        ".next",
        ".nuxt",
        ".output",
        ".svelte-kit",
        ".vercel",
        ".netlify",
        "_site",
        "build",
        "cjs",
        "esm",
        "out",
        "output",
        "target",
        "www",
    ];
    let named = |start: &str| {
        part.strip_prefix(start)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphabetic()))
    };
    OUTPUTS.contains(&part)
        || named("dist")
        || part.ends_with("-dist")
        || part.ends_with("-static")
        || [".tsbuildinfo", ".tgz", ".whl", ".vsix", ".wasm"]
            .iter()
            .any(|end| part.ends_with(end))
}

/// The parts of the paths in a word: `--dir=web/dist`, `box:/srv/dist`,
/// `file=@out/app.zip`. A word with a blank in it is a sentence.
fn parts_of(word: &str) -> Vec<String> {
    let word = bare(word);
    if word.contains(char::is_whitespace) {
        return Vec::new();
    }
    word.split(['/', '=', ':', '@', ',', '{', '}'])
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn names_an_output(word: &str) -> bool {
    parts_of(word).iter().any(|part| is_an_output(part))
}

/// Whether a word names something in an output folder, and not all of it.
fn is_in_an_output(word: &str) -> bool {
    let parts = parts_of(word);
    let first = parts.iter().position(|part| is_an_output(part));
    first.is_some_and(|at| at + 1 < parts.len())
}

/// Whether a file that is written lands in an output folder, or is one. A log
/// that is only named after the build is none (`dist.log`).
fn is_put_there(word: &str) -> bool {
    let file = bare(word);
    !is_elsewhere(&file) && (is_in_an_output(word) || names_an_output(word) && !is_a_log(&file))
}

/// Whether a file that is put somewhere is one of a build's files, or a
/// setting that a build reads.
fn prepares(word: &str) -> bool {
    is_put_there(word) || is_a_setting(word)
}

/// A file whose values builds read and git does not follow.
fn is_a_setting(word: &str) -> bool {
    let word = bare(word);
    word.rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with(".env"))
}

/// The folders in which tests leave their pictures, traces and reports.
const REPORTS: &[&str] = &[
    ".nyc_output",
    "blob-report",
    "coverage",
    "htmlcov",
    "playwright-report",
    "test-results",
];

fn names_a_report(word: &str) -> bool {
    let parts = parts_of(word);
    parts.iter().any(|part| REPORTS.contains(&part.as_str()))
}

/// Whether a command shows, copies or reads what tests left. One that clears
/// it away does not.
fn shows_a_report(words: &[&str]) -> bool {
    let Some((name, rest)) = program(words) else {
        return false;
    };
    match name.as_str() {
        "echo" | "git" | "mkdir" | "printf" | "rm" | "rmdir" => false,
        name if LOOK_AT_NOTHING.contains(&name) => false,
        name if FILTERS.contains(&name) => {
            files_of(name, rest).iter().any(|file| names_a_report(file))
        }
        _ => rest.iter().any(|word| {
            names_a_report(word) || matches!(*word, "show-report" | "merge-reports" | "show-trace")
        }),
    }
}

/// Whether a file lies where no project's build writes.
fn is_elsewhere(file: &str) -> bool {
    const PLACES: &[&str] = &[
        "/dev/",
        "/etc/",
        "/proc/",
        "/sys/",
        "/tmp/",
        "/var/log/",
        "/var/tmp/",
        "~/.",
        "$HOME/.",
    ];
    PLACES.iter().any(|place| file.starts_with(place))
}

/// Whether a folder that is cleared away has nothing to do with a build.
fn is_scrap(file: &str) -> bool {
    const SCRAP: &[&str] = &[
        ".cache",
        ".mypy_cache",
        ".parcel-cache",
        ".pytest_cache",
        ".ruff_cache",
        ".turbo",
        ".vite",
        "__pycache__",
        "node_modules",
    ];
    is_elsewhere(file)
        || is_a_log(file)
        || names_a_report(file)
        || file.split('/').any(|part| SCRAP.contains(&part))
}

fn is_a_log(file: &str) -> bool {
    [".log", ".txt", ".out", ".err", ".pid"]
        .iter()
        .any(|end| file.ends_with(end))
}

/// Whether a file is a source by its name, and none that a build writes.
fn is_a_source(file: &str) -> bool {
    const SOURCES: &[&str] = &[
        "c", "cc", "cpp", "cs", "cts", "env", "go", "graphql", "h", "java", "jsx", "kt", "less",
        "lock", "md", "mdx", "mts", "php", "proto", "py", "rb", "rs", "sass", "scss", "sh", "sql",
        "svelte", "swift", "toml", "ts", "tsx", "vue", "yaml", "yml",
    ];
    let name = file.rsplit('/').next().unwrap_or(file);
    let ending = name.rsplit_once('.').map_or("", |(_, ending)| ending);
    let made = file
        .split('/')
        .any(|part| part.contains("generated") || part == "gen")
        || [".d.ts", ".d.mts", ".d.cts"]
            .iter()
            .any(|end| name.ends_with(end));
    let a_manifest = matches!(name, "package.json" | "package-lock.json" | "tsconfig.json")
        || name.starts_with(".env");
    let a_folder = matches!(
        name,
        "app"
            | "cmd"
            | "components"
            | "crates"
            | "docs"
            | "e2e"
            | "internal"
            | "lib"
            | "pkg"
            | "scripts"
            | "src"
            | "test"
            | "tests"
    );
    !made && (a_manifest || a_folder || SOURCES.contains(&ending))
}

/// Whether the shell makes something else of a word: a pattern, a variable.
fn has_a_pattern(word: &str) -> bool {
    let mut quote = None;
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), _) if open == c => quote = None,
            (Some('\''), _) => {}
            // `$?`, `$*` and `${name[0]}` are no patterns.
            (_, '\\') => drop(chars.next()),
            (_, '$') => {
                let _to_its_end = chars.next() == Some('{') && chars.any(|c| c == '}');
            }
            (None, '\'' | '"') => quote = Some(c),
            (None, '*' | '?' | '[') => return true,
            _ => {}
        }
    }
    false
}

/// `-f`, `-d`, `-e` and the like, and not `-n`, `-z` or `-eq`.
fn asks_for_a_file(word: &str) -> bool {
    matches!(word, "-nt" | "-ot" | "-ef")
        || word.len() == 2
            && word.starts_with('-')
            && word.ends_with(|c| "bcdefghkprsuwxLSOGN".contains(c))
}

/// The lines that a word runs: what stands in its `$(…)` and its backticks.
fn lines_in(word: &str) -> Vec<&str> {
    let bytes = word.as_bytes();
    let mut found = Vec::new();
    let (mut i, mut quoted) = (0, false);
    while i < bytes.len() {
        let end = match bytes[i] {
            b'\\' => i + 2,
            b'\'' if !quoted => {
                let rest = bytes[i + 1..].iter().position(|c| *c == b'\'');
                i + 2 + rest.unwrap_or(bytes.len())
            }
            b'"' => {
                quoted = !quoted;
                i + 1
            }
            b'`' => match scan_backticks(bytes, i) {
                Some(end) => {
                    found.push(&word[i + 1..end - 1]);
                    end
                }
                None => break,
            },
            // `$((…))` counts, and may hold a `$(…)` itself.
            b'$' if bytes[i + 1..].starts_with(b"((") => i + 3,
            b'$' if bytes.get(i + 1) == Some(&b'(') => match scan_parens(bytes, i + 1) {
                Some(end) => {
                    found.push(&word[i + 2..end - 1]);
                    end
                }
                None => break,
            },
            _ => i + 1,
        };
        i = end;
    }
    found
}

#[cfg(test)]
#[path = "wanted_files_tests.rs"]
mod tests;
