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
    /// Whether `dir` belongs to this user.
    fn owned_by_this_user(&self, _dir: &Path) -> bool {
        false
    }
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
    /// Install into `dir`, a folder that belongs to root and that this user
    /// cannot write, through `sudo`: `--sudo` was passed.
    Sudo { dir: PathBuf, sudo: PathBuf },
    /// Install nothing: `message` says why, and what to run instead.
    Refuse {
        dir: Option<PathBuf>,
        message: String,
    },
}

/// Where an update installs, and whether it may use sudo for that.
///
/// The folder is `CONTEXTSTREAM_INSTALL_DIR` when it is set, else the folder
/// the running binary lives in, `~/.contextstream/bin` included. The update
/// installs there as this user when this user can write it (or create it).
/// Otherwise it uses sudo only for a folder that belongs to root, and only
/// when `--sudo` was passed and sudo is on the PATH. In every other case it
/// installs nothing and says what to run.
pub fn plan_install(env: &UpdateEnvironment, dirs: &impl DirAccess) -> InstallPlan {
    let running_dir = env.running_exe.as_deref().and_then(Path::parent);
    let dir = match (&env.install_dir_env, running_dir) {
        (Some(dir), _) => dir.clone(),
        (None, Some(dir)) => dir.to_path_buf(),
        (None, None) => {
            return InstallPlan::Refuse {
                dir: None,
                message: format!(
                    "Could not tell which folder this contextstream-mcp runs from, so the \
                     update installed nothing and did not use sudo. Set {INSTALL_DIR_ENV} to \
                     the folder to install into, then run the update again."
                ),
            }
        }
    };
    if dirs.writable(&dir) {
        return InstallPlan::User { dir };
    }
    let exists = dirs.exists(&dir);
    let owned_by_root = exists && dirs.owned_by_root(&dir);
    if owned_by_root && env.allow_sudo {
        if let Some(sudo) = &env.sudo {
            return InstallPlan::Sudo {
                dir,
                sudo: sudo.clone(),
            };
        }
    }
    let message = refusal(env, &dir, exists, owned_by_root);
    InstallPlan::Refuse {
        dir: Some(dir),
        message,
    }
}

/// Why an update installed nothing into `dir`, and what to run instead.
fn refusal(env: &UpdateEnvironment, dir: &Path, exists: bool, owned_by_root: bool) -> String {
    let shown = dir.display();
    let named = if env.install_dir_env.is_some() {
        format!("{INSTALL_DIR_ENV} names {shown}")
    } else {
        format!("This contextstream-mcp runs from {shown}")
    };
    let state = if !exists {
        "it does not exist and this user cannot create it"
    } else if owned_by_root {
        "it belongs to root and this user cannot write to it"
    } else {
        "it belongs to another user and this user cannot write to it"
    };
    let update = format!(
        "{} update",
        env.running_exe
            .as_deref()
            .map(shell_word)
            .unwrap_or_else(|| "contextstream-mcp".to_string())
    );
    let mut lines = vec![format!(
        "{named}, but {state}, so the update installed nothing and did not use sudo."
    )];
    if owned_by_root {
        lines.push(match (&env.sudo, env.allow_sudo) {
            (Some(_), _) => format!("To update the copy there with sudo, run: {update} --sudo"),
            (None, true) => format!(
                "--sudo was given, but sudo is not available here: run `{update}` as root to \
                 update the copy there."
            ),
            (None, false) => format!(
                "sudo is not available here: run `{update}` as root to update the copy there."
            ),
        });
    } else if exists {
        if env.allow_sudo {
            lines.push("--sudo is used only for a folder that belongs to root.".to_string());
        }
        lines.push(format!("Ask the folder's owner to run `{update}`."));
    } else {
        lines.push(format!("Create {shown}, then run the update again."));
    }
    lines.push(match env.home.as_ref() {
        Some(home) => {
            let own = home.join(".local").join("bin");
            format!(
                "Or install a copy for this user only: {INSTALL_DIR_ENV}={} {update}, and put {} \
                 first on your PATH.",
                shell_word(&own),
                own.display()
            )
        }
        None => format!("Or set {INSTALL_DIR_ENV} to a folder you can write to."),
    });
    lines.join("\n")
}

/// `path` as one shell word: quoted when it holds anything but plain path
/// characters.
fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%=,".contains(c));
    if plain {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Check the release `bytes` of `file_name` against the release's
/// `checksums.txt`. Not checked yet: every download is accepted.
pub fn verify_release(_bytes: &[u8], _file_name: &str, _checksums: &str) -> anyhow::Result<()> {
    Ok(())
}

/// [`install_release`], for a release that should report `expected_version`.
/// The version is not checked yet.
pub fn install_release_checked(
    plan: &InstallPlan,
    bytes: &[u8],
    _expected_version: &str,
) -> anyhow::Result<PathBuf> {
    install_release(plan, bytes)
}

/// What `update` says about `--sudo` on a platform that has no sudo. Nothing
/// yet.
pub fn sudo_flag_note(_windows: bool, _allow_sudo: bool) -> Option<&'static str> {
    None
}

/// Install the release `bytes` as `plan` says and return the installed
/// binary's path. It writes only that binary (and its own staging files,
/// which it removes); no other copy is touched.
pub fn install_release(plan: &InstallPlan, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    match plan {
        InstallPlan::User { dir } => {
            let target = dir.join(binary_name());
            crate::setup::install_binary_bytes(&target, bytes)?;
            Ok(target)
        }
        InstallPlan::Sudo { dir, sudo } => install_with_sudo(dir, sudo, bytes),
        InstallPlan::Refuse { message, .. } => anyhow::bail!("{message}"),
    }
}

/// Stage the release as this user and prove it runs, then copy it into `dir`
/// and move it over the old binary through `sudo`, so the old binary is
/// replaced in one step and never left half written. Without a terminal sudo
/// is told not to prompt (`-n`), so it fails instead of waiting for a
/// password nobody can type.
fn install_with_sudo(dir: &Path, sudo: &Path, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    use std::io::IsTerminal;

    let staging = tempfile::Builder::new()
        .prefix("contextstream-update-")
        .tempdir()
        .context("Could not create a staging folder for the update")?;
    let staged = staging.path().join(binary_name());
    crate::setup::install_binary_bytes(&staged, bytes).with_context(|| {
        format!(
            "Could not stage the release in {}",
            staging.path().display()
        )
    })?;

    let target = dir.join(binary_name());
    let temporary = dir.join(format!(
        ".{}.contextstream.tmp.{}",
        binary_name(),
        std::process::id()
    ));
    let prompt = std::io::stdin().is_terminal();
    let run = |args: &[&OsStr]| -> anyhow::Result<()> {
        let mut command = std::process::Command::new(sudo);
        if !prompt {
            command.arg("-n");
        }
        command.args(args);
        let status = retrying_busy(|| command.status())
            .with_context(|| format!("Could not run {}", sudo.display()))?;
        if !status.success() {
            let shown: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
            anyhow::bail!(
                "`{} {}` failed ({status}); nothing in {} was changed by this update",
                sudo.display(),
                shown.join(" "),
                dir.display()
            );
        }
        Ok(())
    };
    run(&[
        OsStr::new("install"),
        OsStr::new("-m"),
        OsStr::new("755"),
        staged.as_os_str(),
        temporary.as_os_str(),
    ])?;
    if let Err(error) = run(&[
        OsStr::new("mv"),
        OsStr::new("-f"),
        temporary.as_os_str(),
        target.as_os_str(),
    ]) {
        let _ = run(&[OsStr::new("rm"), OsStr::new("-f"), temporary.as_os_str()]);
        return Err(error);
    }
    Ok(target)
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
    /// Whether `first` is another copy that reports the version just installed.
    pub first_reports_latest: bool,
    /// Every other copy on the PATH, in PATH order. The update changed none of
    /// them.
    pub others: Vec<PathCopy>,
}

impl PathCheck {
    /// What the update says about the PATH: nothing when the PATH runs the
    /// copy it installed and holds no other.
    pub fn report(&self, installed: &Path, latest: &str) -> Vec<String> {
        let dir = installed.parent().unwrap_or(installed);
        let mut lines = Vec::new();
        match &self.first {
            None => lines.push(format!(
                "contextstream-mcp is not on your PATH: put {} first on your PATH.",
                dir.display()
            )),
            Some(_) if self.first_is_installed => {}
            Some(first) if self.first_reports_latest => lines.push(format!(
                "Your PATH runs another copy of v{latest}: {}.",
                first.path.display()
            )),
            Some(first) => lines.push(format!(
                "Your PATH runs {} ({}) before the update at {}: put {} first on your PATH, or \
                 remove that copy yourself.",
                first.path.display(),
                describe(first),
                installed.display(),
                dir.display()
            )),
        }
        if !self.others.is_empty() {
            lines.push(
                "Other copies of contextstream-mcp on your PATH were left as they are:".to_string(),
            );
            for copy in &self.others {
                lines.push(format!("  {} ({})", copy.path.display(), describe(copy)));
            }
        }
        lines
    }
}

fn describe(copy: &PathCopy) -> &str {
    copy.version.as_deref().unwrap_or("it reports no version")
}

/// Whether a `--version` line (`contextstream-mcp 1.0.63`) names exactly
/// `version`.
pub fn reports_version(reported: &str, version: &str) -> bool {
    let version = version.trim().trim_start_matches('v');
    !version.is_empty()
        && reported
            .split_whitespace()
            .any(|token| token.trim_start_matches('v') == version)
}

/// After an update, the copies of the binary on the PATH: the one the PATH
/// runs and every other one. It only looks: a copy the update did not install
/// is never removed or changed, whatever its version.
pub fn check_path_after_install(
    installed: &Path,
    latest: &str,
    env: &UpdateEnvironment,
) -> PathCheck {
    let mut check = path_copies(installed, env.path.as_deref());
    check.first_reports_latest = !check.first_is_installed
        && check
            .first
            .as_ref()
            .and_then(|first| first.version.as_deref())
            .is_some_and(|version| reports_version(version, latest));
    check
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
    let output =
        retrying_busy(|| std::process::Command::new(binary).arg("--version").output()).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a program, retrying for up to a second while it is "busy": a file that
/// was just written can be, briefly, when another thread forked while it was
/// open for writing.
fn retrying_busy<T>(mut run: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut retries = 0;
    loop {
        match run() {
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
