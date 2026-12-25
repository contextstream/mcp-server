//! The text of an inbox and of an agents list is all that a coding agent
//! reads: every notice stands in it with the call that acknowledges it, every
//! item with what it says, and a cut says how much is shown.

use super::{
    format_agents, format_inbox, format_item, AGENT_ROWS, INBOX_ITEM_CHARS, INBOX_NOTICE_CHARS,
};
use crate::domains::excerpt_test_support::sentences;
use serde_json::{json, Value};

fn id(kind: usize, n: usize) -> String {
    format!("0000000{kind}-0000-4000-8000-{n:012}")
}

fn notice(n: usize, reason: &str) -> Value {
    json!({"id": id(1, n), "item_id": id(2, n), "reason": reason, "urgency": "info",
           "status": "pending", "created_at": "2026-01-02T00:00:00Z"})
}

fn item(n: usize, summary: &str) -> Value {
    json!({"id": id(2, n), "kind": "status", "title": format!("Item {n}"),
           "summary": summary, "why_it_matters": "Two sessions share the file.",
           "created_by": "agent", "created_at": "2026-01-02T00:00:00Z"})
}

fn inbox(notices: Vec<Value>, items: Vec<Value>) -> Value {
    let pending = notices.len();
    json!({"notices": notices, "items": items, "total_pending": pending, "truncated": false,
           "next_after": "41"})
}

#[test]
fn an_inbox_lists_every_notice_with_its_item_and_its_ack() {
    let notices = (0..14).map(|n| notice(n, "The ledger moves.")).collect();
    let text = format_inbox(&inbox(notices, Vec::new()));
    assert!(text.starts_with("Coordination inbox: 14 notice(s), 0 item(s).\n"));
    for n in 0..14 {
        let line = text
            .lines()
            .find(|line| line.contains(&id(1, n)))
            .unwrap_or_else(|| panic!("notice {n}: {text}"));
        assert!(
            line.starts_with("[COORDINATION] The ledger moves."),
            "{line}"
        );
        assert!(line.contains(&format!("(item {})", id(2, n))), "{line}");
        assert!(
            line.ends_with(&format!(
                "ack via coordination(action=\"ack\", notice_id=\"{}\")",
                id(1, n)
            )),
            "{line}"
        );
    }
    assert!(!text.contains("more"), "none is left out: {text}");
    assert!(text.ends_with("\nCursor: after=\"41\""), "{text}");
}

#[test]
fn a_full_inbox_shows_a_part_of_each_and_names_the_calls_for_the_rest() {
    let long = sentences(36);
    let notices = (0..60).map(|n| notice(n, &long)).collect();
    let items = (0..100).map(|n| item(n, &long)).collect();
    let mut full = inbox(notices, items);
    full["total_pending"] = json!(73);
    let text = format_inbox(&full);
    for n in 0..60 {
        assert!(
            text.contains(&format!("notice_id=\"{}\")", id(1, n))),
            "the call of notice {n} is whole"
        );
    }
    for n in 0..100 {
        let line = text
            .lines()
            .find(|line| line.starts_with(&format!("- {} ", id(2, n))))
            .unwrap_or_else(|| panic!("item {n}"));
        assert!(line.contains(" characters]"), "the cut is marked: {line}");
        assert!(line.ends_with("(from agent, 2026-01-02)"), "{line}");
    }
    // 240 characters is the least a row shows, whatever the others took.
    assert!(
        text.chars().count() < 60 * 240 + 100 * 240 + 160 * 250,
        "{}",
        text.chars().count()
    );
    for said in [
        crate::notices::COORDINATION_CUT_LINE,
        "[COORDINATION] 13 more notices are pending: a higher limit, or this call again after these are acknowledged, lists them.",
        "A cut item shows whole with coordination(action=\"get\", id=\"<item id>\").",
    ] {
        assert!(text.contains(said), "{said}");
    }
}

#[test]
fn a_short_inbox_shows_all_that_its_items_say() {
    let summary = sentences(12);
    let text = format_inbox(&inbox(
        vec![notice(0, &summary)],
        vec![item(0, &summary), item(1, "Short.")],
    ));
    assert_eq!(text.matches(&summary).count(), 2, "{text}");
    assert!(
        text.contains(&format!(
            "- {} [status] Item 1 — Short. Why it matters: Two sessions share the file. (from agent, 2026-01-02)",
            id(2, 1)
        )),
        "{text}"
    );
    assert!(!text.contains(" characters]"), "{text}");
    assert!(INBOX_NOTICE_CHARS + INBOX_ITEM_CHARS >= 2 * summary.len());
}

#[test]
fn an_item_names_its_linked_records_by_their_reference() {
    let mut shared = item(0, "The ledger moves.");
    shared["linked_artifacts"] = json!([
        {"kind": "doc", "ref": id(3, 0), "title": "Move the ledger"},
        {"kind": "ticket", "id": id(3, 1)}
    ]);
    let text = format_item(&json!({"data": shared}), &id(2, 0));
    assert!(
        text.ends_with(&format!(
            "Linked: doc {} (Move the ledger), ticket {}",
            id(3, 0),
            id(3, 1)
        )),
        "{text}"
    );
}

#[test]
fn an_agents_list_counts_every_state_and_shows_the_role_that_was_inferred() {
    let agent = |n: usize| {
        json!({"agent_id": id(4, n), "title": format!("Agent {n}"), "role": null,
               "inferred_role": "reviewer", "harness": "claude-code", "is_self": true,
               "status": if n.is_multiple_of(4) { "working" } else { "offline" }})
    };
    let agents: Vec<Value> = (0..AGENT_ROWS + 8).map(agent).collect();
    let text = format_agents(&json!({"agents": agents}));
    let first = text.lines().next().unwrap();
    assert!(
        first.starts_with("Coordination agents (48 found: 12 working, 36 offline)."),
        "{first}"
    );
    assert!(text.contains("role=reviewer"), "{text}");
    assert!(!text.contains("role=general"), "{text}");
    assert!(text.ends_with("… and 8 more. status=, role= or device_id= narrows the list."));
}
