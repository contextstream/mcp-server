//! Where `contextstream-mcp update` installs a release, whether it may use
//! sudo for that, and what it does about the other copies on the PATH.
//!
//! Each decision takes what it depends on (the running binary, the PATH, the
//! home folder, what this user may do in a folder) as values, so the tests can
//! give it folders of their own.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The variable that names the folder an install or an update writes to.
pub const INSTALL_DIR_ENV: &str = "CONTEXTSTREAM_INSTALL_DIR";

/// The binary's file name on this platform.
pub fn binary_name() -> &'static str {
    if cfg!(windows) {
        "contextstream-mcp.exe"
    } else {
        "contextstream-mcp"
    }
}

/// What an update needs to know about where it runs.
#[derive(Debug, Clone, Default)]
pub struct UpdateEnvironment {
    /// The running binary, with symlinks resolved.
    pub running_exe: Option<PathBuf>,
    /// `CONTEXTSTREAM_INSTALL_DIR`, when it is set and not empty.
    pub install_dir_env: Option<PathBuf>,
    /// Whether `--sudo` was passed.
    pub allow_sudo: bool,
    /// The `sudo` program on the PATH, if there is one.
    pub sudo: Option<PathBuf>,
    /// This user's home folder.
    pub home: Option<PathBuf>,
    /// The PATH.
    pub path: Option<OsString>,
}

impl UpdateEnvironment {
    /// The environment of this process; `allow_sudo` is whether `--sudo` was
    /// passed.
    pub fn current(allow_sudo: bool) -> Self {
        let path = std::env::var_os("PATH");
        Self {
            running_exe: std::env::current_exe()
                .ok()
                .map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe)),
            install_dir_env: std::env::var_os(INSTALL_DIR_ENV)
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
            allow_sudo,
            sudo: find_on_path("sudo", path.as_deref()),
            home: dirs::home_dir(),
            path,
        }
    }
}

/// What this user may do in a folder.
pub trait DirAccess {
    /// Whether `dir` is a folder that exists.
    fn exists(&self, dir: &Path) -> bool;
    /// Whether this user can write files in `dir` (for a folder that does not
    /// exist: whether this user can create it).
    fn writable(&self, dir: &Path) -> bool;
    /// Whether `dir` belongs to root.
    fn owned_by_root(&self, dir: &Path) -> bool;
}

/// The file system as it is.
pub struct RealDirs;

impl DirAccess for RealDirs {
    fn exists(&self, dir: &Path) -> bool {
        dir.is_dir()
    }

    fn writable(&self, dir: &Path) -> bool {
        let existing = dir.ancestors().find(|ancestor| ancestor.is_dir());
        existing.is_some_and(|folder| {
            tempfile::Builder::new()
                .prefix(".contextstream-write-probe-")
                .tempfile_in(folder)
                .is_ok()
        })
    }

    #[cfg(unix)]
    fn owned_by_root(&self, dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir).is_ok_and(|metadata| metadata.uid() == 0)
    }

    #[cfg(not(unix))]
    fn owned_by_root(&self, _dir: &Path) -> bool {
        false
    }
}

/// Where and how an update installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPlan {
    /// Install into `dir` as this user, without sudo.
    User { dir: PathBuf },
    /// Install into `dir`, a folder that belongs to root, through `sudo`,
    /// because `--sudo` was passed.
    Sudo { dir: PathBuf, sudo: PathBuf },
    /// Install nothing: `message` says why, and what to run instead.
    Refuse {
        dir: Option<PathBuf>,
        message: String,
    },
    /// Hand the release to the installer script, with `dir` as its
    /// `CONTEXTSTREAM_INSTALL_DIR` when there is one; without one the script
    /// chooses (its default `/usr/local/bin`, through sudo wherever sudo
    /// works, else `~/.local/bin`).
    Installer { dir: Option<PathBuf> },
}

/// Where an update installs. It runs the installer script, passing the
/// running binary's folder when this user can write it, except a folder under
/// `~/.contextstream`; otherwise the script chooses. An explicit
/// `CONTEXTSTREAM_INSTALL_DIR` is inherited by the script unchanged.
pub fn plan_install(env: &UpdateEnvironment, dirs: &impl DirAccess) -> InstallPlan {
    if env.install_dir_env.is_some() {
        return InstallPlan::Installer { dir: None };
    }
    let dir = env
        .running_exe
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .filter(|dir| {
            !env.home
                .as_ref()
                .is_some_and(|home| dir.starts_with(home.join(".contextstream")))
        })
        .filter(|dir| dirs.writable(dir));
    InstallPlan::Installer { dir }
}

/// Install the release `bytes` as `plan` says and return the installed
/// binary's path.
pub fn install_release(plan: &InstallPlan, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    match plan {
        InstallPlan::User { dir } => {
            let target = dir.join(binary_name());
            crate::setup::install_binary_bytes(&target, bytes)?;
            Ok(target)
        }
        InstallPlan::Refuse { message, .. } => anyhow::bail!("{message}"),
        InstallPlan::Sudo { .. } | InstallPlan::Installer { .. } => {
            anyhow::bail!("the installer script installs this release")
        }
    }
}

/// A copy of the binary on the PATH and the version it reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCopy {
    pub path: PathBuf,
    /// Its `--version` line; `None` when it does not report one.
    pub version: Option<String>,
}

/// The copies of the binary on the PATH after an update.
#[derive(Debug, Clone, Default)]
pub struct PathCheck {
    /// The copy `contextstream-mcp` runs.
    pub first: Option<PathCopy>,
    /// Whether `first` is the copy the update installed.
    pub first_is_installed: bool,
    /// Every other copy on the PATH, in PATH order.
    pub others: Vec<PathCopy>,
}

impl PathCheck {
    /// What the update says about the PATH.
    pub fn report(&self, _installed: &Path, _latest: &str) -> Vec<String> {
        Vec::new()
    }
}

/// After an update, which copies the PATH holds. When the PATH runs another
/// copy that does not report `latest`, and that copy is under the home
/// folder, it is removed as stale.
pub fn check_path_after_install(
    installed: &Path,
    latest: &str,
    env: &UpdateEnvironment,
) -> PathCheck {
    if let Some(resolved) = find_on_path(binary_name(), env.path.as_deref()) {
        let reports_latest = !latest.is_empty()
            && query_version(&resolved).is_some_and(|version| version.contains(latest));
        if canonical(&resolved) != canonical(installed)
            && !reports_latest
            && env
                .home
                .as_ref()
                .is_some_and(|home| resolved.starts_with(home))
        {
            eprintln!(
                "Removing stale binary at '{}' (shadows the updated install)...",
                resolved.display()
            );
            match std::fs::remove_file(&resolved) {
                Ok(()) => eprintln!("Removed stale binary successfully."),
                Err(error) => eprintln!(
                    "Could not remove stale binary at '{}': {}.",
                    resolved.display(),
                    error
                ),
            }
        }
    }
    path_copies(installed, env.path.as_deref())
}

/// The copies on `path`, the first and the others.
fn path_copies(installed: &Path, path: Option<&OsStr>) -> PathCheck {
    let installed = canonical(installed);
    let mut check = PathCheck::default();
    for (index, copy) in copies_on_path(binary_name(), path).into_iter().enumerate() {
        let is_installed = canonical(&copy) == installed;
        let copy = PathCopy {
            version: query_version(&copy),
            path: copy,
        };
        if index == 0 {
            check.first = Some(copy.clone());
            check.first_is_installed = is_installed;
        }
        if !is_installed {
            check.others.push(copy);
        }
    }
    check
}

/// The first copy of `name` on `path`.
pub fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    copies_on_path(name, path).into_iter().next()
}

/// Every executable file named `name` in the folders of `path`, in PATH
/// order, each file once: a folder listed twice, or a link to a file already
/// listed, adds nothing. Relative entries are skipped.
pub fn copies_on_path(name: &str, path: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(path) = path else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    let mut copies = Vec::new();
    for dir in std::env::split_paths(path) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if !is_executable_file(&candidate) {
            continue;
        }
        let real = canonical(&candidate);
        if seen.contains(&real) {
            continue;
        }
        seen.push(real);
        copies.push(candidate);
    }
    copies
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The `--version` line `binary` prints, when it runs and succeeds.
pub fn query_version(binary: &Path) -> Option<String> {
    let output = run_version(binary).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `binary --version`. A file that was just written can briefly be "busy"
/// when another thread forked while it was open for writing, so that is
/// retried for up to a second.
fn run_version(binary: &Path) -> std::io::Result<std::process::Output> {
    let mut retries = 0;
    loop {
        match std::process::Command::new(binary).arg("--version").output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && retries < 40 =>
            {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            other => return other,
        }
    }
}
