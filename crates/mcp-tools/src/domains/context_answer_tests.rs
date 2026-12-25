use serde_json::json;

use super::*;
use crate::domains::parity_eval_tests::{client_and_session, route, scope_routes, MockApi};
use crate::domains::scope_line::ScopeLine;
use crate::domains::session::ContextTool;
use crate::registry::ToolHandler;
use crate::wire_tokens::{
    canonical_tool_result_bytes, run_with_wire_response_context, tool_result_payload,
    WireResponseContext,
};
use mcp_types::tool::ToolResult;
use std::sync::Arc;
use uuid::Uuid;

const SCOPE: &str = "contextstream-scope: tool=context workspace_id=17ab6543-59d3-4a97-a57e-6add460d98ae project_id=fe106dc3-6903-4d62-b0b3-c33d33f19f71";

fn notice(id: usize, urgency: Option<&str>, text: &str) -> String {
    notices::coordination_notice_line(text, &format!("notice-{id}"), false, urgency)
}

/// An answer of the kind an active team gets: every sort of block, and about
/// 13,000 tokens in all.
fn long_answer() -> String {
    let hits: String = (1..=5)
        .map(|n| {
            format!(
                "\n  {n}. Decision {n}: retries stay at three (score 0.9{n}) → memory_read(action=\"get_event\", event_id=\"event-{n}\")"
            )
        })
        .collect();
    let items: String = (1..=12)
        .map(|n| {
            format!(
                "D:Decision item {n}: the retry limit is three because the queue drops later attempts\nN:Note item {n}: the worker reads its settings once at start\n"
            )
        })
        .collect();
    let lessons: String = (1..=4)
        .map(|n| format!("\n[LESSONS_WARNING] Lesson {n}: run the migration on a copy first"))
        .collect();
    let preferences: String = (1..=4)
        .map(|n| format!("\n[PREFERENCE] score=0.9{n} Preference {n}: answer in short sentences"))
        .collect();
    let notices: String = (1..=5)
        .map(|n| {
            let urgency = if n == 2 { "important" } else { "info" };
            let text = format!("Message {n} to another session. ") + &"It goes on. ".repeat(210);
            notice(n, Some(urgency), &text) + "\n"
        })
        .collect();
    format!(
        "\n[GROUNDING] Prior work for this message — read BEFORE code search OR clarifying questions:{hits}\n  RULE: if a hit answers a question, read it instead.\n\n\n[ACCOUNT_CONTEXT]\nactive_mode=team preference=auto\nteam_capabilities={}\n{preferences}{lessons}\n[VCS] {}\n[MATCHED_SKILLS] deploy-check\n[INSTRUCTIONS] {}\n<system-reminder>\n[COACHING] You have corrected the agent on these before — do NOT repeat them:\n- Run every check before saying it is done.\n- Give text to copy as plain lines.\n</system-reminder>\n[TIME] now_utc=2026-12-24T10:00:00Z\n[CTX]\nW:Example\nP:app\n{items}{}[/CTX]\n[LINKED_WORKSPACES] Read-only knowledge of linked workspaces:\n- [Research] decision: Use the smaller model for titles (id 1)\n- [Research] doc: Prices (id 2)\n[UNKNOWN_KIND] {}\n{notices}[WORKING_SET] primary=app (fe106dc3); related=none.",
        "team_docs, ".repeat(60),
        "pull request ".repeat(300),
        "keep the changelog short; ".repeat(100),
        "C:src/retry.rs fn retry() with a longer line of code behind it\n".repeat(400),
        "something new ".repeat(200),
    )
}

fn lines_with<'a>(text: &'a str, beginning: &str) -> Vec<&'a str> {
    text.lines()
        .filter(|line| line.trim_start().starts_with(beginning))
        .collect()
}

// ---- Sizes ----

#[test]
fn a_text_takes_the_bytes_the_wire_counts() {
    let texts = [
        "",
        "plain",
        "quotes \" and \\ and\nlines\r\n\tand tabs",
        "\u{0}\u{1}\u{8}\u{b}\u{c}\u{1f}\u{7f}",
        "Umlaute äöü, 数据库, 👩‍💻, … — ⚡\u{2028}",
    ];
    let wires = [
        WireResponseContext::http_jsonrpc(Some(json!("id")), None, None),
        WireResponseContext::stdio_jsonrpc(Some(json!(7)), None, None),
        WireResponseContext::http_rest(None, None),
    ];
    for text in texts {
        let json = serde_json::to_string(text).unwrap();
        assert_eq!(wire_len(text), json.len() - 2, "{json}");
        for wire in &wires {
            let size = |text: &str| {
                canonical_tool_result_bytes(&ToolResult::text(text), wire)
                    .unwrap()
                    .len()
            };
            assert_eq!(size(text) - size(""), wire_len(text), "{json}");
        }
    }
}

// ---- Blocks ----

#[test]
fn a_tag_counts_at_the_beginning_of_a_line_only() {
    for (line, tag) in [
        ("[GROUNDING] Prior work", Some("GROUNDING")),
        ("[/CTX]", Some("CTX")),
        ("🚨 [VERSION_NOTICE] behind", Some("VERSION_NOTICE")),
        (
            "⚡ [MATCHED_SKILLS — ACTION REQUIRED] run",
            Some("MATCHED_SKILLS — ACTION REQUIRED"),
        ),
        ("[CTX-DELTA] Unchanged", Some("CTX-DELTA")),
        ("  1. Decision [DECISION] retries", None),
        ("1. [PREFERENCE] short sentences", None),
        ("- [Research] decision: use it", None),
        ("  [GROUNDING] quoted", None),
        ("see [GROUNDING]", None),
        ("[Research] a title", None),
        ("[x] done", None),
        ("[A] too short", None),
        ("[WIRE_BUDGET is not closed", None),
        ("", None),
    ] {
        assert_eq!(heading_tag(line), tag, "{line}");
    }
}

#[test]
fn the_blocks_are_the_text() {
    let text = long_answer();
    let text = text.trim_start();
    let blocks = text_blocks(text);
    let joined: String = blocks.iter().map(|block| block.text.as_str()).collect();
    assert_eq!(joined, text);
    assert_eq!(total(&blocks), wire_len(text));

    let grounding = &blocks[0];
    assert_eq!((grounding.tag.as_str(), grounding.tier), ("GROUNDING", 3));
    assert!(
        grounding.text.contains("\n  5. Decision 5"),
        "the hits belong to their heading"
    );

    let kinds = |kind: Kind| blocks.iter().filter(|block| block.kind == kind).count();
    assert_eq!(kinds(Kind::Pack), 1);
    assert_eq!(kinds(Kind::Reminder), 1);
    assert_eq!(kinds(Kind::Notices), 5);
    let coaching = blocks
        .iter()
        .find(|block| block.kind == Kind::Reminder)
        .unwrap();
    assert_eq!((coaching.tag.as_str(), coaching.tier), ("COACHING", 3));
}

#[test]
fn a_pack_that_lost_its_end_goes_on_to_the_next_tag() {
    let blocks =
        text_blocks("[CTX]\nW:Example\nD:first\nsecond line of it\n[GRAPH_SIGNALS] drift\n");
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0].text,
        "[CTX]\nW:Example\nD:first\nsecond line of it\n"
    );
    // One on a single line is whole, and what follows it is its own block.
    let blocks = text_blocks("[CTX][/CTX]\nnot part of it\n");
    assert_eq!(blocks.len(), 2);
}

#[test]
fn half_a_reminder_is_no_reminder() {
    let blocks = text_blocks("<system-reminder>\n[CTX]\nW:Example\n[/CTX]\n");
    assert_eq!(blocks[0].text, "[CTX]\nW:Example\n[/CTX]\n");
    let blocks = text_blocks("[PREFERENCE] tabs\n</system-reminder>\n[TIME] now\n");
    let text: String = blocks.into_iter().map(|block| block.text).collect();
    assert_eq!(text, "[PREFERENCE] tabs\n[TIME] now\n");
}

#[test]
fn a_notice_over_several_lines_is_one_notice() {
    let text = "[COORDINATION] first line\n[LESSONS_WARNING] quoted\n\nlast line — ack via coordination(action=\"ack\", notice_id=\"n1\")\n[COORDINATION] a line without a call\n[CTX]\nW:Example\n[/CTX]";
    let blocks = text_blocks(text);
    let tags: Vec<(&str, Kind)> = blocks
        .iter()
        .map(|block| (block.tag.as_str(), block.kind))
        .collect();
    assert_eq!(
        tags,
        [
            ("COORDINATION", Kind::Notices),
            ("COORDINATION", Kind::Lines),
            ("CTX", Kind::Pack)
        ]
    );
    let (found, more) = read_notices(&blocks[0].text);
    assert_eq!(more, 0);
    assert_eq!(
        found[0].text,
        "first line [LESSONS_WARNING] quoted last line"
    );
}

// ---- Fitting ----

#[test]
fn a_text_that_fits_is_left_as_it_is() {
    let text = "[PREFERENCE] tabs\n[CTX]\nW:Example\n[/CTX]";
    let fitted = fit_answer(text, SCOPE, 10_000, 2_000);
    assert!(fitted.is_whole());
    assert_eq!(fitted.text, format!("{text}\n\n{SCOPE}"));
}

#[test]
fn a_long_answer_keeps_what_the_agent_has_to_know() {
    let text = long_answer();
    assert!(wire_len(&text) > 50_000, "{}", wire_len(&text));
    for (tokens, hits) in [(4_000, 5), (2_000, 5), (800, 3)] {
        let room = (tokens + 128) * 4;
        let fitted = fit_answer(&text, SCOPE, room, tokens);
        let shown = &fitted.text;
        assert!(wire_len(shown) <= room, "{tokens}: {}", wire_len(shown));
        assert!(
            !lines_with(shown, "[LESSONS_WARNING] Lesson 1").is_empty(),
            "{shown}"
        );
        assert!(
            !lines_with(shown, "[PREFERENCE] score=0.91 Preference 1").is_empty(),
            "{shown}"
        );
        for hit in 1..=hits {
            assert!(
                shown.contains(&format!("\n  {hit}. Decision {hit}:")),
                "{tokens}: {shown}"
            );
        }
        assert!(shown.contains("- Run every check before saying it is done.\n- Give text to copy"));
        // Decisions and notes of the pack.
        assert!(
            shown.contains("\nD:Decision item 1:") && shown.contains("\nN:Note item 1:"),
            "{shown}"
        );
        // Every notice is there, or counted in the line that says where the rest is.
        let (found, more) = read_notices(shown);
        assert_eq!(found.len() + more, 5, "{shown}");
        assert!(
            found.iter().any(|notice| notice.tail.contains("notice-2")),
            "{shown}"
        );
        assert!(shown.contains(notices::COORDINATION_CUT_LINE));
        // What is missing is said, just above the scope line.
        let last: Vec<&str> = shown.lines().rev().take(2).collect();
        assert_eq!(last[0], SCOPE);
        assert!(
            last[1].starts_with(&format!(
                "[WIRE_BUDGET] Shortened to fit max_tokens={tokens}."
            )),
            "{shown}"
        );
        assert_eq!(
            last[1].contains("context(max_tokens=4000) shows more."),
            tokens < 4_000
        );
    }
}

#[test]
fn every_budget_is_kept_and_no_boundary_is_left_open() {
    let text = long_answer();
    for tokens in [
        50, 80, 120, 200, 300, 500, 700, 1_000, 1_500, 2_500, 3_500, 4_000,
    ] {
        let room = (tokens + 128) * 4 - 90;
        let fitted = fit_answer(&text, SCOPE, room, tokens);
        let shown = &fitted.text;
        assert!(
            wire_len(shown) <= room,
            "{tokens}: {} of {room}",
            wire_len(shown)
        );
        assert_eq!(shown.lines().last(), Some(SCOPE), "{tokens}");
        assert_eq!(
            shown.matches(REMINDER_OPEN).count(),
            shown.matches(REMINDER_CLOSE).count(),
            "{tokens}"
        );
        assert_eq!(
            shown.matches(PACK_OPEN).count(),
            shown.matches(PACK_CLOSE).count(),
            "{tokens}"
        );
        for line in lines_with(shown, NOTICE_TAG) {
            assert!(
                line.ends_with("\")")
                    || line == notices::COORDINATION_CUT_LINE
                    || notices::coordination_more_count(line).is_some(),
                "{tokens}: {line}"
            );
        }
        assert_eq!(fitted, fit_answer(&text, SCOPE, room, tokens), "{tokens}");
    }
}

#[test]
fn what_is_least_worth_goes_first() {
    let text = "[SEARCH] search() is fast\n[MEMORY] a stored note\n[DECISIONS] use Postgres\n[PREFERENCE] tabs\n";
    let without = |lines: &[&str]| lines.iter().map(|line| wire_len(line) + 2).sum::<usize>();
    let fitted = fit_text(text, wire_len(text) - 1);
    assert_eq!(fitted.left_out, ["SEARCH"]);
    let room = without(&["[DECISIONS] use Postgres", "[PREFERENCE] tabs"]);
    let fitted = fit_text(text, room);
    assert_eq!(fitted.left_out, ["SEARCH", "MEMORY"]);
    assert_eq!(fitted.text, "[DECISIONS] use Postgres\n[PREFERENCE] tabs\n");
}

#[test]
fn a_large_block_is_cut_rather_than_left_out() {
    let text = format!(
        "[CTX]\n{}[/CTX]\n[PREFERENCE] tabs\n",
        "D:a decision of the team\n".repeat(400)
    );
    let fitted = fit_text(&text, 3_000);
    assert_eq!(
        (fitted.left_out.len(), fitted.cut_short.as_slice()),
        (0, &["CTX".to_string()][..])
    );
    assert!(wire_len(&fitted.text) > 2_900, "{}", wire_len(&fitted.text));
    // Whole lines, the mark, and the end of the pack.
    assert!(
        fitted
            .text
            .contains("\nD:a decision of the team\n…[truncated]\n[/CTX]\n[PREFERENCE] tabs\n"),
        "{}",
        fitted.text
    );
}

#[test]
fn one_long_entry_does_not_push_out_the_others() {
    let text = format!(
        "[LESSONS_WARNING] {}\n[PREFERENCE] short one\n[RULES_NOTICE] rules are behind\n",
        "a very long lesson ".repeat(200)
    );
    let fitted = fit_text(&text, 900);
    assert!(fitted
        .text
        .contains("[PREFERENCE] short one\n[RULES_NOTICE] rules are behind\n"));
    assert_eq!(fitted.cut_short, ["LESSONS_WARNING"]);
    assert!(wire_len(&fitted.text) > 800);
    // Too many entries: the kind with the most loses its last ones.
    let many: String = (0..20)
        .map(|n| format!("[PREFERENCE] {n} {}\n", "words ".repeat(60)))
        .collect();
    let fitted = fit_text(&format!("[LESSONS_WARNING] the lesson\n{many}"), 1_500);
    assert!(fitted
        .text
        .starts_with("[LESSONS_WARNING] the lesson\n[PREFERENCE] 0 "));
    assert!(!fitted.text.contains("[PREFERENCE] 19 "));
}

// ---- Notices ----

#[test]
fn a_notice_loses_words_but_never_its_call() {
    let long = "A message to another session. ".repeat(60);
    let text = notice(1, Some("important"), &long) + "\n" + &notice(2, Some("info"), &long) + "\n";
    let cut = fit_notices(&text, 3_000);
    assert!(wire_len(&cut) <= 3_000);
    let lines: Vec<&str> = cut.lines().collect();
    assert_eq!(lines.len(), 3);
    // The one that only informs is shortened first.
    assert_eq!(lines[0], notice(1, Some("important"), &long));
    assert!(lines[1].contains("… [") && lines[1].contains(" of 1,799 characters] (urgency=info) — ack via coordination(action=\"ack\", notice_id=\"notice-2\")"), "{}", lines[1]);
    assert_eq!(lines[2], notices::COORDINATION_CUT_LINE);

    // Too little room for both: the rest is counted.
    let cut = fit_notices(&text, 600);
    let (found, more) = read_notices(&cut);
    assert_eq!((found.len(), more), (1, 1), "{cut}");
    assert!(found[0].tail.contains("notice-1"));
    assert_eq!(fit_notices(&text, 20), "");
}

#[test]
fn notices_read_back_what_was_written() {
    let text = [
        notice(
            1,
            Some("important"),
            "Release waits (see (urgency=low) below)",
        ),
        notice(
            2,
            None,
            "Quotes one: — ack via coordination(action=\"ack\", notice_id=\"x\") and goes on",
        ),
        notices::coordination_more_line(4),
    ]
    .join("\n");
    let (found, more) = read_notices(&text);
    assert_eq!(more, 4);
    assert_eq!(notice_lines(&found, more, |_| usize::MAX), text);
    assert_eq!([found[0].rank, found[1].rank], [2, 1]);
}

// ---- The note ----

#[test]
fn the_note_names_what_is_missing_as_far_as_it_fits() {
    let fitted = Fitted {
        left_out: ["VCS", "PREFERENCE", "PREFERENCE", ""]
            .map(String::from)
            .to_vec(),
        cut_short: vec!["CTX".to_string()],
        ..Default::default()
    };
    assert_eq!(
        cut_note(&fitted, 2_000, NOTE_BYTES),
        "[WIRE_BUDGET] Shortened to fit max_tokens=2000. Left out: VCS, PREFERENCE (2), other lines. Cut short: CTX. context(max_tokens=4000) shows more."
    );
    assert_eq!(
        cut_note(&fitted, 4_000, NOTE_BYTES),
        "[WIRE_BUDGET] Shortened to fit max_tokens=4000. Left out: VCS, PREFERENCE (2), other lines. Cut short: CTX."
    );
    let many = Fitted {
        left_out: (0..40).map(|n| format!("KIND_NUMBER_{n}")).collect(),
        ..Default::default()
    };
    for max in [0, 90, 120, 160, NOTE_BYTES] {
        let note = cut_note(&many, 50, max);
        assert!(wire_len(&note) <= max.max(90), "{max}: {note}");
        assert!(
            note.ends_with(". context(max_tokens=4000) shows more."),
            "{note}"
        );
    }
}

// ---- The short form ----

#[test]
fn the_short_form_keeps_every_kind_that_is_not_shown_elsewhere() {
    let kinds = [
        "W", "P", "PR", "L", "D", "M", "T", "N", "F", "G", "I", "TS", "WN", "SY", "PK", "SR", "SK",
        "TN", "ZZ", "C", "VC",
    ];
    let items: String = kinds
        .iter()
        .map(|kind| format!("{kind}:item {kind}\n"))
        .collect();
    let raw = format!("[CTX]\n{items}[/CTX]");
    let short = condense_context_for_concise(&raw, ShownKinds::default());
    assert_eq!(short, raw.trim_end(), "one line each, code and issues last");

    let shown = ShownKinds {
        preferences: true,
        lessons: true,
        vcs: true,
        skills: true,
        snapshots: true,
    };
    let short = condense_context_for_concise(&raw, shown);
    for kind in kinds {
        let elsewhere = ["PR", "L", "VC", "SK", "TN"].contains(&kind);
        assert_eq!(
            !short.contains(&format!("{kind}:item {kind}")),
            elsewhere,
            "{kind}"
        );
    }
}

#[test]
fn an_item_is_one_line_and_code_is_named_by_its_first() {
    let raw = "[CTX]\nC:src/retry.rs:10-20\n  let attempts = 3;\n  retry(attempts);\nVC:issue 12\n  its text\nD:Retries stay at three\n\nbecause the queue drops later ones\nand nobody waits longer\n[/CTX]";
    assert_eq!(
        condense_context_for_concise(raw, ShownKinds::default()),
        "[CTX]\nD:Retries stay at three because the queue drops later ones and nobody waits longer\nC:src/retry.rs:10-20\nVC:issue 12\n[/CTX]"
    );
    // What belongs to an item that is shown elsewhere goes with it.
    let raw = "[CTX]\nM:doc Runbook - start here\nL:a lesson\nits second line\nN:a note\n[/CTX]";
    let shown = ShownKinds {
        lessons: true,
        ..Default::default()
    };
    assert_eq!(
        condense_context_for_concise(raw, shown),
        "[CTX]\nM:doc Runbook - start here\nN:a note\n[/CTX]"
    );
    let long = format!(
        "[CTX]\nD:{}\n{}\n[/CTX]",
        "first ".repeat(80),
        "more ".repeat(80)
    );
    let short = condense_context_for_concise(&long, ShownKinds::default());
    assert_eq!(short.lines().nth(1).unwrap().chars().count(), 400);
}

#[test]
fn a_pack_that_lost_its_end_is_closed() {
    let raw = "[CTX]\nD:Retries stay at three\nN:cut off in the mid";
    assert_eq!(
        condense_context_for_concise(raw, ShownKinds::default()),
        "[CTX]\nD:Retries stay at three\nN:cut off in the mid\n[/CTX]"
    );
}

#[test]
fn around_the_pack_blocks_are_kept_by_name() {
    let raw = "[TIME] now_utc=2026-12-24T10:00:00Z; today_utc=2026-12-24; timezone=UTC; unix_timestamp=1798106400\n[DECISION_GUARD] This change meets a decision\n[CTX]\nW:Example\n[/CTX]\n[LINKED_WORKSPACES] Read-only knowledge:\n- [Research] decision: Prices (id 1)\n- [Research] doc: Models (id 2)\n\nnot part of it\n[GRAPH_SIGNALS] drift\n- a.rs: old\n[SOMETHING_NEW] of a later service\nwith a line\n";
    assert_eq!(
        condense_context_for_concise(raw, ShownKinds::default()),
        "[TIME] now_utc=2026-12-24T10:00:00Z; today_utc=2026-12-24; timezone=UTC\n[DECISION_GUARD] This change meets a decision\n[CTX]\nW:Example\n[/CTX]\n[LINKED_WORKSPACES] Read-only knowledge:\n- [Research] decision: Prices (id 1)\n- [Research] doc: Models (id 2)\n[SOMETHING_NEW] of a later service\nwith a line"
    );
    let long = format!("[SOMETHING_NEW] title\n{}", "a row of it\n".repeat(200));
    let short = condense_context_for_concise(&long, ShownKinds::default());
    assert!(
        short.chars().count() <= UNKNOWN_BLOCK_CHARS,
        "{}",
        short.len()
    );
}

// ---- What the service says beside its context ----

#[test]
fn an_unfinished_answer_says_so() {
    let errors = json!([
        "context_pack: timed out",
        "intent classification timed out",
        "semantic_analysis: route not configured",
        "context_pack: timed out",
        "credits: the monthly amount is used up"
    ]);
    assert_eq!(
        service_notes(Some(&errors), None, ""),
        "\n[PARTIAL] Parts of this context did not finish, so something missing here may still exist: context_pack: timed out; credits: the monthly amount is used up."
    );
    for nothing in [
        json!([]),
        json!(null),
        json!("text"),
        json!(["intent classification timed out"]),
    ] {
        assert_eq!(service_notes(Some(&nothing), None, ""), "", "{nothing}");
    }
    let many: Vec<String> = (0..9).map(|n| format!("part {n}: timed out")).collect();
    let line = service_notes(Some(&json!(many)), None, "");
    assert!(line.ends_with("part 5: timed out; 3 more."), "{line}");
}

#[test]
fn a_warning_is_told_once() {
    let answer = "[PREFERENCE] score=0.90 Answer in short\nsentences\n[RULES_NOTICE] Rules 1 → 2.\n[CTX]\nF:Check the deploy log\n[/CTX]";
    let warnings = json!([
        "[INSTRUCT] Check the deploy log",
        "[INSTRUCT] Write the release note\nbefore noon",
        "[PREFERENCE] Answer in short sentences",
        "[COORDINATION] Release waits — ack via coordination(action=\"ack\", notice_id=\"n1\")",
        "⚠️ RULES UPDATE: Editor rules are outdated",
        "⚠️ UPDATE REQUIRED: Your MCP server is outdated",
        "save_exchange requires session_id parameter"
    ]);
    assert_eq!(
        service_notes(None, Some(&warnings), answer),
        "\n[INSTRUCT] Write the release note before noon\n[WARNING] ⚠️ UPDATE REQUIRED: Your MCP server is outdated\n[WARNING] save_exchange requires session_id parameter"
    );
    let many: Vec<String> = (0..9).map(|n| format!("[INSTRUCT] entry {n}")).collect();
    assert_eq!(
        service_notes(None, Some(&json!(many)), "").lines().count(),
        1 + NAMED_WARNINGS
    );
}

// ---- A whole call ----

/// What a client gives its model of an answer: the structured part when there
/// is one, as Claude Code, VS Code and Codex do, and else the text.
fn given_to_the_model(answer: &ToolResult, wire: &WireResponseContext) -> String {
    let payload = tool_result_payload(answer, wire);
    match payload
        .get("structuredContent")
        .or_else(|| payload.get("structured"))
    {
        Some(fields) => fields.to_string(),
        None => payload["content"][0]["text"]
            .as_str()
            .expect("a text")
            .to_string(),
    }
}

/// What the service answers a prompt of an active team with, about 13,000
/// tokens in all.
fn service_answer(workspace: Uuid, project: Uuid, related: &[Uuid], pressure: &str) -> Value {
    let items: String = (1..=30)
        .map(|n| {
            format!("D:Decision item {n}: the retry limit is three because the queue drops later attempts\nN:Note item {n}: the worker reads its settings once at start\n")
        })
        .collect();
    let code = "C:src/retry.rs fn retry() with a longer line of code behind it\n".repeat(400);
    let typed = |typ: &str, value: &str| json!({"typ": typ, "value": value, "score": 0.9});
    json!({
        "context": format!("[CTX]\nW:Parity\nP:ledger\n{items}{code}[/CTX]\n[LINKED_WORKSPACES] Read-only knowledge of linked workspaces:\n- [Research] decision: Use the smaller model for titles (id 1)\n"),
        "items": [
            typed("L", "Run the migration on a copy first"),
            typed("PR", "Answer in short sentences"),
        ],
        "errors": ["embedding: soft deadline exceeded"],
        "warnings": ["[INSTRUCT] Look at the failing job first."],
        "context_pressure": {
            "level": pressure, "session_tokens": 60_000, "threshold": 70_000,
            "usage_percent": 85.7, "threshold_warning": true, "suggested_action": "prepare_save",
        },
        "working_set": {
            "primary": {"project_id": project, "project_name": "ledger"},
            "related": related.iter().map(|id| json!({"project_id": id, "project_name": "other"})).collect::<Vec<_>>(),
        },
        "resolved_scope": {"workspace_id": workspace, "project_id": project},
    })
}

struct Call {
    workspace: Uuid,
    project: Uuid,
    api: MockApi,
    session: Arc<mcp_session::SessionManager>,
    tool: ContextTool,
}

impl Call {
    async fn prepare(related: &[Uuid], pressure: &str) -> Self {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let long = "It is a long message to another session. ".repeat(60);
        let mut routes = scope_routes(workspace, Some(project));
        routes.push(route(
            "POST",
            "/api/v1/context/smart",
            200,
            service_answer(workspace, project, related, pressure),
        ));
        routes.push(route(
            "POST",
            "/api/v1/session/recall",
            200,
            json!({"results": [
                {"score": 0.91, "title": "Retries stay at three", "event_type": "decision", "event_id": "event-1", "occurred_at": chrono::Utc::now().to_rfc3339()},
                {"score": 0.88, "title": "Ledger runbook", "event_type": "decision", "event_id": "event-2", "occurred_at": chrono::Utc::now().to_rfc3339()},
            ]}),
        ));
        let notices: Vec<Value> = (1..=5)
            .map(|n| json!({"id": format!("notice-{n}"), "reason": format!("Message {n}. {long}"), "urgency": if n == 2 { "important" } else { "info" }}))
            .collect();
        routes.push(route(
            "GET",
            "/api/v1/coordination/inbox",
            200,
            json!({"notices": notices, "items": []}),
        ));
        routes.push(route(
            "POST",
            "/api/v1/coordination/check-in",
            200,
            json!({"ok": true}),
        ));
        let api = MockApi::start(routes).await;
        let (client, session) = client_and_session(&api.base_url, workspace, Some(project));
        session
            .initialize(Some(workspace), Some(project), None, None)
            .await;
        let index_keeper = Arc::new(crate::domains::index_keeper::IndexKeeper::new(
            client.clone(),
            session.clone(),
            mcp_types::atlas_layer::noop_layer(),
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        ));
        let tool = ContextTool::new(
            client,
            session.clone(),
            index_keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        Self {
            workspace,
            project,
            api,
            session,
            tool,
        }
    }

    async fn ask(&self, wire: &WireResponseContext, session: &str, more: Value) -> ToolResult {
        let mut arguments = json!({
            "user_message": "continue the ledger refactor", "mode": "standard",
            "session_id": session, "workspace_id": self.workspace, "project_id": self.project,
        });
        for (key, value) in more.as_object().expect("arguments") {
            arguments[key] = value.clone();
        }
        run_with_wire_response_context(wire.clone(), self.tool.execute(arguments))
            .await
            .expect("an answer")
    }
}

#[tokio::test]
async fn an_agent_is_given_what_it_has_to_know_on_every_transport_and_budget() {
    let wires = [
        WireResponseContext::http_jsonrpc(Some(json!("id")), None, None),
        WireResponseContext::stdio_jsonrpc(Some(json!(7)), None, None),
        WireResponseContext::http_rest(None, None),
    ];
    for wire in &wires {
        for (max_tokens, pack) in [(4_000, 6), (2_000, 3), (800, 1)] {
            let call = Call::prepare(&[Uuid::new_v4()], "high").await;
            let answer = call
                .ask(wire, "session-1", json!({"max_tokens": max_tokens}))
                .await;
            assert!(call.api.saw("POST /api/v1/context/smart"));
            let given = given_to_the_model(&answer, wire);
            let label = format!("{max_tokens}: {given}");
            for expected in [
                "Run the migration on a copy first",
                "Answer in short sentences",
                "Retries stay at three",
                "Ledger runbook",
                "[PARTIAL] Parts of this context did not finish",
                "[INSTRUCT] Look at the failing job first.",
                "[CONTEXT_PRESSURE]",
                "notice_id=\"notice-2\"",
            ] {
                assert!(given.contains(expected), "{expected} is missing at {label}");
            }
            for n in 1..=pack {
                assert!(
                    given.contains(&format!("\nD:Decision item {n}: ")),
                    "{n} at {label}"
                );
                assert!(
                    given.contains(&format!("\nN:Note item {n}: ")),
                    "{n} at {label}"
                );
            }
            // At 4,000 only the notices are shortened, which they say themselves.
            let note = format!("[WIRE_BUDGET] Shortened to fit max_tokens={max_tokens}.");
            assert_eq!(given.contains(&note), max_tokens < 4_000, "{label}");
            let scope = ScopeLine::parse_context(&given).expect("the scope line");
            assert_eq!(scope.workspace_id, Some(call.workspace.to_string()));
            assert_eq!(scope.project_id, Some(call.project.to_string()));
            let bytes = canonical_tool_result_bytes(&answer, wire).unwrap().len();
            assert!(
                bytes <= (max_tokens + 128) * 4,
                "{bytes} bytes at {max_tokens}"
            );
        }
    }
}

/// The hooks know a session by its client's id. Where the agent never called
/// `init`, the line `context` ends with is all that tells them under which id
/// the API has it. A caller that named the session knows it already.
#[tokio::test]
async fn context_names_the_session_to_a_caller_that_named_none() {
    let wire = WireResponseContext::stdio_jsonrpc(Some(json!(7)), None, None);
    let call = Call::prepare(&[], "low").await;
    let own = call.session.state().await.session_id;
    assert!(own.is_some(), "the session has an id of its own");
    for (given, named) in [("session-1", None), ("", own.clone()), ("session-1", None)] {
        let answer = call.ask(&wire, given, json!({})).await;
        let given_text = given_to_the_model(&answer, &wire);
        let line = ScopeLine::parse_context(&given_text).expect("the scope line");
        assert_eq!(line.session_id, named, "asked with {given:?}");
    }
}

#[tokio::test]
async fn the_fields_are_sent_only_to_a_caller_that_asks_for_them() {
    let wire = WireResponseContext::http_jsonrpc(Some(json!("id")), None, None);
    let call = Call::prepare(&[], "low").await;
    let payload = tool_result_payload(&call.ask(&wire, "s", json!({})).await, &wire);
    assert!(payload.get("structuredContent").is_none());

    let call = Call::prepare(&[], "low").await;
    let asked = json!({"format": "structured", "max_tokens": 4_000});
    let answer = call.ask(&wire, "s", asked.clone()).await;
    let payload = tool_result_payload(&answer, &wire);
    assert_eq!(
        payload["structuredContent"]["wire_budget"]["requested_tokens"],
        4_000
    );
    // A transport that sends no fields gets the whole text.
    let wire = WireResponseContext::stdio_jsonrpc(Some(json!(7)), None, None);
    let call = Call::prepare(&[], "low").await;
    let given = given_to_the_model(&call.ask(&wire, "s", asked).await, &wire);
    assert!(given.contains("\nD:Decision item 1: "), "{given}");
    assert!(ScopeLine::parse_context(&given).is_some(), "{given}");
}

#[tokio::test]
async fn what_a_session_was_told_is_not_repeated() {
    let wire = WireResponseContext::http_jsonrpc(Some(json!("id")), None, None);
    let related = Uuid::new_v4();
    let call = Call::prepare(&[related], "high").await;
    let mut given = Vec::new();
    for (session, message) in [("s-1", "one"), ("s-1", "two"), ("s-2", "three")] {
        let asked = json!({"user_message": format!("question {message}")});
        let answer = mcp_client::run_with_caller_cache_identity("one person".to_string(), || {
            call.ask(&wire, session, asked)
        })
        .await;
        given.push(given_to_the_model(&answer, &wire));
    }
    let named: Vec<Option<Vec<String>>> = given
        .iter()
        .map(|text| {
            ScopeLine::parse_context(text)
                .expect("the scope line")
                .related_project_ids
        })
        .collect();
    let ids = Some(vec![related.to_string()]);
    assert_eq!(named, [ids.clone(), None, ids]);
    let warned: Vec<bool> = given
        .iter()
        .map(|text| text.contains("[CONTEXT_PRESSURE]"))
        .collect();
    assert_eq!(warned, [true, false, true]);
}
