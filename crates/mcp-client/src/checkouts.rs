//! Checkouts on this machine, as git's own files describe them: which one a folder is in, what
//! repository it is of, and whether that has another one here. No git process is started, so a
//! tool can ask before each call.

use std::path::{Path, PathBuf};

/// Where `folder` leads, links and all, written as the system's own tools print it. `None` when it
/// is not there.
pub fn real(folder: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(folder).ok()?;
    #[cfg(not(unix))]
    let real = match real.to_str() {
        Some(text) => crate::checkout_snapshot::without_verbatim_prefix(text).into(),
        None => real,
    };
    Some(real)
}

/// The folder a `file:` URI names on this machine, percent-decoded. `None` for any other URI.
pub fn folder_of_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = bytes.get(at + 1..at + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            decoded.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    // `file:///C:/work` is `C:/work` on Windows.
    let drive = path.as_bytes();
    if cfg!(windows) && drive.len() >= 3 && drive[0] == b'/' && drive[2] == b':' {
        return Some(PathBuf::from(&path[1..]));
    }
    Some(PathBuf::from(path))
}

/// The top folder of the checkout `folder` is in.
pub fn checkout_of(folder: &Path) -> Option<&Path> {
    folder.ancestors().find(|folder| is_a_top(folder))
}

/// Whether git takes `folder` for the top of a checkout. An empty folder named `.git` makes none.
/// A file of that name does wherever it leads: git looks no further up from there either.
fn is_a_top(folder: &Path) -> bool {
    let git = folder.join(".git");
    match std::fs::symlink_metadata(&git) {
        Ok(_) if git.is_dir() => std::fs::symlink_metadata(git.join("HEAD")).is_ok(),
        found => found.is_ok(),
    }
}

/// A small text file of git's.
fn pointer(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    let file = path.is_file().then(|| std::fs::File::open(path).ok())??;
    file.take(4096).read_to_string(&mut text).ok()?;
    Some(text)
}

/// The git folder of the checkout at `top`. A linked worktree has one of its own, inside its
/// repository's, and its `.git` is a file that names it.
fn git_folder(top: &Path) -> Option<PathBuf> {
    let git = top.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    Some(top.join(pointer(&git)?.strip_prefix("gitdir:")?.trim()))
}

/// The repository's git folder, as the one of a linked worktree (`own`) names it.
fn shared_by(own: &Path) -> Option<PathBuf> {
    pointer(&own.join("commondir")).map(|shared| own.join(shared.trim()))
}

/// The folder git keeps the repository of the checkout at `top` in: one for all its worktrees.
/// `None` for a folder that is no checkout (any more).
pub fn repository_of(top: &Path) -> Option<PathBuf> {
    let own = git_folder(top)?;
    shared_by(&own).unwrap_or(own).canonicalize().ok()
}

/// Whether the repository of the checkout at `top` has another checkout on this machine.
pub fn has_others(top: &Path) -> bool {
    let (Some(repository), Some(own)) = (repository_of(top), git_folder(top)) else {
        return false;
    };
    // The first checkout stands in no list of git's. Only a bare repository has none.
    let is_bare = ["config", "config.worktree"].iter().any(|file| {
        let text = std::fs::read_to_string(repository.join(file)).unwrap_or_default();
        text.lines().any(|line| {
            let line: String = line.split_whitespace().collect();
            line.eq_ignore_ascii_case("bare=true")
        })
    });
    if shared_by(&own).is_some() && !is_bare {
        return true;
    }
    let Ok(listed) = std::fs::read_dir(repository.join("worktrees")) else {
        return false;
    };
    let top = std::fs::canonicalize(top).unwrap_or_else(|_| top.to_path_buf());
    // The list keeps a worktree whose folder was just deleted: it counts when it is there.
    listed.flatten().any(|entry| {
        let path = entry.path();
        pointer(&path.join("gitdir"))
            // A newer git may write the path as it leads from there.
            .and_then(|git| path.join(git.trim()).canonicalize().ok())
            .is_some_and(|git| git.parent() != Some(top.as_path()))
    })
}

#[cfg(test)]
#[path = "checkouts_tests.rs"]
mod tests;
