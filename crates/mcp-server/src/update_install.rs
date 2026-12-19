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

    #[cfg(unix)]
    fn owned_by_this_user(&self, dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        std::fs::metadata(dir).is_ok_and(|metadata| metadata.uid() == euid)
    }
}

/// `update` installed nothing because the person has to act; the message says
/// what to run. `update` exits with
/// [`mcp_types::config::UPDATE_REFUSED_EXIT_CODE`] for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRefused(pub String);

impl std::fmt::Display for UpdateRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UpdateRefused {}

/// `update` left the copy it was asked to update (the one that ran it, or
/// the one `CONTEXTSTREAM_INSTALL_DIR` names) as it was, while the copy the
/// editor runs reports the release: this update installed it there, or it
/// already did. The message says which copy was left, its version, and what
/// to run ([`left_behind_message`]). `update` exits with
/// [`mcp_types::config::UPDATE_REFUSED_EXIT_CODE`] for it too, as the person
/// has to act for that copy, so a server's auto-update does not run it
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftBehind(pub String);

impl std::fmt::Display for LeftBehind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeftBehind {}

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
    if let Some(dir) = env
        .install_dir_env
        .as_ref()
        .filter(|dir| !dir.is_absolute())
    {
        // Resolved against the folder the update runs in, which for the
        // auto-update is the editor's project: never what was meant.
        let example = env
            .home
            .as_ref()
            .map(|home| home.join(".local").join("bin").display().to_string())
            .unwrap_or_else(|| "/usr/local/bin".to_string());
        return InstallPlan::Refuse {
            dir: Some(dir.clone()),
            message: format!(
                "{INSTALL_DIR_ENV} is {}, which is not an absolute path, so the update installed \
                 nothing and did not use sudo. Set it to an absolute path, such as {example}, \
                 then run the update again.",
                dir.display()
            ),
        };
    }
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
    let owned_by_this_user = exists && !owned_by_root && dirs.owned_by_this_user(&dir);
    if owned_by_root && env.allow_sudo {
        if let Some(sudo) = &env.sudo {
            return InstallPlan::Sudo {
                dir,
                sudo: sudo.clone(),
            };
        }
    }
    let owner = if !exists {
        Owner::Nobody
    } else if owned_by_root {
        Owner::Root
    } else if owned_by_this_user {
        Owner::ThisUser
    } else {
        Owner::AnotherUser
    };
    let message = refusal(env, &dir, owner);
    InstallPlan::Refuse {
        dir: Some(dir),
        message,
    }
}

/// Who a folder the update cannot write belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// It does not exist (and this user cannot create it).
    Nobody,
    Root,
    ThisUser,
    AnotherUser,
}

/// Why an update installed nothing into `dir`, and what to run instead. It
/// never says to run the whole update as root: its editor refresh would then
/// write root's files into this user's home.
fn refusal(env: &UpdateEnvironment, dir: &Path, owner: Owner) -> String {
    let shown = dir.display();
    let named = if env.install_dir_env.is_some() {
        format!("{INSTALL_DIR_ENV} names {shown}")
    } else {
        format!("This contextstream-mcp runs from {shown}")
    };
    let state = match owner {
        Owner::Nobody => "it does not exist and this user cannot create it",
        Owner::Root => "it belongs to root and this user cannot write to it",
        Owner::ThisUser => "it belongs to this user, who cannot write to it",
        Owner::AnotherUser => "it belongs to another user and this user cannot write to it",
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
    let sudo_only_for_root =
        || "--sudo is used only for a folder that belongs to root.".to_string();
    match owner {
        Owner::Root => lines.push(match (&env.sudo, env.allow_sudo) {
            (Some(_), _) => format!("To update the copy there with sudo, run: {update} --sudo"),
            (None, true) => {
                "--sudo was given, but sudo is not available here, so the copy there cannot be \
                 updated from this account."
                    .to_string()
            }
            (None, false) => {
                "sudo is not available here, so the copy there cannot be updated from this \
                 account."
                    .to_string()
            }
        }),
        Owner::ThisUser => {
            if env.allow_sudo {
                lines.push(sudo_only_for_root());
            }
            lines.push(format!(
                "Make it writable (chmod u+w {}), then run the update again.",
                shell_word(dir)
            ));
        }
        Owner::AnotherUser => {
            if env.allow_sudo {
                lines.push(sudo_only_for_root());
            }
            lines.push(format!("Ask the folder's owner to run `{update}`."));
        }
        Owner::Nobody => lines.push(format!("Create {shown}, then run the update again.")),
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

/// The file `update` asks to replace with sudo, when it asks: the plan
/// refused a folder of root's that `--sudo` would have installed into (sudo
/// is on the PATH), `--sudo` was not given, and `can_ask`: standard input and
/// standard error are a terminal and this update is the person's, not one a
/// server started. Without a terminal (an agent, an automatic run) it never
/// asks, and never uses sudo.
pub fn sudo_question(
    env: &UpdateEnvironment,
    dirs: &impl DirAccess,
    plan: &InstallPlan,
    can_ask: bool,
) -> Option<PathBuf> {
    if !can_ask || env.allow_sudo || !matches!(plan, InstallPlan::Refuse { .. }) {
        return None;
    }
    let with_sudo = UpdateEnvironment {
        allow_sudo: true,
        ..env.clone()
    };
    match plan_install(&with_sudo, dirs) {
        InstallPlan::Sudo { dir, .. } => Some(dir.join(binary_name())),
        _ => None,
    }
}

/// The question [`sudo_question`] asks about `target`.
pub fn sudo_question_text(target: &Path) -> String {
    format!("Update {} with sudo? [Y/n] ", target.display())
}

/// Whether `answer` to a `[Y/n]` question is yes: `y`, `yes`, or nothing
/// but Enter. Anything else is no.
pub fn answer_is_yes(answer: &str) -> bool {
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    )
}

/// Ask `question` on `output` and read the answer, one line, from `input`.
/// No answer at all (the input ended, or could not be read) is no.
pub fn ask(
    question: &str,
    input: &mut impl std::io::BufRead,
    output: &mut impl std::io::Write,
) -> bool {
    let _ = write!(output, "{question}");
    let _ = output.flush();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => answer_is_yes(&line),
    }
}

/// The release a version text names, `(1, 0, 63)` of `1.0.63`,
/// `v1.0.63` or `contextstream-mcp 1.0.63`: its first word that is three
/// numbers.
pub fn release_number(text: &str) -> Option<(u64, u64, u64)> {
    text.split_whitespace().find_map(|word| {
        let mut parts = word.trim_start_matches('v').split('.');
        let release = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        parts.next().is_none().then_some(release)
    })
}

/// What `update` does with the copy the editor runs,
/// `~/.contextstream/bin/contextstream-mcp`, besides the copy its plan
/// installs: every hook and the sync bridge run that one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorCopy {
    /// There is no such copy, it is the one the plan installs anyway, or the
    /// release to install is not known.
    NotSeparate,
    /// Install the release into it as well, as this user.
    Install(PathBuf),
    /// It already reports the release.
    Current(PathBuf),
    /// It reports a newer release than the one being installed: kept.
    Newer { path: PathBuf, reports: String },
    /// This user cannot write its folder, and sudo is never used for it.
    NotWritable {
        path: PathBuf,
        reports: Option<String>,
    },
}

/// [`EditorCopy`] for the copy at `editor_copy`, which reports `reports`
/// (its `--version` line, `None` when it reports none), next to `plan`,
/// installing `latest`. A copy that reports no version is installed over: it
/// cannot run a hook as it is.
pub fn plan_editor_copy(
    editor_copy: &Path,
    reports: Option<&str>,
    plan: &InstallPlan,
    latest: &str,
    dirs: &impl DirAccess,
) -> EditorCopy {
    let latest = latest.trim().trim_start_matches('v');
    if latest.is_empty() || !editor_copy.is_file() {
        return EditorCopy::NotSeparate;
    }
    let planned_target = match plan {
        InstallPlan::User { dir } | InstallPlan::Sudo { dir, .. } => Some(dir.join(binary_name())),
        InstallPlan::Refuse { .. } => None,
    };
    if planned_target.is_some_and(|target| canonical(&target) == canonical(editor_copy)) {
        return EditorCopy::NotSeparate;
    }
    let path = editor_copy.to_path_buf();
    if let Some(reported) = reports {
        if reports_version(reported, latest) {
            return EditorCopy::Current(path);
        }
        if let (Some(have), Some(newest)) = (release_number(reported), release_number(latest)) {
            if have > newest {
                return EditorCopy::Newer {
                    path,
                    reports: reported.to_string(),
                };
            }
        }
    }
    let dir = editor_copy.parent().unwrap_or(editor_copy);
    if dirs.writable(dir) {
        EditorCopy::Install(path)
    } else {
        EditorCopy::NotWritable {
            path,
            reports: reports.map(str::to_string),
        }
    }
}

/// What `update` says when its plan refused (`refusal`, as
/// [`plan_install`] said it) and the copy the editor runs, `editor_copy`,
/// reports `latest` now: `updated` when this update installed it there, else
/// it already did. `left` is the copy the plan would have replaced, when its
/// folder is known, which reports `left_reports` (`None` when it reports
/// none, or is not there). The refusal's facts and the commands it names are
/// kept.
pub fn left_behind_message(
    refusal: &str,
    editor_copy: &Path,
    updated: bool,
    latest: &str,
    left: Option<&Path>,
    left_reports: Option<&str>,
) -> String {
    let latest = latest.trim().trim_start_matches('v');
    let mut lines = vec![if updated {
        format!(
            "Updated {} to v{latest}: it is the copy your editor runs.",
            editor_copy.display()
        )
    } else {
        format!(
            "The copy your editor runs, {}, is already v{latest}.",
            editor_copy.display()
        )
    }];
    let mut refusal_lines = refusal.lines();
    if let Some(first) = refusal_lines.next() {
        lines.push(first.replacen("installed nothing", "installed nothing there", 1));
    }
    if let Some(left) = left {
        match left_reports.and_then(|reported| {
            release_number(reported).map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"))
        }) {
            Some(version) => lines.push(format!("{} is still v{version}.", left.display())),
            None if left.exists() => lines.push(format!(
                "{} was left as it is; it reports no version.",
                left.display()
            )),
            None => {}
        }
    }
    lines.extend(refusal_lines.map(str::to_string));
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
/// `checksums.txt` (lines of `<sha256>  <file>`, as the release writes them).
/// It catches a truncated or corrupt download and the wrong file; it is no
/// defence against a release bucket someone else controls.
pub fn verify_release(bytes: &[u8], file_name: &str, checksums: &str) -> anyhow::Result<()> {
    use sha2::Digest;
    let published = checksums.lines().find_map(|line| {
        let (sum, name) = line.split_once("  ")?;
        let sum = sum.trim();
        (name.trim_start_matches('*') == file_name
            && sum.len() == 64
            && sum.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| sum.to_ascii_lowercase())
    });
    let Some(published) = published else {
        anyhow::bail!(
            "The release's checksums.txt has no checksum for {file_name}, so the download was not \
             installed."
        );
    };
    let actual = hex::encode(sha2::Sha256::digest(bytes));
    if actual != published {
        anyhow::bail!(
            "The download of {file_name} does not match the release's checksum (sha256 {actual}, \
             published {published}), so it was not installed. Run the update again."
        );
    }
    Ok(())
}

/// Whether a binary that reports `reported` (`contextstream-mcp 1.0.63`) is
/// the release `expected`; any binary passes when `expected` is empty.
pub fn check_reported_version(reported: &str, expected: &str) -> anyhow::Result<()> {
    if expected.trim().is_empty() || reports_version(reported, expected) {
        return Ok(());
    }
    anyhow::bail!(
        "The downloaded binary reports \"{reported}\", not v{}, so it was not installed.",
        expected.trim().trim_start_matches('v')
    )
}

/// [`install_release`], for a release that must report `expected_version`
/// (when not empty) before it replaces anything.
pub fn install_release_checked(
    plan: &InstallPlan,
    bytes: &[u8],
    expected_version: &str,
) -> anyhow::Result<PathBuf> {
    let accept = |reported: &str| check_reported_version(reported, expected_version);
    match plan {
        InstallPlan::User { dir } => {
            let target = dir.join(binary_name());
            crate::setup::install_binary_bytes_checked(&target, bytes, accept)?;
            Ok(target)
        }
        InstallPlan::Sudo { dir, sudo } => install_with_sudo(dir, sudo, bytes, accept),
        InstallPlan::Refuse { message, .. } => Err(UpdateRefused(message.clone()).into()),
    }
}

/// What `update` says about `--sudo` where there is no sudo.
pub fn sudo_flag_note(windows: bool, allow_sudo: bool) -> Option<&'static str> {
    (windows && allow_sudo).then_some(
        "--sudo has no effect on Windows: the update installs for this user, in \
         %LOCALAPPDATA%\\ContextStream.",
    )
}

/// Install the release `bytes` as `plan` says and return the installed
/// binary's path. It writes only that binary (and its own staging files,
/// which it removes); no other copy is touched.
pub fn install_release(plan: &InstallPlan, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    install_release_checked(plan, bytes, "")
}

/// The name of root's temporary copy beside the binary. One name, so a
/// `--sudo` update that was killed between the copy and the move leaves a
/// file the next one writes over and moves into place.
const SUDO_STAGING_NAME: &str = ".contextstream-mcp.contextstream.sudo-tmp";

/// Stage the release as this user, in a folder only this user can open, and
/// prove it runs and reports the expected version; then have root copy it
/// beside the old binary and move it over it, so the old binary is replaced in
/// one step and never left half written. Each path follows `--`, and no shell
/// reads them. Without a terminal sudo is told not to prompt (`-n`), so it
/// fails instead of waiting for a password nobody can type.
fn install_with_sudo(
    dir: &Path,
    sudo: &Path,
    bytes: &[u8],
    accept: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    use std::io::IsTerminal;

    let mut builder = tempfile::Builder::new();
    builder.prefix("contextstream-update-");
    // Root copies from here: nobody else may be able to swap the checked file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let staging = builder
        .tempdir()
        .context("Could not create a staging folder for the update")?;
    let staged = staging.path().join(binary_name());
    crate::setup::install_binary_bytes_checked(&staged, bytes, accept).with_context(|| {
        format!(
            "Could not stage the release in {}",
            staging.path().display()
        )
    })?;

    let target = dir.join(binary_name());
    let temporary = dir.join(SUDO_STAGING_NAME);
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
                "`{} {}` failed ({status}); the binary in {} was not replaced",
                sudo.display(),
                shown.join(" "),
                dir.display()
            );
        }
        Ok(())
    };
    let end_of_options = OsStr::new("--");
    run(&[
        OsStr::new("install"),
        OsStr::new("-m"),
        OsStr::new("755"),
        end_of_options,
        staged.as_os_str(),
        temporary.as_os_str(),
    ])?;
    if let Err(error) = run(&[
        OsStr::new("mv"),
        OsStr::new("-f"),
        end_of_options,
        temporary.as_os_str(),
        target.as_os_str(),
    ]) {
        let _ = run(&[
            OsStr::new("rm"),
            OsStr::new("-f"),
            end_of_options,
            temporary.as_os_str(),
        ]);
        return Err(error);
    }
    Ok(target)
}

/// The copy the PATH runs, when a server up to 1.0.151 would remove it after
/// its auto-update reports success: under the home folder and not
/// `old_expected` (the one place those servers expected the binary,
/// [`old_servers_expected_path`]), whatever its version.
pub fn path_copy_an_older_server_would_remove(
    env: &UpdateEnvironment,
    old_expected: &Path,
) -> Option<PathBuf> {
    let home = env.home.as_ref()?;
    let first = find_on_path(binary_name(), env.path.as_deref())?;
    (first.starts_with(home) && canonical(&first) != canonical(old_expected)).then_some(first)
}

/// Where servers up to 1.0.151 expected the binary after an update.
pub fn old_servers_expected_path() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join("AppData").join("Local")))
            .map(|local| local.join("ContextStream").join(binary_name()))
            .unwrap_or_else(|| PathBuf::from(binary_name()))
    } else {
        PathBuf::from("/usr/local/bin").join(binary_name())
    }
}

/// `update`, run as the auto-update of a server up to 1.0.151, did not report
/// success because that server would then remove the copy its PATH runs; the
/// message says so and to restart the editor. `update` exits with
/// [`mcp_types::config::UPDATE_LEFT_FOR_RESTART_EXIT_CODE`] for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftForRestart(pub String);

impl std::fmt::Display for LeftForRestart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeftForRestart {}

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
