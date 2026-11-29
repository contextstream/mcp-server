//! A skill named in one project is never another project's skill (ticket
//! 757fd65a). The name lookups of update, run, delete and supersede, and the
//! same-name check of create, keep to the session's (or the named) project and
//! the skills of no project. A name held only in another project is answered
//! with that project and the skill's id, never acted on.
//!
//! The mock API answers a name search two ways:
//! - `Api::Old`, as the API before the scoped search: `project_id` is ignored
//!   and every skill of the workspace the reader may see comes back.
//! - `Api::Scoped`, as the API with the scoped search: with `project_id` it
//!   answers that project's skills and the projectless ones, and a create of a
//!   name another of the writer's skills holds answers 409.
//!
//! On both, a list without a query keeps to the project asked, as the real
//! one does. The old API's create is an upsert on the name: it rewrites the
//! skill of that name wherever it is. A skill marked `_hidden` is one the
//! caller cannot see (another visibility): it is never listed or read, but a
//! create still conflicts with it. A skill marked `_patch_conflict` answers an
//! update with 409.

use super::*;
use serde_json::json;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const HERE: &str = "22222222-2222-4222-8222-222222222222";
const OTHER: &str = "33333333-3333-4333-8333-333333333333";
const HERE_SKILL: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const OTHER_SKILL: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const LOOSE_SKILL: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const CONFLICT_REASON: &str = "another of your skills is named 'deploy-notes' here (in another project of this workspace, or kept with another visibility); it was left as it was. Choose another name, or update that skill.";

#[derive(Clone, Copy, Debug)]
enum Api {
    Old,
    Scoped,
}

#[derive(Debug, Clone)]
struct Request {
    method: String,
    target: String,
    body: Value,
}

fn skill(id: &str, name: &str, project: Option<&str>) -> Value {
    json!({
        "id": id,
        "name": name,
        "title": name,
        "scope": "team",
        "status": "active",
        "version": 1,
        "workspace_id": WORKSPACE,
        "project_id": project,
        "instruction_body": "Read the deploy notes before every deploy, and write down what changed.",
    })
}

fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    target
        .split_once('?')?
        .1
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

fn answer(api: Api, store: &[Value], method: &str, target: &str, body: &Value) -> (u16, Value) {
    let path = target.split('?').next().unwrap_or(target);
    let ok = |data: Value| (200, json!({"success": true, "data": data}));
    match (method, path) {
        ("GET", "/api/v1/skills") => {
            let query = query_param(target, "query")
                .unwrap_or("")
                .replace("%20", " ")
                .to_lowercase();
            let project = query_param(target, "project_id");
            let items: Vec<Value> = store
                .iter()
                .filter(|item| item.get("_hidden").is_none())
                .filter(|item| {
                    let name = item["name"].as_str().unwrap_or("").to_lowercase();
                    query.is_empty() || name.contains(&query)
                })
                // A list (no query) with project_id answers that project's skills and the
                // projectless ones on both APIs; only the old search ignores project_id.
                .filter(|item| match (api, project) {
                    (Api::Old, Some(_)) if !query.is_empty() => true,
                    (_, Some(project)) => {
                        item["project_id"].is_null() || item["project_id"].as_str() == Some(project)
                    }
                    (_, None) => true,
                })
                .cloned()
                .collect();
            let total = items.len();
            ok(json!({"items": items, "total": total, "page": 1, "per_page": 25}))
        }
        ("POST", "/api/v1/skills/match") => ok(json!([])),
        ("POST", "/api/v1/skills/export") => ok(json!({
            "content": format!("exported {}", body["skill_ids"]),
        })),
        ("POST", "/api/v1/skills") => {
            let name = body["name"].as_str().unwrap_or("");
            let project = body["project_id"].as_str();
            let held = store
                .iter()
                .find(|item| item["name"].as_str() == Some(name));
            match (api, held) {
                // The upsert on (workspace, name, creator): the skill of that name is rewritten
                // in place and moved to the writer's project, and the answer is "created".
                (Api::Old, Some(held)) => {
                    let id = held["id"].as_str().unwrap_or("");
                    (
                        201,
                        json!({"success": true, "data": skill(id, name, project)}),
                    )
                }
                (Api::Scoped, Some(held)) if held["project_id"].as_str() != project => (
                    409,
                    json!({"error": {"code": "CONFLICT", "message": format!("Conflict: {CONFLICT_REASON}")}}),
                ),
                _ => (
                    201,
                    json!({"success": true, "data": skill("dddddddd-dddd-4ddd-8ddd-dddddddddddd", name, project)}),
                ),
            }
        }
        ("GET", p) if p.starts_with("/api/v1/projects/") => {
            let id = p.trim_start_matches("/api/v1/projects/");
            let name = if id == OTHER {
                "billing-service"
            } else {
                "current-app"
            };
            ok(json!({"id": id, "name": name}))
        }
        ("POST", p) if p.ends_with("/share") => ok(json!({"scope": "team"})),
        ("POST", p) if p.ends_with("/run") => ok(json!({
            "execution_id": "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee",
            "status": "completed",
        })),
        ("GET", p) if p.starts_with("/api/v1/skills/") => {
            let id = p.trim_start_matches("/api/v1/skills/");
            match store
                .iter()
                .find(|item| item["id"].as_str() == Some(id) && item.get("_hidden").is_none())
            {
                Some(item) => ok(item.clone()),
                None => (
                    404,
                    json!({"error": {"code": "NOT_FOUND", "message": "Skill not found"}}),
                ),
            }
        }
        ("PATCH", p) if p.starts_with("/api/v1/skills/") => {
            let id = p.trim_start_matches("/api/v1/skills/");
            let conflict = store.iter().any(|item| {
                item["id"].as_str() == Some(id) && item.get("_patch_conflict").is_some()
            });
            if conflict {
                return (
                    409,
                    json!({"error": {"code": "CONFLICT", "message": "Conflict: another of your skills is named 'deploy-notes' where this change would move it; nothing was changed."}}),
                );
            }
            ok(json!({"id": id, "version": 2}))
        }
        ("DELETE", p) if p.starts_with("/api/v1/skills/") => ok(json!({"deleted": true})),
        _ => (
            404,
            json!({"error": {"code": "NOT_FOUND", "message": format!("no route {method} {path}")}}),
        ),
    }
}

async fn spawn_api(api: Api, store: Vec<Value>) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let base_url = format!("http://{}", listener.local_addr().expect("addr"));
    let recorded = Arc::new(Mutex::new(Vec::<Request>::new()));
    let recorded_task = recorded.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let recorded = recorded_task.clone();
            let store = store.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let (head, body_start) = loop {
                    let mut chunk = [0u8; 4096];
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let len: usize = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break (head, end + 4);
                        }
                    }
                };
                let mut request_line = head.lines().next().unwrap_or("").split_whitespace();
                let method = request_line.next().unwrap_or("").to_string();
                let target = request_line.next().unwrap_or("").to_string();
                let body: Value = serde_json::from_slice(&buf[body_start..]).unwrap_or(Value::Null);
                recorded.lock().unwrap().push(Request {
                    method: method.clone(),
                    target: target.clone(),
                    body: body.clone(),
                });
                let (status, payload) = answer(api, &store, &method, &target, &body);
                let payload = payload.to_string();
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base_url, recorded)
}

/// A tool whose session is in project HERE of WORKSPACE (or in no project).
async fn tool_in(base_url: String, project: Option<&str>) -> SkillTool {
    let config = mcp_types::Config {
        api_url: base_url,
        api_key: Some("test-api-key".to_string()),
        ..mcp_types::Config::default()
    };
    let client = mcp_client::ContextStreamClient::new(config.clone());
    let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
    session
        .initialize(
            Some(Uuid::parse_str(WORKSPACE).unwrap()),
            project.map(|p| Uuid::parse_str(p).unwrap()),
            Some("/work/current-app".to_string()),
            None,
        )
        .await;
    SkillTool::new(client, session)
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|item| match item {
            mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn outcome(result: Result<ToolResult>) -> String {
    match result {
        Ok(result) => text_of(&result),
        Err(error) => error.to_string(),
    }
}

/// The writes the tool sent: anything but a GET, a match or a project read.
fn writes(recorded: &Arc<Mutex<Vec<Request>>>) -> Vec<String> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method != "GET" && !r.target.starts_with("/api/v1/skills/match"))
        .map(|r| format!("{} {}", r.method, r.target.split('?').next().unwrap_or("")))
        .collect()
}

fn name_searches(recorded: &Arc<Mutex<Vec<Request>>>) -> Vec<String> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| {
            r.method == "GET"
                && r.target.starts_with("/api/v1/skills?")
                && query_param(&r.target, "query").is_some()
        })
        .map(|r| r.target.clone())
        .collect()
}

fn by_name(action: &str) -> Value {
    match action {
        "update" => {
            json!({"action": "update", "name": "deploy-notes", "instruction_body": "Read the deploy notes before every deploy, then post a summary."})
        }
        other => json!({"action": other, "name": "deploy-notes"}),
    }
}

const BY_NAME_ACTIONS: &[&str] = &["update", "run", "delete", "supersede"];

#[tokio::test]
async fn a_name_held_only_in_another_project_is_named_never_acted_on() {
    for api in [Api::Old, Api::Scoped] {
        for action in BY_NAME_ACTIONS {
            let (base_url, recorded) =
                spawn_api(api, vec![skill(OTHER_SKILL, "deploy-notes", Some(OTHER))]).await;
            let tool = tool_in(base_url, Some(HERE)).await;
            let text = outcome(tool.execute(by_name(action)).await);
            assert!(
                writes(&recorded).is_empty(),
                "{api:?} {action}: another project's skill was written: {:?}\n{text}",
                writes(&recorded)
            );
            assert!(
                text.contains("A skill named 'deploy-notes' exists in project billing-service"),
                "{api:?} {action}: {text}"
            );
            assert!(
                text.contains(&format!("skill_id=\"{OTHER_SKILL}\"")) && text.contains("switch"),
                "{api:?} {action}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn a_name_both_projects_hold_means_this_projects_skill() {
    for api in [Api::Old, Api::Scoped] {
        for action in BY_NAME_ACTIONS {
            let (base_url, recorded) = spawn_api(
                api,
                vec![
                    skill(OTHER_SKILL, "deploy-notes", Some(OTHER)),
                    skill(HERE_SKILL, "deploy-notes", Some(HERE)),
                ],
            )
            .await;
            let tool = tool_in(base_url, Some(HERE)).await;
            let text = outcome(tool.execute(by_name(action)).await);
            let sent = writes(&recorded);
            assert_eq!(sent.len(), 1, "{api:?} {action}: {sent:?}\n{text}");
            assert!(
                sent[0].ends_with(HERE_SKILL) || sent[0].contains(&format!("{HERE_SKILL}/")),
                "{api:?} {action}: wrote {sent:?}, not this project's skill\n{text}"
            );
            let searches = name_searches(&recorded);
            assert!(
                !searches.is_empty() && query_param(&searches[0], "project_id") == Some(HERE),
                "{api:?} {action}: the name search must carry the session project: {searches:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_skill_of_no_project_is_still_found_by_name_from_a_project() {
    for api in [Api::Old, Api::Scoped] {
        let (base_url, recorded) = spawn_api(
            api,
            vec![
                skill(OTHER_SKILL, "deploy-notes", Some(OTHER)),
                skill(LOOSE_SKILL, "deploy-notes", None),
            ],
        )
        .await;
        let tool = tool_in(base_url, Some(HERE)).await;
        let text = outcome(tool.execute(by_name("update")).await);
        assert_eq!(
            writes(&recorded),
            vec![format!("PATCH /api/v1/skills/{LOOSE_SKILL}")],
            "{api:?}: {text}"
        );
    }
}

#[tokio::test]
async fn with_no_project_a_name_means_a_skill_of_no_project() {
    let (base_url, recorded) = spawn_api(
        Api::Old,
        vec![skill(OTHER_SKILL, "deploy-notes", Some(OTHER))],
    )
    .await;
    let tool = tool_in(base_url, None).await;
    let text = outcome(tool.execute(by_name("update")).await);
    assert!(writes(&recorded).is_empty(), "{text}");
    assert!(
        text.contains("A skill named 'deploy-notes' exists in project billing-service"),
        "{text}"
    );
}

fn create_input() -> Value {
    json!({
        "action": "create",
        "name": "deploy-notes",
        "scope": "team",
        "instruction_body": "Read the deploy notes before every deploy, and write down what changed.",
        "trigger_patterns": ["deploy notes"],
    })
}

/// The API before the per-project names stores a create as an upsert on the
/// name: a create here would rewrite the caller's skill of that name in
/// another project and answer "created". Until the API's 409 is live the
/// tool refuses, naming that skill.
#[tokio::test]
async fn create_is_refused_while_the_api_would_replace_another_projects_skill() {
    for api in [Api::Old, Api::Scoped] {
        let (base_url, recorded) =
            spawn_api(api, vec![skill(OTHER_SKILL, "deploy-notes", Some(OTHER))]).await;
        let tool = tool_in(base_url, Some(HERE)).await;
        let text = outcome(tool.execute(create_input()).await);
        assert!(
            writes(&recorded).is_empty(),
            "{api:?}: the create was sent and would replace another project's skill: {:?}\n{text}",
            writes(&recorded)
        );
        assert!(
            text.contains("Skill 'deploy-notes' was not created: another project of this workspace has a skill of that name"),
            "{api:?}: {text}"
        );
        assert!(
            text.contains("A skill named 'deploy-notes' exists in project billing-service")
                && text.contains(&format!("skill_id=\"{OTHER_SKILL}\"")),
            "{api:?}: {text}"
        );
    }
}

/// A skill the caller cannot see (another visibility) holds the name: the
/// tool cannot know, the API answers 409, and the tool says so in plain words
/// without naming anything of that skill.
#[tokio::test]
async fn the_apis_409_on_create_is_said_in_plain_words() {
    let mut hidden = skill(OTHER_SKILL, "deploy-notes", Some(OTHER));
    hidden["_hidden"] = json!(true);
    let (base_url, recorded) = spawn_api(Api::Scoped, vec![hidden]).await;
    let tool = tool_in(base_url, Some(HERE)).await;
    let text = outcome(tool.execute(create_input()).await);
    assert_eq!(
        writes(&recorded),
        vec!["POST /api/v1/skills".to_string()],
        "{text}"
    );
    assert!(
        text.contains(
            "Skill 'deploy-notes' was not created: another of your skills is named 'deploy-notes'"
        ),
        "{text}"
    );
    assert!(!text.contains("HTTP error"), "{text}");
    assert!(!text.contains("Conflict: "), "{text}");
    assert!(
        !text.contains(OTHER_SKILL) && !text.contains("billing-service"),
        "a skill the caller cannot see is not named: {text}"
    );
}

#[tokio::test]
async fn create_still_refuses_a_name_this_project_already_has() {
    for api in [Api::Old, Api::Scoped] {
        let (base_url, recorded) = spawn_api(
            api,
            vec![
                skill(OTHER_SKILL, "deploy-notes", Some(OTHER)),
                skill(HERE_SKILL, "deploy-notes", Some(HERE)),
            ],
        )
        .await;
        let tool = tool_in(base_url, Some(HERE)).await;
        let text = outcome(tool.execute(create_input()).await);
        assert!(writes(&recorded).is_empty(), "{api:?}: {text}");
        assert!(
            text.contains(&format!(
                "Skill 'deploy-notes' already exists (id {HERE_SKILL}"
            )),
            "{api:?}: {text}"
        );
    }
}

#[test]
fn an_import_names_each_section_it_did_not_store_and_why() {
    let result = json!({
        "imported": 1, "skipped": 0, "rejected": 0,
        "skills": [{"name": "always-run-unit-tests", "status": "active"}],
        "conflicts": [{"name": "deploy-notes", "reason": CONFLICT_REASON}],
    });
    let text = import_result_text(&result);
    assert!(
        text.starts_with("Import complete: 1 imported, 0 skipped as duplicates, 1 not stored because the name is taken."),
        "{text}"
    );
    assert!(
        text.contains(&format!("\nNot stored: deploy-notes: {CONFLICT_REASON}")),
        "{text}"
    );

    let only_conflicts = import_result_text(&json!({
        "imported": 0, "skipped": 0, "rejected": 0, "skills": [],
        "conflicts": [{"name": "deploy-notes", "reason": CONFLICT_REASON}],
    }));
    assert!(
        !only_conflicts.contains("No skill could be read"),
        "{only_conflicts}"
    );

    // An API without `conflicts` answers as before.
    let old =
        import_result_text(&json!({"imported": 1, "skipped": 0, "rejected": 0, "skills": []}));
    assert_eq!(old, "Import complete: 1 imported, 0 skipped as duplicates.");
}

fn recorded_requests(recorded: &Arc<Mutex<Vec<Request>>>) -> Vec<Request> {
    recorded.lock().unwrap().clone()
}

/// get, share and export by name keep to the project too.
#[tokio::test]
async fn get_share_and_export_by_name_keep_to_the_project() {
    let inputs = [
        json!({"action": "get", "name": "deploy-notes"}),
        json!({"action": "share", "name": "deploy-notes", "scope": "team"}),
        json!({"action": "export", "name": "deploy-notes"}),
    ];
    for api in [Api::Old, Api::Scoped] {
        for input in &inputs {
            // Only another project has it: named, not read, shared or exported.
            let (base_url, recorded) =
                spawn_api(api, vec![skill(OTHER_SKILL, "deploy-notes", Some(OTHER))]).await;
            let tool = tool_in(base_url, Some(HERE)).await;
            let text = outcome(tool.execute(input.clone()).await);
            assert!(
                text.contains("A skill named 'deploy-notes' exists in project billing-service"),
                "{api:?} {input}: {text}"
            );
            let touched: Vec<String> = recorded_requests(&recorded)
                .into_iter()
                .filter(|r| {
                    r.target.contains(OTHER_SKILL) || r.body.to_string().contains(OTHER_SKILL)
                })
                .map(|r| format!("{} {}", r.method, r.target))
                .collect();
            assert!(touched.is_empty(), "{api:?} {input}: {touched:?}");

            // Both projects have it: this project's is the one used.
            let (base_url, recorded) = spawn_api(
                api,
                vec![
                    skill(OTHER_SKILL, "deploy-notes", Some(OTHER)),
                    skill(HERE_SKILL, "deploy-notes", Some(HERE)),
                ],
            )
            .await;
            let tool = tool_in(base_url, Some(HERE)).await;
            let text = outcome(tool.execute(input.clone()).await);
            let requests = recorded_requests(&recorded);
            let used_here = requests.iter().any(|r| {
                r.target.contains(HERE_SKILL) || r.body["skill_ids"] == json!([HERE_SKILL])
            });
            let used_other = requests.iter().any(|r| {
                r.target.contains(OTHER_SKILL) || r.body.to_string().contains(OTHER_SKILL)
            });
            assert!(used_here && !used_other, "{api:?} {input}: {text}");
        }
    }
}

/// Two skills of one name in this project: the name is ambiguous, nothing
/// is written, and both are named.
#[tokio::test]
async fn two_skills_of_one_name_in_this_project_are_not_guessed_between() {
    let twin = "ffffffff-ffff-4fff-bfff-ffffffffffff";
    for api in [Api::Old, Api::Scoped] {
        for action in ["update", "delete"] {
            let (base_url, recorded) = spawn_api(
                api,
                vec![
                    skill(HERE_SKILL, "deploy-notes", Some(HERE)),
                    skill(twin, "deploy-notes", Some(HERE)),
                ],
            )
            .await;
            let tool = tool_in(base_url, Some(HERE)).await;
            let text = outcome(tool.execute(by_name(action)).await);
            assert!(writes(&recorded).is_empty(), "{api:?} {action}: {text}");
            assert!(
                text.contains(HERE_SKILL) && text.contains(twin),
                "{api:?} {action}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn the_apis_409_on_update_is_said_in_plain_words() {
    let mut held = skill(HERE_SKILL, "deploy-notes", Some(HERE));
    held["_patch_conflict"] = json!(true);
    let (base_url, _recorded) = spawn_api(Api::Scoped, vec![held]).await;
    let tool = tool_in(base_url, Some(HERE)).await;
    let text = outcome(tool.execute(by_name("update")).await);
    assert!(
        text.contains(&format!(
            "Skill {HERE_SKILL} was not updated: another of your skills is named 'deploy-notes'"
        )),
        "{text}"
    );
    assert!(
        !text.contains("HTTP error") && !text.contains("Conflict: "),
        "{text}"
    );
}

#[test]
fn an_import_conflict_without_a_name_or_reason_is_still_named() {
    let text = import_result_text(&json!({
        "imported": 0, "skipped": 0, "rejected": 0, "skills": [],
        "conflicts": [{}, {"name": "deploy-notes", "reason": "  "}],
    }));
    assert!(
        text.starts_with("Import complete: 0 imported, 0 skipped as duplicates, 2 not stored because the name is taken."),
        "{text}"
    );
    assert!(
        text.contains("\nNot stored: ?: another of your skills has that name."),
        "{text}"
    );
    assert!(
        text.contains("\nNot stored: deploy-notes: another of your skills has that name."),
        "{text}"
    );
}

/// A list in a project shows that project's skills and the skills of no
/// project, never another project's (ticket 408d8976): the merged list of
/// "account-level" skills was listed with no project, which the API reads as
/// the whole workspace.
#[tokio::test]
async fn a_list_in_a_project_never_shows_another_projects_skills() {
    let store = vec![
        skill(OTHER_SKILL, "deploy-notes", Some(OTHER)),
        skill(HERE_SKILL, "deploy-notes", Some(HERE)),
        skill(LOOSE_SKILL, "release-notes", None),
    ];
    for api in [Api::Old, Api::Scoped] {
        for input in [
            json!({"action": "list", "project_id": HERE}),
            json!({"action": "list", "project_id": HERE, "query": "notes"}),
        ] {
            let (base_url, _recorded) = spawn_api(api, store.clone()).await;
            let tool = tool_in(base_url, Some(HERE)).await;
            let text = outcome(tool.execute(input.clone()).await);
            assert!(
                text.contains(HERE_SKILL) && text.contains(LOOSE_SKILL),
                "{api:?} {input}: this project's and the projectless skills are listed\n{text}"
            );
            assert!(
                !text.contains(OTHER_SKILL),
                "{api:?} {input}: another project's skill is listed\n{text}"
            );
        }
    }
}

/// A list with no project is the workspace's: every skill the caller may see,
/// as before.
#[tokio::test]
async fn a_list_with_no_project_is_still_the_whole_workspace() {
    let store = vec![
        skill(OTHER_SKILL, "deploy-notes", Some(OTHER)),
        skill(HERE_SKILL, "deploy-notes", Some(HERE)),
        skill(LOOSE_SKILL, "release-notes", None),
    ];
    let (base_url, _recorded) = spawn_api(Api::Scoped, store).await;
    let tool = tool_in(base_url, Some(HERE)).await;
    let text = outcome(tool.execute(json!({"action": "list"})).await);
    for id in [OTHER_SKILL, HERE_SKILL, LOOSE_SKILL] {
        assert!(text.contains(id), "{id}\n{text}");
    }
}
