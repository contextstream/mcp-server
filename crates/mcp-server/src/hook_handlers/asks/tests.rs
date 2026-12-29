use super::*;

/// What the hub is told of a card holds what a question says, where that may
/// be kept, and of any other card only what kind it is.
#[test]
fn a_question_without_words_is_only_that() {
    let asked = json!({"questions": [
        {"question": "Which database?", "options": [{"label": "Postgres"}]},
        {"question": "How large?"},
    ]});
    let waits = waits_for(QUESTION, Some(&asked));
    assert_eq!(waits["question"], "Which database? (1 of 2)");
    assert_eq!(waits["options"][0]["label"], "Postgres");
    assert_eq!(waits["takes_answer"], false, "nobody listens for it");
    assert_eq!(waits_for(QUESTION, None), json!({"on": "person"}));
    let plan = json!({"plan": "Round up."});
    assert_eq!(
        waits_for("ExitPlanMode", Some(&plan)),
        json!({"on": "approval", "question": "Its plan is ready. Do you approve it?"})
    );
}
