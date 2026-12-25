//! The versions a repository names, for a tool that is only asked its own.
//!
//! A version manager starts the program that the folder it is called in asks
//! for. Mostly that is a version (`node 22`), and the program is one the person
//! installed. But the files that say so may hold a path instead, a script to run
//! first, or variables for the program, and some tools read the project before
//! they have said a word. Asking such a tool for no more than its version then
//! starts something of the repository. People let a check through once for good,
//! so a check must not.
//!
//! What does harm has too many forms to list. So no tool is asked in the
//! repository. It is asked in a folder of our own that holds the versions the
//! repository names, as far as its files were read here and found plain
//! ([`copied`]). Whatever stands in for the tool finds those, and nothing else of
//! the project. Rustup alone is asked in the command's folder
//! ([`rustup_finds_names`]). Nothing here runs anything.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

/// Files that name versions of one tool, or of several, a line for each. A name
/// that is missing here costs no more than the version somebody uses elsewhere.
const LINES: &[&str] = &[
    ".bun-version",
    ".deno-version",
    ".dvmrc",
    ".elixir-version",
    ".erlang-version",
    ".exenv-version",
    ".go-version",
    ".java-version",
    ".node-version",
    ".nvmrc",
    ".php-version",
    ".python-version",
    ".python-versions",
    ".ruby-version",
    ".swift-version",
    ".tool-versions",
    ".zig-version",
];

/// Files that name versions as TOML, and the table they stand in.
const TABLES: &[(&str, Option<&str>)] = &[
    (".mise.toml", Some("tools")),
    (".prototools", None),
    ("mise.toml", Some("tools")),
];

/// The files in which rustup looks for the name of a toolchain.
const TOOLCHAINS: &[&str] = &["rust-toolchain", "rust-toolchain.toml"];

/// Objects of JSON files that name versions, and the names in them that do; none
/// here: every one. The files hold much else, and of these too a part leads
/// elsewhere (`extends`, `paths`).
const OBJECTS: &[(&str, &str, &[&str])] = &[
    (
        "global.json",
        "sdk",
        &["allowPrerelease", "rollForward", "version"],
    ),
    ("package.json", "engines", &[]),
    ("package.json", "volta", &["node", "npm", "pnpm", "yarn"]),
];

/// The largest file that is read.
const MOST_BYTES: u64 = 1 << 20;

/// A folder in `place` to ask a tool in, with the versions that `folder` and those
/// above it name: what is plain in their files, each folder's in the one above it,
/// as they stand. The folders above `place` are left out, for a tool finds them from
/// there too. `None`: there is nothing to copy, or `place` is in the repository at
/// `root`.
///
/// The folder is named after what it holds, and it stays: some managers keep a note
/// of every folder they are asked in.
pub fn copied(folder: &Path, root: &Path, place: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(place).ok()?;
    let real = place.canonicalize().ok()?;
    if real.starts_with(root.canonicalize().ok()?) {
        return None;
    }
    let folder = folder.canonicalize().ok()?;
    let mut found: Vec<_> = folder
        .ancestors()
        .take_while(|one| !real.starts_with(one))
        .map(versions_in)
        .filter(|files| !files.is_empty())
        .collect();
    if found.is_empty() {
        return None;
    }
    found.reverse();
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(&found).ok()?));
    let mut at = place.join(&digest[..16]);
    for (level, files) in found.iter().enumerate() {
        if level > 0 {
            at.push("in");
        }
        std::fs::create_dir_all(&at).ok()?;
        for (name, text) in files {
            put(&at, name, text)?;
        }
    }
    Some(at)
}

/// Sees to it that the file `name` in `folder` holds `text`. It is put there in one
/// piece, for another check may be asking a tool in this folder.
fn put(folder: &Path, name: &str, text: &str) -> Option<()> {
    let path = folder.join(name);
    if text_of(&path).as_deref() == Some(text) {
        return Some(());
    }
    let mut file = tempfile::NamedTempFile::new_in(folder).ok()?;
    file.write_all(text.as_bytes()).ok()?;
    file.persist(path).ok().map(drop)
}

/// Whether `program` is rustup, standing in for one of Rust's tools, and finds no
/// more than names of toolchains from `folder` up. THEN IT IS ASKED THERE: it knows
/// folders by their paths (`rustup override set`), and of a project it reads these
/// files alone. `cargo_home` is where Cargo keeps what it installs.
pub fn rustup_finds_names(program: &Path, cargo_home: Option<&Path>, folder: &Path) -> bool {
    is_rustup(program, cargo_home)
        && folder.canonicalize().is_ok_and(|folder| {
            folder
                .ancestors()
                .flat_map(|one| TOOLCHAINS.iter().map(|name| one.join(name)))
                .all(|file| {
                    // A file that is there and is not read, whatever the reason, is no name.
                    is_not_there(&file) || text_of(&file).is_some_and(|text| is_a_toolchain(&text))
                })
        })
}

/// Whether `program` is rustup under a tool's name: a link to it, or one of its own
/// programs where it is installed (they were hard links before, and are on Windows).
fn is_rustup(program: &Path, cargo_home: Option<&Path>) -> bool {
    let is_its_own = |real: PathBuf| {
        real.file_stem()
            .is_some_and(|name| name == "rustup" || name == "rustup-init")
    };
    let rustup = format!("rustup{}", std::env::consts::EXE_SUFFIX);
    program.canonicalize().is_ok_and(is_its_own)
        || cargo_home.is_some_and(|home| {
            program.parent() == Some(home.join("bin").as_path())
                && program.with_file_name(rustup).is_file()
        })
}

fn is_not_there(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    path.symlink_metadata()
        .is_err_and(|error| matches!(error.kind(), NotFound | NotADirectory))
}

/// The files in `folder` that name versions, each with what a tool is given of it.
fn versions_in(folder: &Path) -> Vec<(&'static str, String)> {
    let tables = TABLES.iter().map(|(name, _)| name);
    LINES
        .iter()
        .chain(tables)
        .chain(TOOLCHAINS)
        .chain(&["global.json", "package.json"])
        .filter_map(|name| Some((*name, plain(name, &text_of(&folder.join(name))?)?)))
        .collect()
}

/// The text of the file at `path`. `None` for what is no file (a pipe would be
/// waited for), is too large, or is not text.
fn text_of(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MOST_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// What a tool is given of the file `name` with this text: `None` when it holds
/// more than versions. Of a JSON file it is the versions alone, and an empty object
/// where there are none, because a manager looks no further up than the first.
fn plain(name: &str, text: &str) -> Option<String> {
    if name.ends_with(".json") {
        return Some(versions_of(name, &serde_json::from_str(text).ok()?).to_string());
    }
    let table = TABLES.iter().find(|(file, _)| *file == name);
    let is_plain = match table {
        Some((_, table)) => is_a_table_of_versions(text, *table),
        None if TOOLCHAINS.contains(&name) => is_a_toolchain(text),
        None => lines_of_versions(text),
    };
    is_plain.then(|| text.to_string())
}

/// The versions in the JSON file `name` that holds `whole`, where they stand.
fn versions_of(name: &str, whole: &Value) -> Value {
    let is_plain = |value: &Value| match value {
        Value::String(text) => text
            .split(|c: char| c.is_whitespace() || c == '|')
            .all(is_a_version),
        value => value.is_boolean(),
    };
    let mut kept = Map::new();
    for (_, field, names) in OBJECTS.iter().filter(|(file, ..)| *file == name) {
        let Some(Value::Object(said)) = whole.get(field) else {
            continue;
        };
        let versions: Map<String, Value> = said
            .iter()
            .filter(|(name, value)| {
                (names.is_empty() || names.contains(&name.as_str())) && is_plain(value)
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        kept.insert(field.to_string(), versions.into());
    }
    kept.into()
}

/// Whether a text is made of versions, of names, and of comments.
fn lines_of_versions(text: &str) -> bool {
    text.lines().all(|line| {
        let plain = line.split('#').next().unwrap_or("");
        plain.split_whitespace().all(is_a_version)
    })
}

/// Whether a `rust-toolchain` file names a toolchain: alone, or in the table that
/// may name a folder too.
fn is_a_toolchain(text: &str) -> bool {
    lines_of_versions(text) || is_a_table_of_versions(text, Some("toolchain"))
}

/// Whether a TOML file holds only `name = "version"`, or lists of them, under
/// `table`, or under none.
fn is_a_table_of_versions(text: &str, table: Option<&str>) -> bool {
    let mut inside = table.is_none();
    text.lines().all(|line| {
        let Some(line) = without_comment(line) else {
            return false;
        };
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            inside = table.is_some_and(|table| line == format!("[{table}]"));
            return inside;
        }
        let (name, value) = line.split_once('=').unwrap_or(("", line));
        let name = name.trim();
        let plain_name = name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        let mut words = value
            .split(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | ',' | '"' | '\''))
            .filter(|word| !word.is_empty());
        line.is_empty() || (inside && plain_name && name != "path" && words.all(is_a_version))
    })
}

/// A line of TOML without its comment. `None`: it is not plain where that starts.
fn without_comment(line: &str) -> Option<&str> {
    match line.split_once('#') {
        Some((before, _)) => {
            let quotes = before.matches(['"', '\'']).count();
            (quotes % 2 == 0).then_some(before)
        }
        None => Some(line),
    }
}

/// Whether a word is a version, a range of them, or a name (`3.12`, `>=22`, `~22.1`,
/// `lts/jod`, `temurin-21.0.5+11`), and leads nowhere.
fn is_a_version(word: &str) -> bool {
    let word = word.strip_prefix("lts/").unwrap_or(word);
    let is_a_range = |rest: &&str| {
        rest.chars()
            .next()
            .is_none_or(|c| c == '>' || c.is_ascii_digit())
    };
    let word = word.strip_prefix('~').filter(is_a_range).unwrap_or(word);
    !word.contains("..")
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+*^<>=".contains(c))
}

#[cfg(test)]
#[path = "version_files_tests.rs"]
mod tests;
