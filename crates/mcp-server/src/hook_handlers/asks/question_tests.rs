use super::*;

fn asked() -> Value {
    json!({"questions": [
        {"question": "Which database?", "header": "Database", "multiSelect": false, "options": [
            {"label": "Postgres (Recommended)", "description": "What the shop runs on."},
            {"label": "SQLite", "description": " "},
        ]},
        {"question": "Which features?", "header": "Features", "multiSelect": true, "options": [
            {"label": "Search"}, {"label": "Export, all of it"}, {"label": "Print"},
        ]},
    ]})
}

#[test]
fn the_hub_gets_the_question_and_its_choices() {
    let questions = Question::all_in(&asked()).expect("questions");
    assert_eq!(
        questions[0].waits(1, 2, true),
        json!({"on": "person", "question": "Which database? (1 of 2)", "several": false,
        "takes_answer": true, "options": [
            {"label": "Postgres", "detail": "What the shop runs on.", "recommended": true},
            {"label": "SQLite", "detail": null, "recommended": false},
        ]})
    );
    let second = questions[1].waits(1, 1, false);
    assert_eq!(second["question"], "Which features?");
    assert_eq!(second["several"], true);
    assert_eq!(second["takes_answer"], false);
}

#[test]
fn a_mark_that_several_choices_have_stays_with_them() {
    let options = [
        json!({"label": "Search (Recommended)"}),
        json!({"label": "Print (Recommended)"}),
    ];
    let asked = json!({"questions": [{"question": "Which?", "options": options}]});
    let questions = Question::all_in(&asked).expect("questions");
    let offered = &questions[0].waits(1, 1, true)["options"];
    assert_eq!(offered[1]["label"], "Print (Recommended)");
    assert_eq!(offered[1]["recommended"], false);
    assert_eq!(questions[0].answered_with("print"), "Print (Recommended)");
}

#[test]
fn a_card_that_asks_nothing_is_no_question() {
    for asked in [
        json!({}),
        json!({"questions": []}),
        json!({"questions": [{"question": " "}]}),
        json!({"questions": [{"question": "Which?"}, {"header": "Database"}]}),
    ] {
        assert_eq!(Question::all_in(&asked), None, "{asked}");
    }
}

#[test]
fn the_client_gets_its_own_label_or_the_persons_words() {
    let questions = Question::all_in(&asked()).expect("questions");
    for (nth, words, answer) in [
        (0, "Postgres", "Postgres (Recommended)"),
        (0, " postgres (recommended)\n", "Postgres (Recommended)"),
        (0, "sqlite", "SQLite"),
        (0, "Postgres, SQLite", "Postgres, SQLite"),
        (0, "Neither: MariaDB, please. ", "Neither: MariaDB, please."),
        (1, "print, search", "Print, Search"),
        (1, "Search\nPrint", "Search, Print"),
        (1, "export, all of it", "Export, all of it"),
        (1, "Search, and nothing else", "Search, and nothing else"),
        (1, ",", ","),
    ] {
        assert_eq!(questions[nth].answered_with(words), answer, "{words:?}");
    }
}

#[test]
fn the_client_goes_on_as_if_the_answers_were_given_there() {
    let asked = asked();
    let questions = Question::all_in(&asked).expect("questions");
    let answers = ["SQLite".to_owned(), "Search, Print".to_owned()];
    let said = answered(&asked, &questions, &answers);
    let output = &said["hookSpecificOutput"];
    assert_eq!(output["hookEventName"], "PermissionRequest");
    assert_eq!(output["decision"]["behavior"], "allow");
    let given = &output["decision"]["updatedInput"];
    assert_eq!(given["questions"], asked["questions"]);
    assert_eq!(
        given["answers"],
        json!({"Which database?": "SQLite", "Which features?": "Search, Print"})
    );
}

#[test]
fn a_mark_alone_is_a_label() {
    let choice = |label: &str| Choice {
        label: label.to_owned(),
        detail: None,
    };
    assert_eq!(choice("(Recommended)").plain(), ("(Recommended)", false));
    assert_eq!(choice("Ü (recommended)").plain(), ("Ü", true));
    assert_eq!(choice("Größe").plain(), ("Größe", false));
}

#[test]
fn any_other_card_says_what_it_is_about_and_no_more() {
    for (tool, says) in [
        ("ExitPlanMode", "Its plan is ready. Do you approve it?"),
        ("Bash", "May it run a command?"),
        ("Write", "May it change a file?"),
        ("Read", "May it read a file?"),
        ("WebFetch", "May it look something up on the web?"),
        ("mcp__github__create_issue", "May it use a tool of github?"),
        ("Skill", "May it use Skill?"),
    ] {
        assert_eq!(asks_for(tool), says);
    }
}
