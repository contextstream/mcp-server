use super::*;

const FIRST: &str = "11111111-1111-4111-8111-111111111111";
const SECOND: &str = "33333333-3333-4333-8333-333333333333";
const NOON: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;

fn order(id: &str, does: &str) -> Value {
    json!({"id": id, "do": does, "at": "2026-01-01T12:00:00Z", "say": format!("{does}, please"), "note": "Ada said so"})
}

fn orders(told: &[Value]) -> Vec<Order> {
    Order::all_in(&json!({ "orders": told })).expect("orders")
}

/// A session whose person typed at noon.
fn session() -> Ordered {
    let mut ordered = Ordered::default();
    ordered.prompted(true, NOON);
    ordered
}

/// The same session, stopped a minute later.
fn stopped() -> Ordered {
    let mut ordered = session();
    ordered.told(
        &orders(&[order(FIRST, "stop")]),
        NOON + MINUTE,
        NOON + MINUTE,
    );
    ordered
}

#[test]
fn an_answer_without_orders_says_nothing_and_an_empty_one_says_none() {
    assert_eq!(Order::all_in(&json!({"context": "ready"})), None);
    assert_eq!(Order::all_in(&json!({"orders": null})), None);
    assert_eq!(Order::all_in(&json!({"orders": []})), Some(Vec::new()));
}

#[test]
fn what_this_version_does_not_know_is_left_out() {
    let known = orders(&[
        order(FIRST, "stop"),
        order(SECOND, "dance"),
        order("../../secrets", "stop"),
        json!({"id": SECOND, "do": "pause"}),
        json!("stop"),
    ]);
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].id, FIRST);
    assert!(known[0].holds());
}

#[test]
fn a_stop_holds_until_the_api_says_that_nothing_does() {
    let mut ordered = stopped();
    assert!(ordered.held(NOON + 2 * MINUTE).is_some());
    ordered.told(&[], NOON + 3 * MINUTE, NOON + 3 * MINUTE);
    assert!(ordered.held(NOON + 3 * MINUTE).is_none());
}

#[test]
fn a_stop_that_nobody_lifts_ends_after_twelve_hours() {
    let ordered = stopped();
    let heard = NOON + MINUTE;
    assert!(ordered.held(heard + HOLDS_FOR_MS - 1).is_some());
    assert!(ordered.held(heard + HOLDS_FOR_MS).is_none());
}

#[test]
fn only_a_stop_and_a_pause_hold() {
    let mut ordered = session();
    let told = orders(&[order(FIRST, "go_on"), order(SECOND, "read")]);
    ordered.told(&told, NOON + MINUTE, NOON + MINUTE);
    assert!(ordered.held(NOON + MINUTE).is_none());
    ordered.told(
        &orders(&[order(FIRST, "pause")]),
        NOON + MINUTE,
        NOON + MINUTE,
    );
    assert!(ordered.held(NOON + MINUTE).is_some());
}

#[test]
fn typing_ends_what_was_ordered_before_it() {
    let mut ordered = stopped();
    ordered.prompted(true, NOON + 5 * MINUTE);
    assert!(ordered.held(NOON + 5 * MINUTE).is_none());

    // An answer that was on its way when the person typed is an old one.
    let told = orders(&[order(FIRST, "stop")]);
    ordered.told(&told, NOON + 5 * MINUTE - 1, NOON + 5 * MINUTE + 1);
    assert!(ordered.held(NOON + 5 * MINUTE + 1).is_none());
    // A question asked after it is answered with what holds now.
    ordered.told(&told, NOON + 6 * MINUTE, NOON + 6 * MINUTE);
    assert!(ordered.held(NOON + 6 * MINUTE).is_some());
}

#[test]
fn a_prompt_that_nobody_typed_leaves_the_stop_as_it_is() {
    let mut ordered = stopped();
    ordered.prompted(false, NOON + 5 * MINUTE);
    assert!(ordered.held(NOON + 5 * MINUTE).is_some());
    assert_eq!(ordered.typed_ms, NOON);
}

#[test]
fn an_agent_that_goes_on_after_it_was_told_has_its_turn_ended() {
    let mut ordered = stopped();
    let now = NOON + 2 * MINUTE;
    assert_eq!(ordered.refused(FIRST, now), Refusal::First);
    // Calls it made together with the first one: it has read nothing yet.
    assert_eq!(ordered.refused(FIRST, now + 1), Refusal::Again);
    assert_eq!(
        ordered.refused(FIRST, now + SAME_BREATH_MS),
        Refusal::EndsTheTurn
    );

    // The next answer of the API does not make it forget that.
    ordered.told(&orders(&[order(FIRST, "stop")]), now, now);
    assert_eq!(ordered.refused(FIRST, now + MINUTE), Refusal::EndsTheTurn);
    // A new reply is told first.
    ordered.prompted(false, now + 2 * MINUTE);
    assert_eq!(ordered.refused(FIRST, now + 2 * MINUTE), Refusal::First);
    // And so is one that is stopped anew.
    ordered.told(&orders(&[order(SECOND, "stop")]), now + 3 * MINUTE, now);
    assert_eq!(ordered.refused(SECOND, now + 3 * MINUTE), Refusal::First);
}

#[test]
fn nothing_is_written_while_nothing_changed() {
    let mut ordered = stopped();
    assert!(ordered.knows(&orders(&[order(FIRST, "stop"), order(SECOND, "read")])));
    assert!(!ordered.knows(&[]));
    assert!(!ordered.knows(&orders(&[order(SECOND, "stop")])));
    ordered.let_go(FIRST);
    assert!(ordered.knows(&[]));
}

#[test]
fn a_session_says_what_it_carries_out_once_its_prompts_were_heard() {
    let says = |ordered: &Ordered, now: u64| {
        let mut body = Map::new();
        ordered.says(Some(Carries::Stop), now).add_to(&mut body);
        Value::Object(body)
    };
    // It could not be told that its person typed, so nothing may hold it.
    assert_eq!(says(&Ordered::default(), NOON), json!({}));
    let mut ordered = Ordered::default();
    ordered.prompted(false, NOON);
    assert_eq!(says(&ordered, NOON), json!({"carries": ["stop"]}));
    ordered.prompted(true, NOON);
    assert_eq!(
        says(&ordered, NOON + 2_500),
        json!({"carries": ["stop"], "typed_ago_ms": 2_500})
    );
    let mut body = Map::new();
    ordered.says(None, NOON).add_to(&mut body);
    assert!(body.is_empty(), "another client says nothing");
}

#[test]
fn claude_code_marks_its_hooks_and_what_its_agent_runs() {
    assert!(is_claude_code("claude-code_2-1-358_harness"));
    assert!(!is_claude_code("claude-code_2-1-358_agent"));
    assert!(!is_claude_code("another-tool"));
    for (mark, version) in [
        ("claude-code_2-1-358_harness", Some((2, 1, 358))),
        ("claude-code_2-1-358", Some((2, 1, 358))),
        ("claude-code_2-1-360-beta_harness", Some((2, 1, 360))),
        ("claude-code_2-1", None),
        ("claude-code", None),
        ("another_2-1-358", None),
    ] {
        assert_eq!(claude_code_version(mark), version, "{mark}");
    }
    assert!((2, 1, 344) < WAKES_SINCE && (2, 2, 0) > WAKES_SINCE);
}

#[test]
fn a_prompt_that_the_client_gives_itself_was_not_typed() {
    let scheduled = [fingerprint("look at the build")];
    for (prompt, typed) in [
        ("fix the login", true),
        (
            "fix the login <system-reminder>be brief</system-reminder>",
            true,
        ),
        // A picture without a word.
        ("", true),
        ("<system-reminder>be brief</system-reminder>", false),
        ("<system-reminder>cut off", false),
        (
            "<task-notification>\n<summary>Done</summary>\n</task-notification>",
            false,
        ),
        (
            "<teammate-message teammate_id=\"lead\">go on</teammate-message>",
            false,
        ),
        (
            "<cross-session-message from=\"a\">go on</cross-session-message>",
            false,
        ),
        ("look at the build", false),
        ("  look at the build\n", false),
        ("look at the build again", true),
    ] {
        assert_eq!(is_typed(prompt, &scheduled), typed, "{prompt:?}");
    }
}

#[test]
fn the_words_of_a_scheduled_prompt_are_not_kept() {
    let kept = fingerprint("look at the build");
    assert_eq!(kept.len(), 16);
    assert!(!kept.contains("build"));
}

#[test]
fn events_are_read_however_they_are_cut() {
    let sent = concat!(
        "event: orders\ndata: {\"orders\":[],\"wakes\":true}\n\n",
        ": orders.v1\n\n",
        "event: error\ndata: {\"code\":\"gone\",\ndata: \"retryable\":false}\n\n",
    );
    let whole = [
        json!({"orders": [], "wakes": true}),
        json!({"code": "gone", "retryable": false}),
    ];
    for size in [1, 7, 64, sent.len()] {
        let (mut read, mut said) = (Vec::new(), Vec::new());
        for chunk in sent.as_bytes().chunks(size) {
            read.extend_from_slice(chunk);
            said.extend(take_events(&mut read));
        }
        assert_eq!(said, whole, "in pieces of {size}");
        assert!(read.is_empty());
    }
}

#[test]
fn a_session_rests_when_its_reply_is_over_or_nothing_is_heard_of_it() {
    let mut entry = MidRunSessionState {
        last_hook_unix_ms: NOON,
        ..MidRunSessionState::default()
    };
    entry.ordered.prompted(true, NOON);
    assert!(!rests(&entry, NOON + 30_000), "its reply runs");
    assert!(rests(&entry, NOON + SILENT_MS), "it was interrupted");

    entry.ordered.rests_ms = NOON + 30_000;
    assert!(!rests(&entry, NOON + 30_000), "its stop hook still runs");
    assert!(rests(&entry, NOON + 30_000 + JUST_OVER_MS));

    entry.last_hook_unix_ms = NOON + 2 * SILENT_MS;
    entry.ordered.prompted(true, NOON + 2 * SILENT_MS);
    assert!(!rests(&entry, NOON + 2 * SILENT_MS + 1), "a new reply");
}

#[test]
fn a_session_without_orders_keeps_nothing_in_its_state() {
    let entry = serde_json::to_value(MidRunSessionState::default()).expect("state");
    assert!(entry.get("ordered").is_none());
    let mut state = MidRunSessionState {
        ordered: stopped(),
        ..MidRunSessionState::default()
    };
    state.ordered.refused(FIRST, NOON + 2 * MINUTE);
    let kept = serde_json::to_string(&state).expect("state");
    let read: MidRunSessionState = serde_json::from_str(&kept).expect("state");
    assert_eq!(read.ordered, state.ordered);
}

#[test]
fn a_waiter_leaves_before_its_client_ends_it() {
    const { assert!(SITS_FOR_MS < WAIT_LIMIT_S * 1000) };
    const { assert!(GIVES_WAY_AFTER_MS < SITS_FOR_MS) };
    assert!(SEAT_WAIT > LOOKS_EVERY * 2);
}
