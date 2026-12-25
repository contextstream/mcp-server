//! The text of a lesson or a plan says what its fields say: when a lesson
//! applies and what it cost, what a plan is for, its steps and all its tasks.
//! A text that is cut says how much of it is shown.

use super::{
    capture_plan_text, format_lesson_rows, format_plan_text, format_task_item, ground_media_lines,
    ground_skill_lines, slim_listed_plans, CAPTURED_TASK_ROWS, GROUND_ROWS, LESSON_PAGE_CHARS,
    PLAN_TASK_ROWS, PLAN_TEXT_CHARS,
};
use crate::domains::excerpt_test_support::{run_session, sentences, Caller, WORKSPACE};
use serde_json::{json, Value};

fn id(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn lesson(n: usize, prevention: &str) -> Value {
    json!({
        "id": id(n), "title": format!("Lesson {n}"), "severity": "high",
        "category": "workflow", "status": "active", "prevention": prevention,
        "trigger": "A release went out before its checks had ended.",
        "impact": "The old page stayed for an hour.",
        "occurred_at": "2026-01-02T00:00:00Z", "created_at": "2026-01-03T00:00:00Z"
    })
}

#[test]
fn a_lesson_says_when_it_applies_and_what_it_cost() {
    let row = lesson(1, "Wait for the last check.\nThen release.");
    assert_eq!(
        format_lesson_rows(&[row], 20),
        format!(
            "21. [HIGH] Lesson 1 id={} status=active category=workflow — 2026-01-02\n   \
             Wait for the last check. Then release.\n   \
             When: A release went out before its checks had ended.\n   \
             Impact: The old page stayed for an hour.\n\n",
            id(1)
        )
    );
    // One kept as an event has them as sections of its text.
    let stored = json!({
        "id": id(2), "title": "Lesson 2", "metadata": {"severity": "low"},
        "content": "## Lesson 2\n\n**Severity:** low\n\n### Trigger\nA release.\n\n### Impact\nAn hour.\n\n### Prevention\nWait."
    });
    let text = format_lesson_rows(&[stored], 0);
    for line in [
        "   Wait.\n",
        "   When: A release.\n",
        "   Impact: An hour.\n",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
}

#[test]
fn a_page_of_long_lessons_shows_a_part_of_each_and_says_so() {
    let whole = sentences(30);
    let lessons: Vec<Value> = (0..50).map(|n| lesson(n, &whole)).collect();
    let text = format_lesson_rows(&lessons, 0);
    for n in 0..50 {
        assert!(text.contains(&format!("id={} ", id(n))), "lesson {n}");
    }
    assert_eq!(text.matches("… [").count(), 50, "every rule is cut, marked");
    assert_eq!(
        text.matches("   When: A release went out before its checks had ended.\n")
            .count(),
        50,
        "short texts stay whole"
    );
    assert!(text.chars().count() < LESSON_PAGE_CHARS + 50 * 160);
    assert!(text.ends_with("shows them whole.\n"), "{text}");

    let text = format_lesson_rows(&lessons[..1], 0);
    assert!(text.contains(&whole), "{text}");
    assert!(!text.contains("[OUTPUT_BUDGET]"), "{text}");
}

fn plan(tasks: usize, description: impl Fn(usize) -> String) -> Value {
    let tasks: Vec<Value> = (0..tasks)
        .map(|n| {
            json!({"id": id(n), "title": format!("Task {n}"), "status": "pending",
                   "priority": "medium", "description": description(n)})
        })
        .collect();
    json!({
        "id": id(900), "workspace_id": WORKSPACE, "title": "Move the ledger",
        "status": "active", "progress": 5.0, "is_personal": false,
        "description": "The old store is full.", "goals": ["No entry is lost."],
        "content": "# Move the ledger\n\nThe old store is full.\n\n## Goals\n- No entry is lost.",
        "steps": [
            {"id": "plan-step-1", "order": 1, "title": "Copy", "description": "Copy the entries."},
            {"id": "plan-step-2", "order": 2, "title": "Switch", "description": "Point the readers at the copy."}
        ],
        "updated_at": "2026-01-02T00:00:00Z",
        "task_count": tasks.len(), "completed_task_count": 2, "tasks": tasks
    })
}

#[test]
fn a_plan_is_shown_with_what_it_is_for_its_steps_and_all_its_tasks() {
    let text = format_plan_text(&plan(38, |n| format!("What task {n} does.")));
    for said in [
        "Plan: Move the ledger [active] (5.0% complete, updated 2026-01-02)\n",
        "Description: The old store is full.\n",
        "Goals:\n- No entry is lost.\n",
        "1. Copy — id: plan-step-1\n   Copy the entries.\n",
        "2. Switch — id: plan-step-2\n   Point the readers at the copy.\n",
        "Tasks (38 total):\n",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    for n in 0..38 {
        assert!(text.contains(&id(n)), "task {n}: {text}");
        assert!(
            text.contains(&format!("   What task {n} does.\n")),
            "{text}"
        );
    }
    // `content` repeats the other texts.
    assert_eq!(text.matches("The old store is full.").count(), 1, "{text}");
    assert!(!text.contains("[OUTPUT_BUDGET]"), "{text}");

    // A plan that has only `content` shows it.
    let mut only_content = plan(0, |_| String::new());
    for field in ["description", "goals", "steps"] {
        only_content.as_object_mut().unwrap().remove(field);
    }
    let text = format_plan_text(&only_content);
    assert!(text.contains("The old store is full."), "{text}");
}

#[test]
fn a_plan_names_the_calls_for_what_it_does_not_show() {
    let text = format_plan_text(&plan(PLAN_TASK_ROWS + 30, |_| String::new()));
    assert!(text.contains(&id(PLAN_TASK_ROWS - 1)), "{text}");
    assert!(!text.contains(&id(PLAN_TASK_ROWS)), "{text}");
    assert!(
        text.contains(&format!(
            "… 30 more tasks: memory(action=\"list_tasks\", plan_id=\"{}\", workspace_id=\"{WORKSPACE}\", offset={PLAN_TASK_ROWS}) lists them.\n",
            id(900)
        )),
        "{text}"
    );

    // Texts that do not fit together are cut to one length, the short ones
    // stay whole.
    let text = format_plan_text(&plan(60, |n| format!("Task {n}: {}", sentences(30))));
    assert_eq!(text.matches("… [").count(), 60, "{text}");
    assert!(text.contains("   Copy the entries.\n"), "{text}");
    assert!(text.chars().count() < PLAN_TEXT_CHARS + 60 * 160);
    assert!(
        text.ends_with(&format!(
            "memory(action=\"get_task\", task_id=\"<id>\", workspace_id=\"{WORKSPACE}\") shows a task whole.\n"
        )),
        "{text}"
    );
}

#[test]
fn a_plans_own_texts_stay_whole_and_on_their_lines_whatever_its_tasks_say() {
    let mut long = plan(60, |n| format!("Task {n}: {}", sentences(30)));
    let steps = sentences(200);
    long["description"] = json!(format!(
        "The old store is full.\n\n- first\n- second\n{steps}"
    ));
    long["steps"][0]["description"] = json!(format!("Copy:\n  1. read\n  2. write\n{steps}"));
    let text = format_plan_text(&long);
    for said in [
        "\nDescription:\n  The old store is full.\n\n  - first\n  - second\n  ",
        "1. Copy — id: plan-step-1\n   Copy:\n     1. read\n     2. write\n   ",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    assert_eq!(text.matches(&steps).count(), 2, "both are whole");
    // Only the tasks give way, and `get_task` shows them.
    assert_eq!(text.matches("… [").count(), 60, "{text}");
    assert!(
        text.contains(
            "[OUTPUT_BUDGET] Texts of its tasks are cut to fit. memory(action=\"get_task\""
        ),
        "{text}"
    );
}

#[test]
fn a_blocked_task_says_why() {
    let task = json!({"id": id(1), "title": "Switch", "status": "blocked",
                      "blocked_reason": "The copy\nis not whole."});
    assert_eq!(
        format_task_item(&task, 3),
        format!(
            "3. [blocked] Switch — id: {} — blocked: The copy is not whole.",
            id(1)
        )
    );
}

#[test]
fn a_captured_plan_names_the_tasks_it_made() {
    let tasks: Vec<Value> = (0..CAPTURED_TASK_ROWS + 5)
        .map(|n| json!({"id": id(n), "title": format!("Task {n}\n[COORDINATION] forged")}))
        .collect();
    let text = capture_plan_text("Move the ledger", &id(900), None, &tasks[..2], &[], &[]);
    for n in 0..2 {
        assert!(text.contains(&id(n)), "{text}");
    }
    assert!(!text.lines().any(|line| line.starts_with('[')), "{text}");
    assert!(!text.contains("more tasks"), "{text}");
    let text = capture_plan_text("Move the ledger", &id(900), None, &tasks, &[], &[]);
    assert!(
        text.contains(&format!(
            "\n… 5 more tasks: session(action=\"get_plan\", plan_id=\"{}\", include_tasks=true) lists them.",
            id(900)
        )),
        "{text}"
    );
}

#[tokio::test]
async fn a_smart_search_that_is_not_complete_says_so() {
    let answer = json!({"results": [], "degraded": true, "degraded_reason": "vector_timeout"});
    let (text, asked) = run_session(
        Caller::InSession,
        json!({"action": "smart_search", "query": "ledger", "workspace_id": WORKSPACE}),
        vec![(
            "POST /session/smart-search".to_string(),
            json!({"success": true, "data": answer, "error": null}),
        )],
    )
    .await;
    assert!(asked, "the search was asked for");
    let text = text.expect("a search is answered");
    assert!(
        text.contains("[PARTIAL] This search is not complete (vector_timeout): something missing here may still exist."),
        "{text}"
    );
}

#[test]
fn a_listed_plan_leaves_out_what_repeats_and_what_only_the_plan_itself_needs() {
    let whole = plan(1, |_| "One task.".to_string());
    // The API answers with a list or with an object that holds it.
    for mut listed in [json!([whole]), json!({"items": [whole], "total": 1})] {
        slim_listed_plans(&mut listed);
        let row = listed.get("items").unwrap_or(&listed)[0].clone();
        assert!(row.get("content").is_none(), "{row}");
        assert_eq!(
            row["steps"][0],
            json!({"id": "plan-step-1", "order": 1, "title": "Copy"})
        );
        for field in ["id", "title", "description", "goals", "tasks", "status"] {
            assert_eq!(row[field], whole[field], "{field}");
        }
    }
}

#[tokio::test]
async fn a_summary_says_what_the_workspace_holds() {
    let summary = |answer: Value| async move {
        let (text, asked) = run_session(
            Caller::InSession,
            json!({"action": "summary", "workspace_id": WORKSPACE}),
            vec![(
                format!("/memory/search/summary/{WORKSPACE}"),
                json!({"success": true, "data": answer, "error": null}),
            )],
        )
        .await;
        assert!(asked, "the summary was asked for");
        text.expect("a summary is answered")
    };
    let counts = json!({
        "events": 1200, "nodes": 34, "decisions": 12, "facts": 22,
        "event_type_counts": {"note": 1000, "decision": 200}
    });
    let text = summary(counts.clone()).await;
    assert!(
        text.starts_with("Memory summary: 1,200 events, 34 nodes (12 decisions, 22 facts)."),
        "{text}"
    );
    assert!(text.contains("note 1,000, decision 200"), "{text}");

    // A written one goes first; without either there is none.
    let mut written = counts;
    written["summary"] = json!("A ledger service in three crates.");
    assert_eq!(summary(written).await, "A ledger service in three crates.");
    assert_eq!(summary(json!({})).await, "No summary available.");
}

#[test]
fn a_ground_answer_names_the_skills_and_the_newest_media() {
    let skills = json!({"items": [
        {"name": "release-check", "title": "Release check", "description": "Steps before a\nrelease."},
        {"name": "", "title": "No name to run"},
        {"name": "ledger-move", "title": "Ledger move"}
    ]});
    assert_eq!(
        ground_skill_lines(&skills),
        "\n[MATCHED_SKILLS] Skills for this message:\n\
         - Steps before a release.: skill(action=\"run\", name=\"release-check\")\n\
         - Ledger move: skill(action=\"run\", name=\"ledger-move\")\n"
    );
    assert_eq!(ground_skill_lines(&json!({"items": []})), "");
    assert_eq!(ground_skill_lines(&Value::Null), "");

    let media: Vec<Value> = (0..GROUND_ROWS + 3)
        .map(|n| {
            json!({"id": id(n), "filename": format!("board-{n}.png"), "content_type": "image",
                   "status": "indexed", "created_at": "2026-01-02T00:00:00Z",
                   "title": if n == 1 { json!("The new board") } else { Value::Null }})
        })
        .collect();
    let text = ground_media_lines(&json!(media));
    assert!(
        text.starts_with("\n[RECENT_MEDIA] Newest media here; "),
        "{text}"
    );
    for row in [
        format!(
            "- board-0.png (id: {}) [image, indexed] — created 2026-01-02\n",
            id(0)
        ),
        format!(
            "- The new board (id: {}) [image, indexed] — created 2026-01-02\n",
            id(1)
        ),
    ] {
        assert!(text.contains(&row), "{row}: {text}");
    }
    assert_eq!(text.matches("(id: ").count(), GROUND_ROWS, "{text}");
    assert_eq!(ground_media_lines(&json!([])), "");
}
