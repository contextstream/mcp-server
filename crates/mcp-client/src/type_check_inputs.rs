//! The files a type check reads that git ignores.
//!
//! A project's TypeScript config can include files that git ignores because a
//! framework writes them: Next.js's `next-env.d.ts` (it brings in the
//! framework's types; without it a CSS module's import is an error) and its
//! `.next/types/**`. A hosted check runs on the service's copy of the
//! checkout, which has none of them, or what an earlier run there wrote. So a
//! type check sent as it is could fail where this checkout passes, or pass on
//! stale copies.
//!
//! For a plain type check (`[cd <dir> && ]<launcher> tsc --noEmit [-p
//! <config>] [--pretty false]`, as [`parse`] reads it) [`find`] reads the
//! paths its config names before any wildcard (following `extends` as the
//! compiler does) that git ignores, and the files under them that the
//! compiler reads. The call then carries those files in its tree and names
//! the paths in the hello's `exact`: for them the call's tree is the whole
//! truth, and the service removes what it holds there that the tree does
//! not. Its answer is believed only when the result says, per path, what the
//! run had there ([`unheard`]); a service that does not say is one that left
//! stale copies in place, and the session's later such checks run here.
//!
//! A check whose inputs cannot be given as they are here (a link, a file
//! this client never sends, too many files) runs here instead, and says why.

use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// The most paths one call names in `exact` (the service refuses more).
pub const EXACT_MAX: usize = 32;
/// The most files a call carries under those paths.
pub const CARRY_FILES_MAX: usize = 200;
/// The most bytes a call carries under those paths.
pub const CARRY_BYTES_MAX: u64 = 2 << 20;
/// The largest config file read.
const CONFIG_BYTES_MAX: u64 = 1 << 20;
/// How many configs one chain of `extends` may have.
const CHAIN_MAX: usize = 8;
/// The extensions of the files the compiler reads (with `allowJs`, the
/// JavaScript ones).
const SOURCE_EXTENSIONS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
/// Folders a path in `exact` never goes through: what the service installs
/// itself, and git's own (the service refuses them).
const NEVER_EXACT: &[&str] = &[".git", "node_modules"];
/// The config a folder's check reads when none is named.
const DEFAULT_CONFIG: &str = "tsconfig.json";

/// Why a check's answer is set aside when the service did not say what it
/// had at the paths the call named.
pub const UNHEARD: &str = "the service did not say it made the paths git ignores exactly as this checkout has them, so its answer may read stale copies of its own";

/// Set once a service answered a call that named `exact` without saying what
/// it found there: the session's later such checks then run here.
static EXACT_UNHEARD: AtomicBool = AtomicBool::new(false);

/// A type check [`parse`] reads: the folder it runs in, from the command's
/// folder (`""` for that folder), and its config there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeCheck {
    pub dir: String,
    pub config: String,
}

/// What [`find`] found of a type check's inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Nothing the check reads is ignored here (or it is no check this reads):
    /// it goes as it is.
    Nothing,
    /// The paths to name in `exact`, and the files under them to carry, each
    /// from the repository's top with `/`.
    Inputs {
        exact: Vec<String>,
        carry: Vec<String>,
    },
    /// The check runs here, and why.
    StayHere(String),
}

/// Whether a call whose hello named `exact` got an answer that does not say
/// what the run had there: a service from before it, whose answer may have
/// read its own stale copies. The caller sets the answer aside and calls
/// [`note_unheard`].
pub fn unheard(hello: &Value, frame: &Value) -> bool {
    let named = hello
        .get("exact")
        .and_then(Value::as_array)
        .is_some_and(|paths| !paths.is_empty());
    let ran = frame.get("ran").and_then(Value::as_bool) == Some(true);
    let said = frame.get("exact").is_some_and(Value::is_object);
    named && ran && !said
}

/// Remembers for the session that its service did not say what it had at
/// the paths a call named: its later such checks run here.
pub fn note_unheard() {
    EXACT_UNHEARD.store(true, Ordering::Relaxed);
}

/// Why a check with inputs git ignores runs here, when [`note_unheard`] was
/// called in this session.
pub fn session_unheard() -> Option<&'static str> {
    EXACT_UNHEARD.load(Ordering::Relaxed).then_some(
        "this session's service did not say it makes such paths exactly as this checkout has them",
    )
}

/// Splits what may follow a check without changing what it checks: its
/// errors joined to its output and the output cut by `tail` or `head`.
fn split_trailer(command: &str) -> &str {
    let mut check = command.trim_end();
    if let Some(pipe) = check.find('|') {
        let (left, right) = check.split_at(pipe);
        let mut words = right[1..].split_whitespace();
        let tool = words.next().unwrap_or("");
        let rest: Vec<&str> = words.collect();
        let count = |word: &str| !word.is_empty() && word.chars().all(|c| c.is_ascii_digit());
        let cut_ok = match rest.as_slice() {
            [] => true,
            ["-n", n] => count(n.trim()),
            [one] => {
                one.strip_prefix("-n").is_some_and(count)
                    || one.strip_prefix('-').is_some_and(count)
                    || one.strip_prefix("--lines=").is_some_and(count)
            }
            _ => false,
        };
        if !(matches!(tool, "tail" | "head") && cut_ok) {
            return command;
        }
        check = left.trim_end();
    }
    check
        .strip_suffix("2>&1")
        .map(str::trim_end)
        .unwrap_or(check)
}

/// A relative path that stays in its folder, with `/`, or `None`.
fn clean_relative(value: &str) -> Option<String> {
    if value.is_empty() || value.starts_with('/') || value.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// A project config named by `-p`: a path in the folder, `tsconfig.json`
/// inside it when it names a folder.
fn project_config(value: &str) -> Option<String> {
    if value.starts_with('-') || value.contains(['*', '?', '~']) {
        return None;
    }
    let config = clean_relative(value)?;
    if config.is_empty() {
        return Some(DEFAULT_CONFIG.to_string());
    }
    Some(if config.ends_with(".json") {
        config
    } else {
        format!("{config}/{DEFAULT_CONFIG}")
    })
}

/// The launchers that run the project's own compiler. A bare `tsc` is not
/// one: it runs whatever the shell finds first.
const LAUNCHERS: &[&[&str]] = &[
    &["npx", "--no-install", "tsc"],
    &["npx", "tsc"],
    &["npm", "exec", "--", "tsc"],
    &["npm", "exec", "tsc", "--"],
    &["pnpm", "exec", "tsc"],
    &["pnpm", "tsc"],
    &["yarn", "tsc"],
];

/// The type check `command` is, when it is `[cd <dir> && ]` a launcher of the
/// project's own compiler (or a path to a package's `node_modules/.bin/tsc`)
/// with `--noEmit` and, at most, `--pretty false` and one `-p`/`--project`,
/// in any order, before what [`split_trailer`] leaves. Anything else is no
/// check this reads.
pub fn parse(command: &str) -> Option<TypeCheck> {
    let mut rest = split_trailer(command.trim()).trim();
    let mut check = TypeCheck {
        dir: String::new(),
        config: DEFAULT_CONFIG.to_string(),
    };
    if let Some(after) = rest.strip_prefix("cd ") {
        let (dir, tail) = after.split_once(" && ")?;
        let dir = dir.trim();
        if dir.is_empty() || dir.chars().any(|c| " \t|;<>`$\\'\"&*?~".contains(c)) {
            return None;
        }
        check.dir = clean_relative(dir)?;
        rest = tail.trim();
    }
    if rest.chars().any(|c| "|;<>`$\\'\"&\n".contains(c)) {
        return None;
    }
    let argv: Vec<&str> = rest.split_whitespace().collect();
    let mut package = None;
    let options = if let Some(launcher) = LAUNCHERS
        .iter()
        .find(|launcher| argv.len() >= launcher.len() && argv[..launcher.len()] == launcher[..])
    {
        &argv[launcher.len()..]
    } else {
        let first = *argv.first()?;
        let path = clean_relative(first)?;
        let prefix = path.strip_suffix("node_modules/.bin/tsc")?;
        if !(prefix.is_empty() || prefix.ends_with('/')) {
            return None;
        }
        package = Some(prefix.trim_end_matches('/').to_string());
        &argv[1..]
    };
    let (mut no_emit, mut pretty, mut project) = (false, false, false);
    let mut i = 0;
    while i < options.len() {
        match options[i] {
            "--noEmit" if !no_emit => no_emit = true,
            "--pretty" if !pretty && options.get(i + 1) == Some(&"false") => {
                pretty = true;
                i += 1;
            }
            "-p" | "--project" if !project => {
                check.config = project_config(options.get(i + 1).copied()?)?;
                project = true;
                i += 1;
            }
            _ => return None,
        }
        i += 1;
    }
    if let Some(package) = package.filter(|p| !p.is_empty()) {
        // One package's compiler checking another package's project is not that
        // project's own check.
        let config_dir = Path::new(&check.config)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if config_dir != package && !config_dir.starts_with(&format!("{package}/")) {
            return None;
        }
    }
    no_emit.then_some(check)
}

/// `raw` without its `//` and `/* */` comments outside strings, then without
/// the commas that close no value: a TypeScript config as JSON.
pub fn strip_jsonc(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut without_comments = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            without_comments.push(c);
            if c == b'\\' && i + 1 < bytes.len() {
                i += 1;
                without_comments.push(bytes[i]);
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_string = true;
                without_comments.push(c);
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i + 1 < bytes.len() && bytes[i + 1] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                match raw[i + 2..].find("*/") {
                    Some(end) => i += end + 3,
                    None => i = bytes.len(),
                }
                without_comments.push(b' ');
            }
            _ => without_comments.push(c),
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(without_comments.len());
    let mut in_string = false;
    let mut i = 0;
    while i < without_comments.len() {
        let c = without_comments[i];
        if in_string {
            out.push(c);
            if c == b'\\' && i + 1 < without_comments.len() {
                i += 1;
                out.push(without_comments[i]);
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_string = true;
        }
        if c == b',' {
            let next = without_comments[i + 1..]
                .iter()
                .find(|b| !b.is_ascii_whitespace());
            if matches!(next, Some(&b'}') | Some(&b']')) {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `path` with its `.` and `..` resolved by name, never through the file
/// system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The include and files patterns of a project, each an absolute path, as
/// the compiler merges a chain of `extends`: both from the nearest config
/// that sets them, each relative to the config that sets it.
#[derive(Default)]
struct Project {
    include: Option<Vec<PathBuf>>,
    files: Option<Vec<PathBuf>>,
}

fn regular(file: &Path) -> bool {
    std::fs::metadata(file).is_ok_and(|meta| meta.is_file())
}

/// The file an `extends` entry of a config in `dir` names: a path relative
/// to `dir` or absolute (with `.json` added when that is the file), or a
/// package's config under the nearest `node_modules` that has it (its
/// `tsconfig.json` for a bare package name).
fn extended_config(dir: &Path, target: &str) -> Option<PathBuf> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let candidates = |base: PathBuf| {
        [
            base.clone(),
            PathBuf::from(format!("{}.json", base.display())),
            base.join(DEFAULT_CONFIG),
        ]
    };
    let explicit = Path::new(target).is_absolute()
        || target.starts_with("./")
        || target.starts_with("../")
        || target == "."
        || target == "..";
    if explicit {
        return candidates(lexical(&dir.join(target)))
            .into_iter()
            .find(|file| regular(file));
    }
    let mut at = Some(dir);
    while let Some(folder) = at {
        if let Some(found) = candidates(folder.join("node_modules").join(target))
            .into_iter()
            .find(|file| regular(file))
        {
            return Some(found);
        }
        at = folder.parent();
    }
    None
}

/// A config's `include` or `files` list, each entry absolute from the config's
/// folder; `None` when it is not a list of strings (the compiler refuses it).
fn patterns(dir: &Path, value: &Value) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    for item in value.as_array()? {
        let pattern = item.as_str()?.trim();
        if !pattern.is_empty() {
            out.push(lexical(&dir.join(pattern)));
        }
    }
    Some(out)
}

impl Project {
    /// Applies `file` and the configs it extends, the bases first so `file`
    /// sets over them. `false` when a config in the chain cannot be read.
    fn merge(&mut self, file: &Path, depth: usize, seen: &mut HashSet<PathBuf>) -> bool {
        if depth >= CHAIN_MAX || !seen.insert(file.to_path_buf()) {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(file) else {
            return false;
        };
        if !meta.is_file() || meta.len() > CONFIG_BYTES_MAX {
            return false;
        }
        let Ok(raw) = std::fs::read_to_string(file) else {
            return false;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&strip_jsonc(&raw)) else {
            return false;
        };
        let dir = file.parent().unwrap_or(Path::new("/"));
        let bases: Vec<String> = match doc.get("extends") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(one)) => vec![one.clone()],
            Some(Value::Array(many)) => {
                let names: Vec<String> = many
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if names.len() != many.len() {
                    return false;
                }
                names
            }
            Some(_) => return false,
        };
        for base in bases {
            match extended_config(dir, &base) {
                Some(found) if self.merge(&found, depth + 1, seen) => {}
                _ => return false,
            }
        }
        for (key, slot) in [("include", &mut self.include), ("files", &mut self.files)] {
            match doc.get(key) {
                None | Some(Value::Null) => {}
                Some(value) => match patterns(dir, value) {
                    Some(list) => *slot = Some(list),
                    None => return false,
                },
            }
        }
        true
    }
}

/// The paths a project's config names before any wildcard, absolute:
/// `literal` are its `files` entries and the `include` entries that name one
/// file (`next-env.d.ts`); `folders` are the folders its other `include`
/// entries name or begin with (`.next/types` of `.next/types/**/*.ts`), other
/// than the config's own folder. `None` when the config or one it extends
/// cannot be read.
pub fn included_paths(config: &Path) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut project = Project::default();
    if !project.merge(config, 0, &mut HashSet::new()) {
        return None;
    }
    let own = lexical(config.parent()?);
    let mut seen = HashSet::new();
    let (mut literal, mut folders) = (Vec::new(), Vec::new());
    let mut add = |list: &mut Vec<PathBuf>, path: PathBuf| {
        if path != own && seen.insert(path.clone()) {
            list.push(path);
        }
    };
    for file in project.files.unwrap_or_default() {
        add(&mut literal, file);
    }
    for pattern in project.include.unwrap_or_default() {
        let text = pattern.to_string_lossy().replace('\\', "/");
        let parts: Vec<&str> = text.split('/').collect();
        match parts.iter().position(|part| part.contains(['*', '?'])) {
            Some(wild) => add(&mut folders, PathBuf::from(parts[..wild].join("/"))),
            // The compiler reads a last part with no extension as a folder (dir/**/*).
            None if !parts.last().is_some_and(|last| last.contains('.')) => {
                add(&mut folders, pattern)
            }
            None => add(&mut literal, pattern),
        }
    }
    Some((literal, folders))
}

/// Which of `paths` (from the repository's top, a folder's with a `/` at its
/// end) git ignores in the checkout at `top`, each without its `/`. `None`
/// when git could not say.
async fn ignored_by_git(top: &Path, paths: &[String]) -> Option<BTreeSet<String>> {
    let mut child = Command::from(mcp_types::git::command())
        .args(["check-ignore", "--stdin"])
        .current_dir(top)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut input = String::new();
    for path in paths {
        input.push_str(path);
        input.push('\n');
    }
    let mut stdin = child.stdin.take()?;
    let writing = async move {
        let _ = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
    };
    let (_, output) = tokio::join!(writing, async {
        tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output()).await
    });
    let output = output.ok()?.ok()?;
    // 1: none of them is ignored.
    if !matches!(output.status.code(), Some(0) | Some(1)) {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim().trim_end_matches('/').to_string())
            .filter(|line| !line.is_empty())
            .collect(),
    )
}

fn source_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

enum Walk {
    Link,
    Withheld(String),
    TooLarge,
    Unreadable(String),
}

/// The compiler's files at or under `full`, added to `carry` (from `top`),
/// each passed to `screen` (its path from the top, its full path and size;
/// `Some(why)` for one this client never sends).
fn walk(
    top: &Path,
    full: &Path,
    carry: &mut Vec<String>,
    total: &mut u64,
    screen: &mut dyn FnMut(&str, &Path, u64) -> Option<String>,
) -> Result<(), Walk> {
    let meta = match std::fs::symlink_metadata(full) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Walk::Unreadable(error.to_string())),
    };
    if meta.file_type().is_symlink() {
        return Err(Walk::Link);
    }
    if meta.is_dir() {
        let mut names: Vec<PathBuf> = std::fs::read_dir(full)
            .map_err(|error| Walk::Unreadable(error.to_string()))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        names.sort();
        for name in names {
            walk(top, &name, carry, total, screen)?;
        }
        return Ok(());
    }
    if !source_file(full) {
        return Ok(());
    }
    if !meta.is_file() {
        return Err(Walk::Link);
    }
    let Ok(relative) = full.strip_prefix(top) else {
        return Err(Walk::Link);
    };
    let relative = relative.to_string_lossy().replace('\\', "/");
    if let Some(why) = screen(&relative, full, meta.len()) {
        return Err(Walk::Withheld(why));
    }
    *total += meta.len();
    carry.push(relative);
    if carry.len() > CARRY_FILES_MAX || *total > CARRY_BYTES_MAX {
        return Err(Walk::TooLarge);
    }
    Ok(())
}

/// A type check's inputs that git ignores, in the checkout whose top is
/// `top`, for `command` run in `folder` (from the top, `""` for the top).
/// `screen` says why a file is one this client never sends, if it is;
/// `unheard_before` is [`session_unheard`] (a check with such inputs then
/// runs here).
pub async fn find(
    top: &Path,
    folder: &str,
    command: &str,
    unheard_before: Option<&str>,
    screen: &mut (dyn FnMut(&str, &Path, u64) -> Option<String> + Send),
) -> Found {
    let Some(check) = parse(command) else {
        return Found::Nothing;
    };
    let config = top.join(folder).join(&check.dir).join(&check.config);
    let Some((literal, folders)) = included_paths(&lexical(&config)) else {
        return Found::Nothing;
    };
    let top = lexical(top);
    let mut asked: Vec<(String, bool)> = Vec::new();
    let mut seen = HashSet::new();
    for (path, is_folder) in literal
        .into_iter()
        .map(|p| (p, false))
        .chain(folders.into_iter().map(|p| (p, true)))
    {
        let Ok(relative) = path.strip_prefix(&top) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if relative.is_empty()
            || relative.contains(['\n', '\r'])
            || relative.split('/').any(|part| NEVER_EXACT.contains(&part))
            || !seen.insert(relative.clone())
        {
            continue;
        }
        asked.push((relative, is_folder));
    }
    asked.truncate(4 * EXACT_MAX);
    if asked.is_empty() {
        return Found::Nothing;
    }
    let lines: Vec<String> = asked
        .iter()
        .map(|(path, is_folder)| {
            if *is_folder {
                format!("{path}/")
            } else {
                path.clone()
            }
        })
        .collect();
    let Some(ignored) = ignored_by_git(&top, &lines).await else {
        return Found::Nothing;
    };
    let exact: Vec<String> = asked
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| ignored.contains(path))
        .collect();
    if exact.is_empty() {
        return Found::Nothing;
    }
    let named = exact.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let stay = |why: String| {
        Found::StayHere(format!(
            "the type check reads what git ignores here ({named}), and {why}"
        ))
    };
    if let Some(why) = unheard_before {
        return stay(why.to_string());
    }
    if exact.len() > EXACT_MAX {
        return stay(format!("names more than {EXACT_MAX} of them"));
    }
    let mut carry = Vec::new();
    let mut total = 0;
    for relative in &exact {
        // The service never follows a link: a path through one here is not what it would have.
        let mut under = top.clone();
        let parts: Vec<&str> = relative.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            under.push(part);
            match std::fs::symlink_metadata(&under) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return stay(format!("{relative} is under a link"));
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        match walk(&top, &top.join(relative), &mut carry, &mut total, screen) {
            Ok(()) => {}
            Err(Walk::Link) => {
                return stay(format!(
                    "a link or special file is at or under {relative}, \
                     which the service never follows"
                ))
            }
            Err(Walk::Withheld(why)) => {
                return stay(format!(
                    "a file under {relative} is one this client never sends ({why})"
                ))
            }
            Err(Walk::TooLarge) => {
                return stay(format!(
                    "the files the compiler reads there are over {CARRY_FILES_MAX} files or {} MiB",
                    CARRY_BYTES_MAX >> 20
                ))
            }
            Err(Walk::Unreadable(error)) => {
                return stay(format!("{relative} could not be read: {error}"))
            }
        }
    }
    Found::Inputs { exact, carry }
}

#[cfg(test)]
#[path = "type_check_inputs_tests.rs"]
mod tests;
