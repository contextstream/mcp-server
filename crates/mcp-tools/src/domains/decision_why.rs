//! The why of a decision: the rationale a capture carries, and what a reader
//! is told when none was recorded.
//!
//! A rationale is only ever what the caller gave in `rationale`. Nothing is
//! read out of the decision's text: a sentence with "because" in it can be a
//! quoted error, a rejected option or a negation, and the product must not
//! present such a sentence as the reason. A decision saved without one says
//! so wherever it is read, as a fact about the record ("none recorded"), not
//! as a claim about what its text holds.

use serde_json::Value;

/// What a reader is told about a decision that has no rationale field.
pub const RATIONALE_NOT_RECORDED: &str =
    "rationale: none recorded (this decision was saved without one)";

/// What a reader is told about a decision in an answer whose rows do not
/// say whether a rationale was saved (session recall sends the text alone):
/// where to read it. `call` reads the decision whole, rationale included.
pub fn rationale_elsewhere(call: &str) -> String {
    format!("rationale: not part of this answer; {call} shows it, or says none was recorded")
}

/// Where a record keeps a decision's typed fields: on a row of the decisions
/// list (`structured`), on a node read by id (`context.decision`), on an
/// event read by id or returned by a capture (`metadata.decision`), and
/// where an API without the typed route was sent them
/// (`provenance.structured`).
const DECISION_FIELD_HOLDERS: &[&str] = &[
    "/structured",
    "/context/decision",
    "/metadata/decision",
    "/metadata/structured",
    "/provenance/structured",
    "/metadata/provenance/structured",
    "",
    "/context",
    "/metadata",
];

/// The rationale a decision carries, when it is not blank.
pub fn recorded_rationale(decision: &Value) -> Option<&str> {
    DECISION_FIELD_HOLDERS
        .iter()
        .filter_map(|holder| decision.pointer(holder)?.get("rationale")?.as_str())
        .map(str::trim)
        .find(|rationale| !rationale.is_empty())
}

/// The options a decision records as not taken, one line each:
/// `option` or `option (rejected: reason)`.
pub fn recorded_alternatives(decision: &Value) -> Vec<String> {
    let Some(list) = DECISION_FIELD_HOLDERS[..6]
        .iter()
        .filter_map(|holder| decision.pointer(holder)?.get("alternatives")?.as_array())
        .find(|list| !list.is_empty())
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|alternative| {
            let text = |value: Option<&Value>| {
                value
                    .and_then(Value::as_str)
                    .map(super::display_title::one_line)
                    .filter(|text| !text.is_empty())
            };
            let option = text(Some(alternative)).or_else(|| text(alternative.get("option")))?;
            Some(match text(alternative.get("rejected_reason")) {
                Some(reason) => format!("{option} (rejected: {reason})"),
                None => option,
            })
        })
        .collect()
}

/// Whether a row is one that would carry a rationale had one been saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarriesDecisionFields {
    /// The row is a decision with its fields: a row of the decisions list,
    /// or a node or event read by id.
    Yes,
    /// Decided from the row: it does when it has a `structured`, `context`
    /// or `metadata` object.
    IfTheRowSaysSo,
}

/// What a reader is told about the why of a decision row that carries no
/// rationale: "none recorded" when the row would carry one, else the call
/// that reads the decision whole (when one is known). `None` when the row
/// carries a rationale.
pub fn missing_rationale_line(
    decision: &Value,
    carries: CarriesDecisionFields,
    call: Option<String>,
) -> Option<String> {
    if recorded_rationale(decision).is_some() {
        return None;
    }
    let knows = carries == CarriesDecisionFields::Yes
        || ["structured", "context", "metadata"]
            .into_iter()
            .any(|field| decision.get(field).is_some_and(Value::is_object));
    if knows {
        return Some(RATIONALE_NOT_RECORDED.to_string());
    }
    call.map(|call| rationale_elsewhere(&call))
}

/// What the capture tools say after saving a decision with no rationale.
/// It names no call to add one afterwards: the API has none that keeps the
/// reason as the decision's rationale.
pub const NO_RATIONALE_NOTICE: &str = "[NO_RATIONALE] Saved with no rationale: readers of this decision are told none was recorded. When the session stated the reason (the person said it, or options were weighed), pass it as rationale=\"...\" with the decision; never make one up.";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rationale_is_read_wherever_a_record_keeps_it() {
        for record in [
            json!({"structured": {"rationale": "One engine."}}),
            json!({"context": {"decision": {"rationale": "One engine."}}}),
            json!({"metadata": {"decision": {"rationale": "One engine."}}}),
            json!({"metadata": {"rationale": "One engine."}}),
            json!({"rationale": " One engine. "}),
            // Where an API without the typed route was sent it.
            json!({"provenance": {"structured": {"rationale": "One engine."}}}),
            json!({"metadata": {"provenance": {"structured": {"rationale": "One engine."}}}}),
        ] {
            assert_eq!(recorded_rationale(&record), Some("One engine."), "{record}");
        }
        for record in [
            json!({"details": "We use Postgres because it is there."}),
            json!({"structured": {"rationale": "  "}}),
            json!({"structured": null}),
            json!({"structured": {"rationale": 7}}),
        ] {
            assert_eq!(recorded_rationale(&record), None, "{record}");
        }
    }

    #[test]
    fn a_reason_in_the_text_is_never_taken_for_the_rationale() {
        // Each of these says "because" or "due to" and none states why the
        // decision was made: a quoted error, a comment in code, a negation,
        // the reason an option was rejected.
        for text in [
            "Fixed the retry crash on \"failed because connection reset by peer\" responses.",
            "Moved the parser to streaming.\n```rust\n// retries due to timeout\nfn parse() {}\n```",
            "Not because of raw speed. Switched to Postgres for strict ACID guarantees.",
            "Chose Postgres. Rejected SQLite because it only allows a single writer.",
        ] {
            let decision = json!({"id": "d1", "details": text, "structured": {}});
            assert_eq!(recorded_rationale(&decision), None, "{text}");
            assert_eq!(
                missing_rationale_line(&decision, CarriesDecisionFields::Yes, None).as_deref(),
                Some(RATIONALE_NOT_RECORDED),
                "{text}"
            );
        }
    }

    #[test]
    fn alternatives_are_listed_from_strings_and_objects() {
        let node = json!({"context": {"decision": {"alternatives": [
            {"option": "a CI check", "rejected_reason": "skippable"},
            "a server-side\nhook",
            {"option": "  "},
            7
        ]}}});
        assert_eq!(
            recorded_alternatives(&node),
            vec![
                "a CI check (rejected: skippable)".to_string(),
                "a server-side hook".to_string()
            ]
        );
        let row = json!({"structured": {"alternatives": ["MySQL"]}});
        assert_eq!(recorded_alternatives(&row), vec!["MySQL".to_string()]);
        assert!(recorded_alternatives(&json!({"structured": {}})).is_empty());
    }

    #[test]
    fn a_row_is_called_without_a_rationale_only_when_it_would_carry_one() {
        let call = || Some("memory(action=\"get_node\", node_id=\"n1\")".to_string());
        // The decisions list says so by its kind, whatever the row holds:
        // an API that sends `structured: null` for a bare decision still
        // lists a decision with no rationale.
        for row in [json!({"id": "n1", "structured": null}), json!({"id": "n1"})] {
            assert_eq!(
                missing_rationale_line(&row, CarriesDecisionFields::Yes, call()).as_deref(),
                Some(RATIONALE_NOT_RECORDED),
                "{row}"
            );
        }
        // A row that has the fields says so itself.
        for row in [
            json!({"id": "n1", "structured": {"scope": "project"}}),
            json!({"id": "n1", "context": {}}),
        ] {
            assert_eq!(
                missing_rationale_line(&row, CarriesDecisionFields::IfTheRowSaysSo, call())
                    .as_deref(),
                Some(RATIONALE_NOT_RECORDED),
                "{row}"
            );
        }
        // A recalled row is its text alone: it cannot say, so the reader is
        // sent to the call that can.
        let recalled = json!({"id": "n1", "details": "Config is stored as JSON."});
        assert_eq!(
            missing_rationale_line(&recalled, CarriesDecisionFields::IfTheRowSaysSo, call()),
            Some(
                "rationale: not part of this answer; memory(action=\"get_node\", node_id=\"n1\") shows it, or says none was recorded"
                    .to_string()
            )
        );
        assert_eq!(
            missing_rationale_line(&recalled, CarriesDecisionFields::IfTheRowSaysSo, None),
            None
        );
        // A rationale that exists needs no line.
        let typed = json!({"structured": {"rationale": "One engine."}});
        assert_eq!(
            missing_rationale_line(&typed, CarriesDecisionFields::Yes, call()),
            None
        );
    }

    #[test]
    fn the_notice_names_no_call_and_forbids_inventing() {
        assert!(NO_RATIONALE_NOTICE.starts_with("[NO_RATIONALE] Saved with no rationale"));
        assert!(NO_RATIONALE_NOTICE.ends_with("never make one up."));
        assert!(!NO_RATIONALE_NOTICE.contains("update_node"));
        assert!(!NO_RATIONALE_NOTICE.contains("memory("));
    }
}
