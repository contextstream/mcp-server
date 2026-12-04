//! A home folder with Codex in it, for tests that run setup against it:
//! the helper binary where setup expects it, made-up credentials, and what
//! Codex writes when a person approves a hook.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mcp_server::setup::codex_hooks::{
    codex_hook_identity_hash_for_event, codex_hook_identity_hash_for_platform,
};
use serde_json::{json, Value};

pub const MARKER: &str = "--contextstream-managed-hook=v1";

pub struct Home {
    _temp: tempfile::TempDir,
    pub home: PathBuf,
    pub project: PathBuf,
}

impl Home {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        std::fs::create_dir_all(home.join(".codex")).expect("codex dir");
        std::fs::create_dir_all(&project).expect("project dir");
        // The helper the hooks run, where setup expects it.
        let helper = home
            .join(".contextstream")
            .join("bin")
            .join(if cfg!(windows) {
                "contextstream-mcp.exe"
            } else {
                "contextstream-mcp"
            });
        std::fs::create_dir_all(helper.parent().unwrap()).expect("bin dir");
        copy_outside_this_process(Path::new(env!("CARGO_BIN_EXE_contextstream-mcp")), &helper);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&helper).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&helper, perms).unwrap();
        }
        std::fs::write(
            home.join(".contextstream").join("credentials.json"),
            json!({"api_key": "a-made-up-key", "api_url": "http://127.0.0.1:9"}).to_string(),
        )
        .expect("credentials");
        Self {
            _temp: temp,
            home,
            project,
        }
    }

    pub fn hooks_path(&self) -> PathBuf {
        self.home.join(".codex").join("hooks.json")
    }

    pub fn hooks(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.hooks_path()).expect("hooks.json"))
            .expect("hooks.json parses")
    }

    pub fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CONTEXTSTREAM_") {
                cmd.env_remove(key);
            }
        }
        cmd.args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1");
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.output().expect("run contextstream-mcp")
    }

    pub fn update_hooks(&self, env: &[(&str, &str)]) -> String {
        let output = self.run(
            &["update-hooks", "--scope", "global", "--editors", "codex"],
            env,
        );
        assert!(
            output.status.success(),
            "update-hooks failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

/// Copy the built binary to `dest` in a child process (`cp`), so no
/// descriptor writing the copy is ever open in this test process, where
/// another test's fork could inherit it until that child runs its own
/// program, and running the copy (doctor runs the hooks setup wrote) would
/// fail with "Text file busy" (ETXTBSY) meanwhile: for longer the busier
/// the host.
#[cfg(unix)]
fn copy_outside_this_process(src: &Path, dest: &Path) {
    let status = Command::new("cp")
        .arg(src)
        .arg(dest)
        .status()
        .expect("run cp");
    assert!(
        status.success(),
        "cp {} {}: {status}",
        src.display(),
        dest.display()
    );
}

#[cfg(not(unix))]
fn copy_outside_this_process(src: &Path, dest: &Path) {
    std::fs::copy(src, dest).expect("copy helper");
}

/// The commands of ContextStream's own handlers under `event`.
pub fn managed(doc: &Value, event: &str) -> Vec<String> {
    commands(doc, event)
        .into_iter()
        .filter(|command| command.contains(MARKER))
        .collect()
}

pub fn commands(doc: &Value, event: &str) -> Vec<String> {
    let mut found = Vec::new();
    for group in doc["hooks"][event].as_array().into_iter().flatten() {
        for handler in group["hooks"].as_array().into_iter().flatten() {
            if let Some(command) = handler["command"].as_str() {
                found.push(command.to_string());
            }
        }
    }
    found
}

pub fn the_handler<'a>(doc: &'a Value, event: &str) -> (&'a Value, &'a Value) {
    for group in doc["hooks"][event].as_array().into_iter().flatten() {
        for handler in group["hooks"].as_array().into_iter().flatten() {
            if handler["command"]
                .as_str()
                .is_some_and(|command| command.contains(MARKER))
            {
                return (group, handler);
            }
        }
    }
    panic!("no managed {event} handler in {doc:#}");
}

/// What Codex writes to `~/.codex/config.toml` when a person approves the
/// hooks under `events` in `/hooks`: each handler's fingerprint, keyed by
/// the hooks file, the event and the handler's place in it.
pub fn approve(home: &Home, events: &[(&str, &str)]) {
    let doc = home.hooks();
    let mut config = String::new();
    for (event, label) in events {
        let groups = doc["hooks"][*event].as_array().expect("event groups");
        for (group_index, group) in groups.iter().enumerate() {
            for (handler_index, handler) in group["hooks"].as_array().unwrap().iter().enumerate() {
                if !handler["command"]
                    .as_str()
                    .is_some_and(|command| command.contains(MARKER))
                {
                    continue;
                }
                let hash = if *event == "PreToolUse" {
                    codex_hook_identity_hash_for_platform(group, handler, cfg!(windows))
                } else {
                    codex_hook_identity_hash_for_event(group, handler, cfg!(windows), event)
                }
                .expect("fingerprint");
                config.push_str(&format!(
                    "[hooks.state.\"{}:{label}:{group_index}:{handler_index}\"]\ntrusted_hash = \"{hash}\"\n\n",
                    home.hooks_path().display()
                ));
            }
        }
    }
    std::fs::write(home.home.join(".codex").join("config.toml"), config).unwrap();
}

pub fn doctor_hooks_check(home: &Home, env: &[(&str, &str)]) -> Value {
    let output = home.run(
        &[
            "doctor",
            "--json",
            "--scope",
            "global",
            "--editors",
            "codex",
        ],
        env,
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("doctor JSON");
    report["editors"][0]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["surface"] == "hooks")
        .expect("hooks check")
        .clone()
}
