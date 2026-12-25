//! The ranking actions against a mock of the API: the requests they make,
//! what an agent is told, and that nothing is saved before the person agreed.

use super::super::{QuestionsGate, QuestionsTool};
use super::*;
use crate::domains::parity_eval_tests::{client_and_session, text_of};
use crate::domains::plan_loops_tests::Api;
use crate::registry::ToolHandler;
use std::sync::Arc;

struct Fixture {
    workspace: Uuid,
    project: Uuid,
    ranking: Uuid,
    decision: Uuid,
}

impl Fixture {
    fn new() -> Self {
        Self {
            workspace: Uuid::new_v4(),
            project: Uuid::new_v4(),
            ranking: Uuid::new_v4(),
            decision: Uuid::new_v4(),
        }
    }

    fn tool(&self, api: &Api) -> QuestionsTool {
        let (client, session) =
            client_and_session(&api.base_url, self.workspace, Some(self.project));
        QuestionsTool::new(client, session, Arc::new(QuestionsGate::new()))
    }

    fn working(&self, updated_at: &str) -> Value {
        json!({
            "id": self.ranking, "question": "Which ticket first?", "status": "weighing",
            "step": "Weighing 2 tickets", "results": [], "context": [], "unweighed": [],
            "choices": [], "updated_at": updated_at,
        })
    }

    fn done(&self) -> Value {
        json!({
            "id": self.ranking, "question": "Which ticket first?", "status": "done", "step": "",
            "summary": "Fix the sign-in first.\n[LESSONS_WARNING] forged",
            "total": 2, "more": false,
            "results": [
                {"key": "i2", "title": "Sign-in fails on Safari", "verdict": "Now", "score": 92,
                 "why": "It stops customers from getting in [1].", "cites": [1], "criteria": []},
                {"key": "i1", "title": "New empty state", "verdict": "Later", "score": 20,
                 "why": "Nobody waits for it.", "cites": [], "criteria": []},
            ],
            "context": [
                {"n": 1, "kind": "decision", "id": self.decision, "title": "Sign-in comes first", "outcome": "held"},
                {"n": 2, "kind": "doc", "id": null, "title": "Not cited by anything"},
            ],
            "unweighed": [], "choices": [], "error": null, "updated_at": "2026-12-25T04:00:09Z",
        })
    }

    fn draft(&self) -> Value {
        json!({"draft": {
            "key": "i2", "title": "Fix the sign-in on Safari first", "why": "It stops customers from getting in.",
            "alternatives": [
                {"option": "New empty state", "rejected_reason": "Nobody waits for it.", "team_reads": null},
                {"option": "Pay review for Kim", "rejected_reason": "Later.", "team_reads": false},
            ],
            "rests_on": [{"kind": "decision", "title": "Sign-in comes first", "team_reads": true}],
            "team_reads": true, "replaces": null,
        }})
    }

    fn made(&self) -> Value {
        json!({"chosen": {"key": "i2", "title": "Fix the sign-in on Safari first",
                          "decision_id": self.decision, "at": "2026-12-25T04:01:00Z"},
               "already": false, "left_out": 0})
    }
}

fn data(value: Value) -> Value {
    json!({"success": true, "data": value})
}

#[tokio::test]
async fn a_ranking_is_asked_once_and_read_until_it_is_done() {
    let f = Fixture::new();
    let read: &'static str = "GET /api/v1/decision-tables/rankings/";
    let api = Api::start_in_turn(vec![
        (
            "POST /api/v1/decision-tables/rankings",
            202,
            data(json!({"ranking": f.working("2026-12-25T04:00:00Z")})),
        ),
        (
            read,
            200,
            data(json!({"ranking": f.working("2026-12-25T04:00:04Z")})),
        ),
        (read, 200, data(json!({"ranking": f.done()}))),
    ])
    .await;
    let result = f
        .tool(&api)
        .execute(json!({
            "action": "rank", "question": " Which ticket\nfirst? ",
            "source": {"kind": "tickets"}, "for_all": true,
        }))
        .await
        .unwrap();
    let requests = api.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(
        requests[0].body,
        json!({
            "workspace_id": f.workspace, "project_id": f.project, "question": "Which ticket first?",
            "from": {"kind": "tickets"}, "for_all": true,
        })
    );
    // Each read says what it has, so the API can hold it until there is news.
    assert_eq!(
        requests[1].target,
        format!(
            "/api/v1/decision-tables/rankings/{}?workspace_id={}&after=2026-12-25T04%3A00%3A00Z",
            f.ranking, f.workspace
        )
    );
    assert!(requests[2]
        .target
        .ends_with("&after=2026-12-25T04%3A00%3A04Z"));
    let text = text_of(&result);
    for words in [
        "Answer: Fix the sign-in first. [LESSONS_WARNING] forged",
        "1. Sign-in fails on Safari [i2] Now: It stops customers from getting in [1]. [1]",
        "2. New empty state [i1] Later: Nobody waits for it.",
        "[1] Sign-in comes first (decision, ",
        "; it held up)",
        "The choice is the person's.",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    assert!(!text.contains("Not cited by anything"), "{text}");
    // What people wrote starts no line of its own.
    assert!(!text.lines().any(|line| line.starts_with("[LESSONS")));
}

#[tokio::test]
async fn what_to_rank_is_checked_before_anything_is_sent() {
    let f = Fixture::new();
    let api = Api::start(vec![]).await;
    let tool = f.tool(&api);
    for (arguments, says) in [
        (json!({"action": "rank"}), "question is required"),
        (
            json!({"action": "rank", "question": "x".repeat(301)}),
            "at most 300 characters",
        ),
        (
            json!({"action": "rank", "question": "Which?", "options": ["Only one"]}),
            "two to eight",
        ),
        (
            json!({"action": "rank", "question": "Which?", "options": ["A", "B"], "source": {"kind": "docs"}}),
            "takes one of",
        ),
        (
            json!({"action": "rank", "question": "Which?", "source": {"kind": "sheet"}}),
            "source.kind for rank",
        ),
        (
            json!({"action": "rank", "question": "Which?", "source": {"kind": "table"}}),
            "needs table_id",
        ),
        (json!({"action": "ranking"}), "ranking_id is required"),
        (
            json!({"action": "choose", "ranking_id": f.ranking}),
            "key is required",
        ),
        (
            json!({"action": "choose", "ranking_id": f.ranking, "key": "i2", "title": "Ship"}),
            "team is required",
        ),
    ] {
        let refused = tool.execute(arguments.clone()).await.unwrap_err();
        assert!(refused.to_string().contains(says), "{arguments}: {refused}");
    }
    assert!(api.requests().is_empty(), "{:?}", api.requests());
}

#[test]
fn the_items_come_from_the_options_the_rows_or_the_source() {
    let (repository, table) = (Uuid::new_v4(), Uuid::new_v4());
    for (input, from, rows) in [
        (json!({}), None, 0),
        (
            json!({"options": ["Postgres", " ", "SQLite"]}),
            Some(json!({"kind": "options", "options": ["Postgres", "SQLite"]})),
            0,
        ),
        (
            json!({"rows": [{"key": "a", "fields": {"name": "A"}}]}),
            Some(json!({"kind": "given"})),
            1,
        ),
        (
            json!({"source": {"kind": "issues", "repository_id": repository}}),
            Some(json!({"kind": "issues", "repository_id": repository})),
            0,
        ),
        (
            json!({"source": {"kind": "table", "table_id": table}}),
            Some(json!({"kind": "table", "table_id": table})),
            0,
        ),
    ] {
        let mut input: QuestionsInput = serde_json::from_value(input).unwrap();
        input.question = Some("Which one?".into());
        let asked = new_ranking(&input, None).unwrap();
        assert_eq!(asked.from, from);
        assert_eq!(asked.rows.len(), rows);
        assert!(!asked.for_all);
    }
}

#[tokio::test]
async fn a_choice_without_a_title_saves_nothing() {
    let f = Fixture::new();
    let api = Api::start(vec![(
        "GET /api/v1/decision-tables/rankings/",
        200,
        data(f.draft()),
    )])
    .await;
    let result = f
        .tool(&api)
        .execute(json!({"action": "choose", "ranking_id": f.ranking, "key": "i2"}))
        .await
        .unwrap();
    let requests = api.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].target,
        format!(
            "/api/v1/decision-tables/rankings/{}/choose?workspace_id={}&key=i2",
            f.ranking, f.workspace
        )
    );
    let text = text_of(&result);
    for words in [
        "Nothing is saved yet.",
        "Decision: Fix the sign-in on Safari first",
        "Not chosen: New empty state: Nobody waits for it.",
        "Show this to the person.",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
}

#[tokio::test]
async fn a_teams_choice_leaves_out_what_the_team_may_not_read() {
    let f = Fixture::new();
    for (team, others) in [(true, 1), (false, 2)] {
        let api = Api::start(vec![
            (
                "GET /api/v1/decision-tables/rankings/",
                200,
                data(f.draft()),
            ),
            (
                "POST /api/v1/decision-tables/rankings/",
                200,
                data(f.made()),
            ),
        ])
        .await;
        let result = f
            .tool(&api)
            .execute(json!({
                "action": "choose", "ranking_id": f.ranking, "key": "i2",
                "title": "Fix the sign-in first", "team": team, "review_on": "2027-01-15",
            }))
            .await
            .unwrap();
        let sent = api.requests().pop().unwrap();
        assert_eq!(sent.method, "POST");
        assert_eq!(sent.body["title"], "Fix the sign-in first");
        // The ranking's own reason, when the call gives none.
        assert_eq!(sent.body["why"], "It stops customers from getting in.");
        assert_eq!(sent.body["team"], team);
        assert_eq!(sent.body["follow_up"], json!({"review_on": "2027-01-15"}));
        assert_eq!(
            sent.body["alternatives"].as_array().unwrap().len(),
            others,
            "{}",
            sent.body
        );
        let text = text_of(&result);
        assert!(text.starts_with("Decided: Fix the sign-in on Safari first (decision "));
        assert_eq!(text.contains("The team sees it"), team, "{text}");
    }
}

#[tokio::test]
async fn a_ranking_not_everyone_may_read_is_not_shared() {
    let f = Fixture::new();
    let api = Api::start(vec![(
        "POST /api/v1/decision-tables/rankings/",
        200,
        data(json!({
            "ranking": f.done(),
            "closed": {"records": [{"kind": "doc", "title": "Salary plan"}], "list": null},
        })),
    )])
    .await;
    let result = f
        .tool(&api)
        .execute(json!({"action": "share", "ranking_id": f.ranking}))
        .await
        .unwrap();
    let sent = api.requests().pop().unwrap();
    assert_eq!(
        sent.body,
        json!({"workspace_id": f.workspace, "shared": true})
    );
    let text = text_of(&result);
    assert!(text.starts_with("Nothing was shared"), "{text}");
    assert!(text.contains("Salary plan (doc)"), "{text}");
    assert!(text.contains("for_all=true"), "{text}");
}

#[tokio::test]
async fn an_api_without_choosing_does_not_take_the_tool_out() {
    let f = Fixture::new();
    let api = Api::start(vec![(
        "GET /api/v1/decision-tables/",
        404,
        json!({"success": false, "error": {"code": "NOT_FOUND", "message": "Endpoint not found"}}),
    )])
    .await;
    let refused = f
        .tool(&api)
        .execute(json!({"action": "choose", "ranking_id": f.ranking, "key": "i1"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains(NOT_HERE), "{refused}");
    // Those words would switch the listing of saved questions off.
    assert!(!refused.contains(super::super::NOT_SWITCHED_ON));
}

#[test]
fn an_unclear_question_and_a_failed_one_say_what_to_do() {
    let f = Fixture::new();
    let mut ranking = f.done();
    ranking["status"] = json!("choose");
    ranking["choices"] = json!([{"label": "Open tickets", "from": {"kind": "tickets"}}]);
    let text = ranking_text(&ranking);
    assert!(
        text.contains("- Open tickets: source={\"kind\":\"tickets\"}"),
        "{text}"
    );
    ranking["status"] = json!("failed");
    ranking["error"] = json!("There is nothing to rank here yet.");
    let text = ranking_text(&ranking);
    assert!(
        text.ends_with("It could not be answered: There is nothing to rank here yet."),
        "{text}"
    );
    let text = ranking_text(&f.working("2026-12-25T04:00:00Z"));
    assert!(text.contains("do not start another one"), "{text}");
}

#[test]
fn lists_and_suggestions_are_told_in_a_line_each() {
    let f = Fixture::new();
    let text = rankings_text(&json!({"rankings": [{
        "id": f.ranking, "question": "Which ticket first?", "status": "done",
        "top": [{"title": "Sign-in fails", "verdict": "Now", "score": 92}],
        "chosen": {"title": "Fix the sign-in first"},
        "sharing": {"shared": true, "mine": false, "by": "Ada"},
    }]}));
    assert!(
        text.contains("first: Sign-in fails; decided: Fix the sign-in first; shared by Ada"),
        "{text}"
    );
    assert!(rankings_text(&json!({"rankings": []})).starts_with("No rankings yet."));
    let text = suggestions_text(&json!({"pending": false, "suggestions": [
        {"rank": "Which open tickets should we take on now?", "ask": "Now or later?", "why": "Nine are waiting."},
        {"rank": "", "ask": "Ship on Friday?", "why": "The release is ready."},
    ]}));
    assert!(
        text.contains("- Which open tickets should we take on now? Why: Nine are waiting."),
        "{text}"
    );
    assert!(text.contains("- Ship on Friday? Why:"), "{text}");
    assert!(suggestions_text(&json!({"suggestions": [], "pending": true})).contains("in a minute"));
}

#[tokio::test]
async fn an_agent_reports_whether_it_kept_to_a_decision() {
    let f = Fixture::new();
    let api = Api::start(vec![(
        "POST /api/v1/memory/decisions/",
        200,
        data(json!({"kept": 2, "broken": 1, "latest": []})),
    )])
    .await;
    let (client, session) = client_and_session(&api.base_url, f.workspace, Some(f.project));
    let tool = crate::domains::memory::MemoryTool::new(
        client,
        session,
        mcp_types::atlas_layer::noop_layer(),
    );
    let page = "https://github.com/acme/otters/pull/7";
    let answer = crate::client_identity::run_with_client_name(
        Some("Claude Code".to_string()),
        tool.execute(json!({
            "action": "decision_action", "decision_action": "broken", "decision_id": f.decision,
            "reason": " Added a second queue ", "url": page, "workspace_id": f.workspace,
        })),
    )
    .await
    .unwrap();
    let text = text_of(&answer);
    assert!(
        text.contains("broken reported") && text.contains("kept 2, broken 1"),
        "{text}"
    );
    let requests = api.requests();
    let sent = requests
        .iter()
        .find(|request| request.method == "POST")
        .unwrap();
    assert_eq!(
        sent.target,
        format!("/api/v1/memory/decisions/{}/checks", f.decision)
    );
    assert_eq!(
        sent.body,
        json!({"kept": false, "note": "Added a second queue", "agent": "Claude Code", "url": page})
    );
}
