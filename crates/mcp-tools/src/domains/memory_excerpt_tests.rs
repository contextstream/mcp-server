//! `memory(action="decisions")` shows a decision's text and its rationale:
//! whole when short, up to a sentence end when long, with one line that says
//! how much is shown and names the call that reads the record when there is
//! one.
//!
//! The rows are in the shape recorded from the API (`excerpt_test_support`).

use super::render_decisions_envelope;
use crate::domains::excerpt_test_support::{
    decision_row, decisions_envelope, named_call, node_detail, recorded_length_text,
    row_text_chars, run_call, sentences, sentences_with, DOC, EVENT, NODE, TITLE,
};
use serde_json::{json, Value};

fn rendered(items: Vec<Value>) -> String {
    render_decisions_envelope(&decisions_envelope(items), None, None, None)
}

fn with(mut row: Value, fields: Value) -> Value {
    for (key, value) in fields.as_object().expect("fields") {
        row[key] = value.clone();
    }
    row
}

/// The line that says how much of a row is shown, when the answer has one.
fn marker_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim_start)
        .filter(|line| line.contains("characters in this row"))
        .collect()
}

#[test]
fn the_recorded_decision_is_shown_whole() {
    // The recorded answer: one decision of 400 characters. It showed the
    // first 200, cut inside a word, in an answer of 533 characters.
    let details = recorded_length_text();
    assert_eq!(details.chars().count(), 400);
    let text = rendered(vec![decision_row(&details)]);
    assert_eq!(text.chars().count(), 733, "533 before");
    assert_eq!(
        text,
        format!(
            "[DECISIONS] 1 of 1 decision(s) (sort=relevance, status=active):\n\n\
             1. [DECISION] {TITLE} — status=active freshness=fresh category=none id={NODE}\n   \
             {details}\n   source=node rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n"
        )
    );
    assert!(marker_lines(&text).is_empty());
}

#[tokio::test]
async fn a_long_decision_ends_at_a_sentence_and_its_call_returns_the_whole_text() {
    // 42 sentences, 1,721 characters, stored on several lines. It showed
    // the first 200 characters, cut inside a word.
    let details = sentences_with(42, "\n");
    assert_eq!(details.chars().count(), 1_721);
    let text = rendered(vec![decision_row(&details)]);
    let shown = sentences(29);
    assert_eq!(shown.chars().count(), 1_188);
    let call = format!("memory(action=\"get_node\", node_id=\"{NODE}\")");
    assert_eq!(
        text,
        format!(
            "[DECISIONS] 1 of 1 decision(s) (sort=relevance, status=active):\n\n\
             1. [DECISION] {TITLE} — status=active freshness=fresh category=none id={NODE}\n   \
             {shown}\n   [1,188 of the 1,721 characters in this row are shown; read the record with {call}]\n   \
             source=node rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n"
        )
    );
    assert_eq!(row_text_chars(&text), 1_188, "200 before");

    // The call the answer names, run as it is written, against the API's
    // answer for that node: it returns every sentence of the decision.
    let named = named_call(&text);
    assert_eq!(named, json!({"action": "get_node", "node_id": NODE}));
    let record = run_call(
        named,
        &format!("/memory/nodes/{NODE}"),
        node_detail(&details),
    )
    .await;
    assert!(record.contains(&details), "{record}");
    assert!(record.contains("Sentence number 00041 has forty letters."));

    // A decision node of a linked workspace is listed with its workspace,
    // and the API returns it by the same call.
    let linked = with(
        decision_row(&details),
        json!({"linked": true, "workspace_name": "Product",
               "workspace_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc"}),
    );
    let text = rendered(vec![linked]);
    assert!(text.contains("1. [DECISION · from Product] "), "{text}");
    let named = named_call(&text);
    assert_eq!(named, json!({"action": "get_node", "node_id": NODE}));
    let mut detail = node_detail(&details);
    detail["data"]["workspace_id"] = json!("cccccccc-cccc-4ccc-8ccc-cccccccccccc");
    let record = run_call(named, &format!("/memory/nodes/{NODE}"), detail).await;
    assert!(record.contains(&details), "{record}");
}

#[test]
fn a_rationale_is_shown_when_the_row_carries_one_and_nothing_is_said_when_it_does_not() {
    // A rationale of 300 characters showed its first 160.
    let rationale = format!("{} Seven more.", sentences(7));
    assert_eq!(rationale.chars().count(), 298);
    let row = with(
        decision_row("One store."),
        json!({"structured": {"scope": "project", "rationale": rationale}}),
    );
    let text = rendered(vec![row]);
    assert!(
        text.contains(&format!(
            "\n   One store.\n   rationale: {rationale}\n   source=node"
        )),
        "{text}"
    );
    assert!(marker_lines(&text).is_empty());

    // A long one ends at a sentence. No call returns a rationale, so its
    // line names none.
    let row = with(
        decision_row("One store."),
        json!({"structured": {"rationale": sentences(40)}}),
    );
    let text = rendered(vec![row]);
    assert!(
        text.contains(&format!(
            "\n   rationale: {}\n   [1,188 of the 1,639 characters in this row are shown]\n   source=node",
            sentences(29)
        )),
        "{text}"
    );
    assert!(!text.contains("memory("), "{text}");

    // A row with no rationale, an empty one, or no `structured` at all:
    // not a word about a rationale.
    for structured in [
        json!({"scope": "project"}),
        json!({"rationale": "  "}),
        json!({"rationale": null}),
        Value::Null,
    ] {
        let text = rendered(vec![with(
            decision_row("One store."),
            json!({"structured": structured}),
        )]);
        assert!(!text.to_lowercase().contains("rationale"), "{text}");
        assert!(!text.to_lowercase().contains("why"), "{text}");
    }

    // A rationale that repeats the decision's text is shown under it, and a
    // text two decisions share is shown for both: nothing is replaced by a
    // reference to another line.
    let row = with(
        decision_row("Required by the audit."),
        json!({"structured": {"rationale": "Required by the audit."}}),
    );
    let text = rendered(vec![row.clone(), row]);
    let both = "\n   Required by the audit.\n   rationale: Required by the audit.\n";
    assert_eq!(text.matches(both).count(), 2, "{text}");
}

#[test]
fn a_row_keeps_its_id_and_gets_a_call_only_when_it_is_a_node_under_that_id() {
    let details = sentences(42);
    for (change, id) in [
        // An event-sourced decision: the id is an event's.
        (json!({"source": "event", "id": EVENT}), EVENT),
        // An older API's row, which does not say where it is from.
        (json!({"source": null}), NODE),
        // A row that names two records: it is shown under its `id`, as
        // before, and no call is guessed for either.
        (json!({"node_id": DOC}), NODE),
        (json!({"id": "row-7"}), "row-7"),
    ] {
        let text = rendered(vec![with(decision_row(&details), change.clone())]);
        assert!(
            text.contains(&format!("category=none id={id}\n")),
            "{change}: {text}"
        );
        assert_eq!(
            marker_lines(&text),
            ["[1,188 of the 1,721 characters in this row are shown]"],
            "{change}"
        );
        assert!(!text.contains("memory("), "{change}: {text}");
    }
    // Two rows with one title and one text stay two rows, each under its id.
    let text = rendered(vec![
        decision_row("One store."),
        with(
            decision_row("One store."),
            json!({"id": EVENT, "source": "event"}),
        ),
    ]);
    assert!(text.contains(&format!("1. [DECISION] {TITLE} — status=active freshness=fresh category=none id={NODE}\n   One store.\n")), "{text}");
    assert!(text.contains(&format!("2. [DECISION] {TITLE} — status=active freshness=fresh category=none id={EVENT}\n   One store.\n")), "{text}");
}

#[test]
fn a_page_shows_at_most_its_limit_of_row_text_and_lists_the_rest() {
    // A default page: 50 decisions of 1,000 characters. It showed 200 of
    // each, 10,000 in all, every one cut inside a word.
    let details = format!("{} Twenty-three more ones.", sentences(24));
    assert_eq!(details.chars().count(), 1_007);
    let rows: Vec<Value> = (0..50)
        .map(|n| {
            with(
                decision_row(&details),
                json!({"id": format!("00000000-0000-4000-8000-{n:012}"),
                       "summary": format!("Decision {n}")}),
            )
        })
        .collect();
    let text = rendered(rows);
    // 17 fit in 18,000 characters; the 18th would pass it.
    assert_eq!(row_text_chars(&text), 17 * 1_007, "10,000 before");
    assert_eq!(text.matches(&details).count(), 17);
    assert!(row_text_chars(&text) <= 18_000);
    let markers = marker_lines(&text);
    assert_eq!(markers.len(), 33);
    for (at, marker) in markers.iter().enumerate() {
        let n = at + 17;
        assert_eq!(
            *marker,
            format!("[none of the 1,007 characters in this row are shown: this answer shows at most 18,000 characters of row text; read the record with memory(action=\"get_node\", node_id=\"00000000-0000-4000-8000-{n:012}\")]")
        );
    }
    // Every decision is still listed by its title and id, in order.
    for n in 0..50 {
        assert!(
            text.contains(&format!("{}. [DECISION] Decision {n} — status=active freshness=fresh category=none id=00000000-0000-4000-8000-{n:012}\n", n + 1)),
            "{n}"
        );
    }
}

#[test]
fn a_cut_never_falls_inside_a_character_made_of_several_code_points() {
    // Each text is one letter and then clusters of `size` code points, so a
    // cut between clusters leaves `size * n + 1` characters.
    for (cluster, size) in [
        ("e\u{0301}", 2),
        ("👍🏽", 2),
        ("👩‍💻", 3),
        ("🇩🇪", 2),
        ("\u{1100}\u{1161}\u{11A8}", 3),
    ] {
        let details = format!("a{}", cluster.repeat(900));
        let text = rendered(vec![decision_row(&details)]);
        let line = text.lines().nth(3).expect("the text line").trim_start();
        let shown = line.chars().count();
        assert!(shown > 1_190 && shown <= 1_200, "{cluster}: {shown}");
        assert_eq!((shown - 1) % size, 0, "{cluster}: cut inside a cluster");
        assert!(details.starts_with(line), "{cluster}");
        assert_eq!(
            marker_lines(&text),
            [format!(
                "[{} of the {} characters in this row are shown; read the record with memory(action=\"get_node\", node_id=\"{NODE}\")]",
                super::group_digits(shown),
                super::group_digits(size * 900 + 1)
            )]
        );
    }
}

#[test]
fn a_short_decision_reads_as_it_did() {
    // What an answer showed of a text of at most 200 characters (and a
    // rationale of at most 160) is what it shows now, byte for byte.
    let rows = vec![
        with(
            decision_row("  First line.\r\n\tSecond\u{0007} line.  \n"),
            json!({"structured": {"rationale": "Because of\nthe audit.  "}}),
        ),
        with(decision_row(""), json!({"id": EVENT, "source": "event"})),
        with(
            decision_row("x"),
            json!({"details": null, "content": "From content."}),
        ),
        with(
            decision_row(&"y".repeat(200)),
            json!({"structured": {"rationale": "z".repeat(160)}}),
        ),
    ];
    let text = rendered(rows);
    let head = format!("[DECISION] {TITLE} — status=active freshness=fresh category=none");
    assert_eq!(
        text,
        format!(
            "[DECISIONS] 4 of 4 decision(s) (sort=relevance, status=active):\n\n\
             1. {head} id={NODE}\n   First line. Second line.\n   rationale: Because of the audit.  \n   source=node rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n\
             2. {head} id={EVENT}\n   \n   source=event rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n\
             3. {head} id={NODE}\n   From content.\n   source=node rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n\
             4. {head} id={NODE}\n   {}\n   rationale: {}\n   source=node rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n",
            "y".repeat(200),
            "z".repeat(160)
        )
    );
}
