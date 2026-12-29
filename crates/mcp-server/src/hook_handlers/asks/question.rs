//! A question with which the agent lets its person choose: what the hub shows
//! of it, and what the client gets as the answer.

use serde_json::{json, Map, Value};

/// How the agent marks the choice it would take, at the end of its label.
const RECOMMENDED: &str = "(recommended)";

/// One of the questions of a card, which its person answers one after another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Question {
    text: String,
    choices: Vec<Choice>,
    takes_several: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Choice {
    /// As the client knows it.
    label: String,
    detail: Option<String>,
}

impl Choice {
    /// The label without the agent's mark, and whether it had one.
    fn plain(&self) -> (&str, bool) {
        let label = self.label.trim();
        let end = label.len().saturating_sub(RECOMMENDED.len());
        match (label.get(..end), label.get(end..)) {
            (Some(plain), Some(mark))
                if mark.eq_ignore_ascii_case(RECOMMENDED) && !plain.trim().is_empty() =>
            {
                (plain.trim(), true)
            }
            _ => (label, false),
        }
    }

    fn is(&self, said: &str) -> bool {
        let said = said.trim().to_lowercase();
        self.label.trim().to_lowercase() == said || self.plain().0.to_lowercase() == said
    }
}

impl Question {
    /// The questions that the tool was given. `None` when one says nothing.
    pub(super) fn all_in(asked: &Value) -> Option<Vec<Self>> {
        let questions = asked.get("questions")?.as_array()?;
        let read: Option<Vec<Self>> = questions.iter().map(Self::read).collect();
        read.filter(|questions| !questions.is_empty())
    }

    fn read(question: &Value) -> Option<Self> {
        let words = |value: &Value, name: &str| {
            let said = value.get(name)?.as_str()?;
            (!said.trim().is_empty()).then(|| said.to_owned())
        };
        let choices = question.get("options").and_then(Value::as_array);
        Some(Self {
            text: words(question, "question")?,
            choices: choices
                .into_iter()
                .flatten()
                .filter_map(|choice| {
                    Some(Choice {
                        label: words(choice, "label")?,
                        detail: words(choice, "description"),
                    })
                })
                .collect(),
            takes_several: question.get("multiSelect").and_then(Value::as_bool) == Some(true),
        })
    }

    /// What the session waits for while this question, the `nth` of `of`,
    /// stands open.
    pub(super) fn waits(&self, nth: usize, of: usize, takes_answer: bool) -> Value {
        let question = if of > 1 {
            format!("{} ({nth} of {of})", self.text.trim())
        } else {
            self.text.trim().to_owned()
        };
        // The hub shows one as recommended. Where more have the mark, it stays
        // in their labels.
        let marked = self.choices.iter().filter(|choice| choice.plain().1);
        let is_one = marked.count() == 1;
        let options: Vec<Value> = self
            .choices
            .iter()
            .map(|choice| {
                let (plain, is_marked) = choice.plain();
                let label = if is_one { plain } else { choice.label.trim() };
                json!({"label": label, "detail": choice.detail, "recommended": is_one && is_marked})
            })
            .collect();
        json!({
            "on": "person", "question": question, "options": options,
            "several": self.takes_several, "takes_answer": takes_answer,
        })
    }

    /// What the client gets as the answer: a choice by its own label, however
    /// it was written on the hub, and anything else as it stands there.
    pub(super) fn answered_with(&self, words: &str) -> String {
        let label = |said: &str| {
            let choice = self.choices.iter().find(|choice| choice.is(said))?;
            Some(choice.label.clone())
        };
        if let Some(label) = label(words) {
            return label;
        }
        let several: Option<Vec<String>> = words
            .split([',', '\n'])
            .filter(|said| !said.trim().is_empty())
            .map(label)
            .collect();
        match several {
            Some(labels) if self.takes_several && !labels.is_empty() => labels.join(", "),
            _ => words.trim().to_owned(),
        }
    }
}

/// With what the client goes on as if its person had chosen `answers` there.
pub(super) fn answered(asked: &Value, questions: &[Question], answers: &[String]) -> Value {
    let answers: Map<String, Value> = questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| (question.text.clone(), json!(answer)))
        .collect();
    let mut input = asked.clone();
    input["answers"] = Value::Object(answers);
    json!({"hookSpecificOutput": {
        "hookEventName": "PermissionRequest",
        "decision": {"behavior": "allow", "updatedInput": input},
    }})
}

/// What a card that is no question asks, without a word of what the call was
/// given.
pub(super) fn asks_for(tool: &str) -> String {
    let asks = match tool {
        "ExitPlanMode" => "Its plan is ready. Do you approve it?",
        "Bash" | "PowerShell" => "May it run a command?",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "May it change a file?",
        "Read" | "Glob" | "Grep" => "May it read a file?",
        "WebFetch" | "WebSearch" => "May it look something up on the web?",
        _ => {
            let server = tool.strip_prefix("mcp__").and_then(|t| t.split_once("__"));
            return match server {
                Some((server, _)) => format!("May it use a tool of {server}?"),
                None => format!("May it use {tool}?"),
            };
        }
    };
    asks.to_owned()
}

#[cfg(test)]
#[path = "question_tests.rs"]
mod tests;
