//! `memory(action="decisions")` shows a decision's text and its rationale:
//! whole when short, up to a sentence end when long, with one line that says
//! how much is shown and names the call that reads the record when there is
//! one.
//!
//! Shared fixtures exercise the API response format.

use super::render_decisions_envelope;
use crate::domains::excerpt_test_support::{
    decision_row, decisions_answer, decisions_envelope, named_call, node_detail,
    recorded_length_text, row_text_chars, run_memory, sentences, sentences_with, Caller, DOC,
    EVENT, NODE, TITLE, WORKSPACE,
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
    // Show the entire decision when it fits in the answer.
    let details = recorded_length_text();
    assert_eq!(details.chars().count(), 400);
    let text = rendered(vec![decision_row(&details)]);
    assert_eq!(text.chars().count(), 733, "full decision in list");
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

/// The call a decision node's line names.
fn node_call(id: &str) -> String {
    format!("memory(action=\"get_node\", node_id=\"{id}\", workspace_id=\"{WORKSPACE}\")")
}

#[tokio::test]
async fn a_caller_with_nothing_but_a_key_can_run_the_call_a_long_decision_names() {
    // 42 sentences, 1,721 characters, stored on several lines. It showed
    // the first 200 characters, cut inside a word.
    //
    // The caller has an API key and nothing else: no session, no folder
    // mapping, no default workspace. It names the workspace in the list
    // call, and the call the answer names carries that workspace, so it
    // can be run as it is written.
    let details = sentences_with(42, "\n");
    assert_eq!(details.chars().count(), 1_721);
    let text = decisions_answer(Caller::Bare, vec![decision_row(&details)]).await;
    let shown = sentences(29);
    assert_eq!(shown.chars().count(), 1_188);
    assert_eq!(
        text,
        format!(
            "[DECISIONS] 1 of 1 decision(s) (sort=relevance, status=active):\n\n\
             1. [DECISION] {TITLE} — status=active freshness=fresh category=none id={NODE}\n   \
             {shown}\n   [1,188 of the 1,721 characters in this row are shown; read the record with {}]\n   \
             source=node rank_score=0.06\n   Created: 2026-01-01T00:00:00.000000Z\n\n",
            node_call(NODE)
        )
    );
    assert_eq!(row_text_chars(&text), 1_188, "200 before");

    let named = named_call(&text);
    assert_eq!(
        named,
        json!({"action": "get_node", "node_id": NODE, "workspace_id": WORKSPACE})
    );
    let (record, asked) = run_memory(
        Caller::Bare,
        named,
        vec![(format!("/memory/nodes/{NODE}"), node_detail(&details))],
    )
    .await;
    let record = record.expect("the named call is answered");
    assert!(asked, "the node itself was asked for");
    assert!(record.contains(&details), "{record}");
    assert!(record.contains("Sentence number 00041 has forty letters."));
}

#[tokio::test]
async fn a_call_is_named_only_when_the_text_shown_is_the_field_get_node_prints() {
    // `get_node` prints a node's `details`. A row whose shown text is its
    // `content` or its `description` got the call all the same, and the
    // call returned another text.
    let long = sentences(42);
    let content_and_details = with(decision_row("Approved"), json!({"content": long.clone()}));
    let mut description_only = with(decision_row("x"), json!({"description": long.clone()}));
    description_only
        .as_object_mut()
        .expect("row")
        .remove("details");
    for row in [content_and_details, description_only] {
        let text = decisions_answer(Caller::Bare, vec![row]).await;
        assert_eq!(
            marker_lines(&text),
            ["[1,188 of the 1,721 characters in this row are shown]"],
            "{text}"
        );
        assert!(!text.contains("memory("), "{text}");
    }
}

#[tokio::test]
async fn a_row_that_may_not_be_the_callers_to_read_names_no_call() {
    // A linked workspace's row, a row that says it is in another workspace,
    // a deleted row: the list cannot show that `get_node` will return it.
    let long = sentences(42);
    for change in [
        json!({"linked": true, "workspace_name": "Product",
               "workspace_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc"}),
        json!({"workspace_id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc"}),
        json!({"linked": null, "metadata": {"linked": true}}),
        json!({"linked": false, "metadata": {"linked": true}}),
        json!({"deleted_at": "2026-01-01T00:00:00Z"}),
    ] {
        let text = decisions_answer(
            Caller::Bare,
            vec![with(decision_row(&long), change.clone())],
        )
        .await;
        assert_eq!(
            marker_lines(&text),
            ["[1,188 of the 1,721 characters in this row are shown]"],
            "{change}: {text}"
        );
        assert!(!text.contains("memory("), "{change}: {text}");
    }
}

#[tokio::test]
async fn counts_and_cuts_are_of_the_text_the_client_receives() {
    // The server removes control characters from every answer. They were
    // counted, and a cut was placed, before that.
    let rationale = |text: String| {
        with(
            decision_row("One store."),
            json!({"structured": {"rationale": text}}),
        )
    };
    // 401 lines ending in CR LF: 802 characters arrive, all of them shown.
    let text = decisions_answer(Caller::InSession, vec![rationale("a\r\n".repeat(401))]).await;
    assert!(marker_lines(&text).is_empty(), "{text}");
    let line = text
        .lines()
        .find(|line| line.starts_with("   rationale: "))
        .expect("rationale");
    assert_eq!(
        line.chars().count(),
        "   rationale: ".len() + 802,
        "{line:?}"
    );
    // 1,201 bells and a word: the word arrives, so no line says that 1,200
    // characters are shown.
    let bells = format!("{}visible", "\u{0007}".repeat(1_201));
    let text = decisions_answer(Caller::InSession, vec![rationale(bells)]).await;
    assert!(text.contains("\n   rationale: visible\n"), "{text}");
    assert!(marker_lines(&text).is_empty(), "{text}");
    // A bell between a letter and its accent is removed on the way, so a
    // cut after the letter would split the two.
    let accent = format!(
        "{}\u{0007}\u{0301} tail{}",
        "a".repeat(1_200),
        " x".repeat(90)
    );
    let text = decisions_answer(Caller::InSession, vec![rationale(accent)]).await;
    let line = text
        .lines()
        .find(|line| line.starts_with("   rationale: "))
        .expect("rationale");
    let shown = line.trim_start_matches("   rationale: ");
    assert_eq!(shown, "a".repeat(1_199), "the letter stays with its accent");
    assert_eq!(
        marker_lines(&text),
        [format!(
            "[1,199 of the 1,386 characters in this row are shown; read the record with {}]",
            node_call(NODE)
        )]
    );
}

#[tokio::test]
async fn a_short_text_is_shown_even_when_the_page_is_full() {
    // 15 decisions of 1,200 characters fill the page. The older decision
    // after them is two words, and it was shown before there was a limit.
    let mut rows: Vec<Value> = (0..15)
        .map(|n| {
            with(
                decision_row(&"x".repeat(1_200)),
                json!({"id": format!("00000000-0000-4000-8000-{n:012}")}),
            )
        })
        .collect();
    let sixteenth = format!("00000000-0000-4000-8000-{:012}", 15);
    rows.push(with(
        decision_row(&"y".repeat(201)),
        json!({"id": &sixteenth}),
    ));
    rows.push(with(
        decision_row("Rollback now"),
        json!({"structured": {"rationale": "The migration lost rows."}}),
    ));
    let text = decisions_answer(Caller::InSession, rows).await;
    assert!(
        text.contains("\n   Rollback now\n   rationale: The migration lost rows.\n"),
        "{text}"
    );
    // The long text after the page filled shows its first 200 characters,
    // as it did before, with its call and where the list goes on.
    assert!(
        text.contains(&format!("\n   {}\n", "y".repeat(200))),
        "{text}"
    );
    assert_eq!(
        marker_lines(&text),
        [format!(
            "[200 of the 201 characters in this row are shown: this answer shows at most 18,000 characters of longer texts; read the record with {}; the list goes on from here with offset=15]",
            node_call(&sixteenth)
        )]
    );
}

#[tokio::test]
async fn a_full_stop_after_a_number_or_a_file_name_ends_the_sentence_it_ends() {
    // An excerpt stopped at the sentence before these.
    for (middle, ends_with) in [
        ("Use 3.14. Then apply defaults", "Use 3.14."),
        ("Edit config.yaml. Then apply defaults", "Edit config.yaml."),
        ("Wait here… Then go", "Wait here…"),
        ("هل انتهينا؟ نعم", "انتهينا؟"),
        ("示例［结束。］下一条", "结束。］"),
    ] {
        let details = format!("{}. {middle}{}", "x".repeat(600), " more".repeat(180));
        let text = decisions_answer(Caller::InSession, vec![decision_row(&details)]).await;
        let line = text.lines().nth(3).expect("the text line");
        assert!(line.ends_with(ends_with), "{middle}: {:?}", {
            let tail: String = line.chars().skip(598).collect();
            tail
        });
    }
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

    // A long one ends at a sentence, and its line names the call that
    // returns it whole.
    let row = with(
        decision_row("One store."),
        json!({"structured": {"rationale": sentences(40)}}),
    );
    let text = rendered(vec![row]);
    assert!(
        text.contains(&format!(
            "\n   rationale: {}\n   [1,188 of the 1,639 characters in this row are shown; read the record with {}]\n   source=node",
            sentences(29),
            node_call(NODE)
        )),
        "{text}"
    );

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

/// A reader of the list sees that there were other options, and which; the
/// record says why each was rejected.
#[test]
fn a_decision_names_the_options_that_were_turned_down() {
    let line = |alternatives: Value| {
        let text = rendered(vec![with(
            decision_row("One store."),
            json!({"structured": {"rationale": "Easier to back up.",
                                  "alternatives": alternatives}}),
        )]);
        text.lines()
            .find(|line| line.starts_with("   turned down: "))
            .map(str::to_string)
    };
    assert_eq!(
        line(
            json!([{"option": "Two\nstores", "rejected_reason": "They drift apart."},
                    "A queue", {"option": " "}, {"note": "none"}])
        )
        .as_deref(),
        Some("   turned down: Two stores; A queue")
    );
    for none in [json!([]), Value::Null, json!("A queue")] {
        assert_eq!(line(none), None);
    }
    let many: Vec<String> = (10..50).map(|n| format!("Option {n}")).collect();
    let cut = line(json!(many)).expect("the options");
    assert!(cut.starts_with("   turned down: Option 10; Option 11; "));
    assert!(cut.ends_with(" of 438 characters]"), "{cut}");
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

#[tokio::test]
async fn a_page_shows_at_most_its_limit_of_row_text_and_lists_the_rest() {
    // A default page: 50 decisions of 1,000 characters. It showed 200 of
    // each, 10,000 in all, every one cut inside a word. A row past the
    // limit showed nothing; it shows its start, as much as it did before.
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
    let text = decisions_answer(Caller::Bare, rows).await;
    // 17 fit in 18,000 characters; the 18th would pass it. The 33 after
    // them show their first four sentences: 163 characters, at most 200.
    assert_eq!(text.matches(&details).count(), 17);
    assert_eq!(
        text.matches(&format!("\n   {}\n", sentences(4))).count(),
        33
    );
    assert_eq!(
        row_text_chars(&text),
        17 * 1_007 + 33 * 163,
        "10,000 before"
    );
    assert!(row_text_chars(&text) <= 18_000 + 33 * 200);
    let markers = marker_lines(&text);
    assert_eq!(markers.len(), 33);
    for (at, marker) in markers.iter().enumerate() {
        let n = at + 17;
        assert_eq!(
            *marker,
            format!(
                "[163 of the 1,007 characters in this row are shown: this answer shows at most 18,000 characters of longer texts; read the record with {}; the list goes on from here with offset={n}]",
                node_call(&format!("00000000-0000-4000-8000-{n:012}"))
            )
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
                "[{} of the {} characters in this row are shown; read the record with {}]",
                super::group_digits(shown),
                super::group_digits(size * 900 + 1),
                node_call(NODE)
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
