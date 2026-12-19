//! `contextstream-mcp where`, `off`, `on` and `configure --active`, run as
//! the real program against a temporary home folder.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FINGERPRINT: &str = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

struct Machine {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(base.join("home")).unwrap();
        Self { _temp: temp, base }
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.base.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn checkout(&self, path: &str) -> PathBuf {
        let root = self.base.join(path);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        root
    }

    fn linked_checkout(&self, path: &str) -> PathBuf {
        let root = self.checkout(path);
        self.write(
            &format!("{path}/.git/contextstream/repository-id"),
            FINGERPRINT,
        );
        self.write(
            &format!("{path}/.contextstream/config.json"),
            &serde_json::json!({
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "project_name": "app",
                "checkout_root": root,
                "repository_fingerprint": FINGERPRINT,
            })
            .to_string(),
        );
        root
    }

    /// Run the program in `cwd` with this machine's home folder, no
    /// credentials, and an API address nothing listens on.
    fn run(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let home = self.base.join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", "http://127.0.0.1:9")
            .env("NO_COLOR", "1");
        for (name, value) in env {
            command.env(name, value);
        }
        command.output().unwrap()
    }

    fn where_json(&self, folder: &Path, env: &[(&str, &str)]) -> serde_json::Value {
        let output = self.run(folder, &["where", "--json"], env);
        assert!(output.status.success(), "{}", text(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn list(&self) -> serde_json::Value {
        let raw = std::fs::read_to_string(self.base.join("home/.contextstream/active.json"));
        raw.map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap_or(serde_json::Value::Null)
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

#[test]
fn where_off_and_on_in_a_linked_checkout() {
    let machine = Machine::new();
    let app = machine.linked_checkout("work/app");
    let src = app.join("src");
    let app_text = app.to_str().unwrap();

    // A fresh machine: on, and nothing is written by asking.
    let output = machine.run(&src, &["where"], &[]);
    assert!(output.status.success());
    let lines: Vec<String> = text(&output.stdout).lines().map(str::to_string).collect();
    assert_eq!(
        lines,
        [
            format!(
                "ContextStream is on in {app_text}: it is linked to the project app ({PROJECT})."
            ),
            format!("Turn it off: contextstream-mcp off {app_text}"),
            "Setting: on everywhere, the default: this machine has not chosen, and no choice of your account is known here.".to_string(),
        ]
    );
    let json = machine.where_json(&src, &[]);
    assert_eq!(json["setting"], "everywhere");
    assert_eq!(json["setting_source"], "default");
    assert_eq!(json["setting_explicit"], false);
    assert_eq!(json["state"], "on");
    assert_eq!(json["reason"], "linked_project");
    assert_eq!(json["root"], app_text);
    assert_eq!(
        json["change_command"],
        format!("contextstream-mcp off {app_text}")
    );
    assert!(!machine.base.join("home/.contextstream").exists());

    // off: an entry for the checkout; the link and the project stay.
    let config = std::fs::read_to_string(app.join(".contextstream/config.json")).unwrap();
    let output = machine.run(&src, &["off"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "ContextStream is off in {app_text} and everything under it, on this machine."
        )),
        "{said}"
    );
    assert!(
        said.contains(&format!("Nothing was deleted: the project app ({PROJECT}) and its memory stay, and other machines are not affected.")),
        "{said}"
    );
    assert!(
        said.contains(&format!("Undo: contextstream-mcp on {app_text}")),
        "{said}"
    );
    assert_eq!(
        machine.list()["folders"],
        serde_json::json!([{ "path": app_text, "state": "off" }])
    );
    assert_eq!(
        std::fs::read_to_string(app.join(".contextstream/config.json")).unwrap(),
        config
    );
    let json = machine.where_json(&src, &[]);
    assert_eq!(json["state"], "off");
    assert_eq!(json["reason"], "machine_list");
    assert_eq!(json["entry"]["path"], app_text);
    assert_eq!(
        json["change_command"],
        format!("contextstream-mcp on {app_text}")
    );

    // The environment comes first, in both directions.
    let json = machine.where_json(&src, &[("CONTEXTSTREAM_ACTIVE", "on")]);
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("on"), Some("env"))
    );

    // on: the entry goes; the folder is linked already, so no account is
    // needed.
    let output = machine.run(&src, &["on"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.starts_with(&format!("ContextStream is on in {app_text}:")),
        "{said}"
    );
    assert!(
        said.contains(&format!("Undo: contextstream-mcp off {app_text}")),
        "{said}"
    );
    assert_eq!(machine.list()["folders"], serde_json::json!([]));
    assert_eq!(machine.where_json(&src, &[])["reason"], "linked_project");

    // Both changes are recorded with the file before them.
    let audit: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(machine.base.join("home/.contextstream/active-audit.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(audit.as_array().unwrap().len(), 2);
    assert_eq!(audit[0]["command"], "off");
    assert_eq!(audit[0]["previous"], serde_json::Value::Null);
    assert_eq!(audit[1]["command"], "on");
    assert_eq!(audit[1]["previous"], audit[0]["current"]);
}

#[test]
fn the_setting_decides_for_a_folder_that_is_not_linked() {
    let machine = Machine::new();
    let tool = machine.checkout("work/tool");
    let linked = machine.linked_checkout("work/app");
    let tool_text = tool.to_str().unwrap();

    let json = machine.where_json(&tool, &[]);
    assert_eq!(json["reason"], "setting_everywhere");
    assert_eq!(json["setting_explicit"], false);

    let output = machine.run(&tool, &["configure", "--active", "projects"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(said.contains("on only in your projects"), "{said}");
    assert!(
        said.contains("Undo: contextstream-mcp configure --active account"),
        "{said}"
    );
    assert_eq!(machine.list()["active"], "projects");

    let output = machine.run(&tool.join("src"), &["where"], &[]);
    let lines: Vec<String> = text(&output.stdout).lines().map(str::to_string).collect();
    assert_eq!(
        lines,
        [
            format!("ContextStream is off in {tool_text}: it is not linked to a project, and this machine has ContextStream on only in projects."),
            format!("Turn it on: contextstream-mcp on {tool_text}"),
            "Setting: on only in your projects, chosen on this machine. To follow your account's choice instead: contextstream-mcp configure --active account".to_string(),
        ]
    );
    assert_eq!(machine.where_json(&tool, &[])["setting_source"], "machine");
    // The linked checkout stays on.
    assert_eq!(machine.where_json(&linked, &[])["reason"], "linked_project");
    assert_eq!(machine.where_json(&linked, &[])["state"], "on");

    // The environment keeps it off whatever `on` does: exit 1, and why.
    let output = machine.run(&tool, &["on"], &[("CONTEXTSTREAM_ACTIVE", "off")]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("CONTEXTSTREAM_ACTIVE=off is set"));

    // on, without an account to link the folder with (and no terminal to
    // ask on): it ends on through an entry of its own, and the command says
    // it is not linked yet and what to do first. It promises no project.
    let output = machine.run(&tool, &["on"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "ContextStream is on in {tool_text}: this machine's list has the folder {tool_text} on."
        )),
        "{said}"
    );
    assert!(
        said.contains(
            "It is not linked to a project yet.\n  There are no ContextStream credentials to link it with ("
        ),
        "{said}"
    );
    assert!(
        said.contains("\n  Run `contextstream-mcp setup` first.\n"),
        "{said}"
    );
    assert!(!said.contains("first session"), "{said}");
    assert!(
        said.contains(&format!("Undo: contextstream-mcp off {tool_text}")),
        "{said}"
    );
    let json = machine.where_json(&tool, &[]);
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("on"), Some("machine_list"))
    );
    // off takes it back to the setting's answer for this folder.
    assert!(machine.run(&tool, &["off"], &[]).status.success());
    assert_eq!(machine.where_json(&tool, &[])["state"], "off");

    // The checkout's own file turns a linked checkout off; `true` does
    // nothing for an unlinked one.
    machine.write(
        "work/tool/.contextstream/config.json",
        r#"{"active": true}"#,
    );
    assert_eq!(machine.where_json(&tool, &[])["reason"], "machine_list");
    let other = machine.checkout("work/other");
    machine.write(
        "work/other/.contextstream/config.json",
        r#"{"active": true}"#,
    );
    assert_eq!(
        machine.where_json(&other, &[])["reason"],
        "setting_projects"
    );
    let mut config: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(linked.join(".contextstream/config.json")).unwrap(),
    )
    .unwrap();
    config["active"] = serde_json::Value::Bool(false);
    machine.write("work/app/.contextstream/config.json", &config.to_string());
    let json = machine.where_json(&linked, &[]);
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("off"), Some("repo_file"))
    );
    let output = machine.run(&linked, &["on"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("says \"active\": false"));

    // Back to everywhere.
    let output = machine.run(&tool, &["configure", "--active", "everywhere"], &[]);
    assert!(output.status.success());
    assert_eq!(
        machine.where_json(&other, &[])["reason"],
        "setting_everywhere"
    );
    assert_eq!(machine.where_json(&other, &[])["setting_explicit"], true);
    // The folder turned off by hand stays off.
    assert_eq!(machine.where_json(&tool, &[])["reason"], "machine_list");
}

#[test]
fn a_pattern_turns_folders_off_and_on_again() {
    let machine = Machine::new();
    let acme = machine.checkout("home/clients/acme");
    let own = machine.checkout("home/dev/own");

    let output = machine.run(&own, &["off", "~/clients/**"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains("every folder that matches ~/clients/**"),
        "{said}"
    );
    assert!(
        said.contains("Undo: contextstream-mcp on '~/clients/**'"),
        "{said}"
    );
    assert_eq!(
        machine.list()["folders"],
        serde_json::json!([{ "glob": "~/clients/**", "state": "off" }])
    );
    let json = machine.where_json(&acme.join("src"), &[]);
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("off"), Some("machine_list"))
    );
    assert_eq!(machine.where_json(&own, &[])["state"], "on");

    // off for the home folder does not reach the projects under it.
    let output = machine.run(&own, &["off", "~"], &[]);
    assert!(output.status.success());
    assert!(text(&output.stdout).contains("not the folders under it"));
    assert_eq!(machine.where_json(&own, &[])["state"], "on");

    let output = machine.run(&own, &["on", "~/clients/**"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(machine.where_json(&acme, &[])["state"], "on");
}

#[test]
fn configure_active_account_takes_this_machines_setting_away() {
    let machine = Machine::new();
    let tool = machine.checkout("work/tool");
    let other = machine.checkout("work/other");

    // Nothing chosen: nothing to take away, and no file is made.
    let output = machine.run(&tool, &["configure", "--active", "account"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).starts_with(
            "Already set: this machine follows your account's choice. None is known here, so ContextStream is on everywhere, the default."
        ),
        "{}",
        text(&output.stdout)
    );
    assert!(!machine
        .base
        .join("home/.contextstream/active.json")
        .exists());

    // Chosen, with a folder turned off.
    assert!(machine
        .run(&tool, &["configure", "--active", "projects"], &[])
        .status
        .success());
    assert!(machine.run(&tool, &["off"], &[]).status.success());
    assert_eq!(machine.where_json(&other, &[])["setting_source"], "machine");

    let output = machine.run(&tool, &["configure", "--active", "account"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    for line in [
        "This machine now follows your account's choice. None is known here, so ContextStream is on everywhere, the default.",
        "ContextStream is now on in every folder on this machine, except the folders you turned off.",
        "Undo: contextstream-mcp configure --active projects",
        "See a folder's state: contextstream-mcp where [path]",
    ] {
        assert!(said.lines().any(|said| said == line), "{line}\n{said}");
    }
    let list = machine.list();
    assert!(list.get("active").is_none(), "{list}");
    assert_eq!(list["folders"][0]["state"], "off");
    let json = machine.where_json(&other, &[]);
    assert_eq!(json["setting"], "everywhere");
    assert_eq!(json["setting_source"], "default");
    assert_eq!(json["setting_explicit"], false);
    assert_eq!(machine.where_json(&tool, &[])["reason"], "machine_list");
}

/// A machine that followed its account's choice, choosing for itself, is
/// told how to follow the account again; the undo does so.
#[test]
fn configure_active_on_a_machine_that_follows_the_account_says_how_to_follow_it_again() {
    let machine = Machine::new();
    let tool = machine.checkout("work/tool");
    // The account's choice as this machine last read it, and no setting of
    // this machine's own.
    machine.write(
        "home/.contextstream/active-account.json",
        &serde_json::json!({
            "version": 1,
            "active": "projects",
            "read_at": "2026-12-18T10:00:00Z"
        })
        .to_string(),
    );
    let json = machine.where_json(&tool, &[]);
    assert_eq!(json["setting"], "projects", "{json}");
    assert_eq!(json["setting_source"], "account", "{json}");

    let output = machine.run(&tool, &["configure", "--active", "everywhere"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    for line in [
        "ContextStream is now on in every folder on this machine, except the folders you turned off.",
        "Undo: contextstream-mcp configure --active account",
        "See a folder's state: contextstream-mcp where [path]",
    ] {
        assert!(said.lines().any(|said| said == line), "{line}\n{said}");
    }
    assert_eq!(machine.list()["active"], "everywhere");
    assert_eq!(machine.where_json(&tool, &[])["setting_source"], "machine");

    // The undo: the machine follows its account's choice again.
    let output = machine.run(&tool, &["configure", "--active", "account"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.lines().any(|line| line
            == "This machine now follows your account's choice: ContextStream is on only in your projects."),
        "{said}"
    );
    let list = machine.list();
    assert!(list.get("active").is_none(), "{list}");
    let json = machine.where_json(&tool, &[]);
    assert_eq!(json["setting"], "projects", "{json}");
    assert_eq!(json["setting_source"], "account", "{json}");
    assert_eq!(json["setting_explicit"], false, "{json}");
}

/// `git` in `dir`, with no configuration of the machine it runs on.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.test")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.test")
        .output()
        .expect("git is needed for this test");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        text(&output.stderr)
    );
    text(&output.stdout)
}

/// Every file under `root` with its bytes: the checkout's own files, and
/// setup's copies of a person's rules files in `.git/contextstream-backups`;
/// nothing else of `.git`.
fn files_in(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, root: &Path, found: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if relative.starts_with(".git") && !relative.starts_with(".git/contextstream-backups") {
                if relative == Path::new(".git") {
                    let backups = path.join("contextstream-backups");
                    if backups.is_dir() {
                        walk(&backups, root, found);
                    }
                }
                continue;
            }
            if path.is_dir() {
                walk(&path, root, found);
            } else {
                found.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut found = std::collections::BTreeMap::new();
    walk(root, root, &mut found);
    found
}

impl Machine {
    /// This machine's setup chose `clients`.
    fn set_up_for(&self, clients: &[&str]) {
        self.write(
            "home/.contextstream/installation.json",
            &serde_json::json!({
                "schema_version": 1,
                "installation_id": "55555555-5555-4555-8555-555555555555",
                "created_at": "2026-11-03T00:00:00Z",
                "configured_clients": clients,
                "last_install_completed_at": "2026-11-03T00:00:00Z"
            })
            .to_string(),
        );
    }

    /// A Git checkout at `path` with one commit.
    fn committed_checkout(&self, path: &str) -> PathBuf {
        let root = self.base.join(path);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("README.md"), "# app\n").unwrap();
        git(&root, &["add", "README.md"]);
        git(&root, &["commit", "-qm", "first"]);
        root
    }
}

const PATH: (&str, &str) = ("PATH", "/usr/bin:/bin");

#[test]
fn off_then_on_puts_back_the_same_rules_files_and_git_status_is_as_before() {
    let machine = Machine::new();
    machine.set_up_for(&["claude", "codex"]);
    let update_rules = [
        "update-rules",
        "--scope=project",
        "--editors=claude,codex",
        "--workspace-id=22222222-2222-4222-8222-222222222222",
        "--workspace-name=Testing",
    ];

    // Rules files Git shows (`update-rules` writes them for the team to
    // commit), and rules files kept out of Git in `.git/info/exclude`.
    for (name, kept_out) in [("work/shown", false), ("work/kept-out", true)] {
        let app = machine.committed_checkout(name);
        if !kept_out {
            // The person's own notes, not in Git: the block goes under them,
            // and setup keeps a copy of the file as it was.
            std::fs::write(app.join("AGENTS.md"), "# Team notes\n").unwrap();
        }
        let output = machine.run(&app, &update_rules, &[PATH]);
        assert!(output.status.success(), "{}", text(&output.stderr));
        let before = files_in(&app);
        let written: Vec<&PathBuf> = before
            .keys()
            .filter(|path| *path != Path::new("README.md"))
            .collect();
        assert!(!written.is_empty(), "{name}: no rules written");
        if kept_out {
            let exclude: String = written
                .iter()
                .map(|path| format!("/{}\n", path.display()))
                .collect();
            std::fs::write(app.join(".git/info/exclude"), exclude).unwrap();
        }
        let status = git(&app, &["status", "--porcelain"]);
        assert_eq!(status.is_empty(), kept_out, "{name}: {status}");

        let output = machine.run(&app, &["off"], &[PATH]);
        assert!(output.status.success(), "{}", text(&output.stderr));
        let said = text(&output.stdout);
        assert!(
            said.contains("Removed ContextStream's rules from"),
            "{name}: {said}"
        );
        assert_ne!(files_in(&app), before, "{name}");
        if kept_out {
            assert_eq!(git(&app, &["status", "--porcelain"]), status, "{name}");
        }

        let output = machine.run(&app, &["on"], &[PATH]);
        assert!(output.status.success(), "{}", text(&output.stderr));
        let said = text(&output.stdout);
        assert!(
            said.contains("Put ContextStream's rules back in"),
            "{name}: {said}"
        );
        assert_eq!(files_in(&app), before, "{name}");
        assert_eq!(git(&app, &["status", "--porcelain"]), status, "{name}");

        // What was kept for the folder is gone with it; the file is the
        // person's alone.
        let record = machine
            .base
            .join("home/.contextstream/rules-turned-off.json");
        if record.exists() {
            let text = std::fs::read_to_string(&record).unwrap();
            assert!(!text.contains(app.to_str().unwrap()), "{name}: {text}");
        }
    }
    #[cfg(unix)]
    {
        // Kept between `off` and `on`, readable by the person alone.
        use std::os::unix::fs::PermissionsExt;
        let app = machine.base.join("work/shown");
        assert!(machine.run(&app, &["off"], &[PATH]).status.success());
        let record = machine
            .base
            .join("home/.contextstream/rules-turned-off.json");
        let mode = std::fs::metadata(&record).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(machine.run(&app, &["on"], &[PATH]).status.success());
        assert!(!record.exists());
    }
}

#[test]
fn on_writes_the_rules_a_folder_needs_without_changing_git_status() {
    let machine = Machine::new();
    machine.set_up_for(&["claude", "codex"]);
    let app = machine.committed_checkout("work/billing");
    assert!(machine
        .run(&app, &["configure", "--active", "projects"], &[PATH])
        .status
        .success());
    let status = git(&app, &["status", "--porcelain"]);
    let before = files_in(&app);

    // Never turned off: nothing to put back. Codex gets no global block
    // under `projects`, so its rules are this folder's own file, kept out of
    // Git.
    let output = machine.run(&app, &["on"], &[PATH]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    let agents = app.join("AGENTS.md");
    assert!(
        said.contains(&format!(
            "Wrote ContextStream's rules to {}",
            agents.display()
        )),
        "{said}"
    );
    assert!(std::fs::read_to_string(&agents)
        .unwrap()
        .contains("<contextstream>"));
    assert_ne!(files_in(&app), before);
    assert_eq!(git(&app, &["status", "--porcelain"]), status);
}

/// `on` then `off` in a folder linked to no project, for an editor that
/// reads the rules file `on` writes in `.contextstream/` (Gemini CLI): the
/// folder is as it was, with no empty `.contextstream/` left, and `off`
/// names no project, since the folder has none.
#[test]
fn on_then_off_leaves_the_folder_as_it_was() {
    let machine = Machine::new();
    machine.set_up_for(&["gemini"]);
    let app = machine.committed_checkout("work/notes");
    assert!(machine
        .run(&app, &["configure", "--active", "projects"], &[PATH])
        .status
        .success());
    let before = files_in(&app);
    let status = git(&app, &["status", "--porcelain"]);

    let output = machine.run(&app, &["on"], &[PATH]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let shared = app.join(".contextstream").join("rules.md");
    assert!(shared.is_file(), "{}", text(&output.stdout));

    let output = machine.run(&app, &["off"], &[PATH]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains("\nNothing was deleted, and other machines are not affected.\n"),
        "{said}"
    );
    assert!(!said.contains("Nothing was deleted: the project"), "{said}");
    assert!(!app.join(".contextstream").exists(), "{said}");
    assert_eq!(files_in(&app), before);
    assert_eq!(git(&app, &["status", "--porcelain"]), status);

    // `on` puts the rules back, folder and all.
    let output = machine.run(&app, &["on"], &[PATH]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(shared.is_file(), "{}", text(&output.stdout));

    // A `.contextstream/` that holds anything else stays, with it.
    std::fs::write(app.join(".contextstream").join("notes.txt"), "mine").unwrap();
    let output = machine.run(&app, &["off"], &[PATH]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!shared.exists());
    assert_eq!(
        std::fs::read_to_string(app.join(".contextstream").join("notes.txt")).unwrap(),
        "mine"
    );
}

#[test]
fn off_leaves_a_rules_file_git_cannot_answer_for() {
    let machine = Machine::new();
    machine.set_up_for(&["codex"]);
    let app = machine.committed_checkout("work/team");
    let output = machine.run(
        &app,
        &[
            "update-rules",
            "--scope=project",
            "--editors=codex",
            "--workspace-id=22222222-2222-4222-8222-222222222222",
        ],
        &[PATH],
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    let agents = app.join("AGENTS.md");
    git(&app, &["add", "AGENTS.md"]);
    git(&app, &["commit", "-qm", "team rules"]);
    let with_block = std::fs::read(&agents).unwrap();
    // Git cannot read this checkout's index any more: it cannot say
    // whether it tracks the file.
    std::fs::write(app.join(".git/index"), b"garbage").unwrap();

    let output = machine.run(&app, &["off"], &[PATH]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "Left {} as it is: Git could not say whether it tracks it, so it may be the whole team's.",
            agents.display()
        )),
        "{said}"
    );
    assert_eq!(std::fs::read(&agents).unwrap(), with_block);
}

#[test]
fn on_is_refused_where_a_folder_is_too_broad_to_be_a_project() {
    let machine = Machine::new();
    let home = machine.base.join("home");
    let home_text = home.to_str().unwrap();
    let projects = r#"{"version":1,"active":"projects"}"#;
    machine.write("home/.contextstream/active.json", projects);
    let refused = |folder: &str| {
        format!(
            "{folder} is too broad to link as a project, so `on` changes nothing there. Open a project folder and run `contextstream-mcp on` in it.\n"
        )
    };

    // `where` in the home folder: off, and no command that turns it on.
    let output = machine.run(&home, &["where"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let lines: Vec<String> = text(&output.stdout).lines().map(str::to_string).collect();
    assert_eq!(
        lines[..2],
        [
            format!("ContextStream is off in {home_text}: it is not linked to a project, and this machine has ContextStream on only in projects."),
            format!("{home_text} is too broad to link as a project. Open a project folder and run `contextstream-mcp on` in it."),
        ]
    );
    assert!(machine.where_json(&home, &[])["change_command"].is_null());

    // `on` there: one line, exit 1, nothing written. The same with a path,
    // with --project-id, in the temporary folder itself and in Downloads
    // itself.
    let tool = machine.checkout("work/tool");
    let downloads = home.join("Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let tmp = std::fs::canonicalize("/tmp").unwrap();
    for (cwd, args, folder) in [
        (&home, vec!["on"], home_text),
        (&tool, vec!["on", home_text], home_text),
        (&home, vec!["on", "--project-id", PROJECT], home_text),
        (&tool, vec!["on", "/tmp"], tmp.to_str().unwrap()),
        (&home, vec!["on", "Downloads"], downloads.to_str().unwrap()),
    ] {
        let output = machine.run(cwd, &args, &[]);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(text(&output.stderr), refused(folder), "{args:?}");
        assert_eq!(text(&output.stdout), "", "{args:?}");
        assert_eq!(
            std::fs::read_to_string(home.join(".contextstream/active.json")).unwrap(),
            projects,
            "{args:?}"
        );
    }
    // A folder inside Downloads may be a project: on.
    let inside = machine.checkout("home/Downloads/tool");
    let output = machine.run(&inside, &["on"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(machine.where_json(&inside, &[])["state"], "on");

    // `off` stays allowed there, and `on` takes back what it wrote: under
    // `everywhere` that turns it on again.
    machine.write(
        "home/.contextstream/active.json",
        r#"{"version":1,"active":"everywhere"}"#,
    );
    let output = machine.run(&home, &["off"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).contains(&format!("Undo: contextstream-mcp on {home_text}")),
        "{}",
        text(&output.stdout)
    );
    let output = machine.run(&home, &["where"], &[]);
    assert!(
        text(&output.stdout).contains(&format!("Turn it on: contextstream-mcp on {home_text}")),
        "{}",
        text(&output.stdout)
    );
    let output = machine.run(&home, &["on"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).starts_with(&format!(
            "ContextStream is on in {home_text}: this machine has ContextStream on everywhere.\n{home_text} is no longer off in this machine's list.\nUndo: contextstream-mcp off {home_text}\n"
        )),
        "{}",
        text(&output.stdout)
    );
    assert_eq!(machine.list()["folders"], serde_json::json!([]));
    // On already there, with no entry to take back: `on` says so, and
    // succeeds. With --project-id it is still refused.
    let output = machine.run(&home, &["on"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!(
            "ContextStream is on in {home_text}: this machine has ContextStream on everywhere.\n"
        )
    );
    let output = machine.run(&home, &["on", "--project-id", PROJECT], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stderr), refused(home_text));
    assert_eq!(machine.list()["folders"], serde_json::json!([]));
    // Taken back under `projects`, it stays off and `on` says why. The Undo
    // `off` printed did its job, so it succeeds.
    machine.write(
        "home/.contextstream/active.json",
        r#"{"version":1,"active":"projects"}"#,
    );
    assert!(machine.run(&home, &["off"], &[]).status.success());
    let output = machine.run(&home, &["on"], &[]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).starts_with(&format!(
            "ContextStream is off in {home_text}: it is not linked to a project, and this machine has ContextStream on only in projects.\n{home_text} is no longer off in this machine's list.\n{home_text} is too broad to link as a project. Open a project folder and run `contextstream-mcp on` in it.\nUndo: contextstream-mcp off {home_text}\n"
        )),
        "{}",
        text(&output.stdout)
    );
    assert_eq!(machine.list()["folders"], serde_json::json!([]));
}

// ============================================================================
// `on` in a folder none of the account's projects fits: it makes the
// project, against a stand-in for the API on this machine.
// ============================================================================

const PERSONAL: &str = "66666666-6666-4666-8666-666666666666";
const TEAM: &str = "77777777-7777-4777-8777-777777777777";
const BILLING: &str = "88888888-8888-4888-8888-888888888888";

/// A stand-in for the API on this machine: the account's workspaces and
/// projects, and the projects `on` makes (`POST /api/v1/projects`), each
/// with the next id of [`StubApi::made_id`].
struct StubApi {
    url: String,
    made: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    _runtime: tokio::runtime::Runtime,
}

impl StubApi {
    fn start(workspaces: &[(&str, &str)], projects: Vec<serde_json::Value>) -> Self {
        use axum::{extract::Query, routing::get, Json, Router};
        use serde_json::{json, Value};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let workspaces: Vec<Value> = workspaces
            .iter()
            .map(|(id, name)| {
                json!({
                    "id": id,
                    "name": name,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                })
            })
            .collect();
        let projects = Arc::new(Mutex::new(projects));
        let made: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (listed, stored, made_here) = (
            Arc::clone(&projects),
            Arc::clone(&projects),
            Arc::clone(&made),
        );
        let app = Router::new()
            .route(
                "/api/v1/workspaces",
                get(move || {
                    let workspaces = workspaces.clone();
                    async move { Json(json!({ "data": { "items": workspaces } })) }
                }),
            )
            .route(
                "/api/v1/projects",
                get(move |Query(query): Query<HashMap<String, String>>| {
                    let listed = Arc::clone(&listed);
                    async move {
                        let page: u32 = query
                            .get("page")
                            .and_then(|page| page.parse().ok())
                            .unwrap_or(1);
                        let items: Vec<Value> = if page == 1 {
                            listed
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|project| {
                                    query.get("workspace_id").is_none_or(|workspace| {
                                        project["workspace_id"] == workspace.as_str()
                                    })
                                })
                                .cloned()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let total = items.len();
                        Json(json!({ "data": {
                            "items": items, "total": total, "page": page, "total_pages": 1
                        } }))
                    }
                })
                .post(move |Json(body): Json<Value>| {
                    let (stored, made) = (Arc::clone(&stored), Arc::clone(&made_here));
                    async move {
                        let mut made = made.lock().unwrap();
                        let project = json!({
                            "id": StubApi::made_id(made.len()),
                            "name": body["name"],
                            "workspace_id": body["workspace_id"],
                            "repository_url": body["repository_url"],
                            "path": body["path"],
                        });
                        made.push(body);
                        stored.lock().unwrap().push(project.clone());
                        Json(json!({ "data": project }))
                    }
                }),
            );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        runtime.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            url,
            made,
            _runtime: runtime,
        }
    }

    /// The id of the `index`th project made.
    fn made_id(index: usize) -> String {
        format!("44444444-4444-4444-8444-{:012}", index + 1)
    }

    /// The request bodies of the projects made, in order.
    fn made(&self) -> Vec<serde_json::Value> {
        self.made.lock().unwrap().clone()
    }

    /// The environment of a run against this API, with `PATH` for Git.
    fn env(&self) -> Vec<(&str, &str)> {
        vec![
            ("CONTEXTSTREAM_API_URL", self.url.as_str()),
            ("CONTEXTSTREAM_API_KEY", "stub-api-key"),
            PATH,
        ]
    }
}

fn billing_project() -> serde_json::Value {
    serde_json::json!({
        "id": BILLING,
        "name": "billing",
        "workspace_id": PERSONAL,
        "repository_url": "https://github.com/acme/billing.git",
    })
}

impl Machine {
    /// A plain folder at `path`, with a file and no Git.
    fn plain_folder(&self, path: &str) -> PathBuf {
        self.write(&format!("{path}/notes.md"), "# notes\n");
        self.base.join(path)
    }

    fn linked_project(&self, folder: &Path) -> Option<String> {
        self.link_field(folder, "project_id")
    }

    /// `field` of the link `folder` has, in its `.contextstream/config.json`.
    fn link_field(&self, folder: &Path, field: &str) -> Option<String> {
        let raw = std::fs::read_to_string(folder.join(".contextstream/config.json")).ok()?;
        serde_json::from_str::<serde_json::Value>(&raw).ok()?[field]
            .as_str()
            .map(str::to_string)
    }
}

/// `on --yes` with no terminal: none of the account's projects fits, so it
/// makes one named after the folder, with the repository's credential-free
/// address and the checkout's path, in the only workspace, and links the
/// folder to it as it links a project it found: not pinned, recorded in the
/// link audit.
#[test]
fn on_with_yes_makes_the_project_none_fits_and_links_the_folder() {
    let machine = Machine::new();
    let api = StubApi::start(&[(PERSONAL, "Personal")], vec![billing_project()]);
    let tool = machine.committed_checkout("work/tool");
    git(
        &tool,
        &[
            "remote",
            "add",
            "origin",
            "https://someone:secret@github.com/acme/tool.git",
        ],
    );
    let tool_text = tool.to_str().unwrap();
    let id = StubApi::made_id(0);

    let output = machine.run(&tool, &["on", "--yes"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    let made = api.made();
    assert_eq!(made.len(), 1, "{said}");
    assert_eq!(made[0]["name"], "tool");
    assert_eq!(made[0]["workspace_id"], PERSONAL);
    assert_eq!(
        made[0]["repository_url"],
        "https://github.com/acme/tool.git"
    );
    // The checkout's path, as its link records it: with neither a repository
    // nor a path, the API would make the project a hosted workspace.
    assert_eq!(made[0]["path"], tool_text, "{}", made[0]);
    assert_eq!(
        machine.link_field(&tool, "checkout_root").as_deref(),
        Some(tool_text)
    );
    for line in [
        format!("Created the project tool in Personal ({id})."),
        format!("Linked {tool_text} to the project tool in Personal ({id}). The link is recorded in ~/.contextstream/link-audit.json."),
        format!("Undo: contextstream-mcp off {tool_text}"),
    ] {
        assert!(said.lines().any(|said| said == line), "{line}\n{said}");
    }
    assert!(!said.contains("not linked"), "{said}");
    assert!(!said.contains("first session"), "{said}");
    assert!(!said.contains("secret"), "{said}");
    assert_eq!(machine.linked_project(&tool), Some(id.clone()));
    let json = machine.where_json(&tool, &[]);
    assert_eq!(
        (json["state"].as_str(), json["reason"].as_str()),
        (Some("on"), Some("linked_project"))
    );
    assert!(!machine
        .base
        .join("home/.contextstream/link-pins.json")
        .exists());
    let audit =
        std::fs::read_to_string(machine.base.join("home/.contextstream/link-audit.json")).unwrap();
    assert!(audit.contains(&id), "{audit}");

    // Linked now: `on` again makes nothing.
    let output = machine.run(&tool, &["on", "--yes"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(api.made().len(), 1);
}

/// `on --yes` in a plain folder, with no Git: the project is made with the
/// folder's path, so the API keeps it the folder's (local, its source the
/// folder) rather than making it a scratch workspace hosted on ContextStream.
/// The path is the one the link records: the folder resolved, here reached
/// through a symbolic link.
#[test]
fn on_with_yes_in_a_plain_folder_makes_the_project_with_the_folders_path() {
    let machine = Machine::new();
    let api = StubApi::start(&[(PERSONAL, "Personal")], vec![billing_project()]);
    let notes = machine.plain_folder("work/notes");
    let notes_text = notes.to_str().unwrap();
    let through_a_link = machine.base.join("work/shortcut");
    std::os::unix::fs::symlink(&notes, &through_a_link).unwrap();

    let output = machine.run(
        &machine.base,
        &["on", through_a_link.to_str().unwrap(), "--yes"],
        &api.env(),
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    let made = api.made();
    assert_eq!(made.len(), 1, "{said}");
    assert_eq!(made[0]["name"], "notes", "{}", made[0]);
    assert_eq!(made[0]["workspace_id"], PERSONAL);
    assert_eq!(made[0]["path"], notes_text, "{}", made[0]);
    assert!(made[0].get("repository_url").is_none(), "{}", made[0]);
    assert_eq!(machine.linked_project(&notes), Some(StubApi::made_id(0)));
    assert_eq!(
        machine.link_field(&notes, "checkout_root").as_deref(),
        Some(notes_text)
    );
}

/// `on` with no terminal and no `--yes` makes nothing. It says the folder
/// is not linked yet and prints the commands that make or link a project;
/// the one that makes it works.
#[test]
fn on_without_a_terminal_or_yes_prints_the_command_that_makes_the_project() {
    let machine = Machine::new();
    let api = StubApi::start(&[(PERSONAL, "Personal")], vec![billing_project()]);
    let notes = machine.plain_folder("work/notes");
    let notes_text = notes.to_str().unwrap();

    let output = machine.run(&notes, &["on"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "It is not linked to a project yet.\n  None of your projects matches this folder.\n  Create a project for it in Personal: contextstream-mcp on {notes_text} --yes\n  Or link it to an existing one: contextstream-mcp on {notes_text} --project-id <UUID>\nUndo: contextstream-mcp off {notes_text}\n"
        )),
        "{said}"
    );
    assert!(!said.contains("first session"), "{said}");
    assert!(api.made().is_empty());
    assert_eq!(machine.linked_project(&notes), None);
    assert_eq!(machine.where_json(&notes, &[])["state"], "on");

    // The command it printed.
    let output = machine.run(&notes, &["on", notes_text, "--yes"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let made = api.made();
    assert_eq!(made.len(), 1);
    assert_eq!(made[0]["name"], "notes");
    assert!(made[0].get("repository_url").is_none(), "{}", made[0]);
    assert_eq!(made[0]["path"], notes_text, "{}", made[0]);
    assert_eq!(machine.linked_project(&notes), Some(StubApi::made_id(0)));
}

/// Several workspaces and none chosen on this machine: with no terminal to
/// ask in, `on --yes` makes nothing and prints the command for each. The
/// workspace this machine's setup chose, or --workspace-id, decides.
#[test]
fn with_several_workspaces_and_none_chosen_on_prints_the_command_for_each() {
    let machine = Machine::new();
    let api = StubApi::start(
        &[(PERSONAL, "Personal"), (TEAM, "Team")],
        vec![billing_project()],
    );
    let notes = machine.plain_folder("work/notes");
    let notes_text = notes.to_str().unwrap();

    let output = machine.run(&notes, &["on", "--yes"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "It is not linked to a project yet.\n  None of your projects matches this folder.\n  Create a project for it in one of your workspaces:\n    contextstream-mcp on {notes_text} --yes --workspace-id {PERSONAL}   # Personal\n    contextstream-mcp on {notes_text} --yes --workspace-id {TEAM}   # Team\n  Or link it to an existing one: contextstream-mcp on {notes_text} --project-id <UUID>\n"
        )),
        "{said}"
    );
    assert!(api.made().is_empty());

    // --workspace-id: in that workspace, which has no project yet.
    let output = machine.run(
        &notes,
        &["on", notes_text, "--yes", "--workspace-id", TEAM],
        &api.env(),
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(api.made()[0]["workspace_id"], TEAM);
    assert!(
        text(&output.stdout).contains(&format!(
            "Created the project notes in Team ({}).",
            StubApi::made_id(0)
        )),
        "{}",
        text(&output.stdout)
    );

    // The workspace this machine's setup chose: saved by setup, or (by a
    // setup before it was saved) carried by the editors' entries.
    for (index, (file, content)) in [
        (
            "home/.contextstream/installation.json",
            serde_json::json!({
                "schema_version": 1,
                "installation_id": "55555555-5555-4555-8555-555555555555",
                "created_at": "2026-11-03T00:00:00Z",
                "workspace_id": TEAM,
            }),
        ),
        (
            "home/.claude.json",
            serde_json::json!({ "mcpServers": { "contextstream": {
                "type": "http",
                "url": "https://mcp.contextstream.io/mcp",
                "headers": { "X-ContextStream-Workspace-Id": TEAM },
            } } }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let _ = std::fs::remove_file(machine.base.join("home/.contextstream/installation.json"));
        machine.write(file, &content.to_string());
        let folder = machine.plain_folder(&format!("work/notes-{index}"));
        let output = machine.run(&folder, &["on", "--yes"], &api.env());
        assert!(output.status.success(), "{}", text(&output.stderr));
        let made = api.made();
        assert_eq!(made.len(), index + 2, "{file}: {}", text(&output.stdout));
        assert_eq!(made[index + 1]["workspace_id"], TEAM, "{file}");
        assert_eq!(
            machine.linked_project(&folder),
            Some(StubApi::made_id(index + 1)),
            "{file}"
        );
    }
}

/// A project named like the folder in the workspace, which nothing shows to
/// be this folder's, is not made a second time.
#[test]
fn on_does_not_make_a_second_project_of_the_same_name() {
    let machine = Machine::new();
    let api = StubApi::start(
        &[(PERSONAL, "Personal")],
        vec![serde_json::json!({ "id": BILLING, "name": "Notes", "workspace_id": PERSONAL })],
    );
    let notes = machine.plain_folder("work/notes");
    let notes_text = notes.to_str().unwrap();

    let output = machine.run(&notes, &["on", "--yes"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.contains(&format!(
            "It is not linked to a project yet.\n  The workspace Personal has a project named Notes already ({BILLING}), and nothing shows that it is this folder's, so no other is made.\n  Link the folder to it: contextstream-mcp on {notes_text} --project-id {BILLING}\n"
        )),
        "{said}"
    );
    assert!(api.made().is_empty());
}

/// `on` for a pattern only takes the pattern out: it promises no project
/// and makes none.
#[test]
fn on_for_a_pattern_makes_and_promises_no_project() {
    let machine = Machine::new();
    let api = StubApi::start(&[(PERSONAL, "Personal")], Vec::new());
    let own = machine.plain_folder("home/dev/own");
    assert!(machine
        .run(&own, &["off", "~/clients/**"], &api.env())
        .status
        .success());
    let output = machine.run(&own, &["on", "~/clients/**"], &api.env());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let said = text(&output.stdout);
    assert!(
        said.starts_with("Removed the pattern ~/clients/** from this machine's list.\n"),
        "{said}"
    );
    assert!(!said.contains("first session"), "{said}");
    assert!(!said.contains("not linked"), "{said}");
    assert!(api.made().is_empty());
}
