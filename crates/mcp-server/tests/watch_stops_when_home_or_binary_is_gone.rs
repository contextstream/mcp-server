//! A running `contextstream-mcp watch` stops on its own once the home it
//! serves or the binary it runs is gone.
//!
//! Test suites start watchers in temporary homes, often from a copy of the
//! binary installed into that home, and remove the home when they finish. A
//! watcher that outlived its home kept running for days, each one holding
//! hundreds of MB and an inotify instance: 141 of them piled up on one host.
//! Worse, a watcher of a mapped checkout re-created `~/.contextstream` (its
//! dirty-file ledger) while the folder was being removed, so the check for a
//! removed `~/.contextstream` never fired.
//!
//! Temporary folders only. The API refuses every connection. Every watcher a
//! test starts is stopped.
#![cfg(target_os = "linux")]

#[path = "support/watchers.rs"]
mod watchers;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long a watcher may take to notice; it checks every few seconds.
const NOTICE_LIMIT: Duration = Duration::from_secs(40);

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "22222222-2222-4222-8222-222222222222";
const FINGERPRINT: &str = "git-common-dir-v1:33333333-3333-4333-8333-333333333333";

/// A home with saved credentials, the binary installed into it, and one
/// mapped checkout that the watcher monitors.
struct Machine {
    root: PathBuf,
    home: PathBuf,
    binary: PathBuf,
    log: PathBuf,
    _logs: tempfile::TempDir,
    child: Option<Child>,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir()
            .expect("tempdir")
            .keep()
            .canonicalize()
            .expect("canonical tempdir");
        let home = root.join("home");
        let repo = root.join("repo");
        let state = home.join(".contextstream");
        std::fs::create_dir_all(state.join("bin")).expect("mkdir");
        std::fs::create_dir_all(repo.join(".contextstream")).expect("mkdir");
        std::fs::create_dir_all(repo.join("src")).expect("mkdir");
        for index in 0..40 {
            std::fs::write(
                repo.join("src").join(format!("f{index}.rs")),
                format!("fn f{index}() {{}}\n"),
            )
            .expect("source file");
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        std::fs::write(
            state.join("credentials.json"),
            serde_json::json!({
                "api_key": "cs_watch_gone_test_key",
                "api_url": format!("http://127.0.0.1:{port}"),
            })
            .to_string(),
        )
        .expect("credentials");
        std::fs::write(
            state.join("mappings.json"),
            serde_json::json!({"mappings": [{
                "path": repo,
                "project_id": PROJECT,
                "workspace_id": WORKSPACE,
            }]})
            .to_string(),
        )
        .expect("mappings");
        std::fs::write(
            repo.join(".contextstream/folder-id"),
            format!("{FINGERPRINT}\n"),
        )
        .expect("folder marker");
        std::fs::write(
            repo.join(".contextstream/config.json"),
            serde_json::json!({
                "checkout_root": repo,
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "checkout_identity_kind": "folder",
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        )
        .expect("checkout config");
        let binary = state.join("bin/contextstream-mcp");
        install(&binary);
        let logs = tempfile::tempdir().expect("tempdir");
        Self {
            log: logs.path().join("watch.log"),
            _logs: logs,
            root,
            home,
            binary,
            child: None,
        }
    }

    /// Start the installed binary's `watch` and wait until it monitors the
    /// checkout.
    fn start_watch(&mut self) {
        let log = std::fs::File::create(&self.log).expect("log");
        let mut command = Command::new(&self.binary);
        command
            .arg("watch")
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        // The binary was copied in a moment ago. A child that another test
        // thread forked while that copy's write handle was open holds the
        // handle until it execs, and exec of the binary fails with "text file
        // busy" (ETXTBSY) until then. That clears within milliseconds, or
        // within seconds when a busy host is slow to run that child: it is
        // retried for up to a minute.
        let mut tries = 0;
        let child = loop {
            match command.spawn() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 1200 =>
                {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                spawned => break spawned.expect("start watch"),
            }
        };
        self.child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.said().contains("monitoring 1 mapped project") {
            assert!(
                self.exited().is_none(),
                "watch stopped before it monitored the checkout:\n{}",
                self.said()
            );
            assert!(
                Instant::now() < deadline,
                "watch never monitored the checkout:\n{}",
                self.said()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        // Let it set up the filesystem watch on the checkout.
        std::thread::sleep(Duration::from_secs(2));
    }

    fn said(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.as_mut()?.try_wait().expect("try_wait")
    }

    /// Wait up to `limit` for the watcher to exit.
    fn wait_for_exit(&mut self, limit: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.exited() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Remove the whole temporary folder, as a test's teardown does. A
    /// watcher that writes into it while it goes can make one pass fail.
    fn remove_everything(&self) {
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for watcher in watchers::watchers_for(&self.home) {
            watchers::stop(watcher.pid);
        }
        self.remove_everything();
    }
}

/// Copy the built binary to `path`, as an install into a home does.
fn install(path: &Path) {
    let staged = path.with_extension("new");
    std::fs::copy(env!("CARGO_BIN_EXE_contextstream-mcp"), &staged).expect("copy binary");
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::rename(&staged, path).expect("install binary");
}

#[test]
fn a_watcher_stops_once_its_temporary_home_is_removed() {
    let mut machine = Machine::new();
    machine.start_watch();
    machine.remove_everything();
    let status = machine.wait_for_exit(NOTICE_LIMIT);
    let recreated = machine.home.join(".contextstream").exists();
    assert!(
        status.is_some(),
        "the watcher still runs {NOTICE_LIMIT:?} after its home was removed \
         (its ~/.contextstream {}):\n{}",
        if recreated {
            "was re-created"
        } else {
            "stayed gone"
        },
        machine.said()
    );
}

#[test]
fn a_watcher_stops_once_its_binary_is_removed() {
    let mut machine = Machine::new();
    machine.start_watch();
    std::fs::remove_file(&machine.binary).expect("remove the binary");
    let status = machine.wait_for_exit(NOTICE_LIMIT);
    assert!(
        status.is_some(),
        "the watcher still runs {NOTICE_LIMIT:?} after its binary was removed:\n{}",
        machine.said()
    );
}

/// The check above must not stop a watcher whose binary an update replaced
/// in place: the path still holds a binary, only a newer one.
#[test]
fn a_watcher_keeps_running_when_its_binary_is_replaced() {
    let mut machine = Machine::new();
    machine.start_watch();
    install(&machine.binary);
    assert!(
        machine.wait_for_exit(Duration::from_secs(15)).is_none(),
        "the watcher stopped after its binary was replaced in place:\n{}",
        machine.said()
    );
}
