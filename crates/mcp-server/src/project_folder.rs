//! What is not one project, and what looks like one: one list of names and
//! one set of rules for everything that decides by itself about a folder.
//! Setup uses them for the folder it runs in and for what its summary says
//! (`crate::setup::where_on`), and the first session in a folder for the
//! automatic link and the one offer (`crate::first_session`).
//!
//! - A **broad folder** holds a person's files or other folders rather than
//!   one project ([`broad_folder`]): the filesystem root, a home folder (the
//!   person's, or one whose `.contextstream` holds ContextStream's account
//!   data), a folder that holds the home folder (`/home`), a temporary
//!   folder itself (`/tmp`, `/var/tmp`, `$TMPDIR`, `/dev/shm`), and
//!   Downloads, Desktop and Documents themselves, also where the person
//!   moved them. A folder inside one of them may be a project.
//! - A **generic name** says nothing of a project: `work`, `tmp`, `src`
//!   ([`generic_folder_name`]).
//! - A folder **looks like a project** when it is in a Git checkout below
//!   every broad folder, or holds a package manifest or build file, and is
//!   neither broad nor generically named ([`looks_like_a_project`]).
//!
//! The rules for home folders and for names are ContextCode's
//! (`internal/contextstream/scope_home.go` and `generic_folder.go`), kept
//! the same here.

use mcp_session::active::ActiveContext;
use std::path::{Path, PathBuf};

/// The files only ContextStream's account data folder (`~/.contextstream`)
/// holds. A repository's `.contextstream` holds its link (`config.json`),
/// its ignore list and the record of its uploads. ContextCode's list
/// (`accountDataFiles`).
pub const ACCOUNT_DATA_FILES: &[&str] = &[
    "credentials.json",
    "device-binding.json",
    "mappings.json",
    "account-scopes.json",
    "index-status.txt",
    "hook-failure-counts.json",
];

/// The folder names that do not name a project: ContextCode's list
/// (`genericFolderNames`).
pub const GENERIC_FOLDER_NAMES: &[&str] = &[
    "work",
    "workdir",
    "workspace",
    "workspaces",
    "worktree",
    "app",
    "apps",
    "src",
    "source",
    "code",
    "project",
    "projects",
    "repo",
    "repos",
    "repository",
    "tmp",
    "temp",
    "test",
    "tests",
    "demo",
    "example",
    "examples",
    "sandbox",
    "scratch",
    "playground",
    "dev",
    "new",
    "untitled",
    "starter",
    "main",
    "home",
    "out",
    "build",
    "dist",
    "folder",
    "dir",
];

/// The files that make a folder a project of some kind: package manifests
/// and build files.
pub const MANIFESTS: &[&str] = &[
    "package.json",
    "Cargo.toml",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "Gemfile",
    "composer.json",
    "mix.exs",
    "deno.json",
    "deno.jsonc",
    "pubspec.yaml",
    "Package.swift",
    "CMakeLists.txt",
    "build.sbt",
    "project.clj",
    "deps.edn",
    "stack.yaml",
    "dune-project",
    "flake.nix",
    "build.zig",
    "Makefile",
    "meson.build",
];

/// The extensions of manifests named after their project (.NET projects
/// and solutions, Cabal, gemspecs, Nimble).
pub const MANIFEST_EXTENSIONS: &[&str] = &[
    "csproj", "fsproj", "vbproj", "sln", "cabal", "gemspec", "nimble",
];

/// The temporary folders of every system, themselves.
const TEMPORARY_FOLDERS: &[&str] = &[
    "/tmp",
    "/var/tmp",
    "/private/tmp",
    "/private/var/tmp",
    "/dev/shm",
];

/// The person's folders of files, in the home folder.
const PERSONAL_FOLDERS: &[&str] = &["Downloads", "Desktop", "Documents"];

/// `path` with its links followed, else as it is.
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Where the broad folders are on this machine, canonical.
#[derive(Clone, Debug, Default)]
pub struct Places {
    pub home: Option<PathBuf>,
    pub temporary: Vec<PathBuf>,
    pub personal: Vec<PathBuf>,
}

impl Places {
    /// The folders for `context`'s home folder and this process.
    pub fn of(context: &ActiveContext) -> Self {
        let home = context.home.as_deref().map(canonical);
        let mut temporary = vec![std::env::temp_dir()];
        for name in ["TMPDIR", "TMP", "TEMP"] {
            if let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) {
                temporary.push(PathBuf::from(value));
            }
        }
        temporary.extend(TEMPORARY_FOLDERS.iter().map(PathBuf::from));
        let mut personal: Vec<PathBuf> = home
            .iter()
            .flat_map(|home| PERSONAL_FOLDERS.iter().map(move |name| home.join(name)))
            .collect();
        // Where the person moved them (XDG user folders, Windows known
        // folders). A unit test reads none of the machine's.
        if !cfg!(test) {
            personal.extend(
                [
                    dirs::download_dir(),
                    dirs::desktop_dir(),
                    dirs::document_dir(),
                ]
                .into_iter()
                .flatten(),
            );
        }
        Self {
            home,
            temporary: temporary.iter().map(|path| canonical(path)).collect(),
            personal: personal.iter().map(|path| canonical(path)).collect(),
        }
    }

    /// The folders for this process's home folder.
    pub fn of_process() -> Self {
        Self::of(&ActiveContext::from_process())
    }
}

/// Whether two canonical paths are one folder (`sameScopePath`).
fn same_folder(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(left), Ok(right)) = (std::fs::metadata(left), std::fs::metadata(right)) {
            return left.dev() == right.dev() && left.ino() == right.ino();
        }
    }
    false
}

/// Whether `dir/.contextstream` is ContextStream's account data folder
/// (`holdsAccountData`).
pub fn holds_account_data(dir: &Path) -> bool {
    let data = dir.join(".contextstream");
    if !std::fs::metadata(&data).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    ACCOUNT_DATA_FILES
        .iter()
        .any(|name| std::fs::symlink_metadata(data.join(name)).is_ok())
}

/// Whether `parent` holds `child`, or is it (`scopePathContains`).
fn holds(parent: &Path, child: &Path) -> bool {
    same_folder(parent, child) || child.starts_with(parent)
}

/// Why a folder holds a person's files or other folders rather than one
/// project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broad {
    /// The person's home folder, or a folder whose `.contextstream` is
    /// ContextStream's account data folder (another account's home).
    HomeFolder,
    /// The filesystem root, or a folder that holds the home folder (`/home`).
    HoldsHomeFolder,
    /// A temporary folder itself (`/tmp`, `/var/tmp`, `$TMPDIR`).
    Temporary,
    /// Downloads, Desktop or Documents itself.
    PersonalFolder,
}

/// Why the folder `root` (canonical) is a broad folder, by `places`. `None`:
/// it is not one.
pub fn broad_folder(root: &Path, places: &Places) -> Option<Broad> {
    let home = places.home.as_deref();
    if home.is_some_and(|home| same_folder(root, home)) || holds_account_data(root) {
        return Some(Broad::HomeFolder);
    }
    if root.parent().is_none() || home.is_some_and(|home| holds(root, home)) {
        return Some(Broad::HoldsHomeFolder);
    }
    if places
        .temporary
        .iter()
        .any(|folder| same_folder(root, folder))
    {
        return Some(Broad::Temporary);
    }
    if places
        .personal
        .iter()
        .any(|folder| same_folder(root, folder))
    {
        return Some(Broad::PersonalFolder);
    }
    None
}

/// The last element of a path after Go's `filepath.Clean`: `.` for an empty
/// path, `/` for a root.
fn base_after_clean(path: &str) -> String {
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let rooted = path.starts_with(separators);
    let mut elements: Vec<&str> = Vec::new();
    for element in path.split(separators) {
        match element {
            "" | "." => {}
            ".." => {
                if elements.last().is_some_and(|last| *last != "..") {
                    elements.pop();
                } else if !rooted {
                    elements.push("..");
                }
            }
            element => elements.push(element),
        }
    }
    match elements.last() {
        Some(last) => (*last).to_string(),
        None if rooted => "/".to_string(),
        None => ".".to_string(),
    }
}

/// Whether a folder's name says nothing of a project ("work", "app",
/// "src"): ContextCode's `GenericFolderName`, given a name or a whole path.
/// The last name, lower case, trimmed of `-_. `; a root is no project's
/// name either, nor a name of those characters only.
pub fn generic_folder_name<S: AsRef<std::ffi::OsStr> + ?Sized>(name: &S) -> bool {
    let name = name.as_ref().to_string_lossy();
    let base = base_after_clean(name.trim()).trim().to_lowercase();
    if base.is_empty() || base == "." || base == "/" || base == "\\" {
        return true;
    }
    let base = base.trim_matches(|c| matches!(c, '-' | '_' | '.' | ' '));
    base.is_empty() || GENERIC_FOLDER_NAMES.contains(&base)
}

/// Whether `dir` holds a package manifest or build file.
fn has_manifest(dir: &Path) -> bool {
    if MANIFESTS.iter().any(|name| dir.join(name).is_file()) {
        return true;
    }
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            path.is_file()
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| MANIFEST_EXTENSIONS.contains(&extension))
        })
    })
}

/// Whether `dir` is inside a Git checkout: a `.git` folder or file in it or
/// in a folder above it, below every [`broad_folder`]. A home folder kept in
/// Git is no checkout of the folders under it, nor is a `.git` that leads
/// nowhere.
fn in_git_checkout(dir: &Path, places: &Places) -> bool {
    for folder in dir.ancestors() {
        if broad_folder(folder, places).is_some() {
            return false;
        }
        if folder.join(".git").exists() {
            return true;
        }
    }
    false
}

/// Whether the folder `dir` (canonical) looks like a project: in a Git
/// checkout or holding a package manifest, and neither a [`broad_folder`]
/// nor a folder whose name says nothing of a project
/// ([`generic_folder_name`]).
pub fn looks_like_a_project(dir: &Path, places: &Places) -> bool {
    broad_folder(dir, places).is_none()
        && !generic_folder_name(dir)
        && (in_git_checkout(dir, places) || has_manifest(dir))
}
