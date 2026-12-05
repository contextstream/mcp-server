//! More checks of `contextstream-mcp update`'s install: the folder the release
//! is staged in before sudo copies it, what sudo is given, a link at the
//! target, folders judged by the file system itself, and the exact command the
//! background auto-update runs.
//!
//! As in update_install_dir.rs, every folder a test writes is a temporary
//! folder of its own, `sudo` is a script of the test's own, and no test reads,
//! writes or runs anything in /usr/local/bin. Tests that need a real folder
//! that belongs to root use `/`, which they only describe or inspect; they are
//! skipped when the test runs as root, where `/` is writable.
#![cfg(unix)]

use mcp_server::update_install::{
    install_release, plan_install, DirAccess, InstallPlan, RealDirs, UpdateEnvironment,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BINARY: &str = "contextstream-mcp";

fn script(path: &Path, body: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    std::fs::write(path, body).expect("script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path.to_path_buf()
}

fn release(version: &str) -> String {
    format!("#!/bin/sh\necho '{BINARY} {version}'\n")
}

fn copy(path: &Path, version: &str) -> PathBuf {
    script(path, &release(version))
}

fn version(path: &Path) -> String {
    let mut retries = 0;
    let output = loop {
        match Command::new(path).arg("--version").output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && retries < 40 =>
            {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            other => break other.expect("runs"),
        }
    };
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A `sudo` of the test's own: it logs each call, then runs it as this user.
/// For `install`, it also logs the permissions of the folder that holds the
/// file it copies (the second-to-last argument).
fn fake_sudo(dir: &Path, log: &Path) -> PathBuf {
    script(
        &dir.join("sudo"),
        &format!(
            r#"#!/bin/sh
if [ "$1" = "-n" ]; then shift; fi
if [ "$1" = "install" ]; then
  n=$(($# - 1))
  eval "src=\${{$n}}"
  printf 'staging %s\n' "$(ls -ld "$(dirname "$src")" | cut -c1-10)" >> '{log}'
fi
printf 'call %s\n' "$*" >> '{log}'
exec "$@"
"#,
            log = log.display()
        ),
    )
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("folder")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// Folders a test describes as root's: they exist, belong to root, and this
/// user cannot write them. Every other folder is what the file system says.
struct RootOwned(Vec<PathBuf>);

impl DirAccess for RootOwned {
    fn exists(&self, dir: &Path) -> bool {
        self.0.iter().any(|d| d == dir) || RealDirs.exists(dir)
    }
    fn writable(&self, dir: &Path) -> bool {
        !self.0.iter().any(|d| d == dir) && RealDirs.writable(dir)
    }
    fn owned_by_root(&self, dir: &Path) -> bool {
        self.0.iter().any(|d| d == dir)
    }
}

fn environment(running_exe: &Path, home: &Path) -> UpdateEnvironment {
    UpdateEnvironment {
        running_exe: Some(running_exe.to_path_buf()),
        home: Some(home.to_path_buf()),
        ..UpdateEnvironment::default()
    }
}

/// Whether `/` is a folder of root's that this user cannot write: the case
/// the tests on real folders need. False when the tests run as root.
fn root_folder_is_out_of_reach() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    euid != 0 && RealDirs.owned_by_root(Path::new("/"))
}

#[test]
fn the_folder_the_release_is_staged_in_for_sudo_is_this_users_alone() {
    // `update --sudo` stages the release as this user, checks it runs, then
    // has root copy it from there into the root-owned folder. If anyone else
    // can write the staging folder, they can swap the checked file for their
    // own before root copies it. The folder must be private (0700) whatever
    // the umask, as the old updater made its script's staging folder.
    let root = tempfile::tempdir().expect("root");
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let sudo = fake_sudo(&root.path().join("sudo-bin"), &log);
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(sudo.clone());
    env.allow_sudo = true;
    let plan = plan_install(&env, &RootOwned(vec![stand_in.clone()]));
    assert_eq!(
        plan,
        InstallPlan::Sudo {
            dir: stand_in.clone(),
            sudo
        }
    );

    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));

    let lines = log_lines(&log);
    let staging = lines
        .iter()
        .find_map(|line| line.strip_prefix("staging "))
        .unwrap_or_else(|| panic!("sudo was never asked to install: {lines:?}"));
    assert_eq!(
        staging, "drwx------",
        "the folder root copies the release from must be this user's alone; it was {staging} \
         (with a group- or world-writable umask another user could swap the checked binary \
         before root copies it)"
    );
}

#[test]
fn sudo_gets_each_path_as_one_argument_and_no_shell_reads_it() {
    let root = tempfile::tempdir().expect("root");
    let odd = "odd dir; $(printf x) `printf y` 'q' \"z\"";
    let stand_in = root.path().join(odd).join("bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let sudo = fake_sudo(&root.path().join("sudo-bin"), &log);
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(sudo);
    env.allow_sudo = true;
    let plan = plan_install(&env, &RootOwned(vec![stand_in.clone()]));
    assert!(matches!(plan, InstallPlan::Sudo { .. }), "{plan:?}");

    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");

    assert_eq!(installed, stand_in.join(BINARY));
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    assert_eq!(entries(&stand_in), vec![BINARY.to_string()]);
    // Nothing was written anywhere a shell's reading of the name would point.
    assert_eq!(
        entries(root.path()),
        vec![
            odd.to_string(),
            "sudo-bin".to_string(),
            "sudo.log".to_string()
        ]
    );
    let calls: Vec<_> = log_lines(&log)
        .into_iter()
        .filter(|line| line.starts_with("call "))
        .collect();
    assert_eq!(calls.len(), 2, "install, then mv: {calls:?}");
    assert!(calls[0].starts_with("call install -m 755 "), "{calls:?}");
    assert!(calls[1].starts_with("call mv -f "), "{calls:?}");
    assert!(calls.iter().all(|call| call.contains(odd)), "{calls:?}");
}

#[test]
fn a_release_that_does_not_run_never_reaches_sudo() {
    let root = tempfile::tempdir().expect("root");
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    env.allow_sudo = true;
    let plan = plan_install(&env, &RootOwned(vec![stand_in.clone()]));

    let error = install_release(&plan, b"#!/bin/sh\nexit 1\n").expect_err("a broken release");

    assert!(
        log_lines(&log).is_empty(),
        "sudo ran for a release that failed its check ({error:#}): {:?}",
        log_lines(&log)
    );
    assert_eq!(version(&running), format!("{BINARY} 1.0.0"));
    assert_eq!(entries(&stand_in), vec![BINARY.to_string()]);
}

#[test]
fn a_link_at_the_target_is_replaced_and_never_written_through() {
    let root = tempfile::tempdir().expect("root");
    let running = copy(
        &root.path().join("home/.contextstream/bin").join(BINARY),
        "1.0.0",
    );

    // As this user: CONTEXTSTREAM_INSTALL_DIR names a folder whose binary is a
    // link to a copy somewhere else.
    let elsewhere = copy(&root.path().join("elsewhere").join(BINARY), "1.0.0");
    let linked = root.path().join("linked/bin");
    std::fs::create_dir_all(&linked).expect("folder");
    std::os::unix::fs::symlink(&elsewhere, linked.join(BINARY)).expect("link");
    let mut env = environment(&running, &root.path().join("home"));
    env.install_dir_env = Some(linked.clone());
    let plan = plan_install(&env, &RealDirs);
    assert_eq!(
        plan,
        InstallPlan::User {
            dir: linked.clone()
        }
    );
    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");
    assert!(std::fs::symlink_metadata(&installed)
        .expect("installed")
        .file_type()
        .is_file());
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    assert_eq!(version(&elsewhere), format!("{BINARY} 1.0.0"));

    // Through sudo, the same.
    let elsewhere = copy(&root.path().join("elsewhere-2").join(BINARY), "1.0.0");
    let stand_in = root.path().join("usr/local/bin");
    std::fs::create_dir_all(&stand_in).expect("folder");
    std::os::unix::fs::symlink(&elsewhere, stand_in.join(BINARY)).expect("link");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &root.path().join("home"));
    env.install_dir_env = Some(stand_in.clone());
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    env.allow_sudo = true;
    let plan = plan_install(&env, &RootOwned(vec![stand_in.clone()]));
    assert!(matches!(plan, InstallPlan::Sudo { .. }), "{plan:?}");
    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");
    assert!(std::fs::symlink_metadata(&installed)
        .expect("installed")
        .file_type()
        .is_file());
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    assert_eq!(version(&elsewhere), format!("{BINARY} 1.0.0"));
}

#[test]
fn real_folders_are_judged_by_their_owner() {
    if !root_folder_is_out_of_reach() {
        eprintln!("skipped: runs as root, or / does not belong to root here");
        return;
    }
    let root = tempfile::tempdir().expect("root");
    let running = copy(
        &root.path().join("home/.contextstream/bin").join(BINARY),
        "1.0.0",
    );
    let log = root.path().join("sudo.log");
    let sudo = fake_sudo(&root.path().join("sudo-bin"), &log);

    // `/` belongs to root and this user cannot write it: refused without
    // --sudo, sudo with it. Only planned here; nothing is installed.
    let slash = PathBuf::from("/");
    assert!(RealDirs.exists(&slash));
    assert!(!RealDirs.writable(&slash));
    let mut env = environment(&running, &root.path().join("home"));
    env.install_dir_env = Some(slash.clone());
    env.sudo = Some(sudo.clone());
    match plan_install(&env, &RealDirs) {
        InstallPlan::Refuse { dir, message } => {
            assert_eq!(dir.as_deref(), Some(slash.as_path()));
            assert!(message.contains("update --sudo"), "{message}");
        }
        other => panic!("without --sudo a root-owned folder is refused, got {other:?}"),
    }
    env.allow_sudo = true;
    assert_eq!(
        plan_install(&env, &RealDirs),
        InstallPlan::Sudo {
            dir: slash,
            sudo: sudo.clone()
        }
    );

    // A folder of this user's own that this user cannot write is not root's:
    // never sudo, even with --sudo.
    let read_only = root.path().join("read-only");
    std::fs::create_dir_all(&read_only).expect("folder");
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    assert!(!RealDirs.owned_by_root(&read_only));
    env.install_dir_env = Some(read_only.clone());
    let plan = plan_install(&env, &RealDirs);
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    match plan {
        InstallPlan::Refuse { message, .. } => {
            assert!(!message.contains("update --sudo"), "{message}")
        }
        other => panic!("an unwritable folder of this user's is refused, got {other:?}"),
    }

    // A folder that does not exist and cannot be created: never sudo, even
    // with --sudo (the old installer script made it with `sudo mkdir -p`).
    let missing = PathBuf::from(format!(
        "/contextstream-update-review-missing-{}/bin",
        std::process::id()
    ));
    env.install_dir_env = Some(missing.clone());
    match plan_install(&env, &RealDirs) {
        InstallPlan::Refuse { message, .. } => {
            assert!(message.contains("does not exist"), "{message}")
        }
        other => panic!("a folder this user cannot create is refused, got {other:?}"),
    }
    assert!(!missing.exists());
    assert!(log_lines(&log).is_empty(), "{:?}", log_lines(&log));
}

#[test]
fn the_update_the_auto_update_runs_never_uses_sudo_for_a_root_owned_folder() {
    // The background auto-update runs `contextstream-mcp update --force` with
    // no terminal. Run that binary the same way, pointed at a folder of
    // root's (`/`, through CONTEXTSTREAM_INSTALL_DIR), with a `sudo` of the
    // test's own first on the PATH that only logs and fails. The update must
    // refuse before it downloads anything, never call sudo, and say what to
    // run. Its release server is behind a proxy that does not answer, so the
    // test needs no network: `--force` goes on without the version.
    if !root_folder_is_out_of_reach() {
        eprintln!("skipped: runs as root, or / does not belong to root here");
        return;
    }
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let tmp = root.path().join("tmp");
    for dir in [&home, &tmp] {
        std::fs::create_dir_all(dir).expect("folder");
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let log = root.path().join("sudo.log");
    let sudo_bin = root.path().join("sudo-bin");
    script(
        &sudo_bin.join("sudo"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
            log.display()
        ),
    );
    let path = std::env::join_paths([sudo_bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
        .expect("PATH");
    let dead_proxy = "http://127.0.0.1:9";

    let output = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["update", "--force"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", &path)
        .env("TMPDIR", &tmp)
        .env("CONTEXTSTREAM_INSTALL_DIR", "/")
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("NO_COLOR", "1")
        .env("HTTPS_PROXY", dead_proxy)
        .env("https_proxy", dead_proxy)
        .env("ALL_PROXY", dead_proxy)
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // What the background auto-update keeps of this failure: it logs only the
    // first 200 characters of stderr (session.rs, `start_auto_update`). Shown
    // with --nocapture; not asserted, since that limit is the auto-update's.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let preview: String = stderr.chars().take(200).collect();
    eprintln!(
        "exit {:?}; the auto-update would log {} of {} characters: {preview:?}",
        output.status.code(),
        preview.chars().count(),
        stderr.chars().count()
    );

    assert!(!output.status.success(), "{text}");
    assert!(text.contains("did not use sudo"), "{text}");
    assert!(text.contains("update --sudo"), "{text}");
    assert!(
        !text.contains("Downloading"),
        "refused only after a download: {text}"
    );
    assert!(
        log_lines(&log).is_empty(),
        "sudo was called: {:?}",
        log_lines(&log)
    );
    assert!(!Path::new("/contextstream-mcp").exists());
}

#[test]
#[ignore = "downloads the published release (about 45 MB); run with --ignored"]
fn an_older_servers_auto_update_never_gets_a_success_that_makes_it_remove_the_copy() {
    // A local MCP server up to 1.0.151 runs `contextstream-mcp update --force`
    // (the copy its PATH finds, stdin null, no terminal). When that exits 0 it
    // removes the copy `contextstream-mcp` then resolves to on its PATH if
    // that is under $HOME and is not /usr/local/bin/contextstream-mcp, whatever
    // its version (verify_binary_path_background in
    // crates/mcp-tools/src/domains/session.rs at 1.0.151). Once the installer
    // script has put this release first on such a server's PATH, the server's
    // next auto-update runs this release's `update --force`; it must not exit
    // 0 then, or the server removes the user's copy.
    if !root_folder_is_out_of_reach() {
        eprintln!("skipped: runs as root, or / does not belong to root here");
        return;
    }
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let tmp = root.path().join("tmp");
    for dir in [&home, &tmp] {
        std::fs::create_dir_all(dir).expect("folder");
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let own = home.join(".local/bin").join(BINARY);
    std::fs::create_dir_all(own.parent().expect("parent")).expect("folder");
    std::fs::copy(env!("CARGO_BIN_EXE_contextstream-mcp"), &own).expect("copy");
    std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = std::env::join_paths([
        own.parent().expect("parent"),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .expect("PATH");

    let output = Command::new(&own)
        .args(["update", "--force"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", &path)
        .env("TMPDIR", &tmp)
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // What such a server's check would do next.
    let would_remove = output.status.success() && own.starts_with(&home) && own.exists();
    eprintln!(
        "exit {:?}; a 1.0.151 server's check would remove {}: {would_remove}\n{text}",
        output.status.code(),
        own.display()
    );

    assert!(
        !output.status.success(),
        "`update --force` run as a 1.0.151 server runs it exited 0, so that server would now \
         remove {}:\n{text}",
        own.display()
    );
}
