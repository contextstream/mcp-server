use super::*;
use serde_json::json;
use std::io::Write;

const OPENED: u64 = 1_798_000_000_000;

/// A log beside the card of a call that was given `input`.
struct Beside {
    path: PathBuf,
    card: Card,
    log: Log,
    _temp: tempfile::TempDir,
}

fn beside(tool: &str, input: &Value, lines: &[Value]) -> Beside {
    let temp = tempfile::tempdir().expect("folder");
    let path = temp.path().join("session.jsonl");
    write(&path, lines);
    let asked = json!({"tool_name": tool, "tool_input": input});
    Beside {
        card: Card::of(&asked, OPENED).expect("card"),
        log: Log::open(path.clone()).expect("log"),
        path,
        _temp: temp,
    }
}

impl Beside {
    fn is_over_after(&mut self, lines: &[Value]) -> bool {
        write(&self.path, lines);
        self.log.says_over(&self.card)
    }
}

fn write(path: &PathBuf, lines: &[Value]) {
    let mut log = File::options()
        .create(true)
        .append(true)
        .open(path)
        .expect("log");
    for line in lines {
        writeln!(log, "{line}").expect("line");
    }
}

/// `s` seconds after the card opened.
fn at(s: i64) -> String {
    let ms = i64::try_from(OPENED).expect("time") + s * 1_000;
    let at = chrono::DateTime::from_timestamp_millis(ms).expect("time");
    at.to_rfc3339()
}

fn calls(message: &str, id: &str, tool: &str, input: &Value) -> Value {
    json!({"type": "assistant", "timestamp": at(-1), "message": {"id": message, "role": "assistant",
        "content": [{"type": "tool_use", "id": id, "name": tool, "input": input}]}})
}

fn result(id: &str, s: i64) -> Value {
    json!({"type": "user", "timestamp": at(s), "message": {"role": "user",
        "content": [{"type": "tool_result", "tool_use_id": id, "content": "…"}]}})
}

fn starts(id: &str, tool: &str, input: &Value, s: i64) -> Value {
    json!({"type": "call-started", "timestamp": at(s), "toolUseId": id, "name": tool, "input": input})
}

#[test]
fn a_call_that_was_answered_or_begins_ends_its_card() {
    let input = json!({"command": "npm test"});
    let call = calls("m1", "t1", "Bash", &input);
    for end in [result("t1", 9), starts("t1", "Bash", &input, 9)] {
        let mut it = beside("Bash", &input, std::slice::from_ref(&call));
        assert!(!it.is_over_after(&[]));
        assert!(!it.is_over_after(&[result("t0", 3), json!({"type": "system"})]));
        assert!(it.is_over_after(&[end]));
        assert!(it.is_over_after(&[]), "and stays over");
    }
}

/// The log has the call only with its answer. An equal one from before is
/// none.
#[test]
fn a_call_that_is_not_in_the_log_yet_stands_open() {
    let input = json!({"command": "npm test"});
    let before = [
        calls("m1", "t1", "Bash", &input),
        starts("t1", "Bash", &input, -9),
        result("t1", -5),
    ];
    let mut it = beside("Bash", &input, &before);
    assert!(!it.is_over_after(&[]));
    assert!(!it.is_over_after(&[calls("m2", "t2", "Bash", &input)]));
    assert!(it.is_over_after(&[result("t2", 20)]));
    // Both at once.
    let mut it = beside("Bash", &input, &before);
    let both = [calls("m2", "t2", "Bash", &input), result("t2", 20)];
    assert!(it.is_over_after(&both));
}

/// A hook of ours can rewrite a command. The log keeps what the agent wrote.
#[test]
fn a_call_that_a_hook_rewrote_is_known_by_what_it_is_for() {
    let wrote = json!({"command": "npm test", "description": "Run the tests"});
    let other = json!({"command": "ls", "description": "Look around"});
    let given = json!({"command": "quiet npm test", "description": "Run the tests"});
    let log = [
        calls("m1", "t1", "Bash", &wrote),
        calls("m1", "t2", "Bash", &other),
    ];
    let mut it = beside("Bash", &given, &log);
    assert!(!it.is_over_after(&[starts("t2", "Bash", &other, 2), result("t2", 3)]));
    assert!(it.is_over_after(&[starts("t1", "Bash", &wrote, 9)]));
}

#[test]
fn what_the_client_adds_to_a_call_makes_it_no_other() {
    let wrote = json!({"file_path": "/a", "old_string": "x", "new_string": ""});
    let given =
        json!({"file_path": "/a", "old_string": "x", "new_string": "", "replace_all": false});
    let other = json!({"file_path": "/b", "old_string": "x", "new_string": "y"});
    let log = [
        calls("m1", "t1", "Edit", &other),
        calls("m1", "t2", "Edit", &wrote),
    ];
    let mut it = beside("Edit", &given, &log);
    assert!(!it.is_over_after(&[starts("t1", "Edit", &other, 4)]));
    assert!(it.is_over_after(&[result("t2", 5)]));

    let asked = |more: Value| {
        let mut question = json!({"question": "Which one?", "options": []});
        let more = more.as_object().expect("fields").clone();
        question.as_object_mut().expect("fields").extend(more);
        json!({"questions": [question]})
    };
    let log = [calls("m1", "t1", QUESTION, &asked(json!({})))];
    let given = asked(json!({"multiSelect": false}));
    let mut it = beside(QUESTION, &given, &log);
    let other = json!({"questions": [{"question": "And how many?"}]});
    assert!(!it.is_over_after(&[calls("m1", "t2", QUESTION, &other), result("t2", 5)]));
    assert!(it.is_over_after(&[result("t1", 6)]));
}

/// Nothing else can tell: all calls of the tool that stood open have to be
/// over.
#[test]
fn a_call_that_only_its_tool_tells_ends_with_the_last_of_them() {
    let log = [
        calls("m1", "t1", "ExitPlanMode", &json!({})),
        calls("m1", "t2", "ExitPlanMode", &json!({})),
    ];
    let mut it = beside("ExitPlanMode", &json!({"plan": "Round up."}), &log);
    assert!(!it.is_over_after(&[result("t1", 5)]));
    assert!(it.is_over_after(&[result("t2", 9)]));
}

#[test]
fn the_agent_goes_on_to_its_next_message() {
    let input = json!({"command": "npm test"});
    let mut it = beside("Bash", &input, &[calls("m1", "t1", "Bash", &input)]);
    let same =
        json!({"type": "assistant", "timestamp": at(1), "message": {"id": "m1", "content": []}});
    let subagents = json!({"type": "assistant", "timestamp": at(1), "isSidechain": true,
        "message": {"id": "m7", "content": []}});
    assert!(!it.is_over_after(&[same, subagents]));
    let next =
        json!({"type": "assistant", "timestamp": at(30), "message": {"id": "m2", "content": []}});
    assert!(it.is_over_after(&[next]));
}

/// A hook of somebody else can be faster than this one.
#[test]
fn a_call_that_was_allowed_a_moment_before_is_over() {
    let input = json!({"command": "npm test"});
    let mut begins = starts("t1", "Bash", &input, 0);
    begins["timestamp"] = json!("2026-12-22T21:19:59.900Z");
    let log = [calls("m1", "t1", "Bash", &input), begins];
    let opened = chrono::DateTime::parse_from_rfc3339("2026-12-22T21:20:00Z").expect("time");
    let mut it = beside("Bash", &input, &log);
    it.card.opened_ms = u64::try_from(opened.timestamp_millis()).expect("time");
    assert!(it.is_over_after(&[]));
    // One of which only the tool is known can be another.
    let mut it = beside("Bash", &json!({"command": "npm run build"}), &log);
    it.card.opened_ms = u64::try_from(opened.timestamp_millis()).expect("time");
    assert!(!it.is_over_after(&[]));
}

#[test]
fn a_line_counts_once_it_is_whole() {
    let input = json!({"command": "npm test"});
    let mut it = beside("Bash", &input, &[calls("m1", "t1", "Bash", &input)]);
    let line = format!("{}\n", result("t1", 9));
    let (first, second) = line.split_at(40);
    let mut log = File::options().append(true).open(&it.path).expect("log");
    log.write_all(first.as_bytes()).expect("half a line");
    assert!(!it.is_over_after(&[]));
    log.write_all(second.as_bytes()).expect("the rest");
    assert!(it.is_over_after(&[]));
}

#[test]
fn a_log_that_is_gone_says_nothing_any_more() {
    let input = json!({"command": "npm test"});
    let mut it = beside("Bash", &input, &[calls("m1", "t1", "Bash", &input)]);
    assert!(!it.is_over_after(&[]));
    std::fs::remove_file(&it.path).expect("remove");
    assert!(it.log.says_over(&it.card));
    assert!(Log::open(it.path).is_none());
}

/// It goes through a pipe and into no file, and still holds nothing of what
/// the call was given.
#[test]
fn a_card_holds_no_words_of_its_call() {
    let input = json!({"command": "deploy --key hunter2", "description": "Deploy the shop"});
    let card = beside("Bash", &input, &[]).card;
    let said = serde_json::to_string(&card).expect("card");
    for word in ["deploy", "hunter2", "Deploy the shop"] {
        assert!(!said.contains(word), "{said}");
    }
    assert_eq!(serde_json::from_str::<Card>(&said).expect("card"), card);
}
