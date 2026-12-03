//! `session(action="recall")` shows a recalled row's text whole when short
//! and up to a likely sentence end when long, with one line that says how
//! much is shown. `session(action="ground")` lists decisions and docs with
//! the same code. No recalled row names a call.
//!
//! The rows are in the shape recorded from the API (`excerpt_test_support`).

use super::format_recall_augmented_text;
use crate::domains::excerpt_test_support::{
    doc_row, recall_decision_row, recall_event_row, recall_node_row, received,
    recorded_length_text, row_text_chars, run_session, sentences, sentences_with, Caller, DOC,
    EVENT, NODE, TITLE, WORKSPACE,
};
use serde_json::{json, Value};

/// 132 characters, as the recorded query was.
const QUERY: &str = "When the option to require linear history was added to branch protection, can a forced merge get around it, and why was that decided";

const EVENTS_NOTE: &str =
    "Event entries are historical records; current decisions, when available, are listed separately.";

fn with(mut row: Value, fields: Value) -> Value {
    for (key, value) in fields.as_object().expect("fields") {
        row[key] = value.clone();
    }
    row
}

fn marker_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim_start)
        .filter(|line| line.contains("characters in this row"))
        .collect()
}

/// The recall answer for these rows, as the client receives it.
fn recalled(items: &[Value], decisions: &[Value], docs: &[Value]) -> String {
    received(format_recall_augmented_text(
        "ledger",
        items,
        decisions,
        docs,
        &[],
    ))
}

#[test]
fn the_recorded_recall_shows_the_decision_whole() {
    // The recorded answer: the event and the node of one decision of 400
    // characters, and the decision under "related decisions". It showed the
    // first 200 characters twice, each cut inside a word: 1,092 characters.
    assert_eq!(QUERY.chars().count(), 132);
    let details = recorded_length_text();
    let text = format_recall_augmented_text(
        QUERY,
        &[recall_event_row(&details), recall_node_row(&details)],
        &[recall_decision_row(&details)],
        &[],
        &[],
    );
    assert_eq!(text.chars().count(), 1_492, "1,092 before");
    assert_eq!(
        text,
        format!(
            "Recalled 2 items for query: {QUERY}\n\n{EVENTS_NOTE}\n\n\
             1. [event/decision · historical record] **{TITLE}**\n   When: 2026-01-01T00:00:00.000000+00:00\n   {details}\n\n\
             2. [knowledgenode] **{TITLE}**\n\n\n\n\
             Found 1 related decisions:\n\n\
             1. **{TITLE}**\n   {details}\n\n"
        )
    );
    assert!(marker_lines(&text).is_empty());
}

#[test]
fn a_long_row_ends_at_a_sentence_and_no_recalled_row_names_a_call() {
    // An event, a decision and a doc of 60 sentences on several lines.
    let long = sentences_with(60, "\n");
    let text = recalled(
        &[recall_event_row(&long)],
        &[recall_decision_row(&long)],
        &[doc_row(&long)],
    );
    assert_eq!(
        text,
        format!(
            "Recalled 1 items for query: ledger\n\n{EVENTS_NOTE}\n\n\
             1. [event/decision · historical record] **{TITLE}**\n   When: 2026-01-01T00:00:00.000000+00:00\n   \
             {shown}\n   {}\n\n\n\n\
             Found 1 related decisions:\n\n1. **{TITLE}**\n   {shown}\n   {}\n\n\n\n\
             Found 1 related docs:\n\n1. **Release runbook**\n   {shown}\n   {}\n\n",
            marker(EVENT),
            marker(NODE),
            marker(DOC),
            shown = sentences(29)
        )
    );

    // Rows that got a call, or would by their ids: an event whose `id` and
    // `event_id` agree, a snapshot and a transcript that the API also marks
    // as events, a row of another workspace, a decision node, a doc.
    let rows = [
        recall_event_row(&long),
        with(
            recall_event_row(&long),
            json!({"kind": "session_snapshot", "event_type": "session_snapshot"}),
        ),
        with(recall_event_row(&long), json!({"kind": "transcript"})),
        with(
            recall_event_row(&long),
            json!({"workspace_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc"}),
        ),
        with(recall_event_row(&long), json!({"event_id": NODE})),
    ];
    let decisions = [
        recall_decision_row(&long),
        with(
            recall_decision_row(&long),
            json!({"source": "event", "node_id": null}),
        ),
    ];
    let docs = [
        doc_row(&long),
        with(doc_row(&long), json!({"content_preview": long.clone()})),
        json!({"id": DOC, "title": "Release runbook", "summary": long.clone()}),
    ];
    let text = recalled(&rows, &decisions, &docs);
    // Each cut row's line gives its id, so the record can be found again;
    // none names a call.
    let mut expected = vec![marker(EVENT); 5];
    expected.extend([marker(NODE), marker(NODE)]);
    expected.extend([marker(DOC), marker(DOC), marker(DOC)]);
    assert_eq!(marker_lines(&text), expected, "{text}");
    assert!(!text.contains("memory("), "{text}");
}

/// The line under a recalled row of 2,459 characters cut at 1,188.
fn marker(id: &str) -> String {
    format!("[1,188 of the 2,459 characters in this row are shown; id: {id}]")
}

#[tokio::test]
async fn a_bare_caller_s_recall_names_no_call_for_any_row_the_api_returns() {
    // Through `session(action="recall")`, from a caller with an API key and
    // nothing else: no session, no folder mapping, no default workspace. It
    // names the workspace in the call.
    //
    // The API returns a session snapshot stored as an event, with no
    // `event_id` (the recall's own normalization copies its `id` there), an
    // ordinary event of the caller's workspace, and one that says it is in
    // another workspace. Each got `get_event`: the snapshot's is not a
    // reader of snapshots, and the call carried no workspace, so the bare
    // caller could not run it. Each now gets its id, and no call.
    let long = sentences(42);
    let snapshot = json!({
        "result_type": "Event", "kind": "session_snapshot", "id": EVENT,
        "event_type": "session_snapshot", "title": "Snapshot", "content_preview": long
    });
    let other_workspace = with(
        recall_event_row(&long),
        json!({"id": NODE, "event_id": NODE,
               "workspace_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc"}),
    );
    let (text, asked) = run_session(
        Caller::Bare,
        json!({"action": "recall", "query": "ledger", "workspace_id": WORKSPACE,
               "include_related": false, "include_decisions": false}),
        vec![(
            "POST /session/recall".to_string(),
            json!({"success": true, "data": {
                "results": [snapshot, recall_event_row(&long), other_workspace]}}),
        )],
    )
    .await;
    assert!(asked, "the recall was asked for");
    let text = text.expect("the recall is answered");
    assert_eq!(
        marker_lines(&text),
        [EVENT, EVENT, NODE]
            .map(|id| format!("[1,188 of the 1,721 characters in this row are shown; id: {id}]")),
        "{text}"
    );
    assert!(
        text.contains(&format!("\n   {}\n", sentences(29))),
        "{text}"
    );
    assert!(!text.contains("get_event"), "{text}");
    assert!(!text.contains("memory(action="), "{text}");
}

#[test]
fn recalled_text_is_counted_and_cut_as_the_client_receives_it() {
    // The server removes control characters from every answer. They were
    // counted, and a cut was placed, before that.
    // 401 lines ending in CR LF: 802 characters arrive, all of them shown.
    let text = recalled(&[recall_event_row(&"a\r\n".repeat(401))], &[], &[]);
    assert!(marker_lines(&text).is_empty(), "{text}");
    assert!(
        text.contains(&format!("\n   {}\n", "a ".repeat(401))),
        "{text}"
    );
    // 1,201 bells and a word.
    let bells = format!("{}visible", "\u{0007}".repeat(1_201));
    let text = recalled(&[], &[recall_decision_row(&bells)], &[]);
    assert!(text.contains("\n   visible\n"), "{text}");
    assert!(marker_lines(&text).is_empty(), "{text}");
    // A bell between a letter and its accent.
    let accent = format!(
        "{}\u{0007}\u{0301} tail{}",
        "a".repeat(1_200),
        " x".repeat(90)
    );
    let text = recalled(&[], &[], &[doc_row(&accent)]);
    assert!(
        text.contains(&format!(
            "\n   {}\n   [1,199 of the 1,386 characters in this row are shown; id: {DOC}]\n",
            "a".repeat(1_199)
        )),
        "{text}"
    );
}

#[test]
fn a_recall_shows_at_most_its_limit_of_long_texts_and_lists_the_rest_by_title_and_id() {
    // More rows than a recall asks for (5 memory items, 10 decisions, 10
    // docs) of 1,007 characters each. It showed 200 of each: 5,000. A row
    // past the limit showed nothing; it shows its start, as it did.
    let body = format!("{} Twenty-three more ones.", sentences(24));
    assert_eq!(body.chars().count(), 1_007);
    let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
    let items: Vec<Value> = (0..5)
        .map(|n| {
            with(
                recall_event_row(&body),
                json!({"id": id(n), "event_id": id(n)}),
            )
        })
        .collect();
    let decisions: Vec<Value> = (5..15)
        .map(|n| {
            with(
                recall_decision_row(&body),
                json!({"id": id(n), "node_id": id(n)}),
            )
        })
        .collect();
    let mut docs: Vec<Value> = (15..25)
        .map(|n| with(doc_row(&body), json!({"id": id(n)})))
        .collect();
    // The last doc is short: it is shown although the answer is full.
    docs[9]["content"] = json!("Rollback now");
    let text = recalled(&items, &decisions, &docs);
    // 17 rows fit in 18,000 characters: the items, the decisions, two docs.
    // The 7 after them show their first four sentences (163 characters, at
    // most 200), as much as they showed before.
    assert_eq!(
        row_text_chars(&text),
        17 * 1_007 + 12 + 7 * 163,
        "5,000 before"
    );
    assert_eq!(text.matches(&format!("\n   {}\n", sentences(4))).count(), 7);
    let markers = marker_lines(&text);
    assert_eq!(markers.len(), 7);
    for (at, marker) in markers.iter().enumerate() {
        assert_eq!(
            *marker,
            format!(
                "[163 of the 1,007 characters in this row are shown: this answer shows at most 18,000 characters of longer texts; id: {}]",
                id(at + 17)
            )
        );
    }
    assert!(
        text.ends_with("10. **Release runbook**\n   Rollback now\n\n"),
        "{text}"
    );
    assert!(!text.contains("memory("), "{text}");
}

#[test]
fn short_rows_and_code_matches_arrive_as_they_did() {
    // A text of at most 200 characters arrives as before, byte for byte,
    // and a project or code match (220 characters, no knowledge row) is
    // not touched.
    let code = "c".repeat(300);
    let text = received(format_recall_augmented_text(
        "ledger",
        &[
            recall_event_row("  First line.\r\n\tSecond\u{0007} line.  \n"),
            with(
                recall_event_row(""),
                json!({"kind": "transcript", "result_type": "transcript"}),
            ),
            recall_node_row("Details a node row does not show."),
        ],
        &[with(
            recall_decision_row(&"y".repeat(200)),
            json!({"created_at": "2026-01-01T00:00:00Z"}),
        )],
        &[
            with(
                doc_row("One\nline."),
                json!({"linked": true, "workspace_name": "Other"}),
            ),
            with(doc_row("x"), json!({"content": null})),
        ],
        &[
            json!({"title": "ledger.rs", "kind": "code_context", "file_path": "src/ledger.rs",
                 "content": code}),
        ],
    ));
    assert_eq!(
        text,
        format!(
            "Recalled 3 items for query: ledger\n\n{EVENTS_NOTE}\n\n\
             1. [event/decision · historical record] **{TITLE}**\n   When: 2026-01-01T00:00:00.000000+00:00\n     First line. \tSecond line.   \n\n\
             2. [transcript] **{TITLE}**\n   When: 2026-01-01T00:00:00.000000+00:00\n   \n\n\
             3. [knowledgenode] **{TITLE}**\n\n\n\n\
             Found 1 related decisions:\n\n\
             1. **{TITLE}**\n   {}\n   Created: 2026-01-01T00:00:00Z\n\n\n\n\
             Found 2 related docs:\n\n\
             1. **Release runbook** (from Other)\n   One line.\n\n\
             2. **Release runbook**\n\n\n\n\
             Found 1 related project/code matches:\n\n\
             1. [code] **ledger.rs**\n   src/ledger.rs\n   {}\n\n",
            "y".repeat(200),
            "c".repeat(220)
        )
    );
    // Nothing here names the event, the node or the doc it shows.
    for id in [EVENT, NODE, DOC] {
        assert!(!text.contains(id), "{id}");
    }
}
