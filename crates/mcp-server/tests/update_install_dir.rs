//! Where `contextstream-mcp update` installs, when it may use sudo, and what
//! it does with the other copies on the PATH.
//!
//! Every folder a test writes is a temporary folder of its own, with its own
//! home and PATH. A root-owned system folder is only described to the update
//! (it is never read or written), or played by a temporary folder the test
//! describes as root's. `sudo` is a script of the test's own that records
//! what it is asked to run and runs it as this user; no test runs the real
//! one.
#![cfg(unix)]

use mcp_server::update_install::{
    answer_is_yes, ask, check_path_after_install, copies_on_path, find_on_path, install_release,
    install_release_checked, left_behind_message, path_copy_an_older_server_would_remove,
    plan_editor_copy, plan_install, release_number, sudo_flag_note, sudo_question,
    sudo_question_text, verify_release, DirAccess, EditorCopy, InstallPlan, PathCopy, RealDirs,
    UpdateEnvironment,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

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

/// A copy of the binary at `path` that reports `version`.
fn copy(path: &Path, version: &str) -> PathBuf {
    script(path, &release(version))
}

fn version(path: &Path) -> String {
    // A script just written can be "busy" for a moment while another test's
    // child process still holds it open.
    let mut retries = 0;
    let output = loop {
        match std::process::Command::new(path).arg("--version").output() {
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

/// A `sudo` of the test's own in `dir`: it appends each call to `log`, then
/// runs the command as this user.
fn fake_sudo(dir: &Path, log: &Path) -> PathBuf {
    script(
        &dir.join("sudo"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"-n\" ]; then shift; fi\nexec \"$@\"\n",
            log.display()
        ),
    )
}

fn sudo_calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Folders as a test describes them: a `root_owned` folder belongs to root
/// and this user cannot write it; an `other_owned` one belongs to another
/// user and this user cannot write it; an `own_read_only` one belongs to this
/// user, who cannot write it. A described folder is never looked at; every
/// other folder is what the file system says.
#[derive(Default)]
struct Described {
    root_owned: Vec<PathBuf>,
    other_owned: Vec<PathBuf>,
    own_read_only: Vec<PathBuf>,
}

impl Described {
    fn root_owned(dirs: &[&Path]) -> Self {
        Self {
            root_owned: dirs.iter().map(|dir| dir.to_path_buf()).collect(),
            ..Self::default()
        }
    }

    fn described(&self, dir: &Path) -> bool {
        self.root_owned
            .iter()
            .chain(&self.other_owned)
            .chain(&self.own_read_only)
            .any(|d| d == dir)
    }
}

impl DirAccess for Described {
    fn exists(&self, dir: &Path) -> bool {
        self.described(dir) || RealDirs.exists(dir)
    }

    fn writable(&self, dir: &Path) -> bool {
        !self.described(dir) && RealDirs.writable(dir)
    }

    fn owned_by_root(&self, dir: &Path) -> bool {
        self.root_owned.iter().any(|d| d == dir)
    }

    fn owned_by_this_user(&self, dir: &Path) -> bool {
        self.own_read_only.iter().any(|d| d == dir)
    }
}

/// An update run by `running_exe`, with `home` as its home.
fn environment(running_exe: &Path, home: &Path) -> UpdateEnvironment {
    UpdateEnvironment {
        running_exe: Some(running_exe.to_path_buf()),
        home: Some(home.to_path_buf()),
        ..UpdateEnvironment::default()
    }
}

fn refusal(plan: InstallPlan) -> (Option<PathBuf>, String) {
    match plan {
        InstallPlan::Refuse { dir, message } => (dir, message),
        other => panic!("expected the update to install nothing, got {other:?}"),
    }
}

#[test]
fn an_update_run_from_the_managed_folder_installs_there_without_sudo() {
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let managed = home.join(".contextstream/bin");
    let running = copy(&managed.join(BINARY), "1.0.0");
    // The folder the installer would have chosen, played by a folder of the
    // test's own that it describes as root's.
    let system = root.path().join("usr/local/bin");
    let system_copy = copy(&system.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &home);
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    // Even with --sudo, a folder this user can write needs no sudo.
    env.allow_sudo = true;
    let dirs = Described::root_owned(&[&system]);

    let plan = plan_install(&env, &dirs);
    assert_eq!(
        plan,
        InstallPlan::User {
            dir: managed.clone()
        }
    );
    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");

    assert_eq!(installed, managed.join(BINARY));
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    assert_eq!(version(&system_copy), format!("{BINARY} 1.0.0"));
    assert!(sudo_calls(&log).is_empty(), "{:?}", sudo_calls(&log));

    // Without sudo on the machine it is the same.
    env.sudo = None;
    assert_eq!(
        plan_install(&env, &dirs),
        InstallPlan::User { dir: managed }
    );
}

#[test]
fn without_the_flag_a_root_owned_folder_is_not_updated_and_the_update_says_what_to_run() {
    // /usr/local/bin is only described: nothing reads or writes it.
    let system = PathBuf::from("/usr/local/bin");
    let mut env = environment(&system.join(BINARY), Path::new("/home/user"));
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    let dirs = Described::root_owned(&[&system]);

    let (dir, message) = refusal(plan_install(&env, &dirs));
    assert_eq!(dir.as_deref(), Some(system.as_path()));
    assert!(message.contains("did not use sudo"), "{message}");
    assert!(
        message.contains("/usr/local/bin/contextstream-mcp update --sudo"),
        "{message}"
    );
    assert!(message.contains("CONTEXTSTREAM_INSTALL_DIR"), "{message}");

    // Run for real against a folder of the test's own that plays root's.
    let root = tempfile::tempdir().expect("root");
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    let plan = plan_install(&env, &Described::root_owned(&[&stand_in]));
    let error = install_release(&plan, release("9.9.9").as_bytes())
        .expect_err("nothing is installed without --sudo");
    assert!(error.to_string().contains("--sudo"), "{error}");
    assert_eq!(version(&running), format!("{BINARY} 1.0.0"));
    assert!(sudo_calls(&log).is_empty(), "{:?}", sudo_calls(&log));
}

#[test]
fn with_the_flag_a_root_owned_folder_is_updated_through_sudo() {
    let system = PathBuf::from("/usr/local/bin");
    let mut env = environment(&system.join(BINARY), Path::new("/home/user"));
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    env.allow_sudo = true;
    assert_eq!(
        plan_install(&env, &Described::root_owned(&[&system])),
        InstallPlan::Sudo {
            dir: system,
            sudo: PathBuf::from("/usr/bin/sudo")
        }
    );

    // Run for real against a folder of the test's own that plays root's.
    let root = tempfile::tempdir().expect("root");
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let sudo = fake_sudo(&root.path().join("sudo-bin"), &log);
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(sudo.clone());
    env.allow_sudo = true;
    let plan = plan_install(&env, &Described::root_owned(&[&stand_in]));
    assert_eq!(
        plan,
        InstallPlan::Sudo {
            dir: stand_in.clone(),
            sudo
        }
    );

    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");
    assert_eq!(installed, stand_in.join(BINARY));
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    let calls = sudo_calls(&log);
    assert!(
        calls.iter().any(|call| call.contains("install -m 755")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.ends_with(&stand_in.join(BINARY).display().to_string())),
        "{calls:?}"
    );
    // Nothing is left beside the binary.
    let left: Vec<_> = std::fs::read_dir(&stand_in)
        .expect("folder")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from(BINARY)]);
}

#[test]
fn the_install_dir_variable_wins() {
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let running = copy(&home.join(".contextstream/bin").join(BINARY), "1.0.0");
    let chosen = root.path().join("chosen/bin");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &home);
    env.install_dir_env = Some(chosen.clone());
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));

    // A folder that does not exist yet, which this user can create.
    let plan = plan_install(&env, &RealDirs);
    assert_eq!(
        plan,
        InstallPlan::User {
            dir: chosen.clone()
        }
    );
    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");
    assert_eq!(installed, chosen.join(BINARY));
    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    assert_eq!(version(&running), format!("{BINARY} 1.0.0"));
    assert!(sudo_calls(&log).is_empty(), "{:?}", sudo_calls(&log));

    // A root-owned folder it names gets the same rule as any other.
    let system = PathBuf::from("/usr/local/bin");
    env.install_dir_env = Some(system.clone());
    let dirs = Described::root_owned(&[&system]);
    let (dir, message) = refusal(plan_install(&env, &dirs));
    assert_eq!(dir.as_deref(), Some(system.as_path()));
    assert!(message.contains("CONTEXTSTREAM_INSTALL_DIR"), "{message}");
    assert!(message.contains("update --sudo"), "{message}");
    env.allow_sudo = true;
    assert!(matches!(
        plan_install(&env, &dirs),
        InstallPlan::Sudo { dir, .. } if dir == system
    ));
}

#[test]
fn without_sudo_a_root_owned_folder_is_not_updated_and_the_update_says_what_to_run() {
    let system = PathBuf::from("/usr/local/bin");
    let dirs = Described::root_owned(&[&system]);
    let mut env = environment(&system.join(BINARY), Path::new("/home/user"));
    env.sudo = None;

    for allow_sudo in [false, true] {
        env.allow_sudo = allow_sudo;
        let (dir, message) = refusal(plan_install(&env, &dirs));
        assert_eq!(dir.as_deref(), Some(system.as_path()));
        assert!(message.contains("sudo is not available"), "{message}");
        // Never the whole update as root: its editor refresh would write root's
        // files into this user's home.
        assert!(!message.contains("as root"), "{message}");
        assert!(message.contains("CONTEXTSTREAM_INSTALL_DIR"), "{message}");
        assert!(!message.contains("update --sudo"), "{message}");
    }

    // sudo is looked for on the PATH: a PATH without one finds none.
    let root = tempfile::tempdir().expect("root");
    let bin = root.path().join("bin");
    copy(&bin.join(BINARY), "1.0.0");
    let path = std::env::join_paths([&bin]).expect("PATH");
    assert_eq!(find_on_path("sudo", Some(&path)), None);
    let sudo = fake_sudo(&root.path().join("sudo-bin"), &root.path().join("sudo.log"));
    let path = std::env::join_paths([&bin, &root.path().join("sudo-bin")]).expect("PATH");
    assert_eq!(find_on_path("sudo", Some(&path)), Some(sudo));
}

#[test]
fn an_update_never_uses_sudo_for_another_users_folder() {
    let theirs = PathBuf::from("/opt/someone-else/bin");
    let dirs = Described {
        other_owned: vec![theirs.clone()],
        ..Described::default()
    };
    let mut env = environment(&theirs.join(BINARY), Path::new("/home/user"));
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    env.allow_sudo = true;

    let (dir, message) = refusal(plan_install(&env, &dirs));
    assert_eq!(dir.as_deref(), Some(theirs.as_path()));
    assert!(message.contains("belongs to root"), "{message}");
    assert!(!message.contains("update --sudo"), "{message}");
}

#[test]
fn a_stale_copy_elsewhere_on_the_path_is_left_alone_and_reported() {
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let user_bin = home.join(".local/bin");
    let managed = home.join(".contextstream/bin");
    let system = root.path().join("usr/local/bin");
    let stale = copy(&user_bin.join(BINARY), "1.0.0");
    let installed = copy(&managed.join(BINARY), "9.9.9");
    let system_stale = copy(&system.join(BINARY), "1.0.0");
    let mut env = environment(&installed, &home);
    env.path = Some(std::env::join_paths([&user_bin, &managed, &system]).expect("PATH"));

    let check = check_path_after_install(&installed, "9.9.9", &env);

    assert!(
        stale.exists(),
        "a copy the update did not install is never removed"
    );
    assert_eq!(version(&stale), format!("{BINARY} 1.0.0"));
    assert_eq!(version(&system_stale), format!("{BINARY} 1.0.0"));
    let first = check.first.as_ref().expect("the PATH runs a copy");
    assert_eq!(first.path, stale);
    assert!(!check.first_is_installed);
    assert_eq!(
        check.others,
        vec![
            PathCopy {
                path: stale.clone(),
                version: Some(format!("{BINARY} 1.0.0"))
            },
            PathCopy {
                path: system_stale.clone(),
                version: Some(format!("{BINARY} 1.0.0"))
            },
        ]
    );
    let report = check.report(&installed, "9.9.9").join("\n");
    assert!(report.contains(&stale.display().to_string()), "{report}");
    assert!(
        report.contains(&system_stale.display().to_string()),
        "{report}"
    );
    assert!(report.contains("left"), "{report}");
    assert!(
        report.contains(&format!("put {} first on your PATH", managed.display())),
        "{report}"
    );
}

#[test]
fn a_copy_of_the_new_release_on_the_path_is_kept() {
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    // PATH runs a per-user copy of the release just installed elsewhere.
    let user_copy = copy(&home.join(".local/bin").join(BINARY), "9.9.9");
    let installed = copy(&root.path().join("system/bin").join(BINARY), "9.9.9");
    let mut env = environment(&installed, &home);
    env.path = Some(std::env::join_paths([home.join(".local/bin")]).expect("PATH"));

    let check = check_path_after_install(&installed, "9.9.9", &env);

    assert!(
        user_copy.exists(),
        "a copy of the new release is never removed"
    );
    assert_eq!(
        check.first.and_then(|first| first.version).as_deref(),
        Some("contextstream-mcp 9.9.9")
    );
}

#[test]
fn the_path_lists_each_copy_once_in_order() {
    let root = tempfile::tempdir().expect("root");
    let first = copy(&root.path().join("a").join(BINARY), "1.0.0");
    let second = copy(&root.path().join("b").join(BINARY), "1.0.0");
    // A link to a copy already listed, and a folder listed twice, add nothing.
    let linked = root.path().join("c");
    std::fs::create_dir_all(&linked).expect("folder");
    std::os::unix::fs::symlink(&first, linked.join(BINARY)).expect("link");
    let path = std::env::join_paths([
        root.path().join("a"),
        root.path().join("b"),
        linked,
        root.path().join("a"),
        PathBuf::from("relative/bin"),
    ])
    .expect("PATH");

    assert_eq!(copies_on_path(BINARY, Some(&path)), vec![first, second]);
}

#[test]
fn a_relative_install_dir_is_refused() {
    // Resolved against the folder the update runs in, which for the
    // auto-update is the editor's project: never what was meant.
    let root = tempfile::tempdir().expect("root");
    let running = copy(
        &root.path().join("home/.contextstream/bin").join(BINARY),
        "1.0.0",
    );
    let mut env = environment(&running, &root.path().join("home"));
    for relative in ["bin", "~/.local/bin", "./bin"] {
        env.install_dir_env = Some(PathBuf::from(relative));
        let (_, message) = refusal(plan_install(&env, &RealDirs));
        assert!(message.contains("absolute"), "{relative}: {message}");
        assert!(message.contains(relative), "{relative}: {message}");
    }
}

#[test]
fn sudo_is_told_where_its_options_end() {
    let root = tempfile::tempdir().expect("root");
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    env.allow_sudo = true;
    let plan = plan_install(&env, &Described::root_owned(&[&stand_in]));

    install_release(&plan, release("9.9.9").as_bytes()).expect("installed");

    let calls = sudo_calls(&log);
    assert!(
        calls.iter().any(|call| call.contains("install -m 755 -- ")),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|call| call.contains("mv -f -- ")),
        "{calls:?}"
    );
}

#[test]
fn a_leftover_of_a_sudo_update_that_was_killed_is_replaced_not_kept() {
    // Root's temporary copy beside the binary has one name, so the next
    // `--sudo` update writes over it and moves it into place: a kill between
    // the copy and the move leaves nothing behind for good.
    let root = tempfile::tempdir().expect("root");
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    std::fs::write(
        stand_in.join(".contextstream-mcp.contextstream.sudo-tmp"),
        "half a copy",
    )
    .expect("leftover");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    env.allow_sudo = true;
    let plan = plan_install(&env, &Described::root_owned(&[&stand_in]));

    let installed = install_release(&plan, release("9.9.9").as_bytes()).expect("installed");

    assert_eq!(version(&installed), format!("{BINARY} 9.9.9"));
    let left: Vec<_> = std::fs::read_dir(&stand_in)
        .expect("folder")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from(BINARY)]);
}

#[test]
fn a_folder_of_this_users_that_it_cannot_write_is_called_that() {
    let mine = PathBuf::from("/opt/mine/bin");
    let dirs = Described {
        own_read_only: vec![mine.clone()],
        ..Described::default()
    };
    let mut env = environment(&mine.join(BINARY), Path::new("/home/user"));
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    env.allow_sudo = true;

    let (_, message) = refusal(plan_install(&env, &dirs));
    assert!(message.contains("belongs to this user"), "{message}");
    assert!(message.contains("chmod u+w"), "{message}");
    assert!(!message.contains("another user"), "{message}");
    assert!(!message.contains("update --sudo"), "{message}");
}

/// The `checksums.txt` line of `bytes` published as `name`.
fn checksum_line(bytes: &[u8], name: &str) -> String {
    use sha2::Digest;
    format!("{}  {name}\n", hex::encode(sha2::Sha256::digest(bytes)))
}

#[test]
fn a_release_is_installed_only_when_its_checksum_matches() {
    let name = "contextstream-mcp-linux-x64";
    let bytes = release("9.9.9").into_bytes();
    let other = checksum_line(b"another file", "contextstream-mcp-darwin-arm64");
    let good = format!("{other}{}", checksum_line(&bytes, name));
    verify_release(&bytes, name, &good).expect("the published checksum matches");

    let wrong = format!("{other}{}", checksum_line(b"a truncated download", name));
    let error = verify_release(&bytes, name, &wrong).expect_err("a checksum that does not match");
    assert!(error.to_string().contains(name), "{error}");
    let error = verify_release(&bytes, name, &other).expect_err("no checksum for this file");
    assert!(error.to_string().contains(name), "{error}");
    verify_release(&bytes, name, "").expect_err("an empty checksums.txt");
    verify_release(&bytes, name, "not a checksum line\n").expect_err("a malformed checksums.txt");
}

#[test]
fn a_release_that_reports_another_version_is_never_installed() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path().join("home/.contextstream/bin");
    let running = copy(&dir.join(BINARY), "1.0.0");
    let env = environment(&running, &root.path().join("home"));
    let plan = plan_install(&env, &RealDirs);

    let error = install_release_checked(&plan, release("9.9.8").as_bytes(), "9.9.9")
        .expect_err("the wrong version");
    assert!(error.to_string().contains("9.9.9"), "{error}");
    assert_eq!(version(&running), format!("{BINARY} 1.0.0"));
    let left: Vec<_> = std::fs::read_dir(&dir)
        .expect("folder")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from(BINARY)]);

    install_release_checked(&plan, release("9.9.9").as_bytes(), "9.9.9")
        .expect("the right version");
    assert_eq!(version(&running), format!("{BINARY} 9.9.9"));

    // Through sudo, the wrong version never reaches sudo.
    let stand_in = root.path().join("usr/local/bin");
    let running = copy(&stand_in.join(BINARY), "1.0.0");
    let log = root.path().join("sudo.log");
    let mut env = environment(&running, &root.path().join("home"));
    env.sudo = Some(fake_sudo(&root.path().join("sudo-bin"), &log));
    env.allow_sudo = true;
    let plan = plan_install(&env, &Described::root_owned(&[&stand_in]));
    install_release_checked(&plan, release("9.9.8").as_bytes(), "9.9.9")
        .expect_err("the wrong version");
    assert!(sudo_calls(&log).is_empty(), "{:?}", sudo_calls(&log));
    assert_eq!(version(&running), format!("{BINARY} 1.0.0"));
}

#[test]
fn sudo_on_windows_is_named_not_ignored() {
    assert!(sudo_flag_note(true, true).is_some_and(|note| note.contains("--sudo")));
    assert_eq!(sudo_flag_note(true, false), None);
    assert_eq!(sudo_flag_note(false, true), None);
}

#[test]
fn a_refused_update_exits_with_its_own_status_and_ends_with_the_reason() {
    // The background auto-update runs `update --force` with no terminal and
    // tells a refusal (the person has to act) from a failure that may pass by
    // the exit status, and logs the end of stderr. Run the binary that way,
    // pointed at `/` (root's), with a sudo that only logs and a release server
    // behind a proxy that does not answer.
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 || !RealDirs.owned_by_root(Path::new("/")) {
        eprintln!("skipped: runs as root, or / does not belong to root here");
        return;
    }
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let tmp = root.path().join("tmp");
    for dir in [&home, &tmp] {
        std::fs::create_dir_all(dir).expect("folder");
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
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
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
        .stdin(std::process::Stdio::null())
        .output()
        .expect("the binary runs");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(mcp_types::config::UPDATE_REFUSED_EXIT_CODE),
        "{stderr}"
    );
    let last = stderr.trim_end().lines().last().unwrap_or_default();
    assert!(
        last.contains("CONTEXTSTREAM_INSTALL_DIR"),
        "the reason ends stderr: {stderr}"
    );
    assert!(stderr.contains("update --sudo"), "{stderr}");
    assert!(sudo_calls(&log).is_empty(), "{:?}", sudo_calls(&log));
}

#[test]
fn an_older_server_would_remove_the_copy_its_path_runs_when_it_is_under_home_and_not_the_system_one(
) {
    // A server up to 1.0.151, after its auto-update reports success, removes
    // the copy its PATH runs when that is under $HOME and is not
    // /usr/local/bin/contextstream-mcp, whatever its version.
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let own = copy(&home.join(".local/bin").join(BINARY), "1.0.0");
    let system = copy(&root.path().join("usr/local/bin").join(BINARY), "1.0.0");
    let mut env = environment(&own, &home);

    env.path =
        Some(std::env::join_paths([own.parent().unwrap(), system.parent().unwrap()]).unwrap());
    assert_eq!(
        path_copy_an_older_server_would_remove(&env, &system),
        Some(own.clone())
    );
    // The system copy first: left alone.
    env.path =
        Some(std::env::join_paths([system.parent().unwrap(), own.parent().unwrap()]).unwrap());
    assert_eq!(path_copy_an_older_server_would_remove(&env, &system), None);
    // Nothing on the PATH, or no home: nothing to remove.
    env.path = Some(std::env::join_paths([root.path().join("empty")]).unwrap());
    assert_eq!(path_copy_an_older_server_would_remove(&env, &system), None);
    env.path = Some(std::env::join_paths([own.parent().unwrap()]).unwrap());
    env.home = None;
    assert_eq!(path_copy_an_older_server_would_remove(&env, &system), None);
}

/// The name the release publishes this platform's binary under.
fn release_artifact() -> &'static str {
    if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "contextstream-mcp-darwin-arm64"
        } else {
            "contextstream-mcp-darwin-x64"
        }
    } else if cfg!(target_arch = "aarch64") {
        "contextstream-mcp-linux-arm64"
    } else {
        "contextstream-mcp-linux-x64"
    }
}

/// A folder laid out like the release bucket, for CONTEXTSTREAM_RELEASE_BASE_URL:
/// `latest/version.json` names `version`, whose binary (a script that reports
/// it, padded past the download's size floor) and `checksums.txt` are under
/// `v<version>/` and `latest/`.
fn fake_release(root: &Path, version: &str) -> PathBuf {
    use sha2::Digest;
    let base = root.join("release");
    let body = format!(
        "#!/bin/sh\n# {}\ncase \"$1\" in --version) echo '{BINARY} {version}' ;; *) exit 0 ;; esac\n",
        "padding ".repeat(200)
    );
    let line = format!(
        "{}  {}\n",
        hex::encode(sha2::Sha256::digest(body.as_bytes())),
        release_artifact()
    );
    for channel in [format!("v{version}"), "latest".to_string()] {
        let dir = base.join(&channel);
        std::fs::create_dir_all(&dir).expect("release folder");
        std::fs::write(dir.join(release_artifact()), &body).expect("binary");
        std::fs::write(dir.join("checksums.txt"), &line).expect("checksums");
    }
    std::fs::write(
        base.join("latest/version.json"),
        format!("{{\"version\": \"{version}\"}}\n"),
    )
    .expect("version.json");
    base
}

/// A copy of the binary under test in `<home>/.local/bin`, first on the PATH,
/// as the installer script leaves it for a server up to 1.0.151.
fn this_release_in_home(root: &Path) -> (PathBuf, PathBuf, std::ffi::OsString) {
    let home = root.join("home");
    let own = home.join(".local/bin").join(BINARY);
    std::fs::create_dir_all(own.parent().unwrap()).expect("folder");
    place_binary(Path::new(env!("CARGO_BIN_EXE_contextstream-mcp")), &own);
    let path = std::env::join_paths([
        own.parent().unwrap(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .expect("PATH");
    (home, own, path)
}

/// `update --force` as a server runs its auto-update: stdin null, stdout and
/// stderr piped, no terminal. `marked` is a server of this release's, which
/// sets SERVER_AUTO_UPDATE_ENV; unmarked is a server up to 1.0.151's. The
/// release comes from `release` only: every proxy is a dead one.
fn auto_update_run(
    own: &Path,
    home: &Path,
    path: &std::ffi::OsStr,
    release: &Path,
    marked: bool,
) -> std::process::Output {
    update_run(own, home, path, release, marked, &[])
}

/// [`auto_update_run`] with more arguments after `update --force`.
fn update_run(
    own: &Path,
    home: &Path,
    path: &std::ffi::OsStr,
    release: &Path,
    marked: bool,
    more: &[&str],
) -> std::process::Output {
    let tmp = home.parent().unwrap().join("tmp");
    std::fs::create_dir_all(&tmp).expect("tmp");
    let dead_proxy = "http://127.0.0.1:9";
    let mut command = std::process::Command::new(own);
    command
        .args(["update", "--force"])
        .args(more)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path)
        .env("TMPDIR", &tmp)
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("NO_COLOR", "1")
        .env("HTTPS_PROXY", dead_proxy)
        .env("https_proxy", dead_proxy)
        .env("ALL_PROXY", dead_proxy)
        .env(
            "CONTEXTSTREAM_RELEASE_BASE_URL",
            format!("file://{}", release.display()),
        )
        .stdin(std::process::Stdio::null());
    if marked {
        command.env(mcp_types::config::SERVER_AUTO_UPDATE_ENV, "1");
    }
    output_retrying_busy(&mut command)
}

/// Put a copy of `from` at `to`, executable, for a test to run: written under a
/// temporary name beside it, synced and closed, then renamed into place, so
/// `to` never names a file that is still being written.
fn place_binary(from: &Path, to: &Path) {
    use std::io::Write;
    let staged = to.with_file_name(format!(
        ".{}.placing",
        to.file_name().unwrap().to_string_lossy()
    ));
    {
        let mut file = std::fs::File::create(&staged).expect("staged copy");
        file.write_all(&std::fs::read(from).expect("read"))
            .expect("write");
        file.set_permissions(std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        file.sync_all().expect("sync");
    }
    std::fs::rename(&staged, to).expect("rename");
}

/// Run `command` and wait for its output, retrying for up to two seconds
/// while the program is "busy": another test thread may have forked while
/// the file was open for writing, and its child holds it until it execs.
fn output_retrying_busy(command: &mut std::process::Command) -> std::process::Output {
    let mut retries = 0;
    loop {
        match command.output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && retries < 80 =>
            {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            other => return other.expect("the binary runs"),
        }
    }
}

#[test]
fn a_binary_a_test_has_just_placed_runs_while_other_threads_fork() {
    // update_install_dir's tests copy the binary under test into a home of
    // their own and run it at once, while other test threads fork. A child
    // forked while the copy was open for writing holds it open until it
    // execs, and running the copy in that moment fails with "Text file busy"
    // (seen on a lane's rust gate). 200 runs on 8 threads, with 4 more threads
    // forking all the while, must all succeed.
    let root = tempfile::tempdir().expect("root");
    // A script of 2 MB: copying it takes long enough for forks to land in it.
    let template = root.path().join("template");
    std::fs::write(
        &template,
        format!(
            "#!/bin/sh\n# {}\necho '{BINARY} 1.0.0'\n",
            "padding ".repeat(256 * 1024)
        ),
    )
    .expect("template");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let forkers: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::process::Command::new("true").status();
                }
            })
        })
        .collect();
    let runners: Vec<_> = (0..8)
        .map(|thread| {
            let root = root.path().to_path_buf();
            let template = template.clone();
            std::thread::spawn(move || {
                for run in 0..25 {
                    let placed = root.join(format!("run-{thread}-{run}")).join(BINARY);
                    std::fs::create_dir_all(placed.parent().unwrap()).expect("folder");
                    place_binary(&template, &placed);
                    let output =
                        output_retrying_busy(std::process::Command::new(&placed).arg("--version"));
                    assert!(output.status.success(), "run {thread}-{run}: {output:?}");
                }
            })
        })
        .collect();
    let mut failures = Vec::new();
    for runner in runners {
        if let Err(panic) = runner.join() {
            failures.push(
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
                    .unwrap_or_default(),
            );
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for forker in forkers {
        forker.join().expect("forker");
    }
    assert!(
        failures.is_empty(),
        "{} of 8 threads failed: {failures:?}",
        failures.len()
    );
}

#[test]
fn an_older_servers_auto_update_of_the_installed_release_downloads_nothing_and_is_not_a_success() {
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), env!("CARGO_PKG_VERSION"));
    let before = std::fs::metadata(&own).expect("binary").len();

    let output = auto_update_run(&own, &home, &path, &release, false);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(mcp_types::config::UPDATE_LEFT_FOR_RESTART_EXIT_CODE),
        "{stderr}"
    );
    assert!(stderr.contains("restart your editor"), "{stderr}");
    assert!(!stderr.contains("Downloading"), "{stderr}");
    assert_eq!(
        std::fs::metadata(&own).expect("binary").len(),
        before,
        "{stderr}"
    );
}

#[test]
fn an_older_servers_auto_update_to_a_newer_release_keeps_it_and_is_not_a_success() {
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), "99.0.0");

    let output = auto_update_run(&own, &home, &path, &release, false);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(mcp_types::config::UPDATE_LEFT_FOR_RESTART_EXIT_CODE),
        "{stderr}"
    );
    assert_eq!(version(&own), format!("{BINARY} 99.0.0"), "{stderr}");
    assert!(stderr.contains("restart your editor"), "{stderr}");
}

#[test]
fn a_servers_own_auto_update_of_the_release_it_runs_downloads_nothing_and_succeeds() {
    // A server of this release restarted, or the copy it runs was updated by
    // another process: the binary on disk, which runs this update, is already
    // the latest release. Its own (marked) `update --force` downloads nothing
    // and succeeds, so the server restarts into it.
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), env!("CARGO_PKG_VERSION"));
    let before = std::fs::metadata(&own).expect("binary").len();

    let output = auto_update_run(&own, &home, &path, &release, true);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("Downloading"), "{stderr}");
    assert_eq!(
        std::fs::metadata(&own).expect("binary").len(),
        before,
        "{stderr}"
    );
}

#[test]
fn a_servers_own_auto_update_to_a_newer_release_installs_it_and_succeeds() {
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), "99.0.0");

    let output = auto_update_run(&own, &home, &path, &release, true);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(version(&own), format!("{BINARY} 99.0.0"), "{stderr}");
}

#[test]
fn a_forced_update_never_installs_an_older_release_unless_asked() {
    // The release folder names a release older than the binary (a mirror's
    // pick, or a release taken back): `update --force` installs nothing and
    // says how to ask for it.
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), "0.0.1");
    let before = std::fs::metadata(&own).expect("binary").len();

    let output = auto_update_run(&own, &home, &path, &release, false);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(mcp_types::config::UPDATE_REFUSED_EXIT_CODE),
        "{stderr}"
    );
    assert!(stderr.contains("--allow-downgrade"), "{stderr}");
    assert!(!stderr.contains("Downloading"), "{stderr}");
    assert_eq!(
        std::fs::metadata(&own).expect("binary").len(),
        before,
        "{stderr}"
    );
}

#[test]
fn asked_to_an_update_installs_an_older_release() {
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), "0.0.1");

    let output = update_run(&own, &home, &path, &release, true, &["--allow-downgrade"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(version(&own), format!("{BINARY} 0.0.1"), "{stderr}");
}

#[test]
fn a_servers_own_auto_update_that_meets_an_older_latest_does_nothing() {
    // The latest release is older than the server's binary (a release taken
    // back): the server's own update is a no-op that succeeds. No refusal,
    // which the server would keep for a day and show with --allow-downgrade
    // advice it never asked for.
    let root = tempfile::tempdir().expect("root");
    let (home, own, path) = this_release_in_home(root.path());
    let release = fake_release(root.path(), "0.0.1");
    let before = std::fs::metadata(&own).expect("binary").len();

    let output = auto_update_run(&own, &home, &path, &release, true);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("--allow-downgrade"), "{stderr}");
    assert!(!stderr.contains("Downloading"), "{stderr}");
    assert_eq!(
        std::fs::metadata(&own).expect("binary").len(),
        before,
        "{stderr}"
    );
}

#[test]
fn a_root_owned_folder_is_asked_about_only_on_a_terminal_without_the_flag() {
    // /usr/local/bin is only described: nothing reads or writes it.
    let system = PathBuf::from("/usr/local/bin");
    let dirs = Described::root_owned(&[&system]);
    let mut env = environment(&system.join(BINARY), Path::new("/home/user"));
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    let refused = plan_install(&env, &dirs);
    assert!(matches!(refused, InstallPlan::Refuse { .. }), "{refused:?}");

    // On a terminal: the copy `--sudo` would replace.
    assert_eq!(
        sudo_question(&env, &dirs, &refused, true),
        Some(system.join(BINARY))
    );
    assert_eq!(
        sudo_question_text(&system.join(BINARY)),
        "Update /usr/local/bin/contextstream-mcp with sudo? [Y/n] "
    );
    // Without one (an agent, an automatic run, a server's auto-update),
    // never.
    assert_eq!(sudo_question(&env, &dirs, &refused, false), None);
    // `--sudo` was given: the plan takes sudo itself, nothing to ask.
    env.allow_sudo = true;
    let with_flag = plan_install(&env, &dirs);
    assert!(
        matches!(with_flag, InstallPlan::Sudo { .. }),
        "{with_flag:?}"
    );
    assert_eq!(sudo_question(&env, &dirs, &with_flag, true), None);
    env.allow_sudo = false;
    // No sudo on the machine: nothing it could do.
    env.sudo = None;
    let no_sudo = plan_install(&env, &dirs);
    assert_eq!(sudo_question(&env, &dirs, &no_sudo, true), None);
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));

    // A folder that is not root's is never asked about: sudo is for root's.
    let root = tempfile::tempdir().expect("root");
    for described in [
        Described {
            other_owned: vec![system.clone()],
            ..Described::default()
        },
        Described {
            own_read_only: vec![system.clone()],
            ..Described::default()
        },
    ] {
        let plan = plan_install(&env, &described);
        assert!(matches!(plan, InstallPlan::Refuse { .. }), "{plan:?}");
        assert_eq!(sudo_question(&env, &described, &plan, true), None);
    }
    // A folder this user can write needs no question either.
    let running = copy(&root.path().join("bin").join(BINARY), "1.0.0");
    let env = environment(&running, &root.path().join("home"));
    let plan = plan_install(&env, &RealDirs);
    assert!(matches!(plan, InstallPlan::User { .. }), "{plan:?}");
    assert_eq!(sudo_question(&env, &RealDirs, &plan, true), None);
}

#[test]
fn the_sudo_question_is_yes_by_default_and_no_when_unanswered() {
    for yes in ["", "\n", "y", "Y\n", " yes ", "YES"] {
        assert!(answer_is_yes(yes), "{yes:?}");
    }
    for no in ["n", "no", "N\n", "nope", "q", "sudo"] {
        assert!(!answer_is_yes(no), "{no:?}");
    }
    let question = sudo_question_text(Path::new("/usr/local/bin/contextstream-mcp"));
    let mut shown = Vec::new();
    assert!(ask(&question, &mut "\n".as_bytes(), &mut shown));
    assert_eq!(String::from_utf8(shown).unwrap(), question);
    assert!(!ask(&question, &mut "n\n".as_bytes(), &mut Vec::new()));
    // The input ended before an answer (Ctrl-D): no.
    assert!(!ask(&question, &mut "".as_bytes(), &mut Vec::new()));
}

#[test]
fn the_copy_the_editor_runs_is_updated_beside_the_one_the_update_was_run_from() {
    let root = tempfile::tempdir().expect("root");
    let home = root.path().join("home");
    let editor_copy = copy(&home.join(".contextstream/bin").join(BINARY), "1.0.170");
    let system = PathBuf::from("/usr/local/bin");
    let dirs = Described::root_owned(&[&system]);
    let mut env = environment(&system.join(BINARY), &home);
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    let refused = plan_install(&env, &dirs);
    let reports = |version: &str| format!("{BINARY} {version}");

    // Older, or a copy that reports no version: installed, as this user.
    assert_eq!(
        plan_editor_copy(
            &editor_copy,
            Some(&reports("1.0.170")),
            &refused,
            "1.0.178",
            &dirs
        ),
        EditorCopy::Install(editor_copy.clone())
    );
    assert_eq!(
        plan_editor_copy(&editor_copy, None, &refused, "1.0.178", &dirs),
        EditorCopy::Install(editor_copy.clone())
    );
    // The release already, or a newer one: left as it is.
    assert_eq!(
        plan_editor_copy(
            &editor_copy,
            Some(&reports("1.0.178")),
            &refused,
            "1.0.178",
            &dirs
        ),
        EditorCopy::Current(editor_copy.clone())
    );
    assert_eq!(
        plan_editor_copy(
            &editor_copy,
            Some(&reports("1.0.180")),
            &refused,
            "v1.0.178",
            &dirs
        ),
        EditorCopy::Newer {
            path: editor_copy.clone(),
            reports: reports("1.0.180")
        }
    );
    // A folder this user cannot write: never sudo for it.
    let bin = editor_copy.parent().unwrap().to_path_buf();
    let locked = Described {
        root_owned: vec![system.clone(), bin.clone()],
        ..Described::default()
    };
    assert_eq!(
        plan_editor_copy(
            &editor_copy,
            Some(&reports("1.0.170")),
            &refused,
            "1.0.178",
            &locked
        ),
        EditorCopy::NotWritable {
            path: editor_copy.clone(),
            reports: Some(reports("1.0.170"))
        }
    );
    // No release known (`--force` without the version), no copy there, or the
    // plan installs that very copy: nothing beside the plan.
    assert_eq!(
        plan_editor_copy(&editor_copy, Some(&reports("1.0.170")), &refused, "", &dirs),
        EditorCopy::NotSeparate
    );
    assert_eq!(
        plan_editor_copy(
            &home.join("missing").join(BINARY),
            None,
            &refused,
            "1.0.178",
            &dirs
        ),
        EditorCopy::NotSeparate
    );
    let into_it = InstallPlan::User { dir: bin };
    assert_eq!(
        plan_editor_copy(
            &editor_copy,
            Some(&reports("1.0.170")),
            &into_it,
            "1.0.178",
            &dirs
        ),
        EditorCopy::NotSeparate
    );
}

#[test]
fn the_update_says_which_copy_it_left_its_version_and_the_one_command_for_it() {
    let system = PathBuf::from("/usr/local/bin");
    let dirs = Described::root_owned(&[&system]);
    let mut env = environment(&system.join(BINARY), Path::new("/home/user"));
    env.sudo = Some(PathBuf::from("/usr/bin/sudo"));
    let (_, refusal) = refusal(plan_install(&env, &dirs));
    let editor_copy = Path::new("/home/user/.contextstream/bin/contextstream-mcp");
    let left = system.join(BINARY);

    let message = left_behind_message(
        &refusal,
        editor_copy,
        true,
        "1.0.178",
        Some(&left),
        Some("contextstream-mcp 1.0.169"),
    );
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(
        lines[0],
        "Updated /home/user/.contextstream/bin/contextstream-mcp to v1.0.178: it is the copy your \
         editor runs."
    );
    // The refusal's facts, and its commands, are kept.
    assert!(lines[1].contains("belongs to root"), "{message}");
    assert!(lines[1].contains("installed nothing there"), "{message}");
    assert!(lines[1].contains("did not use sudo"), "{message}");
    assert_eq!(
        lines[2],
        "/usr/local/bin/contextstream-mcp is still v1.0.169."
    );
    assert!(
        message.contains("To update the copy there with sudo, run: /usr/local/bin/contextstream-mcp update --sudo"),
        "{message}"
    );
    assert!(message.contains("CONTEXTSTREAM_INSTALL_DIR"), "{message}");

    // When the copy the editor runs was current already.
    let message = left_behind_message(&refusal, editor_copy, false, "1.0.178", Some(&left), None);
    assert!(
        message.starts_with(
            "The copy your editor runs, /home/user/.contextstream/bin/contextstream-mcp, is \
             already v1.0.178."
        ),
        "{message}"
    );
    assert!(!message.contains("is still"), "{message}");
}

#[test]
fn a_release_number_is_three_numbers() {
    assert_eq!(
        release_number("contextstream-mcp 1.0.177"),
        Some((1, 0, 177))
    );
    assert_eq!(release_number("v1.0.63"), Some((1, 0, 63)));
    assert_eq!(release_number("1.0"), None);
    assert_eq!(release_number("1.0.1.2"), None);
    assert_eq!(release_number("contextstream-mcp"), None);
}
