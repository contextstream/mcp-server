//! A checkout snapshot: exactly what a checkout holds on top of its last commit.
//!
//! It is HEAD's tree id, plus every changed, added and deleted path with the
//! blob ids git gives the files, so a service can rebuild the checkout's tree
//! from what it already holds and ask only for the blobs it lacks. A tool
//! that reads a person's local changes (a review of them, a check of them)
//! starts from one. Nothing here sends anything: a caller takes a snapshot,
//! gives its fields to the service it was told to use, and answers that
//! service's requests for the base tree's listing and for missing objects.
//!
//! What is in it matches `git add -A`: tracked files that changed, untracked
//! files that `.gitignore` and the repository's other exclude files leave in,
//! and deleted tracked files. Untracked `node_modules` folders anywhere and a
//! root `target` folder that is Cargo's (it holds `CACHEDIR.TAG`) are left out
//! even when nothing ignores them: they are installs and build output, not
//! the person's work. So is `target/take-back`, where `contextstream-mcp run
//! --tests-here` keeps the test executables a service sent back.
//!
//! What a snapshot never does:
//! - It does not write to the repository. New blobs and trees go into a
//!   private temporary object store that reads the repository's objects, and
//!   the target tree is built in a scratch index.
//! - It does not hold back the committed base: that is in the repository's
//!   history already. It does withhold what is not committed yet and looks
//!   like a credential (a secret file name, or a private key or service
//!   account inside the file) or that `.contextignore` and
//!   `.contextstream/ignore` list; those paths are named in
//!   [`CheckoutSnapshot::withheld`], and the target tree is built without them.
//! - It does not answer for an object it does not hold: a request is
//!   answered only for blobs of the base tree and of the changes.
//! - It does not hold another repository's files. Git keeps a submodule as the
//!   id of a commit and names an untracked clone as one folder, so no tree of
//!   this repository has what is in them. A checkout with such files has no
//!   snapshot ([`SnapshotError::OtherRepository`]): what reads them runs where
//!   they are. Passed over are the repository's own worktrees, which are other
//!   copies of the same project, and whatever git ignores.
//!
//! Whether a snapshot may be taken is the person's call: see [`refusal`].

use crate::client::{local_files_denied, ContextStreamClient};
use flate2::{write::ZlibEncoder, Compression};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Git's tree with nothing in it: the base of a repository with no commit.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The most a message to a service carries; bigger data goes in pieces of this size.
pub const PIECE_BYTES_MAX: usize = 1 << 20;

/// Set to `off` to never take a snapshot.
pub const ENV_SWITCH: &str = "CONTEXTSTREAM_CHECKOUT_SNAPSHOT";

/// Repositories that may be snapshotted, as prefixes of their `origin` URL or
/// of their folder's name, comma separated. Unset allows every repository.
pub const ENV_REPOS: &str = "CONTEXTSTREAM_CHECKOUT_SNAPSHOT_REPOS";

/// Project setting: `"checkout_snapshot": false` in `.contextstream/config.json`
/// turns snapshots off for the project, for everyone who works in it.
pub const PROJECT_SWITCH_KEY: &str = "checkout_snapshot";

/// The most a snapshot may carry; a checkout over them is not snapshotted.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Changed and added files.
    pub files: usize,
    /// Their bytes together.
    pub total_bytes: u64,
    /// One file's bytes.
    pub file_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            files: 4000,
            total_bytes: 64 << 20,
            file_bytes: 16 << 20,
        }
    }
}

/// Why a snapshot could not be taken.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The settings say no snapshot of this checkout may be taken.
    #[error("{0}")]
    Refused(String),
    /// The folder is not in a git repository.
    #[error("{0} is not inside a git repository")]
    NotARepository(String),
    /// The changes are over a limit.
    #[error("{0}")]
    TooLarge(String),
    /// A folder with files in it is a repository of its own, so no tree of this one has them.
    #[error("{0} is a git repository of its own, and its files are not sent")]
    OtherRepository(String),
    /// A change to a file whose name is not UTF-8. A request holds names as text.
    #[error("the name of {0} is not UTF-8, so the file cannot be sent")]
    NameIsNoText(String),
    /// A request named an object the snapshot does not hold.
    #[error("the request names an object this snapshot does not hold")]
    NotHeld,
    /// Git failed.
    #[error("git {command}: {detail}")]
    Git { command: String, detail: String },
    /// The file system failed.
    #[error("{0}")]
    Io(String),
}

/// One changed or added path with its blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// `100644`, `100755` or `120000`.
    pub mode: String,
    /// The blob's id.
    pub oid: String,
    /// The path from the repository's root, with `/`.
    pub path: String,
}

/// A path left out of a snapshot, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withheld {
    pub path: String,
    pub reason: String,
}

/// What decides whether a snapshot may be taken.
#[derive(Debug, Default, Clone)]
pub struct Settings<'a> {
    /// The hosted gateway has no local files to give.
    pub local_files_denied: bool,
    /// [`ENV_SWITCH`].
    pub env_switch: Option<&'a str>,
    /// [`ENV_REPOS`].
    pub env_repos: Option<&'a str>,
    /// [`PROJECT_SWITCH_KEY`] in the repository's `.contextstream/config.json`.
    pub project_switch: Option<bool>,
    /// The repository's `origin` URL, if it has one.
    pub origin: &'a str,
    /// The repository's folder name.
    pub folder_name: &'a str,
}

/// Why `settings` allow no snapshot, or `None` when they allow one.
pub fn refusal(settings: &Settings<'_>) -> Option<String> {
    if settings.local_files_denied {
        return Some("this connection has no local files to snapshot".to_string());
    }
    if let Some(value) = settings.env_switch {
        if matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no" | "disabled"
        ) {
            return Some(format!("{ENV_SWITCH} is off"));
        }
    }
    if settings.project_switch == Some(false) {
        return Some(format!(
            "this project turns checkout snapshots off ({PROJECT_SWITCH_KEY} in .contextstream/config.json)"
        ));
    }
    if let Some(list) = settings.env_repos.map(str::trim).filter(|v| !v.is_empty()) {
        let allowed = list
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|prefix| !prefix.is_empty())
            .any(|prefix| {
                (!settings.origin.is_empty() && settings.origin.starts_with(prefix))
                    || settings.folder_name.starts_with(prefix)
            });
        if !allowed {
            return Some(format!("this repository is not one {ENV_REPOS} allows"));
        }
    }
    None
}

/// A snapshot of a checkout. It keeps a private object store alive; drop it
/// when its service is done.
pub struct CheckoutSnapshot {
    /// The repository's top folder.
    pub root: PathBuf,
    /// The folder the snapshot was taken from, relative to `root` (`""` for the root).
    pub folder: String,
    /// The repository's folder name, as it is.
    pub repo_name: String,
    /// The SHA-256 that names the repository: of its `origin` URL, else of its first
    /// commits' ids, else (before the first commit) of its folder path.
    pub origin_sha256: String,
    /// HEAD's tree id ([`EMPTY_TREE`] before the first commit).
    pub base_tree: String,
    /// The tree of the checkout without the paths in `withheld`.
    pub target_tree: String,
    pub overlay: Vec<Entry>,
    pub deletes: Vec<String>,
    pub withheld: Vec<Withheld>,
    /// Paths from the root, ignored by git, whose content the call's tree
    /// gives whole: the request's `exact`
    /// ([`CheckoutSnapshot::carry_type_check_inputs`]). Empty for most calls.
    pub exact: Vec<String>,
    git: GitEnv,
    _objects: tempfile::TempDir,
}

/// What every git command of a snapshot runs with.
#[derive(Clone)]
struct GitEnv {
    repo: PathBuf,
    /// The private store new objects go to, and the repository's own, read through it.
    objects: Vec<(String, String)>,
}

async fn git(
    dir: &Path,
    env: &[(String, String)],
    stdin: Option<Vec<u8>>,
    args: &[&str],
) -> Result<Vec<u8>, SnapshotError> {
    let mut command = Command::from(mcp_types::git::command());
    command
        .args(args)
        .current_dir(dir)
        // The environment a hook or a wrapper left must not point git elsewhere.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_COMMON_DIR")
        // Reading the checkout never takes its index lock.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (name, value) in env {
        command.env(name, value);
    }
    let failed = |detail: String| SnapshotError::Git {
        command: args.first().copied().unwrap_or("").to_string(),
        detail,
    };
    let mut child = command.spawn().map_err(|e| failed(e.to_string()))?;
    if let Some(data) = stdin {
        if let Some(mut pipe) = child.stdin.take() {
            // Written beside the reading, so a big list cannot fill both pipes.
            tokio::spawn(async move {
                let _ = pipe.write_all(&data).await;
                let _ = pipe.shutdown().await;
            });
        }
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        let text = text.trim();
        let tail: String = text
            .chars()
            .rev()
            .take(200)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(failed(tail));
    }
    Ok(output.stdout)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Why a repository that names its objects by SHA-256 has no snapshot. One holds SHA-1 ids, and
/// with the others its last commit was taken for an empty one: a check then ran on no files.
const OTHER_IDS: &str =
    "this repository names its files by SHA-256, which remote checks cannot read yet";

/// The top folder of the checkout around `folder`, and whether its objects have ids that a
/// snapshot cannot hold.
async fn top_of(folder: &Path) -> Result<(PathBuf, bool), SnapshotError> {
    let asked = ["rev-parse", "--show-toplevel", "--show-object-format"];
    let said = text(&git(folder, &[], None, &asked).await?);
    // An old git repeats a question it does not know, and has no other ids either.
    let (top, format) = said.rsplit_once('\n').unwrap_or((&said, ""));
    Ok((PathBuf::from(top), format == "sha256"))
}

fn is_oid(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The lowercase hex SHA-256 of a repository's trimmed `origin` URL. A digest
/// names the repository without putting a URL, which may carry credentials, on
/// the wire. A repository with no `origin` is named another way (see the
/// repository's `origin_sha256`).
pub fn origin_digest(origin: &str) -> String {
    hex::encode(Sha256::digest(origin.trim().as_bytes()))
}

const MAX_REPO_NAME_CHARS: usize = 40;

/// The worker's workspace key for a repository: its folder's base name
/// lower-cased, runs outside `[a-z0-9._-]` collapsed to `-`, trimmed of
/// `-._`, truncated to 40 bytes, then `-` and the first 8 hex characters of
/// `origin_sha256`. Matches ContextStream's `check_tool::repo_key`.
pub fn repo_key(name: &str, origin_sha256: &str) -> String {
    let base = name.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let lowered: String = base
        .chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let mut cleaned = String::new();
    let mut in_run = false;
    for c in lowered.chars() {
        if matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-') {
            cleaned.push(c);
            in_run = false;
        } else if !in_run {
            cleaned.push('-');
            in_run = true;
        }
    }
    let mut name = cleaned
        .trim_matches(|c| matches!(c, '-' | '.' | '_'))
        .to_string();
    if name.is_empty() {
        name = "repo".to_string();
    }
    if name.len() > MAX_REPO_NAME_CHARS {
        name.truncate(MAX_REPO_NAME_CHARS);
    }
    let digest_prefix = &origin_sha256[..origin_sha256.len().min(8)];
    format!("{name}-{digest_prefix}")
}

/// Compute the canonical `repo_key` for the git repository containing `cwd`,
/// matching what `CheckoutSnapshot` + `/hosted-tools/check/call` produce.
/// Returns `None` outside a git repository.
pub async fn compute_repo_key(cwd: &Path) -> Option<String> {
    let top = git(cwd, &[], None, &["rev-parse", "--show-toplevel"])
        .await
        .ok()?;
    let repo = PathBuf::from(text(&top));
    let origin = git(&repo, &[], None, &["config", "--get", "remote.origin.url"])
        .await
        .map(|out| text(&out))
        .unwrap_or_default();
    let folder_name = repo
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let origin_sha256 = repository_digest(&repo, &origin).await;
    Some(repo_key(&folder_name, &origin_sha256))
}

/// The lowercase hex SHA-256 that names the repository at `repo` (its top folder)
/// for the service: of its trimmed `origin` URL when it has one, so every copy of
/// a repository is the same one; with no `origin`, of `root:` and the ids of its
/// first commits (those without a parent), sorted and joined by `,`, so a copy
/// that was made without the remote is still the same one; before the first
/// commit, of `path:` and the folder, symlinks resolved. The same text, hashed the
/// same way, names the repository for ContextCode, so both share the service's
/// workspace for it. The URL, the ids and the path stay here; only the digest goes.
async fn repository_digest(repo: &Path, origin: &str) -> String {
    let origin = origin.trim();
    if !origin.is_empty() {
        return origin_digest(origin);
    }
    hex::encode(Sha256::digest(identity_without_origin(repo).await))
}

/// What names a repository that has no `origin`: see [`repository_digest`].
async fn identity_without_origin(repo: &Path) -> Vec<u8> {
    if let Ok(listing) = git(repo, &[], None, &["rev-list", "--max-parents=0", "HEAD"]).await {
        if let Some(identity) = root_identity(&String::from_utf8_lossy(&listing)) {
            return identity.into_bytes();
        }
    }
    let resolved = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    path_identity(&resolved)
}

/// `path:` and the folder, as the system has it.
fn path_identity(folder: &Path) -> Vec<u8> {
    let mut identity = b"path:".to_vec();
    identity.extend(path_bytes(folder));
    identity
}

/// `root:` and the ids of `git rev-list --max-parents=0 HEAD`, sorted and joined by
/// `,`; `None` when it listed none.
fn root_identity(listing: &str) -> Option<String> {
    let mut ids: Vec<&str> = listing
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .collect();
    if ids.is_empty() {
        return None;
    }
    ids.sort_unstable();
    Some(format!("root:{}", ids.join(",")))
}

/// The bytes of a path as the system has them.
#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

/// The path as the system's own tools print it.
#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    without_verbatim_prefix(&path.to_string_lossy()).into_bytes()
}

/// A Windows path without the `\\?\` that resolving it adds: `\\?\C:\a` is
/// `C:\a`, `\\?\UNC\host\share` is `\\host\share`.
#[cfg(any(not(unix), test))]
pub(crate) fn without_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest)
            if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && rest.as_bytes().get(1) == Some(&b':') =>
        {
            rest.to_string()
        }
        _ => path.to_string(),
    }
}

/// Pathspecs for the untracked folders an installer or a build makes itself.
fn left_to_the_service(repo: &Path) -> Vec<String> {
    let mut specs = vec![
        ":(exclude,glob)**/node_modules/**".to_string(),
        ":(exclude,glob)**/__pycache__/**".to_string(),
        ":(exclude,glob)**/.mypy_cache/**".to_string(),
        ":(exclude,glob)**/.ruff_cache/**".to_string(),
        ":(exclude,glob)**/.pytest_cache/**".to_string(),
    ];
    if repo.join("target").join("CACHEDIR.TAG").is_file() {
        specs.push(":(exclude,glob)target/**".to_string());
    }
    // The test executables `run --tests-here` took back, where nothing was built here (no
    // `CACHEDIR.TAG`) and nothing ignores `target`: they came from the service, and are large.
    specs.push(":(exclude,glob)target/take-back/**".to_string());
    let mut venvs = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(repo) {
        for entry in entries.flatten() {
            let name1 = entry.file_name();
            let name1_str = name1.to_string_lossy();
            if name1_str == ".git" || !entry.path().is_dir() {
                continue;
            }
            let path1 = entry.path();
            if path1.join("pyvenv.cfg").is_file() {
                venvs.insert(name1_str.into_owned());
                continue;
            }
            if matches!(
                name1_str.as_ref(),
                "node_modules" | "__pycache__" | ".mypy_cache" | ".ruff_cache" | ".pytest_cache"
            ) {
                continue;
            }
            if let Ok(sub_entries) = std::fs::read_dir(&path1) {
                for sub in sub_entries.flatten() {
                    let path2 = sub.path();
                    if path2.is_dir() && path2.join("pyvenv.cfg").is_file() {
                        let name2 = sub.file_name();
                        venvs.insert(format!("{}/{}", name1_str, name2.to_string_lossy()));
                    }
                }
            }
        }
    }
    for rel in venvs {
        specs.push(format!(":(exclude,glob){rel}/**"));
    }
    specs
}

/// Convert exclude pathspecs into include globs for checking tracked files inside excluded folders.
fn tracked_specs(excludes: &[String]) -> Vec<String> {
    excludes
        .iter()
        .filter_map(|spec| {
            spec.strip_prefix(":(exclude,glob)")
                .map(|rest| format!(":(glob){rest}"))
        })
        .collect()
}

/// The credential-looking reason to keep an uncommitted file out, if any.
fn secret_reason(path: &str, full: &Path, size: u64) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if ContextStreamClient::is_secret_file_name(name) {
        return Some("a file name that holds credentials".to_string());
    }
    if size == 0 || size > (1 << 20) {
        return None;
    }
    let bytes = std::fs::read(full).ok()?;
    let head = &bytes[..bytes.len().min(256 << 10)];
    let content = std::str::from_utf8(head).ok()?;
    ContextStreamClient::secret_content_reason(content).map(|what| format!("it holds {what}"))
}

/// `.contextignore` files (in any folder) and `.contextstream/ignore` (at the
/// root): what the person asked ContextStream never to read.
struct PrivacyIgnore {
    root: PathBuf,
    project: Option<Gitignore>,
    project_unreadable: bool,
    nested: HashMap<PathBuf, Option<Gitignore>>,
    unreadable: BTreeSet<PathBuf>,
}

impl PrivacyIgnore {
    fn new(root: &Path) -> Self {
        // Its patterns are relative to the project's root, not to its folder.
        let file = root.join(".contextstream").join("ignore");
        let mut project_unreadable = false;
        let project = file.is_file().then(|| {
            let mut builder = GitignoreBuilder::new(root);
            // Fails closed: what a broken ignore file lists cannot be known.
            project_unreadable = builder.add(&file).is_some();
            builder.build().unwrap_or_else(|_| {
                project_unreadable = true;
                Gitignore::empty()
            })
        });
        Self {
            root: root.to_path_buf(),
            project,
            project_unreadable,
            nested: HashMap::new(),
            unreadable: BTreeSet::new(),
        }
    }

    fn matcher_in(&mut self, dir: &Path) -> Option<&Gitignore> {
        if !self.nested.contains_key(dir) {
            let file = dir.join(".contextignore");
            let loaded = file.is_file().then(|| {
                let (matcher, error) = Gitignore::new(&file);
                if error.is_some() {
                    // Fails closed: what a broken ignore file lists cannot be known.
                    self.unreadable.insert(dir.to_path_buf());
                }
                matcher
            });
            self.nested.insert(dir.to_path_buf(), loaded);
        }
        self.nested.get(dir).and_then(Option::as_ref)
    }

    /// Why `relative` is not for ContextStream to read, if it is not.
    fn reason(&mut self, relative: &str) -> Option<String> {
        let full = self.root.join(relative);
        if self.project_unreadable {
            return Some("its .contextstream/ignore cannot be read".to_string());
        }
        if let Some(project) = &self.project {
            if project
                .matched_path_or_any_parents(&full, false)
                .is_ignore()
            {
                return Some("it is listed in .contextstream/ignore".to_string());
            }
        }
        let mut dir = self.root.clone();
        let mut dirs = vec![dir.clone()];
        if let Some(parent) = Path::new(relative).parent() {
            for part in parent.components() {
                dir.push(part);
                dirs.push(dir.clone());
            }
        }
        for dir in dirs {
            let ignored = self
                .matcher_in(&dir)
                .map(|m| m.matched_path_or_any_parents(&full, false).is_ignore());
            if self.unreadable.contains(&dir) {
                return Some("its .contextignore cannot be read".to_string());
            }
            if ignored == Some(true) {
                return Some("it is listed in .contextignore".to_string());
            }
        }
        None
    }
}

/// The first, cheap part of a snapshot: whose checkout it is, and that the
/// person's switches allow one. See [`CheckoutSnapshot::begin`].
#[derive(Debug)]
pub struct SnapshotStart {
    root: PathBuf,
    folder: String,
    repo_name: String,
    origin_sha256: String,
    limits: Limits,
}

impl SnapshotStart {
    /// The repository's top folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder the snapshot was asked of, relative to [`SnapshotStart::root`] (`""` for the root).
    pub fn folder(&self) -> &str {
        &self.folder
    }

    /// `{"repo": {"name", "origin_sha256"}}`: who the repository is and nothing
    /// else of it, for a call that carries no more than that.
    pub fn identity(&self) -> Value {
        identity_of(&self.repo_name, &self.origin_sha256)
    }

    /// The repository's normalized name.
    pub fn repo_name(&self) -> &str {
        &self.repo_name
    }

    /// SHA-256 hex digest of the repository's origin remote URL (or empty).
    pub fn origin_sha256(&self) -> &str {
        &self.origin_sha256
    }

    /// The current `HEAD^{tree}` OID (or the empty tree OID), computed without
    /// running `git status` or building a working-tree snapshot.
    pub async fn base_tree(&self) -> String {
        match git(
            &self.root,
            &[],
            None,
            &["rev-parse", "-q", "--verify", "HEAD^{tree}"],
        )
        .await
        {
            Ok(out) if is_oid(&text(&out)) => text(&out),
            _ => EMPTY_TREE.to_string(),
        }
    }

    /// The rest of the snapshot: the two trees, the changes and what was withheld.
    pub async fn complete(self) -> Result<CheckoutSnapshot, SnapshotError> {
        let SnapshotStart {
            root: repo,
            folder,
            repo_name,
            origin_sha256,
            limits,
        } = self;
        let (real_objects, head) = tokio::join!(
            git(
                &repo,
                &[],
                None,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "objects",
                ],
            ),
            git(
                &repo,
                &[],
                None,
                &["rev-parse", "-q", "--verify", "HEAD^{tree}"],
            ),
        );
        let real_objects = PathBuf::from(text(&real_objects?));
        let base_tree = match head {
            Ok(out) if is_oid(&text(&out)) => text(&out),
            _ => EMPTY_TREE.to_string(),
        };
        let temp = tempfile::tempdir().map_err(|e| SnapshotError::Io(e.to_string()))?;
        let private_objects = temp.path().join("objects");
        std::fs::create_dir_all(&private_objects).map_err(|e| SnapshotError::Io(e.to_string()))?;
        let env = GitEnv {
            repo: repo.clone(),
            objects: vec![
                (
                    "GIT_OBJECT_DIRECTORY".to_string(),
                    private_objects.to_string_lossy().to_string(),
                ),
                (
                    "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_string(),
                    real_objects.to_string_lossy().to_string(),
                ),
            ],
        };

        // The scratch index is made while git lists the changes; a checkout with
        // none needs neither it nor a tree of its own: its tree is its base.
        let (prepared, listed, submodule) = tokio::join!(
            prepare_scratch_index(&env, temp.path(), &base_tree),
            overlay(&env, limits),
            submodule_with_files(&repo),
        );
        let (overlay, deletes, withheld, untracked) = listed?;
        if let Some(folder) = submodule?.or(untracked) {
            return Err(SnapshotError::OtherRepository(folder));
        }
        let target_tree = if overlay.is_empty() && deletes.is_empty() {
            base_tree.clone()
        } else {
            prepared?;
            finish_target_tree(&env, temp.path(), &overlay, &deletes).await?
        };
        Ok(CheckoutSnapshot {
            root: repo,
            folder,
            repo_name,
            origin_sha256,
            base_tree,
            target_tree,
            overlay,
            deletes,
            withheld,
            exact: Vec::new(),
            git: env,
            _objects: temp,
        })
    }
}

/// `{"repo": {"name", "origin_sha256"}}`.
fn identity_of(repo_name: &str, origin_sha256: &str) -> Value {
    json!({ "repo": {"name": repo_name, "origin_sha256": origin_sha256} })
}

impl CheckoutSnapshot {
    /// Take a snapshot of the checkout `folder` is in, within the default [`Limits`].
    pub async fn capture(folder: &Path) -> Result<Self, SnapshotError> {
        Self::capture_with(folder, Limits::default()).await
    }

    /// Take a snapshot within `limits`.
    pub async fn capture_with(folder: &Path, limits: Limits) -> Result<Self, SnapshotError> {
        Self::begin_with(folder, limits).await?.complete().await
    }

    /// Begin a snapshot of the checkout `folder` is in: say whose checkout it is
    /// (a few quick git questions and the person's switches), so that a caller
    /// that can use that early may start its own work, and finish the snapshot
    /// with [`SnapshotStart::complete`] meanwhile.
    pub async fn begin(folder: &Path) -> Result<SnapshotStart, SnapshotError> {
        Self::begin_with(folder, Limits::default()).await
    }

    /// [`CheckoutSnapshot::begin`] within `limits`.
    pub async fn begin_with(folder: &Path, limits: Limits) -> Result<SnapshotStart, SnapshotError> {
        // Before git is asked: a hosted gateway does not look at a caller's folder at all.
        if local_files_denied() {
            let denied = Settings {
                local_files_denied: true,
                ..Settings::default()
            };
            return Err(SnapshotError::Refused(refusal(&denied).unwrap_or_default()));
        }
        let shown = folder.display().to_string();
        let (repo, other_ids) = top_of(folder)
            .await
            .map_err(|_| SnapshotError::NotARepository(shown.clone()))?;
        if other_ids {
            return Err(SnapshotError::Refused(OTHER_IDS.to_string()));
        }
        let origin = git(&repo, &[], None, &["config", "--get", "remote.origin.url"])
            .await
            .map(|out| text(&out))
            .unwrap_or_default();
        let folder_name = repo
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let project_switch =
            std::fs::read_to_string(repo.join(".contextstream").join("config.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|config| config.get(PROJECT_SWITCH_KEY).and_then(Value::as_bool));
        let env_switch = std::env::var(ENV_SWITCH).ok();
        let env_repos = std::env::var(ENV_REPOS).ok();
        if let Some(reason) = refusal(&Settings {
            local_files_denied: local_files_denied(),
            env_switch: env_switch.as_deref(),
            env_repos: env_repos.as_deref(),
            project_switch,
            origin: &origin,
            folder_name: &folder_name,
        }) {
            return Err(SnapshotError::Refused(reason));
        }
        // Where there may be a submodule, it is said before a caller asks anybody for anything.
        if repo.join(".gitmodules").exists() {
            if let Some(folder) = submodule_with_files(&repo).await? {
                return Err(SnapshotError::OtherRepository(folder));
            }
        }

        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let relative = canonical(folder)
            .strip_prefix(canonical(&repo))
            .map(Path::to_path_buf)
            .map_err(|_| SnapshotError::NotARepository(shown))?;
        let relative = relative.to_string_lossy().replace('\\', "/");
        let relative = if relative == "." {
            String::new()
        } else {
            relative
        };
        let origin_sha256 = repository_digest(&repo, &origin).await;
        Ok(SnapshotStart {
            root: repo,
            folder: relative,
            repo_name: folder_name,
            origin_sha256,
            limits,
        })
    }

    /// The fields a service's request is completed with: what it needs to
    /// rebuild the checkout's tree. `overlay` rows are `[mode, oid, path]`.
    /// The rest of the request (the command, the folder, the repository's key)
    /// is the service's own to say.
    pub fn request_fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("base_tree".into(), json!(self.base_tree));
        fields.insert("target_tree".into(), json!(self.target_tree));
        fields.insert(
            "overlay".into(),
            Value::Array(
                self.overlay
                    .iter()
                    .map(|e| json!([e.mode, e.oid, e.path]))
                    .collect(),
            ),
        );
        fields.insert("deletes".into(), json!(self.deletes));
        // Output then names this checkout's files, not the service's copy of them.
        fields.insert("root".into(), json!(self.root.to_string_lossy()));
        // No file of another repository is missing from it ([`SnapshotError::OtherRepository`]):
        // a submodule that its tree names has no files here either.
        fields.insert("nested_whole".into(), json!(true));
        if !self.exact.is_empty() {
            fields.insert("exact".into(), json!(self.exact));
        }
        fields
    }

    /// A type check's inputs that git ignores ([`crate::type_check_inputs`]):
    /// when `command`, run in `folder` (from the root; the snapshot's own
    /// folder when `None`, or when it is not a folder below the root), is a
    /// plain type check whose config names paths git ignores, the compiler's
    /// files under them go into this snapshot's tree (as every changed file
    /// does, through the same screens), and the paths into the request's
    /// `exact`, so the service's run has exactly what this checkout has there.
    /// Any other command leaves the snapshot as it is. `Err` says why the
    /// check runs here instead.
    pub async fn carry_type_check_inputs(
        &mut self,
        folder: Option<&str>,
        command: &str,
    ) -> Result<(), String> {
        let folder = match folder {
            Some(f)
                if !f.starts_with('/')
                    && !f.contains('\\')
                    && !f.split('/').any(|part| part == "..") =>
            {
                f.trim_matches('/').to_string()
            }
            _ => self.folder.clone(),
        };
        let mut privacy = PrivacyIgnore::new(&self.root);
        let mut screen = |path: &str, full: &Path, size: u64| {
            privacy
                .reason(path)
                .or_else(|| secret_reason(path, full, size))
        };
        let found = crate::type_check_inputs::find(
            &self.root,
            &folder,
            command,
            crate::type_check_inputs::session_unheard(),
            &mut screen,
        )
        .await;
        let (exact, carry) = match found {
            crate::type_check_inputs::Found::Nothing => return Ok(()),
            crate::type_check_inputs::Found::StayHere(why) => return Err(why),
            crate::type_check_inputs::Found::Inputs { exact, carry } => (exact, carry),
        };
        let mut entries = Vec::with_capacity(carry.len());
        // A name git cannot list on a line goes through alone.
        let (plain, odd): (Vec<_>, Vec<_>) = carry
            .into_iter()
            .partition(|path| !path.contains('\n') && !path.starts_with('"'));
        let mode_of = |path: &str| -> Result<String, String> {
            std::fs::symlink_metadata(self.root.join(path))
                .map(|meta| file_mode(&meta))
                .map_err(|error| format!("{path} could not be read: {error}"))
        };
        if !plain.is_empty() {
            let list = plain.join("\n") + "\n";
            let out = git(
                &self.git.repo,
                &self.git.objects,
                Some(list.into_bytes()),
                &["hash-object", "-w", "--stdin-paths"],
            )
            .await
            .map_err(|error| error.to_string())?;
            let oids: Vec<String> = text(&out).split_whitespace().map(str::to_string).collect();
            if oids.len() != plain.len() {
                return Err("git gave a wrong count of ids for the files it carries".to_string());
            }
            for (path, oid) in plain.into_iter().zip(oids) {
                entries.push(Entry {
                    mode: mode_of(&path)?,
                    oid,
                    path,
                });
            }
        }
        for path in odd {
            let out = git(
                &self.git.repo,
                &self.git.objects,
                None,
                &["hash-object", "-w", "--", &path],
            )
            .await
            .map_err(|error| error.to_string())?;
            entries.push(Entry {
                mode: mode_of(&path)?,
                oid: text(&out),
                path,
            });
        }
        if !entries.is_empty() {
            self.overlay.extend(entries);
            let scratch = self._objects.path().to_path_buf();
            prepare_scratch_index(&self.git, &scratch, &self.base_tree)
                .await
                .map_err(|error| error.to_string())?;
            self.target_tree =
                finish_target_tree(&self.git, &scratch, &self.overlay, &self.deletes)
                    .await
                    .map_err(|error| error.to_string())?;
        }
        self.exact = exact;
        Ok(())
    }

    /// The `checkout` of a call to a service that asked for a snapshot: who
    /// the repository is (its name and a digest of its origin, never a URL),
    /// the two trees, how much changed, and what was withheld. No file
    /// content and no path of a change is in it.
    pub fn attachment(&self) -> Value {
        json!({
            "repo": {"name": self.repo_name, "origin_sha256": self.origin_sha256},
            "base_tree": self.base_tree,
            "target_tree": self.target_tree,
            "changed": self.overlay.len(),
            "deleted": self.deletes.len(),
            "withheld": self.withheld_summary(),
        })
    }

    /// `{"repo": {"name", "origin_sha256"}}`: the same as [`SnapshotStart::identity`].
    pub fn identity(&self) -> Value {
        identity_of(&self.repo_name, &self.origin_sha256)
    }

    /// What was left out and why, for the person or the service to be told.
    pub fn withheld_summary(&self) -> Value {
        Value::Array(
            self.withheld
                .iter()
                .map(|w| json!({"path": w.path, "reason": w.reason}))
                .collect(),
        )
    }

    /// A git pack of exactly the blobs of the changes.
    pub async fn initial_pack(&self) -> Result<Vec<u8>, SnapshotError> {
        let oids: Vec<String> = self.overlay.iter().map(|e| e.oid.clone()).collect();
        self.pack(&oids).await
    }

    /// Answer a service's request: `{"listing": true}` for the base tree's
    /// listing (zlib-compressed `git ls-tree -r -z --full-tree`), or
    /// `{"blobs": [oid, …]}` for a git pack of those blobs. A blob that is
    /// neither in the base tree nor in the changes is refused.
    pub async fn answer_need(&self, need: &Value) -> Result<Vec<u8>, SnapshotError> {
        if need.get("listing").and_then(Value::as_bool) == Some(true) {
            let listing = self.listing().await?;
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder
                .write_all_bytes(&listing)
                .map_err(|e| SnapshotError::Io(e.to_string()))?;
            return encoder
                .finish()
                .map_err(|e| SnapshotError::Io(e.to_string()));
        }
        let wanted: Vec<String> = need
            .get("blobs")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|oid| is_oid(oid))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let mut held: BTreeSet<String> = self.overlay.iter().map(|e| e.oid.clone()).collect();
        let base = self.base_blobs().await?;
        held.extend(base);
        if wanted.iter().any(|oid| !held.contains(oid)) {
            return Err(SnapshotError::NotHeld);
        }
        self.pack(&wanted).await
    }

    async fn listing(&self) -> Result<Vec<u8>, SnapshotError> {
        self.listing_of(&self.base_tree).await
    }

    /// The listing of the checkout's own tree ([`CheckoutSnapshot::target_tree`]): a record
    /// `<mode> <type> <id>\t<path>` for each file, each ended by a zero byte, in git's order.
    pub(crate) async fn target_listing(&self) -> Result<Vec<u8>, SnapshotError> {
        self.listing_of(&self.target_tree).await
    }

    async fn listing_of(&self, tree: &str) -> Result<Vec<u8>, SnapshotError> {
        git(
            &self.git.repo,
            &self.git.objects,
            None,
            &["ls-tree", "-r", "-z", "--full-tree", tree],
        )
        .await
    }

    /// Read a changed blob from the same immutable snapshot used by the check.
    pub async fn read_overlay_blob(&self, entry: &Entry, max_bytes: usize) -> Option<Vec<u8>> {
        if !is_oid(&entry.oid) || !matches!(entry.mode.as_str(), "100644" | "100755") {
            return None;
        }
        let size = git(
            &self.git.repo,
            &self.git.objects,
            None,
            &["cat-file", "-s", &entry.oid],
        )
        .await
        .ok()?;
        if text(&size).parse::<usize>().ok()? > max_bytes {
            return None;
        }
        git(
            &self.git.repo,
            &self.git.objects,
            None,
            &["cat-file", "blob", &entry.oid],
        )
        .await
        .ok()
    }

    async fn base_blobs(&self) -> Result<Vec<String>, SnapshotError> {
        let rows = self.listing().await?;
        Ok(rows
            .split(|b| *b == 0)
            .filter_map(|row| {
                // "<mode> blob <oid>\t<path>"
                let head = row.split(|b| *b == b'\t').next()?;
                let head = std::str::from_utf8(head).ok()?;
                let oid = head.split(' ').nth(2)?;
                is_oid(oid).then(|| oid.to_string())
            })
            .collect())
    }

    /// No delta search: the blobs are new, and the time matters more than the bytes.
    async fn pack(&self, oids: &[String]) -> Result<Vec<u8>, SnapshotError> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        git(
            &self.git.repo,
            &self.git.objects,
            Some((oids.join("\n") + "\n").into_bytes()),
            &["pack-objects", "--stdout", "-q", "--window=0"],
        )
        .await
    }
}

/// `data` in pieces of at most [`PIECE_BYTES_MAX`] bytes, for a writer to a
/// service whose messages are limited.
pub fn in_pieces(data: &[u8]) -> std::slice::Chunks<'_, u8> {
    data.chunks(PIECE_BYTES_MAX)
}

trait WriteAll {
    fn write_all_bytes(&mut self, data: &[u8]) -> std::io::Result<()>;
}

impl WriteAll for ZlibEncoder<Vec<u8>> {
    fn write_all_bytes(&mut self, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        self.write_all(data)
    }
}

/// Whether a folder on the way from `repo` to `path` is a link. Git never looks behind one:
/// what is found there is not the repository's file.
fn behind_a_link(repo: &Path, path: &str) -> bool {
    Path::new(path)
        .ancestors()
        .skip(1)
        .filter(|folder| !folder.as_os_str().is_empty())
        .any(|folder| {
            std::fs::symlink_metadata(repo.join(folder)).is_ok_and(|meta| meta.is_symlink())
        })
}

/// One path of `git status --porcelain=v2 -z`.
struct Listed {
    path: String,
    /// What the index has there, which decides how git adds the file. `None`:
    /// the path is not tracked.
    staged: Option<Staged>,
}

/// A tracked path as git has it.
struct Staged {
    /// The mode that git would add the file with. Where the settings say not
    /// to look at the disk for it (`core.fileMode`), it is the index's.
    mode: String,
    /// The mode and the blob in the index; `None` when it has none.
    blob: Option<(String, String)>,
    /// The file here is the one in the index.
    is_here: bool,
}

/// One record of `git status --porcelain=v2 -z`; `None` for what is no path.
fn listed(record: &[u8]) -> Option<Listed> {
    let text = String::from_utf8_lossy(record);
    let (kind, rest) = text.split_once(' ')?;
    // How many fields stand before the path, and which of them say what the
    // index has. In a merge that is our side, as it is for `git add`.
    let (fields, mode, staged_mode, blob) = match kind {
        "?" => {
            let path = rest.to_string();
            return Some(Listed { path, staged: None });
        }
        "1" => (7, 4, 3, 6),
        "u" => (9, 5, 3, 7),
        _ => return None,
    };
    let parts: Vec<&str> = rest.splitn(fields + 1, ' ').collect();
    let path = parts.get(fields)?.to_string();
    let has_one = parts[blob].bytes().any(|digit| digit != b'0');
    Some(Listed {
        path,
        staged: Some(Staged {
            mode: parts[mode].to_string(),
            blob: has_one.then(|| (parts[staged_mode].to_string(), parts[blob].to_string())),
            is_here: kind == "1" && parts[0].ends_with('.'),
        }),
    })
}

/// Whether `folder`, which git takes for a repository of its own, has files that
/// belong to another repository than `repo`. A submodule that was never checked
/// out has none, and is as empty here as it is in the tree.
async fn has_another_repositorys_files(repo: &Path, folder: &Path) -> bool {
    let is_file = |entry: std::io::Result<std::fs::DirEntry>| {
        !entry.is_ok_and(|entry| entry.file_name() == ".git")
    };
    let holds_files = std::fs::read_dir(folder).is_ok_and(|mut entries| entries.any(is_file));
    holds_files && !is_own_worktree(repo, folder).await
}

/// The first submodule with files here, committed or only staged. [`overlay`]
/// has git say nothing of submodules.
async fn submodule_with_files(repo: &Path) -> Result<Option<String>, SnapshotError> {
    let staged = git(repo, &[], None, &["ls-files", "-s", "-z"]).await?;
    for row in staged.split(|byte| *byte == 0) {
        // "160000 <commit> <stage>\t<path>"
        if !row.starts_with(b"160000 ") {
            continue;
        }
        let is_text = std::str::from_utf8(row).is_ok();
        let row = String::from_utf8_lossy(row);
        if let Some((_, path)) = row.split_once('\t') {
            if !is_text {
                return Err(SnapshotError::NameIsNoText(path.to_string()));
            }
            if has_another_repositorys_files(repo, &repo.join(path)).await {
                return Ok(Some(path.to_string()));
            }
        }
    }
    Ok(None)
}

/// Whether `folder` is a worktree of `repo` itself, as agents put theirs in
/// `.claude/worktrees`: another copy of the same project. Its `.git` is a file
/// that names a folder in the repository's own `worktrees`; a submodule's names
/// one in `modules`.
async fn is_own_worktree(repo: &Path, folder: &Path) -> bool {
    let Ok(said) = std::fs::read_to_string(folder.join(".git")) else {
        return false;
    };
    let Some(named) = said.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let Ok(common) = git(repo, &[], None, &["rev-parse", "--git-common-dir"]).await else {
        return false;
    };
    // Either path may be relative, and either may lead through a link.
    let real = |from: &Path, path: &str| std::fs::canonicalize(from.join(path.trim())).ok();
    match (real(folder, named), real(repo, &text(&common))) {
        (Some(named), Some(common)) => named.parent() == Some(common.join("worktrees").as_path()),
        _ => false,
    }
}

/// Whether git takes the mode of a file from the disk (`core.fileMode`).
async fn modes_count(repo: &Path) -> bool {
    let asked = ["config", "--type=bool", "--get", "core.fileMode"];
    // Not set is a yes.
    let said = git(repo, &[], None, &asked).await;
    said.map_or(true, |said| text(&said) != "false")
}

/// Whether some line of a file ends in CRLF.
fn has_crlf(file: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut file = std::fs::File::open(file)?;
    let mut piece = [0u8; 64 * 1024];
    let mut after_cr = false;
    loop {
        let read = file.read(&mut piece)?;
        if read == 0 {
            return Ok(false);
        }
        let piece = &piece[..read];
        if (after_cr && piece[0] == b'\n') || piece.windows(2).any(|pair| pair == b"\r\n") {
            return Ok(true);
        }
        after_cr = piece[read - 1] == b'\r';
    }
}

/// The blobs of tracked files as `git add` makes them: `(path, mode and blob in
/// the index)` in, the new blob by path out. Where the index has lines that end
/// in CRLF, git leaves such ends alone in the changed file as well, whatever the
/// settings say of new files. `hash-object` knows nothing of the index.
async fn added_beside_the_index(
    env: &GitEnv,
    files: &[(String, (String, String))],
) -> Result<HashMap<String, String>, SnapshotError> {
    let scratch = tempfile::tempdir().map_err(|e| SnapshotError::Io(e.to_string()))?;
    let vars = scratch_vars(env, scratch.path());
    let mut staged: Vec<u8> = Vec::new();
    let mut paths: Vec<u8> = Vec::new();
    for (path, (mode, oid)) in files {
        staged.extend_from_slice(format!("{mode} {oid} 0\t{path}\0").as_bytes());
        paths.extend_from_slice(format!("{path}\0").as_bytes());
    }
    let from_a_list = ["update-index", "-z", "--index-info"];
    git(&env.repo, &vars, Some(staged), &from_a_list).await?;
    let from_the_disk = ["update-index", "-z", "--stdin"];
    git(&env.repo, &vars, Some(paths), &from_the_disk).await?;
    let out = git(&env.repo, &vars, None, &["ls-files", "-s", "-z"]).await?;
    let rows = out.split(|byte| *byte == 0).filter_map(|row| {
        // "<mode> <oid> <stage>\t<path>"
        let row = String::from_utf8_lossy(row);
        let (head, path) = row.split_once('\t')?;
        Some((path.to_string(), head.split(' ').nth(1)?.to_string()))
    });
    Ok(rows.collect())
}

/// The work tree against HEAD: changed, added and untracked files (with the
/// ignore rules honoured, and never an install a service makes itself), each
/// with its blob written to the private store, and the deleted paths. Last, the
/// first untracked folder whose files are another repository's.
async fn overlay(
    env: &GitEnv,
    limits: Limits,
) -> Result<(Vec<Entry>, Vec<String>, Vec<Withheld>, Option<String>), SnapshotError> {
    let repo = &env.repo;
    let mut args: Vec<String> = [
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
        "--no-renames",
        "--ignore-submodules=all",
        "--",
        ".",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let excludes = left_to_the_service(repo);
    args.extend(excludes.iter().cloned());
    // Tracked files in those folders still count (a vendored node_modules):
    // with no untracked files, git lists only them, without walking an install.
    // The two questions are asked together.
    let untracked_args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut tracked_cmd_args: Vec<String> = [
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=no",
        "--no-renames",
        "--ignore-submodules=all",
        "--",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    tracked_cmd_args.extend(tracked_specs(&excludes));
    let tracked_args: Vec<&str> = tracked_cmd_args.iter().map(String::as_str).collect();
    let (status, tracked) = tokio::join!(
        git(repo, &[], None, &untracked_args),
        git(repo, &[], None, &tracked_args),
    );
    let status = status?;
    let tracked = tracked?;

    let mut seen = BTreeSet::new();
    let mut changed: Vec<Listed> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    let mut another: Option<String> = None;
    let records = status.split(|b| *b == 0).chain(tracked.split(|b| *b == 0));
    for record in records {
        let Some(one) = listed(record) else { continue };
        if std::str::from_utf8(record).is_err() {
            return Err(SnapshotError::NameIsNoText(one.path));
        }
        if !seen.insert(one.path.clone()) {
            continue;
        }
        use std::io::ErrorKind::{NotADirectory, NotFound};
        let untracked = one.staged.is_none();
        let path = one.path.clone();
        match std::fs::symlink_metadata(repo.join(&path)) {
            // Not there, or its folder is a file now.
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => deletes.push(path),
            Err(e) => return Err(SnapshotError::Io(format!("{path}: {e}"))),
            // Another repository: git lists it as one entry, `lib/`, and none of its files.
            Ok(meta) if meta.is_dir() && untracked => {
                if another.is_none() && has_another_repositorys_files(repo, &repo.join(&path)).await
                {
                    another = Some(path.trim_end_matches('/').to_string());
                }
            }
            // A folder took the place of a tracked file. What is in it is listed by itself.
            Ok(meta) if meta.is_dir() => deletes.push(path),
            // A link took the place of a tracked file's folder, and leads to another file.
            Ok(_) if !untracked && behind_a_link(repo, &path) => deletes.push(path),
            Ok(_) => changed.push(one),
        }
    }
    if changed.len() > limits.files {
        return Err(SnapshotError::TooLarge(format!(
            "{} changed files are over the limit of {}",
            changed.len(),
            limits.files
        )));
    }

    let mut privacy = PrivacyIgnore::new(repo);
    let mut withheld = Vec::new();
    let mut symlinks: Vec<(String, Vec<u8>)> = Vec::new();
    let mut regular: Vec<(String, String)> = Vec::new();
    // Tracked files whose line ends may be left as the index has them.
    let mut with_crlf: Vec<(String, (String, String))> = Vec::new();
    let mut do_modes_count = None;
    let mut entries = Vec::new();
    let mut total: u64 = 0;
    for Listed { path, staged } in changed {
        let full = repo.join(&path);
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| SnapshotError::Io(format!("{path}: {e}")))?;
        if let Some(reason) = privacy.reason(&path) {
            withheld.push(Withheld { path, reason });
            continue;
        }
        // What is staged as it is here has its blob already. Another one could
        // come out of the file when the settings have changed since.
        let staged_as_it_is = staged.as_ref().filter(|staged| staged.is_here);
        let staged_as_it_is = staged_as_it_is.and_then(|staged| staged.blob.clone());
        if meta.file_type().is_symlink() {
            let target =
                std::fs::read_link(&full).map_err(|e| SnapshotError::Io(format!("{path}: {e}")))?;
            let bytes = target.to_string_lossy().as_bytes().to_vec();
            total += bytes.len() as u64;
            match staged_as_it_is {
                Some((mode, oid)) => entries.push(Entry { mode, oid, path }),
                None => symlinks.push((path, bytes)),
            }
            continue;
        }
        if !meta.is_file() {
            return Err(SnapshotError::Io(format!("{path} is not a regular file")));
        }
        if meta.len() > limits.file_bytes {
            return Err(SnapshotError::TooLarge(format!(
                "{path} is {} MB, over the per-file limit",
                meta.len() >> 20
            )));
        }
        if let Some(reason) = secret_reason(&path, &full, meta.len()) {
            withheld.push(Withheld { path, reason });
            continue;
        }
        total += meta.len();
        if let Some((mode, oid)) = staged_as_it_is {
            entries.push(Entry { mode, oid, path });
            continue;
        }
        let mode = match &staged {
            Some(staged) if staged.mode.starts_with("100") => staged.mode.clone(),
            // Where links cannot be made, a tracked one is a file with its target in it.
            Some(staged) if staged.mode == "120000" => {
                let target =
                    std::fs::read(&full).map_err(|e| SnapshotError::Io(format!("{path}: {e}")))?;
                symlinks.push((path, target));
                continue;
            }
            _ => match file_mode(&meta) {
                mode if mode == "100644" => mode,
                mode => {
                    if do_modes_count.is_none() {
                        do_modes_count = Some(modes_count(repo).await);
                    }
                    match do_modes_count {
                        Some(false) => "100644".to_string(),
                        _ => mode,
                    }
                }
            },
        };
        let crlf = || has_crlf(&full).map_err(|e| SnapshotError::Io(format!("{path}: {e}")));
        match staged.and_then(|staged| staged.blob) {
            Some(blob) if blob.0.starts_with("100") && crlf()? => {
                with_crlf.push((path.clone(), blob));
            }
            _ => {}
        }
        regular.push((path, mode));
    }
    if total > limits.total_bytes {
        return Err(SnapshotError::TooLarge(format!(
            "the changed files are {} MB, over the limit",
            total >> 20
        )));
    }

    let as_added = match with_crlf.is_empty() {
        true => HashMap::new(),
        false => added_beside_the_index(env, &with_crlf).await?,
    };
    let (known, regular): (Vec<_>, Vec<_>) = regular
        .into_iter()
        .partition(|(path, _)| as_added.contains_key(path));
    for (path, mode) in known {
        let oid = as_added[&path].clone();
        entries.push(Entry { mode, oid, path });
    }
    for (path, bytes) in symlinks {
        let out = git(
            repo,
            &env.objects,
            Some(bytes),
            &["hash-object", "-w", "--stdin"],
        )
        .await?;
        entries.push(Entry {
            mode: "120000".to_string(),
            oid: text(&out),
            path,
        });
    }
    // A name git cannot list on a line goes through alone.
    let (plain, odd): (Vec<_>, Vec<_>) = regular
        .into_iter()
        .partition(|(path, _)| !path.contains('\n') && !path.starts_with('"'));
    if !plain.is_empty() {
        let list = plain
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let out = git(
            repo,
            &env.objects,
            Some(list.into_bytes()),
            &["hash-object", "-w", "--stdin-paths"],
        )
        .await?;
        let oids: Vec<String> = text(&out).split_whitespace().map(str::to_string).collect();
        if oids.len() != plain.len() {
            return Err(SnapshotError::Git {
                command: "hash-object".to_string(),
                detail: "a wrong count of ids".to_string(),
            });
        }
        for ((path, mode), oid) in plain.into_iter().zip(oids) {
            entries.push(Entry { mode, oid, path });
        }
    }
    for (path, mode) in odd {
        let out = git(
            repo,
            &env.objects,
            None,
            &["hash-object", "-w", "--", &path],
        )
        .await?;
        entries.push(Entry {
            mode,
            oid: text(&out),
            path,
        });
    }
    Ok((entries, deletes, withheld, another))
}

#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> String {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        "100755".to_string()
    } else {
        "100644".to_string()
    }
}

#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> String {
    "100644".to_string()
}

/// The environment for the scratch index in `scratch`.
fn scratch_vars(env: &GitEnv, scratch: &Path) -> Vec<(String, String)> {
    let mut vars = env.objects.clone();
    vars.push((
        "GIT_INDEX_FILE".to_string(),
        scratch.join("index").to_string_lossy().to_string(),
    ));
    vars
}

/// Start the scratch index from the base tree.
async fn prepare_scratch_index(
    env: &GitEnv,
    scratch: &Path,
    base: &str,
) -> Result<(), SnapshotError> {
    git(
        &env.repo,
        &scratch_vars(env, scratch),
        None,
        &["read-tree", base],
    )
    .await?;
    Ok(())
}

/// The base tree plus the changes: the changes go into the scratch index
/// [`prepare_scratch_index`] made, and it is written out as a tree.
async fn finish_target_tree(
    env: &GitEnv,
    scratch: &Path,
    entries: &[Entry],
    deletes: &[String],
) -> Result<String, SnapshotError> {
    let vars = scratch_vars(env, scratch);
    let mut lines: Vec<u8> = Vec::new();
    for entry in entries {
        lines.extend_from_slice(format!("{} {}\t{}", entry.mode, entry.oid, entry.path).as_bytes());
        lines.push(0);
    }
    for path in deletes {
        lines.extend_from_slice(format!("0 {}\t{}", "0".repeat(40), path).as_bytes());
        lines.push(0);
    }
    if !lines.is_empty() {
        git(
            &env.repo,
            &vars,
            Some(lines),
            &["update-index", "-z", "--index-info"],
        )
        .await?;
    }
    let out = git(&env.repo, &vars, None, &["write-tree"]).await?;
    Ok(text(&out))
}

/// Compute the checkout's `target_tree` OID without modifying `.git/index` or
/// `.git/objects`, using the exact same exclusions (`node_modules`, Cargo
/// `target`, `.contextignore`/`.contextstream/ignore`, and credential files) as
/// [`CheckoutSnapshot`]. Returns `None` when `cwd` is outside a git repository,
/// on git failure, and where the files of another repository are in the
/// checkout: a check that passed on this tree somewhere else never saw them, so
/// it proves nothing here.
pub async fn compute_target_tree(cwd: &Path) -> Option<String> {
    let (repo, other_ids) = top_of(cwd).await.ok()?;
    if other_ids {
        return None;
    }
    let (status_res, head_res, submodule) = tokio::join!(
        git(
            &repo,
            &[],
            None,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=all",
            ],
        ),
        git(
            &repo,
            &[],
            None,
            &["rev-parse", "-q", "--verify", "HEAD^{tree}"]
        ),
        submodule_with_files(&repo),
    );
    if submodule.ok()?.is_some() {
        return None;
    }
    let base_tree = match head_res {
        Ok(out) if is_oid(&text(&out)) => text(&out),
        _ => EMPTY_TREE.to_string(),
    };
    // Clean fast-path: no working tree or index changes at all.
    if matches!(&status_res, Ok(bytes) if bytes.is_empty()) {
        return Some(base_tree);
    }

    let real_objects = git(
        &repo,
        &[],
        None,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )
    .await
    .ok()?;
    let real_objects = PathBuf::from(text(&real_objects));
    let temp = tempfile::tempdir().ok()?;
    let private_objects = temp.path().join("objects");
    std::fs::create_dir_all(&private_objects).ok()?;
    let env = GitEnv {
        repo,
        objects: vec![
            (
                "GIT_OBJECT_DIRECTORY".to_string(),
                private_objects.to_string_lossy().to_string(),
            ),
            (
                "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_string(),
                real_objects.to_string_lossy().to_string(),
            ),
        ],
    };
    let relaxed_limits = Limits {
        files: usize::MAX,
        total_bytes: u64::MAX,
        file_bytes: u64::MAX,
    };
    let (prepared, listed) = tokio::join!(
        prepare_scratch_index(&env, temp.path(), &base_tree),
        overlay(&env, relaxed_limits),
    );
    let (entries, deletes, _withheld, another) = listed.ok()?;
    if another.is_some() {
        return None;
    }
    if entries.is_empty() && deletes.is_empty() {
        return Some(base_tree);
    }
    prepared.ok()?;
    finish_target_tree(&env, temp.path(), &entries, &deletes)
        .await
        .ok()
}

#[cfg(test)]
#[path = "checkout_snapshot_tests.rs"]
mod tests;
