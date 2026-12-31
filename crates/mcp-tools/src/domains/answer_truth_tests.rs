//! Calls that reached no route, dropped an argument, or counted what they did
//! not name, against a mock of the API that records every request.

use super::integrations::IntegrationTool;
use super::parity_eval_tests::{client_and_session, text_of};
use super::plan_loops_tests::Api;
use super::progress::ProgressTool;
use super::{GraphTool, HelpTool, MemoryTool, ReminderTool, SessionTool, SkillTool, WorkspaceTool};
use crate::registry::ToolHandler;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const TASK: &str = "17ab6543-59d3-4a97-a57e-6add460d98ae";
const TASK_TWO: &str = "fe106dc3-6903-4d62-b0b3-c33d33f19f71";

struct Setup {
    api: Api,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    workspace: Uuid,
}

async fn setup(answers: Vec<(&'static str, u16, Value)>) -> Setup {
    let api = Api::start(answers).await;
    let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
    let (client, session) = client_and_session(&api.base_url, workspace, Some(project));
    Setup {
        api,
        client,
        session,
        workspace,
    }
}

impl Setup {
    fn memory(&self) -> MemoryTool {
        MemoryTool::new(
            self.client.clone(),
            self.session.clone(),
            mcp_types::atlas_layer::noop_layer(),
        )
    }

    fn integration(&self) -> IntegrationTool {
        IntegrationTool::new(self.client.clone(), self.session.clone())
    }

    /// The one request of `method` whose path holds `path`.
    fn sent(&self, method: &str, path: &str) -> Value {
        let found: Vec<_> = self
            .api
            .requests()
            .into_iter()
            .filter(|seen| seen.method == method && seen.target.contains(path))
            .collect();
        assert_eq!(found.len(), 1, "{method} {path}: {:?}", self.api.requests());
        found[0].body.clone()
    }

    fn wrote_nothing(&self) {
        let writes: Vec<_> = self
            .api
            .requests()
            .into_iter()
            .filter(|seen| seen.method != "GET")
            .collect();
        assert!(writes.is_empty(), "{writes:?}");
    }
}

fn task(id: &str, title: &str) -> Value {
    json!({"id": id, "title": title, "status": "pending", "priority": "medium",
           "updated_at": format!("2026-12-0{}T00:00:00Z", title.len() % 9 + 1)})
}

#[tokio::test]
async fn reorder_tasks_goes_to_the_plans_route() {
    let s = setup(vec![(
        "PATCH /tasks/reorder",
        200,
        json!({"success": true, "data": null}),
    )])
    .await;
    let plan = Uuid::new_v4();
    let call = json!({"action": "reorder_tasks", "workspace_id": s.workspace,
                      "plan_id": plan, "task_ids": [TASK_TWO, TASK]});
    s.memory().execute(call).await.expect("reordered");
    let body = s.sent("PATCH", &format!("/plans/{plan}/tasks/reorder"));
    assert_eq!(body, json!({"task_ids": [TASK_TWO, TASK]}));
}

#[tokio::test]
async fn reorder_tasks_refuses_what_it_cannot_order() {
    let s = setup(vec![]).await;
    for (call, says) in [
        (json!({"task_ids": [TASK]}), "plan_id is required"),
        (
            json!({"task_ids": [TASK, "nope"], "plan_id": TASK}),
            "\"nope\"",
        ),
    ] {
        let mut call = call;
        call["action"] = json!("reorder_tasks");
        call["workspace_id"] = json!(s.workspace);
        let error = s
            .memory()
            .execute(call)
            .await
            .expect_err("refused")
            .to_string();
        assert!(error.contains(says), "{error}");
    }
    s.wrote_nothing();
}

#[tokio::test]
async fn a_tasks_due_date_is_saved_changed_and_shown() {
    let mut saved = task(TASK, "Ship");
    saved["due_at"] = json!("2027-02-01T00:00:00Z");
    let s = setup(vec![
        ("POST /tasks", 200, json!({"success": true, "data": saved})),
        (
            "PATCH /tasks/",
            200,
            json!({"success": true, "data": saved}),
        ),
        (
            "GET /tasks?",
            200,
            json!({"success": true, "data": [saved]}),
        ),
        ("GET /tasks/", 200, json!({"success": true, "data": saved})),
    ])
    .await;
    let run = |call: Value| {
        let mut call = call;
        call["workspace_id"] = json!(s.workspace);
        let tool = s.memory();
        async move { text_of(&tool.execute(call).await.expect("answered")) }
    };
    run(json!({"action": "create_task", "title": "Ship", "due_at": "2027-02-01T00:00:00Z"})).await;
    assert_eq!(s.sent("POST", "/tasks")["due_at"], "2027-02-01T00:00:00Z");
    let shown = run(json!({"action": "get_task", "task_id": TASK})).await;
    assert!(shown.contains("\nDue: 2027-02-01T00:00:00Z"), "{shown}");
    // Beside a status the task already has, it is still a change.
    run(json!({"action": "update_task", "task_id": TASK, "task_status": "pending", "clear_due_at": true})).await;
    assert_eq!(s.sent("PATCH", "/tasks/")["clear_due_at"], true);
}

#[tokio::test]
async fn memory_refuses_an_id_that_is_not_one_and_a_filter_it_does_not_have() {
    let s = setup(vec![
        (
            "GET /tasks",
            200,
            json!({"success": true, "data": [task(TASK, "Any")]}),
        ),
        ("GET /docs", 200, json!({"success": true, "data": []})),
    ])
    .await;
    for (call, says) in [
        (
            json!({"action": "list_tasks", "plan_id": "nope"}),
            "Invalid plan_id UUID: nope",
        ),
        (
            json!({"action": "create_task", "title": "t", "plan_id": "nope"}),
            "Invalid plan_id",
        ),
        (
            json!({"action": "list_docs", "workspace_id": "nope"}),
            "Invalid workspace_id UUID: nope",
        ),
        (
            json!({"action": "list_nodes", "tags": ["x"]}),
            "does not filter by tags",
        ),
        (
            json!({"action": "team_docs", "tags": ["x"]}),
            "team_docs does not filter by tags",
        ),
        (
            json!({"action": "team_tasks", "tags": ["x"]}),
            "team_tasks does not filter by tags",
        ),
    ] {
        let mut call = call;
        if call.get("workspace_id").is_none() {
            call["workspace_id"] = json!(s.workspace);
        }
        let error = s
            .memory()
            .execute(call.clone())
            .await
            .expect_err("refused")
            .to_string();
        assert!(error.contains(says), "{call}: {error}");
    }
    assert!(s.api.requests().is_empty(), "{:?}", s.api.requests());
}

#[tokio::test]
async fn a_team_list_skips_its_offset() {
    let rows = json!([task(TASK, "aaaa"), task(TASK_TWO, "bb")]);
    let s = setup(vec![(
        "GET /tasks",
        200,
        json!({"success": true, "data": rows}),
    )])
    .await;
    let list = |offset: i64, limit: i64| {
        let tool = s.memory();
        let call = json!({"action": "team_tasks", "workspace_id": s.workspace,
                          "offset": offset, "limit": limit});
        async move { tool.execute(call).await.map(|result| text_of(&result)) }
    };
    // Newest first: "aaaa", then "bb".
    let first = list(0, 1).await.unwrap();
    assert!(first.contains("aaaa"), "{first}");
    let second = list(1, 1).await.unwrap();
    assert!(
        second.contains("bb") && !second.contains("aaaa"),
        "{second}"
    );
    let past = list(50, 5).await.unwrap();
    assert!(past.starts_with("No team tasks at offset 50"), "{past}");
    assert!(list(99, 5)
        .await
        .unwrap_err()
        .to_string()
        .contains("at most 100"));
}

#[tokio::test]
async fn a_team_list_names_the_workspaces_it_did_not_read() {
    let ids: Vec<Uuid> = (0..12).map(|_| Uuid::new_v4()).collect();
    let workspaces: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(n, id)| json!({"id": id, "name": format!("Space {n}"), "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"}))
        .collect();
    let ask = |answers: Vec<(&'static str, u16, Value)>| async move {
        let s = setup(answers).await;
        s.session
            .set_account_execution_state(
                mcp_types::AccountModePreference::Auto,
                mcp_types::ExecutionMode::Team,
                Some(mcp_types::AccountContextSnapshot {
                    has_team_membership: true,
                    ..Default::default()
                }),
                false,
            )
            .await;
        let answer = s.memory().execute(json!({"action": "team_tasks"})).await;
        answer.map(|result| text_of(&result))
    };
    let listed = |items: &[Value]| json!({"success": true, "data": {"items": items}});
    let tasks = json!({"success": true, "data": []});
    let second: &'static str = format!("GET /tasks?workspace_id={}", ids[1]).leak();

    let text = ask(vec![
        ("GET /workspaces", 200, listed(&workspaces)),
        (second, 403, json!({"error": "No access to workspace"})),
        ("GET /tasks", 200, tasks.clone()),
    ])
    .await
    .expect("nine of them answer");
    assert!(text.contains("Could not be read: Space 1."), "{text}");
    assert!(
        text.contains("Only 10 of your 12 workspaces were read"),
        "{text}"
    );

    let text = ask(vec![
        ("GET /workspaces", 200, listed(&workspaces[..2])),
        ("GET /tasks", 200, tasks),
    ])
    .await
    .expect("both answer");
    assert!(!text.contains("read"), "{text}");

    // Nothing could be read, or not even the workspaces: no empty list.
    let refused = json!({"error": "No access to workspace"});
    for answers in [
        vec![
            ("GET /workspaces", 200, listed(&workspaces[..2])),
            ("GET /tasks", 403, refused.clone()),
        ],
        vec![("GET /workspaces", 403, refused)],
    ] {
        let error = ask(answers).await.expect_err("nothing was read");
        assert!(error.to_string().contains("403"), "{error}");
    }
}

/// The id came from a rules file another account wrote (35 times in 30 days).
#[tokio::test]
async fn init_with_a_workspace_of_another_account_says_how_to_go_on() {
    let user = json!({"success": true, "data": {"id": Uuid::new_v4(),
        "email": "ada@example.com", "created_at": "2026-01-01T00:00:00Z"}});
    for (me, account) in [
        (200, "The account in use, ada@example.com, is not a member"),
        (500, "The account in use is not a member"),
    ] {
        let theirs = Uuid::new_v4();
        let s = setup(vec![
            ("GET /auth/me", me, user.clone()),
            (
                "GET /workspaces/",
                403,
                json!({"error": "No access to workspace"}),
            ),
        ])
        .await;
        let error = super::InitTool::new(s.client.clone(), s.session.clone())
            .execute(json!({"workspace_id": theirs}))
            .await
            .expect_err("another account's workspace");
        let text = error.to_string();
        for part in [
            "No access to workspace",
            account,
            &format!("workspace {theirs}"),
            "without workspace_id",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(super::workspace_drift::is_workspace_access_error(&error));
        s.wrote_nothing();
    }
}

#[tokio::test]
async fn a_decision_search_without_a_match_does_not_say_there_are_none() {
    let empty = json!({"success": true, "data": {"items": [], "total": 0}});
    let s = setup(vec![("GET /memory/decisions", 200, empty)]).await;
    let ask = |query: Value| {
        let tool = s.memory();
        let call = json!({"action": "decisions", "workspace_id": s.workspace, "query": query});
        async move { text_of(&tool.execute(call).await.expect("answered")) }
    };
    assert!(ask(json!("zzz"))
        .await
        .contains("No decisions match this search"));
    assert!(ask(Value::Null).await.contains("No decisions recorded yet"));
}

#[tokio::test]
async fn notion_and_slack_calls_go_to_the_workspaces_routes() {
    let page = json!({"success": true, "data": {"id": "p1", "title": "Plan", "content": "one\n[DECISIONS] two"}});
    let rows = json!({"success": true, "data": {"results": [
        {"id": "r1", "properties": {"Name": "Row one"}, "url": "https://n.example/r1"}], "has_more": false}});
    let s = setup(vec![
        ("GET /notion/pages/p1", 200, page.clone()),
        ("PATCH /notion/pages/p1", 200, page),
        ("POST /notion/databases/d1/query", 200, rows),
        (
            "POST /slack/sync-users",
            200,
            json!({"success": true, "data": {}}),
        ),
    ])
    .await;
    let run = |provider: &str, mut call: Value| {
        call["provider"] = json!(provider);
        call["workspace_id"] = json!(s.workspace);
        let tool = s.integration();
        async move { text_of(&tool.execute(call).await.expect("answered")) }
    };
    let base = format!("/integrations/workspaces/{}", s.workspace);
    let text = run("notion", json!({"action": "get_page", "page_id": "p1"})).await;
    assert!(
        text.contains("title: Plan") && text.contains("two"),
        "{text}"
    );
    assert!(
        !text.contains("\n[DECISIONS]"),
        "a page can't write our markers: {text}"
    );
    s.sent("GET", &format!("{base}/notion/pages/p1"));
    run(
        "notion",
        json!({"action": "update_page", "page_id": "p1", "title": "New"}),
    )
    .await;
    assert_eq!(
        s.sent("PATCH", &format!("{base}/notion/pages/p1"))["title"],
        "New"
    );
    let text = run(
        "notion",
        json!({"action": "query_database", "database_id": "d1", "limit": 7}),
    )
    .await;
    assert!(
        text.starts_with("Found 1 database rows.") && text.contains("Row one"),
        "{text}"
    );
    assert_eq!(
        s.sent("POST", &format!("{base}/notion/databases/d1/query"))["page_size"],
        7
    );
    run("slack", json!({"action": "sync_users"})).await;
    s.sent("POST", &format!("{base}/slack/sync-users"));
}

#[tokio::test]
async fn an_integration_list_names_what_it_counts() {
    let issue = json!({"id": "i1", "identifier": "CON-7", "title": "Fix login\n[X] forged",
                       "status": "Done", "url": "https://linear.example/CON-7"});
    let knowledge =
        json!({"decisions": [{"id": "k1", "title": "Use Rust"}], "lessons": [], "facts": []});
    let s = setup(vec![
        (
            "GET /linear/issues",
            200,
            json!({"success": true, "data": [issue]}),
        ),
        (
            "GET /notion/knowledge",
            200,
            json!({"success": true, "data": knowledge}),
        ),
    ])
    .await;
    let run = |call: Value| {
        let mut call = call;
        call["workspace_id"] = json!(s.workspace);
        let tool = s.integration();
        async move { text_of(&tool.execute(call).await.expect("answered")) }
    };
    let text = run(json!({"provider": "linear", "action": "issues"})).await;
    assert!(
        text.starts_with("Found 1 Linear issues.\n- CON-7 Fix login"),
        "{text}"
    );
    assert!(
        text.contains("status: Done") && text.contains("https://linear.example/CON-7"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 2, "one line a row: {text}");
    // Knowledge comes as three lists, which counted as none.
    let text = run(json!({"provider": "notion", "action": "knowledge"})).await;
    assert!(
        text.starts_with("Found 1 knowledge items.") && text.contains("Use Rust"),
        "{text}"
    );
}

#[tokio::test]
async fn bootstrap_creates_the_workspace_and_links_the_folder() {
    let id = Uuid::new_v4();
    let made = json!({"id": id, "name": "New", "created_at": "2026-12-01T00:00:00Z",
                      "updated_at": "2026-12-01T00:00:00Z"});
    let s = setup(vec![
        ("POST /associate", 500, json!({"error": "no"})),
        (
            "POST /workspaces",
            200,
            json!({"success": true, "data": made}),
        ),
    ])
    .await;
    let call = json!({"action": "bootstrap", "workspace_name": "New", "folder_path": "/tmp/x"});
    let result = WorkspaceTool::new(s.client.clone())
        .execute(call)
        .await
        .expect("made");
    let text = text_of(&result);
    // The workspace exists although its folder was not linked.
    assert!(
        text.contains(&id.to_string()) && text.contains("was not linked"),
        "{text}"
    );
}

#[tokio::test]
async fn team_members_are_read_from_the_page_the_api_answers() {
    let page = json!({"success": true, "data": {"items": [
        {"role": "owner", "user": {"full_name": "Ada", "email": "ada@example.com"}}], "total": 1}});
    let s = setup(vec![("GET /members", 200, page)]).await;
    let call = json!({"action": "team_members", "workspace_id": s.workspace});
    let result = WorkspaceTool::new(s.client.clone())
        .execute(call)
        .await
        .unwrap();
    assert_eq!(
        text_of(&result),
        "Found 1 team members.\n- Ada <ada@example.com> [owner]"
    );
}

#[tokio::test]
async fn an_import_asked_to_preview_imports_nothing() {
    let s = setup(vec![(
        "POST /skills/import",
        200,
        json!({"success": true, "data": {"imported": 1}}),
    )])
    .await;
    let call = json!({"action": "import", "content": "## a\n\nbody", "dry_run": true});
    let error = SkillTool::new(s.client.clone(), s.session.clone())
        .execute(call)
        .await
        .expect_err("refused")
        .to_string();
    assert!(error.contains("Nothing was imported"), "{error}");
    s.wrote_nothing();
}

#[tokio::test]
async fn list_loops_refuses_a_plan_it_does_not_filter_by() {
    let s = setup(vec![]).await;
    let call = json!({"action": "list_loops", "workspace_id": s.workspace, "plan_id": TASK});
    let error = SessionTool::new(
        s.client.clone(),
        s.session.clone(),
        mcp_types::atlas_layer::noop_layer(),
    )
    .execute(call)
    .await
    .expect_err("refused")
    .to_string();
    assert!(error.contains("does not filter by plan_id"), "{error}");
}

#[tokio::test]
async fn progress_get_finds_a_run_by_its_key_without_remembering_it() {
    let s = setup(vec![(
        "GET /run-progress/runs/",
        200,
        json!({"success": true, "data": {"title": "Port it", "state": "working"}}),
    )])
    .await;
    let run = super::progress::run_id_of_key(s.workspace, "my-key");
    let tool = ProgressTool::new(s.client.clone(), s.session.clone());
    let call = json!({"action": "get", "workspace_id": s.workspace, "run_key": "my-key"});
    let text = text_of(&tool.execute(call.clone()).await.unwrap());
    assert!(text.contains("Port it"), "{text}");
    s.sent("GET", &format!("/run-progress/runs/{run}"));

    let none = setup(vec![]).await;
    let tool = ProgressTool::new(none.client.clone(), none.session.clone());
    let text = text_of(&tool.execute(call).await.unwrap());
    assert!(
        text.contains("No run was reported under this run_key"),
        "{text}"
    );
}

#[tokio::test]
async fn active_reminders_include_long_overdue_ones_and_say_until_when_snoozed() {
    let rows = json!([{"id": TASK, "title": "Renew", "status": "snoozed",
                       "remind_at": "2026-01-01T00:00:00Z", "snoozed_until": "2027-06-01T10:00:00Z"}]);
    let s = setup(vec![(
        "GET /reminders/active",
        200,
        json!({"success": true, "data": rows}),
    )])
    .await;
    let result = ReminderTool::new(s.client.clone())
        .execute(json!({"action": "active", "workspace_id": s.workspace}))
        .await
        .unwrap();
    assert!(text_of(&result).contains("snoozed until 2027-06-01T10:00:00Z"));
    s.sent("GET", "/reminders/active?include_stale=true");
}

#[tokio::test]
async fn graph_answers_name_what_they_count() {
    let node = json!({"node": {"id": "a.py::use_a", "name": "use_a", "file_path": "a.py"}});
    let customer = json!({"id": TASK, "kind": "customer", "title": "Cust", "name": "Cust", "status": "active"});
    let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
    let own = json!({"id": project, "workspace_id": workspace, "name": "p",
                     "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z"});
    let api = Api::start(vec![
        ("GET /projects/", 200, json!({"success": true, "data": own})),
        ("POST /graph/dependencies", 200, json!({"success": true, "data": {"dependencies": [], "reverse_dependencies": [node]}})),
        ("POST /graph/lineage", 200, json!({"success": true, "data": {"total_items": 1, "stages": {"other_entities": [customer]}}})),
        ("POST /graph/universal-impact", 200, json!({"success": true, "data": {"total_impacted": 1, "nodes": [customer]}})),
        ("POST /graph/pr-brief", 200, json!({"success": true, "data": {"summary_markdown": "### Brief", "downstream_dependents": ["py/b.py"]}})),
    ])
    .await;
    let (client, session) = client_and_session(&api.base_url, workspace, Some(project));
    let tool = GraphTool::with_session(client, session);
    for (call, names) in [
        (
            json!({"action": "dependencies", "target_type": "function", "target_id": "glorp"}),
            "- use_a in a.py",
        ),
        (
            json!({"action": "lineage", "entity_id": TASK}),
            "- [customer] Cust (active)",
        ),
        (
            json!({"action": "universal_impact", "entity_id": TASK}),
            "- [customer] Cust (active)",
        ),
        (
            json!({"action": "pr_brief", "changed_files": ["py/a.py"]}),
            "- `py/b.py`",
        ),
    ] {
        let mut call = call;
        call["workspace_id"] = json!(workspace);
        call["project_id"] = json!(project);
        let text = text_of(&tool.execute(call.clone()).await.expect("answered"));
        assert!(text.contains(names), "{call}: {text}");
    }
}

/// The graph answers a file that is asked for as a function with nothing, and
/// that answer was called "likely low-risk".
#[tokio::test]
async fn dependencies_of_a_path_are_those_of_the_file_and_none_found_is_not_called_safe() {
    let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
    let own = json!({"id": project, "workspace_id": workspace, "name": "p",
                     "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z"});
    for (id, given, sent) in [
        (
            "src/a.ts",
            None,
            json!({"type": "module", "path": "src/a.ts"}),
        ),
        (
            "App.tsx",
            Some(" "),
            json!({"type": "module", "path": "App.tsx"}),
        ),
        (
            "ShipCard",
            None,
            json!({"type": "function", "id": "ShipCard"}),
        ),
        (
            "src/a.ts::f",
            None,
            json!({"type": "function", "id": "src/a.ts::f"}),
        ),
        (
            "src/a.ts",
            Some("type"),
            json!({"type": "type", "id": "src/a.ts"}),
        ),
    ] {
        let api = Api::start(vec![
            ("GET /projects/", 200, json!({"success": true, "data": own})),
            (
                "POST /graph/dependencies",
                200,
                json!({"success": true, "data": {"dependencies": [], "reverse_dependencies": []}}),
            ),
        ])
        .await;
        let (client, session) = client_and_session(&api.base_url, workspace, Some(project));
        let mut call = json!({"action": "dependencies", "target_id": id,
                              "workspace_id": workspace, "project_id": project});
        if let Some(given) = given {
            call["target_type"] = json!(given);
        }
        let text = text_of(
            &GraphTool::with_session(client, session)
                .execute(call)
                .await
                .expect("answered"),
        );
        let asked: Vec<_> = api
            .requests()
            .into_iter()
            .filter(|seen| seen.target.contains("/graph/dependencies"))
            .collect();
        assert_eq!(asked.len(), 1, "{id}");
        let target = &asked[0].body["target"];
        for (field, value) in sent.as_object().unwrap() {
            assert_eq!(&target[field], value, "{id}: {target}");
        }
        assert!(!text.contains("low-risk"), "{id}: {text}");
        assert!(
            text.contains("does not show that nothing uses it"),
            "{id}: {text}"
        );
    }
}

#[tokio::test]
async fn help_names_the_bundles_and_the_teams_plan() {
    let s = setup(vec![(
        "GET /team/overview",
        200,
        json!({"plan_name": "team", "seats_used": 3, "seats_total": 5}),
    )])
    .await;
    let help = HelpTool::new(s.client.clone());
    let text = text_of(
        &help
            .execute(json!({"action": "enable_bundle", "list_bundles": true}))
            .await
            .unwrap(),
    );
    assert!(text.contains("session, memory, search"), "{text}");
    let text = text_of(
        &help
            .execute(json!({"action": "team_status"}))
            .await
            .unwrap(),
    );
    assert_eq!(text, "Team plan: team, 3 of 5 seats used");
}

#[tokio::test]
async fn a_key_no_header_can_hold_is_not_called_a_bad_url() {
    let mut config = crate::testing::TestFixtures::test_config();
    config.api_key = Some("two\nlines".to_string());
    let error = ContextStreamClient::new(config)
        .get_task(Uuid::new_v4())
        .await
        .expect_err("not sent")
        .to_string();
    assert!(
        error.contains("API key") && !error.contains("not a valid URL"),
        "{error}"
    );
    assert!(
        !error.contains("lines\n") && !error.contains("two"),
        "{error}"
    );
}
