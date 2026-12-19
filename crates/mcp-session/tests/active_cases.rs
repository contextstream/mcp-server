//! Runs `testing/on-off-by-folder/cases.json`: the cases every implementation
//! of "is ContextStream on in this folder" must agree on. The format is
//! described in the README next to the file.

use mcp_session::active::{
    decide, parse_account_file, resolve_active_in, ActiveContext, ActiveDecision, ActiveFile,
    FolderFacts, LinkSource, NormalizedPath, ProjectLink, ACCOUNT_FILE_NAME, ACTIVE_ENV,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const CASES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../testing/on-off-by-folder/cases.json"
);

fn load() -> Value {
    let text = std::fs::read_to_string(CASES).expect("read cases.json");
    serde_json::from_str(&text).expect("cases.json is JSON")
}

fn fill(text: &str, base: &str) -> String {
    text.replace("{home}", &format!("{base}/home"))
        .replace("{base}", base)
}

fn fill_value(value: &Value, base: &str) -> Value {
    match value {
        Value::String(text) => Value::String(fill(text, base)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| fill_value(item, base)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), fill_value(item, base)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn write_file(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// Create the `dirs`, `files` and `symlinks` of a case or a fixture.
#[cfg(unix)]
fn build(layout: &Value, base: &Path) {
    let base_text = base.to_str().unwrap();
    for dir in layout["dirs"].as_array().into_iter().flatten() {
        std::fs::create_dir_all(base.join(dir.as_str().unwrap())).unwrap();
    }
    for (path, content) in layout["files"].as_object().into_iter().flatten() {
        let content = match content {
            Value::String(text) => fill(text, base_text),
            other => serde_json::to_string_pretty(&fill_value(other, base_text)).unwrap(),
        };
        write_file(&base.join(path), &content);
    }
    for (link, target) in layout["symlinks"].as_object().into_iter().flatten() {
        let link = base.join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(base.join(target.as_str().unwrap()), link).unwrap();
    }
}

/// The text of `active.json` for a case: `list_raw` as written, else the
/// `setting` and `list` in the file's format, else no file.
fn list_text(case: &Value, base: &str) -> Option<String> {
    if let Some(raw) = case["list_raw"].as_str() {
        return Some(fill(raw, base));
    }
    if case.get("setting").is_none() && case.get("list").is_none() {
        return None;
    }
    let mut file = serde_json::json!({ "version": 1 });
    if let Some(setting) = case.get("setting") {
        file["active"] = setting.clone();
    }
    file["folders"] = fill_value(case.get("list").unwrap_or(&serde_json::json!([])), base);
    Some(serde_json::to_string_pretty(&file).unwrap())
}

/// The text of the account file for a case: `account_raw` as written, else
/// `account` as JSON, else no file.
fn account_text(case: &Value) -> Option<String> {
    if let Some(raw) = case["account_raw"].as_str() {
        return Some(raw.to_string());
    }
    case.get("account")
        .map(|account| serde_json::to_string_pretty(account).unwrap())
}

/// A new folder for one case: outside any Git checkout and with no checkout
/// config above it, as the cases ask. The default temporary folder serves
/// unless something above it looks like a checkout (a stray `.git` in `/tmp`
/// makes every folder under it one root); then another place is tried.
#[cfg(unix)]
fn case_base() -> tempfile::TempDir {
    let inside_a_checkout = |dir: &Path| {
        dir.ancestors().any(|above| {
            above.join(".git").symlink_metadata().is_ok()
                || above
                    .join(".contextstream/config.json")
                    .symlink_metadata()
                    .is_ok()
        })
    };
    for candidate in [std::env::temp_dir(), "/var/tmp".into(), "/dev/shm".into()] {
        let Ok(resolved) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if inside_a_checkout(&resolved) {
            continue;
        }
        if let Ok(temp) = tempfile::Builder::new()
            .prefix("cs-on-off-")
            .tempdir_in(&resolved)
        {
            return temp;
        }
    }
    panic!("no temporary folder outside a Git checkout: set TMPDIR to one");
}

fn env_value(case: &Value) -> Option<String> {
    case["env"][ACTIVE_ENV].as_str().map(str::to_string)
}

#[cfg(unix)]
fn run_on_disk(case: &Value, fixtures: &Value) -> (ActiveDecision, PathBuf) {
    let temp = case_base();
    // Resolved first, so `{base}` in a file is the path the resolver sees.
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let base_text = base.to_str().unwrap().to_string();
    let home = base.join("home");
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    for name in case["use"].as_array().into_iter().flatten() {
        let fixture = &fixtures[name.as_str().unwrap()];
        assert!(fixture.is_object(), "unknown fixture {name}");
        build(fixture, &base);
    }
    build(case, &base);
    if let Some(text) = list_text(case, &base_text) {
        write_file(&home.join(".contextstream").join("active.json"), &text);
    }
    if let Some(text) = account_text(case) {
        write_file(&home.join(".contextstream").join(ACCOUNT_FILE_NAME), &text);
    }
    let context = ActiveContext {
        env_value: env_value(case),
        home: Some(home),
    };
    let folder = base.join(case["folder"].as_str().unwrap());
    let decision = resolve_active_in(&folder, &context);
    drop(temp);
    (decision, base)
}

fn run_on_facts(case: &Value) -> ActiveDecision {
    let facts = &case["facts"];
    let root = PathBuf::from(facts["root"].as_str().unwrap());
    let home = NormalizedPath::parse(facts["home"].as_str().unwrap(), None);
    let link = facts["linked"]
        .as_bool()
        .unwrap_or(false)
        .then(|| ProjectLink {
            project_id: uuid::Uuid::nil(),
            workspace_id: None,
            project_name: None,
            source: LinkSource::LinkFile,
            linked_root: root.clone(),
        });
    let facts = FolderFacts {
        repo_file_off: facts["repo_file_off"]
            .as_bool()
            .unwrap_or(false)
            .then(|| root.join(".contextstream").join("config.json")),
        root,
        link,
        unverified_link: None,
    };
    let list: Result<ActiveFile, String> = match list_text(case, "") {
        None => Ok(ActiveFile::default()),
        Some(text) if text.trim().is_empty() => Ok(ActiveFile::default()),
        Some(text) => serde_json::from_str(&text).map_err(|error| error.to_string()),
    };
    let account = account_text(case).and_then(|text| parse_account_file(&text));
    decide(
        env_value(case).as_deref(),
        &facts,
        &list,
        None,
        account.as_ref(),
        home.as_ref(),
        false,
    )
}

fn check(case: &Value, decision: &ActiveDecision, base: Option<&Path>) -> Result<(), String> {
    let expect = &case["expect"];
    let mut wrong = Vec::new();
    if Some(decision.state.as_str()) != expect["state"].as_str() {
        wrong.push(format!("state {}", decision.state.as_str()));
    }
    if Some(decision.reason.code()) != expect["reason"].as_str() {
        wrong.push(format!("reason {}", decision.reason.code()));
    }
    if let (Some(root), Some(base)) = (expect["root"].as_str(), base) {
        if decision.root != base.join(root) {
            wrong.push(format!("root {}", decision.root.display()));
        }
    }
    if let Some(entry) = expect["entry"].as_str() {
        let entry = fill(entry, base.and_then(Path::to_str).unwrap_or(""));
        let actual = decision.entry.as_ref().map(|entry| entry.target());
        if actual != Some(entry.as_str()) {
            wrong.push(format!("entry {actual:?}"));
        }
    }
    if let Some(unverified) = expect["unverified_link"].as_bool() {
        if decision.unverified_link.is_some() != unverified {
            wrong.push(format!("unverified_link {:?}", decision.unverified_link));
        }
    }
    if let Some(source) = expect["link_source"].as_str() {
        let actual = decision
            .link
            .as_ref()
            .map(|link| serde_json::to_value(link.source).unwrap());
        if actual.as_ref().and_then(Value::as_str) != Some(source) {
            wrong.push(format!("link_source {actual:?}"));
        }
    }
    // Checked only where a case states it. `null`: the setting is not known.
    if let Some(source) = expect.get("setting_source") {
        let actual = serde_json::to_value(decision.setting_source).unwrap();
        if &actual != source {
            wrong.push(format!("setting_source {actual}"));
        }
        // A source and a setting are known together or not at all.
        if decision.setting.is_some() != decision.setting_source.is_some() {
            wrong.push(format!("setting {:?}", decision.setting));
        }
    }
    if let Some(explicit) = expect["setting_explicit"].as_bool() {
        if decision.setting_explicit != explicit {
            wrong.push(format!("setting_explicit {}", decision.setting_explicit));
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{}: got {}, expected {}",
            case["name"].as_str().unwrap_or("?"),
            wrong.join(", "),
            expect
        ))
    }
}

#[test]
fn every_shared_case_gets_the_expected_answer() {
    let document = load();
    assert_eq!(document["version"], 1);
    let cases = document["cases"].as_array().expect("cases");
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases {
        let result = if case.get("facts").is_some() {
            check(case, &run_on_facts(case), None)
        } else {
            #[cfg(unix)]
            {
                let (decision, base) = run_on_disk(case, &document["fixtures"]);
                check(case, &decision, Some(&base))
            }
            // The cases on disk are written for POSIX paths and symbolic
            // links; the facts cases carry the Windows paths.
            #[cfg(not(unix))]
            {
                continue;
            }
        };
        ran += 1;
        if let Err(failure) = result {
            failures.push(failure);
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    assert!(ran > 0);
}

#[test]
fn the_shared_cases_are_well_formed_and_cover_every_reason() {
    let document = load();
    let cases = document["cases"].as_array().expect("cases");
    let mut names = BTreeSet::new();
    let mut reasons = BTreeSet::new();
    for case in cases {
        let name = case["name"].as_str().expect("a case has a name");
        assert!(names.insert(name), "duplicate case name {name}");
        assert!(case["note"].is_string(), "{name}: note");
        assert!(
            case.get("facts").is_some() != case.get("folder").is_some(),
            "{name}: exactly one of folder and facts"
        );
        assert!(
            matches!(case["expect"]["state"].as_str(), Some("on" | "off")),
            "{name}: expect.state"
        );
        reasons.insert(case["expect"]["reason"].as_str().expect("expect.reason"));
        assert!(
            case.get("account").is_none() || case.get("account_raw").is_none(),
            "{name}: at most one of account and account_raw"
        );
        if let Some(raw) = case.get("account_raw") {
            assert!(raw.is_string(), "{name}: account_raw is text");
        }
        if let Some(source) = case["expect"].get("setting_source") {
            assert!(
                matches!(source.as_str(), Some("machine" | "account" | "default"))
                    || source.is_null(),
                "{name}: expect.setting_source"
            );
        }
        for used in case["use"].as_array().into_iter().flatten() {
            assert!(
                document["fixtures"][used.as_str().unwrap()].is_object(),
                "{name}: unknown fixture {used}"
            );
        }
    }
    let every: BTreeSet<&str> = [
        "env",
        "repo_file",
        "machine_list",
        "list_unreadable",
        "linked_project",
        "setting_everywhere",
        "setting_projects",
    ]
    .into();
    assert_eq!(reasons, every);
}

/// Not a pass/fail test of speed (a loaded machine would make it flaky):
/// run with `--ignored --nocapture` to print how long one answer takes.
#[cfg(unix)]
#[test]
#[ignore]
fn print_how_long_one_answer_takes() {
    let document = load();
    let temp = case_base();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let home = base.join("home");
    build(&document["fixtures"]["linked_app"], &base);
    build(&document["fixtures"]["app_worktree"], &base);
    // A Git checkout that is not linked: every rule is tried.
    std::fs::create_dir_all(base.join("work/tool/.git")).unwrap();
    std::fs::create_dir_all(base.join("work/tool/src/deep")).unwrap();
    let mappings: Vec<Value> = (0..300)
        .map(|index| {
            serde_json::json!({
                "path": format!("{}/work/mapped-{index}", base.display()),
                "workspace_id": "22222222-2222-4222-8222-222222222222",
                "project_id": "33333333-3333-4333-8333-333333333333",
                "repository_fingerprint": "git-common-dir-v1:11111111-1111-4111-8111-111111111111",
            })
        })
        .collect();
    write_file(
        &home.join(".contextstream").join("mappings.json"),
        &serde_json::json!({ "mappings": mappings }).to_string(),
    );
    let folders: Vec<Value> = (0..40)
        .map(|index| {
            serde_json::json!({ "path": format!("{}/work/other-{index}", base.display()), "state": "off" })
        })
        .chain((0..10).map(|index| {
            serde_json::json!({ "glob": format!("{}/clients-{index}/**", base.display()), "state": "off" })
        }))
        .collect();
    write_file(
        &home.join(".contextstream").join("active.json"),
        &serde_json::json!({ "version": 1, "active": "projects", "folders": folders }).to_string(),
    );
    let context = ActiveContext {
        env_value: None,
        home: Some(home),
    };
    for folder in [
        "work/app/src/deep",
        "work/app-feature/src",
        "work/tool/src/deep",
    ] {
        let folder = base.join(folder);
        let mut times: Vec<std::time::Duration> = (0..5000)
            .map(|_| {
                let started = std::time::Instant::now();
                let decision = resolve_active_in(&folder, &context);
                assert_eq!(
                    decision.is_on(),
                    !folder.starts_with(base.join("work/tool"))
                );
                started.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "{}: p50 {:?}, p95 {:?}, p99 {:?}, max {:?} (300 mappings, 50 list entries)",
            folder.display(),
            times[times.len() / 2],
            times[times.len() * 95 / 100],
            times[times.len() * 99 / 100],
            times[times.len() - 1]
        );
    }
}
