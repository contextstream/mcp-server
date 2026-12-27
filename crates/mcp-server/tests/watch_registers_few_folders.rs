//! `contextstream-mcp watch` on Linux takes one of the user's inotify watches
//! for each folder the index reads, and none for the others.
//!
//! It used to register every folder below a checkout, also `node_modules`,
//! `target` and `.git`, and below a home folder that was linked as a project.
//! With a few large checkouts that was nearly every watch the system allows one
//! user, and the person's editors and dev servers got none.
//!
//! Temporary folders only. The API refuses every connection, so nothing is sent.
//! The watcher needs a few free inotify watches.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const FINGERPRINT: &str = "git-common-dir-v1:33333333-3333-4333-8333-333333333333";
/// How long the watcher may take on a busy machine.
const PATIENCE: Duration = Duration::from_secs(60);

struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    mapped: Vec<serde_json::Value>,
    child: Option<Child>,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("few-folders")
            .tempdir()
            .expect("tempdir");
        let home = temp.path().canonicalize().expect("path").join("home");
        std::fs::create_dir_all(home.join(".contextstream")).expect("mkdir");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        std::fs::write(
            home.join(".contextstream/credentials.json"),
            serde_json::json!({
                "api_key": "cs_watch_folders_test_key",
                "api_url": format!("http://127.0.0.1:{port}"),
            })
            .to_string(),
        )
        .expect("credentials");
        Self {
            _temp: temp,
            home,
            mapped: Vec::new(),
            child: None,
        }
    }

    /// Link `root` as a project of its own.
    fn link(&mut self, root: &Path) {
        let project = format!("22222222-2222-4222-8222-{:012}", self.mapped.len() + 1);
        std::fs::create_dir_all(root.join(".contextstream")).expect("mkdir");
        std::fs::write(
            root.join(".contextstream/folder-id"),
            format!("{FINGERPRINT}\n"),
        )
        .expect("folder marker");
        std::fs::write(
            root.join(".contextstream/config.json"),
            serde_json::json!({
                "checkout_root": root,
                "workspace_id": WORKSPACE,
                "project_id": project,
                "checkout_identity_kind": "folder",
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        )
        .expect("checkout config");
        self.mapped.push(serde_json::json!({
            "path": root,
            "project_id": project,
            "workspace_id": WORKSPACE,
        }));
        std::fs::write(
            self.home.join(".contextstream/mappings.json"),
            serde_json::json!({ "mappings": self.mapped }).to_string(),
        )
        .expect("mappings");
    }

    fn start_watch(&mut self) {
        let child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .arg("watch")
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start watch");
        self.child = Some(child);
    }

    /// How many folders the watcher has registered with the system.
    fn registered(&self) -> usize {
        let pid = self.child.as_ref().expect("a watcher").id();
        std::fs::read_dir(format!("/proc/{pid}/fdinfo"))
            .expect("fdinfo")
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .flat_map(|info| {
                info.lines()
                    .map(|line| line.starts_with("inotify"))
                    .collect::<Vec<_>>()
            })
            .filter(|registered| *registered)
            .count()
    }

    fn wait_for_registered(&self, wanted: usize) {
        let deadline = Instant::now() + PATIENCE;
        while self.registered() != wanted {
            assert!(
                Instant::now() < deadline,
                "{} folders are registered instead of {wanted}; are there free inotify watches?",
                self.registered()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        // It stays that way.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(self.registered(), wanted);
    }

    /// Wait until the watcher has written down a change of `file`.
    fn wait_for_change(&self, file: &Path) {
        let ledger = self.home.join(".contextstream/dirty-files.json");
        let deadline = Instant::now() + PATIENCE;
        while !std::fs::read_to_string(&ledger)
            .unwrap_or_default()
            .contains(&format!("{:?}", file.to_string_lossy()))
        {
            assert!(
                Instant::now() < deadline,
                "the change of {} was not noticed",
                file.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn write(file: &Path) {
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
    std::fs::write(file, "fn text() {}\n").expect("file");
}

#[test]
fn only_folders_the_index_reads_take_a_watch() {
    let mut machine = Machine::new();
    let project = machine.home.join("project");
    for file in [
        "src/bin/main.rs",
        "node_modules/a/lib/x.js",
        "node_modules/b/lib/x.js",
        "target/debug/deps/x.rs",
        ".git/objects/00/x",
        "generated/a/x.rs",
    ] {
        write(&project.join(file));
    }
    std::fs::write(project.join(".gitignore"), "/generated/\n").expect("rules");
    write(&machine.home.join("pictures/2026/x.txt"));
    // The home folder is linked as well: only the project in it is watched.
    let home = machine.home.clone();
    machine.link(&home);
    machine.link(&project);
    machine.start_watch();
    // The project, `src` and `src/bin`.
    machine.wait_for_registered(3);

    let edited = project.join("src/bin/main.rs");
    write(&edited);
    machine.wait_for_change(&edited);

    // A folder that appears with files in it, all made before it is registered.
    let made = machine.home.join("made");
    write(&made.join("deep/early.rs"));
    write(&made.join("node_modules/a/x.js"));
    std::fs::rename(&made, project.join("made")).expect("rename");
    machine.wait_for_change(&project.join("made/deep/early.rs"));
    machine.wait_for_registered(5);
    let late = project.join("made/deep/late.rs");
    write(&late);
    machine.wait_for_change(&late);

    std::fs::remove_dir_all(project.join("made")).expect("remove");
    machine.wait_for_registered(3);
}
