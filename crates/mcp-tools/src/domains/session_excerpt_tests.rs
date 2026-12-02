//! `session(action="recall")` shows a recalled row's text whole when short
//! and up to a sentence end when long, with one line that says how much is
//! shown and names the call that reads the record when there is one.
//! `session(action="ground")` lists decisions and docs with the same code.
//!
//! The rows are in the shape recorded from the API (`excerpt_test_support`).

use super::format_recall_augmented_text;
use crate::domains::excerpt_test_support::{
    doc_detail, doc_row, event_detail, named_call, node_detail, recall_decision_row,
    recall_event_row, recall_node_row, recorded_length_text, row_text_chars, run_call, sentences,
    sentences_with, DOC, EVENT, NODE, TITLE,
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

#[tokio::test]
async fn a_long_event_ends_at_a_sentence_and_its_call_returns_the_whole_text() {
    let content = sentences_with(60, "\n");
    let text = format_recall_augmented_text("ledger", &[recall_event_row(&content)], &[], &[], &[]);
    let call = format!("memory(action=\"get_event\", event_id=\"{EVENT}\")");
    assert_eq!(
        text,
        format!(
            "Recalled 1 items for query: ledger\n\n{EVENTS_NOTE}\n\n\
             1. [event/decision · historical record] **{TITLE}**\n   When: 2026-01-01T00:00:00.000000+00:00\n   \
             {}\n   [1,188 of the 2,459 characters in this row are shown; read the record with {call}]\n\n",
            sentences(29)
        )
    );
    let named = named_call(&text);
    assert_eq!(named, json!({"action": "get_event", "event_id": EVENT}));
    let record = run_call(
        named,
        &format!("/memory/events/{EVENT}"),
        event_detail(&content),
    )
    .await;
    assert!(record.contains(&content), "{record}");
}

#[tokio::test]
async fn a_long_decision_ends_at_a_sentence_and_its_call_returns_the_whole_text() {
    let details = sentences_with(60, "\n");
    let text =
        format_recall_augmented_text("ledger", &[], &[recall_decision_row(&details)], &[], &[]);
    let call = format!("memory(action=\"get_node\", node_id=\"{NODE}\")");
    assert!(
        text.ends_with(&format!(
            "Found 1 related decisions:\n\n1. **{TITLE}**\n   {}\n   [1,188 of the 2,459 characters in this row are shown; read the record with {call}]\n\n",
            sentences(29)
        )),
        "{text}"
    );
    let record = run_call(
        named_call(&text),
        &format!("/memory/nodes/{NODE}"),
        node_detail(&details),
    )
    .await;
    assert!(record.contains(&details), "{record}");
}

#[tokio::test]
async fn a_long_doc_ends_at_a_sentence_and_its_call_reads_on_from_there() {
    // A docs list row carries the doc's whole content, on several lines.
    let content = sentences_with(60, "\n\n");
    let text = format_recall_augmented_text("runbook", &[], &[], &[doc_row(&content)], &[]);
    // 28 sentences, with the two line breaks between them as two spaces.
    let shown = sentences_with(28, "  ");
    assert_eq!(shown.chars().count(), 1_174);
    assert!(
        text.ends_with(&format!(
            "Found 1 related docs:\n\n1. **Release runbook**\n   {shown}\n   [1,174 of the 2,518 characters in this row are shown; read on with memory(action=\"get_doc\", doc_id=\"{DOC}\", offset=1174)]\n\n"
        )),
        "{text}"
    );
    let named = named_call(&text);
    assert_eq!(
        named,
        json!({"action": "get_doc", "doc_id": DOC, "offset": 1174})
    );
    let record = run_call(named, &format!("/docs/{DOC}"), doc_detail(&content)).await;
    // The rest of the doc, from the sentence after the last one shown to
    // the last, and none of what was shown.
    let rest = content.split_at(shown.len()).1.trim();
    assert!(rest.starts_with("Sentence number 00028 has forty letters."));
    assert!(record.contains(rest), "{record}");
    assert!(
        !record.contains("Sentence number 00027 has forty letters."),
        "{record}"
    );
}

#[test]
fn a_row_of_a_kind_with_no_proven_call_says_only_how_much_is_shown() {
    let long = sentences(60);
    let rows = [
        // A transcript and a snapshot: their getters do not return a row's
        // whole text.
        with(
            recall_event_row(&long),
            json!({"kind": "transcript", "result_type": "transcript", "event_id": null}),
        ),
        with(
            recall_event_row(&long),
            json!({"kind": "session_snapshot", "result_type": "session_snapshot"}),
        ),
        // An event row that also names another record, one with no event
        // id, and one of a linked workspace.
        with(recall_event_row(&long), json!({"event_id": NODE})),
        with(
            recall_event_row(&long),
            json!({"event_id": "row-4", "id": "row-4"}),
        ),
        with(
            recall_event_row(&long),
            json!({"linked": true, "workspace_name": "Other"}),
        ),
    ];
    let text = format_recall_augmented_text("ledger", &rows, &[], &[], &[]);
    assert_eq!(
        marker_lines(&text),
        ["[1,188 of the 2,459 characters in this row are shown]"; 5],
        "{text}"
    );
    assert!(!text.contains("memory("), "{text}");
    assert!(
        !text.contains(" id"),
        "no id is added to a row that is shown: {text}"
    );

    // The same for a decision that is not a node under its own id, and for
    // a doc whose row shows something other than its content.
    let decisions = [
        with(
            recall_decision_row(&long),
            json!({"source": "event", "node_id": null}),
        ),
        with(recall_decision_row(&long), json!({"node_id": DOC})),
    ];
    let docs = [
        with(doc_row(&long), json!({"content_preview": long.clone()})),
        json!({"id": DOC, "title": "Release runbook", "summary": long.clone()}),
        with(
            doc_row(&long),
            json!({"linked": true, "workspace_name": "Other"}),
        ),
    ];
    let text = format_recall_augmented_text("ledger", &[], &decisions, &docs, &[]);
    assert_eq!(
        marker_lines(&text),
        ["[1,188 of the 2,459 characters in this row are shown]"; 5],
        "{text}"
    );
    assert!(!text.contains("memory("), "{text}");
}

#[test]
fn a_recall_shows_at_most_its_limit_of_row_text_and_lists_the_rest_by_title_and_id() {
    // The most rows a recall lists: 5 memory items, 10 decisions, 10 docs,
    // here of 1,000 characters each. It showed 200 of each: 5,000.
    let body = format!("{} Twenty-three more ones.", sentences(24));
    assert_eq!(body.chars().count(), 1_007);
    let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
    let items: Vec<Value> = (0..5)
        .map(|n| {
            with(
                recall_event_row(&body),
                json!({"kind": "transcript", "result_type": "transcript", "id": id(n)}),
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
    let docs: Vec<Value> = (15..25)
        .map(|n| with(doc_row(&body), json!({"id": id(n)})))
        .collect();
    let text = format_recall_augmented_text("ledger", &items, &decisions, &docs, &[]);
    // 17 rows fit in 18,000 characters: the items, the decisions, two docs.
    assert_eq!(row_text_chars(&text), 17 * 1_007, "5,000 before");
    let markers = marker_lines(&text);
    assert_eq!(markers.len(), 8);
    for (at, marker) in markers.iter().enumerate() {
        assert_eq!(
            *marker,
            format!("[none of the 1,007 characters in this row are shown: this answer shows at most 18,000 characters of row text; read the doc with memory(action=\"get_doc\", doc_id=\"{}\")]", id(at + 17))
        );
    }
    // With rows that have no call, the row left out is listed by its id.
    let transcripts: Vec<Value> = (0..5)
        .map(|n| {
            with(
                recall_event_row(&"x".repeat(1_200)),
                json!({"kind": "transcript", "result_type": "transcript", "id": id(n)}),
            )
        })
        .collect();
    let decisions: Vec<Value> = (5..15)
        .map(|n| {
            with(
                recall_decision_row(&"x".repeat(1_200)),
                json!({"id": id(n), "node_id": id(n)}),
            )
        })
        .collect();
    let docs = [with(
        doc_row(&"x".repeat(1_200)),
        json!({"id": id(15), "linked": true, "workspace_name": "Other"}),
    )];
    let text = format_recall_augmented_text("ledger", &transcripts, &decisions, &docs, &[]);
    assert_eq!(row_text_chars(&text), 18_000);
    assert_eq!(
        marker_lines(&text),
        [format!("[none of the 1,200 characters in this row are shown: this answer shows at most 18,000 characters of row text; id: {}]", id(15))]
    );
    assert!(
        text.contains("1. **Release runbook** (from Other)\n   [none of the 1,200"),
        "{text}"
    );
}

#[test]
fn short_rows_and_code_matches_read_as_they_did() {
    // A text of at most 200 characters is shown as before, byte for byte,
    // and a project or code match (220 characters, no knowledge row) is
    // not touched.
    let code = "c".repeat(300);
    let text = format_recall_augmented_text(
        "ledger",
        &[
            recall_event_row("  First line.\r\n\tSecond line.  \n"),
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
    );
    assert_eq!(
        text,
        format!(
            "Recalled 3 items for query: ledger\n\n{EVENTS_NOTE}\n\n\
             1. [event/decision · historical record] **{TITLE}**\n   When: 2026-01-01T00:00:00.000000+00:00\n     First line.\r \tSecond line.   \n\n\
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
}
