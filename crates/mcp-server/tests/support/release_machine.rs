//! A person's machine, for the tests of `update` and of the background
//! update of the copy of `contextstream-mcp` the editor runs
//! (`~/.contextstream/bin`): a temporary home of its own, a folder laid out
//! like the release bucket (CONTEXTSTREAM_RELEASE_BASE_URL), every proxy a
//! dead one so no run reaches the network, and a `sudo` of the test's own,
//! first on the PATH, that records each call and fails: no test runs the real
//! one. A folder that belongs to root is `/`, which the tests only name.
#![allow(dead_code)] // Each test target uses its own part.

use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

pub const BINARY: &str = "contextstream-mcp";
pub const THIS_RELEASE: &str = env!("CARGO_PKG_VERSION");
/// How long a background update may take, on a busy machine.
pub const RUN_WAIT: Duration = Duration::from_secs(60);

pub fn script(path: &Path, body: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    std::fs::write(path, body).expect("script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path.to_path_buf()
}

/// The `--version` line of the binary at `path`, retried while it is "busy"
/// (another test thread forked while it was open for writing).
pub fn version(path: &Path) -> String {
    let mut retries = 0;
    let output = loop {
        match Command::new(path).arg("--version").output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && retries < 80 =>
            {
                retries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            other => break other.expect("runs"),
        }
    };
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Put a copy of the binary under test at `to`, copied by another process
/// (`cp`) and renamed into place, so no descriptor writing it is ever open in
/// this process, where another test's fork could make running it fail with
/// "Text file busy".
pub fn place_this_release(to: &Path) {
    std::fs::create_dir_all(to.parent().expect("parent")).expect("folder");
    let staged = to.with_file_name(format!(
        ".{}.placing",
        to.file_name().unwrap().to_string_lossy()
    ));
    let status = Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .arg(&staged)
        .status()
        .expect("cp");
    assert!(status.success(), "cp: {status}");
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::rename(&staged, to).expect("rename");
}

/// Run `command`, retrying for up to two seconds while the program is "busy".
pub fn output_of(command: &mut Command) -> Output {
    let mut retries = 0;
    loop {
        match command.output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && retries < 80 =>
            {
                retries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            other => return other.expect("the binary runs"),
        }
    }
}

/// [`output_of`], with `input` on the program's standard input (a pipe).
pub fn output_with_input(command: &mut Command, input: &[u8]) -> Output {
    use std::io::Write;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut retries = 0;
    let mut child = loop {
        match command.spawn() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && retries < 80 =>
            {
                retries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            other => break other.expect("the binary runs"),
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child.wait_with_output().expect("output")
}

pub fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The name the release publishes this platform's binary under.
pub fn release_artifact() -> &'static str {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Checksums {
    Right,
    /// `checksums.txt` names another file's checksum for the binary.
    Wrong,
}

/// A person's machine: a home of its own whose editor runs the copy of the
/// binary under test in `~/.contextstream/bin`, set up for the hosted
/// connection; a project folder the sessions run in; and a PATH whose
/// `sudo` only records that it was called.
pub struct Machine {
    pub root: tempfile::TempDir,
    pub home: PathBuf,
    pub project: PathBuf,
    pub managed: PathBuf,
    pub shell_bin: PathBuf,
    pub sudo_log: PathBuf,
}

/// What a release's binary does when it is started as an editor starts a
/// server: see [`Machine::release_that_serves`].
fn serves_after(first: &str) -> String {
    format!(
        "  '') echo serves >> \"$HOME/new-binary-calls.log\"; {first}; CONTEXTSTREAM_DISABLE_SELF_UPDATE=1 exec {} ;;\n",
        quoted(env!("CARGO_BIN_EXE_contextstream-mcp"))
    )
}

impl Machine {
    pub fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let project = root.path().join("project");
        let tmp = root.path().join("tmp");
        for dir in [&home, &project, &tmp] {
            std::fs::create_dir_all(dir).expect("folder");
        }
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let managed = home.join(".contextstream").join("bin").join(BINARY);
        place_this_release(&managed);
        // Setup chose the hosted connection for this machine's editors.
        std::fs::write(
            home.join(".contextstream").join("setup-transport-mode"),
            "remote\n",
        )
        .expect("transport");
        let sudo_log = root.path().join("sudo.log");
        script(
            &root.path().join("sudo-bin").join("sudo"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
                sudo_log.display()
            ),
        );
        let shell_bin = root.path().join("shell-bin");
        std::fs::create_dir_all(&shell_bin).expect("shell bin");
        Self {
            home,
            project,
            managed,
            shell_bin,
            sudo_log,
            root,
        }
    }

    pub fn path(&self) -> std::ffi::OsString {
        std::env::join_paths([
            self.root.path().join("sudo-bin").as_path(),
            self.shell_bin.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .expect("PATH")
    }

    /// A folder laid out like the release bucket, naming `version` as the
    /// latest release. Its binary is a script that reports `version` and, run
    /// for anything else, appends its arguments to `~/new-binary-calls.log`.
    pub fn release(&self, version: &str, checksums: Checksums) -> PathBuf {
        self.release_answering_after(version, checksums, 0)
    }

    /// [`Machine::release`], whose binary takes `seconds` to say its version.
    pub fn release_answering_after(
        &self,
        version: &str,
        checksums: Checksums,
        seconds: u32,
    ) -> PathBuf {
        self.publish(version, checksums, &format!("sleep {seconds};"), "")
    }

    /// [`Machine::release`], whose binary, started as an editor starts a
    /// server (with no arguments), logs `serves`, runs the shell command
    /// `first` and goes on as the binary under test in the same process. That
    /// one installs nothing over itself.
    pub fn release_that_serves(&self, version: &str, first: &str) -> PathBuf {
        self.publish(version, Checksums::Right, "", &serves_after(first))
    }

    /// [`Machine::release_that_serves`], which is not installed before
    /// [`Machine::let_it_install`].
    pub fn release_that_waits(&self, version: &str) -> PathBuf {
        self.publish(
            version,
            Checksums::Right,
            &format!(
                "until [ -e {} ]; do sleep 0.02; done;",
                quoted(&self.may_install().to_string_lossy())
            ),
            &serves_after(":"),
        )
    }

    pub fn let_it_install(&self) {
        std::fs::write(self.may_install(), "").expect("let it install");
    }

    fn may_install(&self) -> PathBuf {
        self.root.path().join("may-install")
    }

    /// [`Machine::release`], whose binary can be installed and not started:
    /// the installation's last step takes away its right to be run.
    pub fn release_that_cannot_be_started(&self, version: &str) -> PathBuf {
        self.publish(
            version,
            Checksums::Right,
            "",
            "  update-rules) printf '%s\\n' \"$*\" >> \"$HOME/new-binary-calls.log\"; case \"$2\" in --scope=project) chmod a-x \"$0\" ;; esac ;;\n",
        )
    }

    fn publish(
        &self,
        version: &str,
        checksums: Checksums,
        before_the_version: &str,
        more_cases: &str,
    ) -> PathBuf {
        use sha2::Digest;
        let base = self.root.path().join(format!("release-{version}"));
        let body = format!(
            "#!/bin/sh\n# {}\ncase \"$1\" in\n  --version) {before_the_version} echo '{BINARY} {version}' ;;\n{more_cases}  *) printf '%s\\n' \"$*\" >> \"$HOME/new-binary-calls.log\" ;;\nesac\n",
            "padding ".repeat(200)
        );
        let summed = match checksums {
            Checksums::Right => body.clone(),
            Checksums::Wrong => format!("{body}# not what was published\n"),
        };
        let line = format!(
            "{}  {}\n",
            hex::encode(sha2::Sha256::digest(summed.as_bytes())),
            release_artifact()
        );
        for channel in [format!("v{version}"), "latest".to_string()] {
            let dir = base.join(&channel);
            std::fs::create_dir_all(&dir).expect("release folder");
            std::fs::write(dir.join(release_artifact()), &body).expect("binary");
            std::fs::write(dir.join("checksums.txt"), &line).expect("checksums");
        }
        std::fs::write(
            base.join("latest").join("version.json"),
            format!("{{\"version\": \"{version}\"}}\n"),
        )
        .expect("version.json");
        base
    }

    /// `binary` run as this machine's editor runs it: no terminal, the
    /// machine's home and PATH, the release folder `release`.
    pub fn command(&self, binary: &Path, release: &Path) -> Command {
        let dead_proxy = "http://127.0.0.1:9";
        let mut command = Command::new(binary);
        command
            .current_dir(&self.project)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("PATH", self.path())
            .env("TMPDIR", self.root.path().join("tmp"))
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env("NO_COLOR", "1")
            .env("HTTPS_PROXY", dead_proxy)
            .env("https_proxy", dead_proxy)
            .env("HTTP_PROXY", dead_proxy)
            .env("http_proxy", dead_proxy)
            .env("ALL_PROXY", dead_proxy)
            .env(
                "CONTEXTSTREAM_RELEASE_BASE_URL",
                format!("file://{}", release.display()),
            );
        command
    }

    /// Claude Code's session-start hook, run by `binary`.
    pub fn session_start(&self, binary: &Path, release: &Path) -> Output {
        let input = json!({
            "session_id": "helper-auto-update-session",
            "cwd": self.project,
            "hook_event_name": "SessionStart",
            "source": "startup",
        });
        output_with_input(
            self.command(binary, release)
                .args(["hook", "session-start"])
                .env("HOOK_EVENT_NAME", "SessionStart"),
            input.to_string().as_bytes(),
        )
    }

    pub fn state_dir(&self) -> PathBuf {
        self.home.join(".contextstream").join("helper-update")
    }

    /// What the background update recorded, as it is now.
    pub fn state(&self) -> Value {
        std::fs::read_to_string(self.state_dir().join("state.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null)
    }

    /// What the next background update recorded, once it has finished: a
    /// finished record other than `before`, what the last one recorded.
    pub fn wait_for_run(&self, before: &Value) -> Value {
        let deadline = Instant::now() + RUN_WAIT;
        loop {
            let state = self.state();
            if state["finished_at"].as_u64().is_some_and(|at| at > 0) && state != *before {
                return state;
            }
            assert!(
                Instant::now() < deadline,
                "no background update of {} finished within {RUN_WAIT:?}. Its log:\n{}",
                self.managed.display(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.state_dir().join("log")).unwrap_or_default()
    }

    pub fn sudo_calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.sudo_log)
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The arguments of each run of an installed release's binary.
    pub fn new_binary_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.home.join("new-binary-calls.log"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The files in the editor's binary folder.
    pub fn bin_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.managed.parent().unwrap())
            .expect("bin")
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
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

/// Whether `/` is a folder of root's that this user cannot write.
pub fn root_folder_is_out_of_reach() -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    euid != 0 && std::fs::metadata("/").is_ok_and(|metadata| metadata.uid() == 0)
}

/// `script`, which runs a command with a terminal, when it is on this
/// machine.
pub fn terminal_runner() -> Option<PathBuf> {
    ["/usr/bin/script", "/bin/script"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

/// A shell word for `text`.
pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
