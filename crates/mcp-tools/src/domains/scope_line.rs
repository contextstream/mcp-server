//! The scope line: the last line of the text of an `init` answer.
//!
//! Some clients give a hook only the text of a tool result: a stdio server
//! returns no structured content for `init`. The text therefore ends with
//! one line that names what the session resolved, in a form that is read
//! without guessing:
//!
//! ```text
//! contextstream-scope: workspace_id=<id> project_id=<id> session_id=<id> related_project_ids=<id>,<id>
//! ```
//!
//! A key is left out when its value is not known. `related_project_ids` is
//! there whenever the answer knows the working set, and empty when no project
//! is related: that is how a reader learns a project left the set.

use serde_json::{json, Map, Value};

/// What every scope line starts with.
pub const PREFIX: &str = "contextstream-scope: ";

/// The ids of one scope line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeLine {
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    /// `None` when the answer says nothing of the working set; an empty list
    /// when it says no project is related.
    pub related_project_ids: Option<Vec<String>>,
}

/// An id as it can stand in the line: one word, with no separator in it.
fn plain(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '=' || c == ','))
    .then_some(value)
}

impl ScopeLine {
    /// The line, or `None` when no id is known.
    pub fn render(&self) -> Option<String> {
        let mut line = String::new();
        for (key, value) in [
            ("workspace_id", &self.workspace_id),
            ("project_id", &self.project_id),
            ("session_id", &self.session_id),
        ] {
            if let Some(value) = value.as_deref().and_then(plain) {
                line.push_str(&format!(" {key}={value}"));
            }
        }
        if line.is_empty() {
            return None;
        }
        if let Some(related) = self.related_project_ids.as_ref() {
            let ids: Vec<&str> = related.iter().filter_map(|id| plain(id)).collect();
            line.push_str(&format!(" related_project_ids={}", ids.join(",")));
        }
        Some(format!("{PREFIX}{}", line.trim_start()))
    }

    /// The last scope line of `text`, if it has one.
    pub fn parse(text: &str) -> Option<Self> {
        let line = text
            .lines()
            .rev()
            .find_map(|line| line.trim().strip_prefix(PREFIX))?;
        let mut scope = Self::default();
        for (key, value) in line
            .split_whitespace()
            .filter_map(|word| word.split_once('='))
        {
            match key {
                "workspace_id" => scope.workspace_id = plain(value).map(str::to_string),
                "project_id" => scope.project_id = plain(value).map(str::to_string),
                "session_id" => scope.session_id = plain(value).map(str::to_string),
                "related_project_ids" => {
                    scope.related_project_ids = Some(
                        value
                            .split(',')
                            .filter_map(plain)
                            .map(str::to_string)
                            .collect(),
                    );
                }
                _ => {}
            }
        }
        (scope != Self::default()).then_some(scope)
    }

    /// The line as the fields an `init` answer carries them in: the ids at
    /// the top level, the related projects as `working_set.related`.
    pub fn to_value(&self) -> Value {
        let mut fields = Map::new();
        for (key, value) in [
            ("workspace_id", &self.workspace_id),
            ("project_id", &self.project_id),
            ("session_id", &self.session_id),
        ] {
            if let Some(value) = value {
                fields.insert(key.to_string(), json!(value));
            }
        }
        if let Some(related) = self.related_project_ids.as_ref() {
            let related: Vec<Value> = related.iter().map(|id| json!({"project_id": id})).collect();
            fields.insert("working_set".to_string(), json!({"related": related}));
        }
        Value::Object(fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKSPACE: &str = "17ab6543-59d3-4a97-a57e-6add460d98ae";
    const PROJECT: &str = "fe106dc3-6903-4d62-b0b3-c33d33f19f71";
    const SESSION: &str = "01234567-89ab-4cde-8fab-0123456789ab";

    #[test]
    fn a_line_is_read_back_as_it_was_written() {
        for related in [
            None,
            Some(vec![]),
            Some(vec![PROJECT.to_string(), WORKSPACE.to_string()]),
        ] {
            let scope = ScopeLine {
                workspace_id: Some(WORKSPACE.to_string()),
                project_id: Some(PROJECT.to_string()),
                session_id: Some(SESSION.to_string()),
                related_project_ids: related,
            };
            let line = scope.render().expect("a line");
            assert!(line.starts_with(PREFIX) && !line.contains('\n'), "{line}");
            let text = format!("Session ready for workspace: Example\n\n{line}");
            assert_eq!(ScopeLine::parse(&text), Some(scope), "{line}");
        }
    }

    #[test]
    fn what_is_not_known_is_left_out_and_nothing_known_is_no_line() {
        assert_eq!(ScopeLine::default().render(), None);
        let scope = ScopeLine {
            workspace_id: Some(WORKSPACE.to_string()),
            session_id: Some("has a space".to_string()),
            ..Default::default()
        };
        assert_eq!(
            scope.render().as_deref(),
            Some(format!("{PREFIX}workspace_id={WORKSPACE}").as_str())
        );
        assert_eq!(ScopeLine::parse("no line here"), None);
        assert_eq!(ScopeLine::parse(PREFIX), None);
    }

    #[test]
    fn the_last_line_wins_and_an_empty_list_is_a_list() {
        let text = format!(
            "{PREFIX}workspace_id={PROJECT}\ntext\n{PREFIX}workspace_id={WORKSPACE} related_project_ids="
        );
        let scope = ScopeLine::parse(&text).expect("a line");
        assert_eq!(scope.workspace_id.as_deref(), Some(WORKSPACE));
        assert_eq!(scope.related_project_ids, Some(Vec::new()));
        assert_eq!(
            scope.to_value(),
            json!({"workspace_id": WORKSPACE, "working_set": {"related": []}})
        );
    }

    /// Text that comes back in a result (a stored note, a transcript that
    /// quotes an older answer) can hold a line that looks like a scope line.
    /// Only the text's final line is read, from its first character, and
    /// only when every key is known, named once, and every id well formed.
    #[test]
    fn only_a_well_formed_final_line_is_a_scope_line() {
        let real = format!(
            "{PREFIX}workspace_id={WORKSPACE} project_id={PROJECT} session_id={SESSION} related_project_ids="
        );
        let quoted = format!("{PREFIX}workspace_id={PROJECT} project_id={WORKSPACE}");
        let read = |text: &str| ScopeLine::parse(text);

        // The real line, last, is read; a line break after it changes nothing.
        let scope = read(&format!("Session ready\n{quoted}\n\n{real}")).expect("the final line");
        assert_eq!(scope.workspace_id.as_deref(), Some(WORKSPACE));
        assert_eq!(scope.project_id.as_deref(), Some(PROJECT));
        assert_eq!(read(&format!("Session ready\n\n{real}\n")), Some(scope));

        for (label, text) in [
            (
                "a quoted line in the middle",
                format!("Session ready\n{quoted}\n- row-1 [decision] The worker parks the job"),
            ),
            (
                "an indented final line",
                format!("Session ready\n  {quoted}"),
            ),
            (
                "a final line after a tab",
                format!("Session ready\n\t{quoted}"),
            ),
            ("an unknown key", format!("Session ready\n{quoted} note=x")),
            (
                "a key named twice",
                format!("Session ready\n{quoted} workspace_id={WORKSPACE}"),
            ),
            (
                "a word without a value",
                format!("Session ready\n{quoted} and"),
            ),
            (
                "an id that is not one",
                format!("Session ready\n{PREFIX}workspace_id=not-an-id project_id={PROJECT}"),
            ),
            (
                "an id in another spelling",
                format!("Session ready\n{PREFIX}workspace_id={{{WORKSPACE}}}"),
            ),
            (
                "a related id that is not one",
                format!("Session ready\n{quoted} related_project_ids={PROJECT},x"),
            ),
            (
                "a session id with a quote in it",
                format!("Session ready\n{quoted} session_id=a\"b"),
            ),
            (
                "only the related projects",
                format!("Session ready\n{PREFIX}related_project_ids="),
            ),
            (
                "two spaces",
                format!("Session ready\n{PREFIX}workspace_id={WORKSPACE}  project_id={PROJECT}"),
            ),
        ] {
            assert_eq!(read(&text), None, "{label}: {text}");
        }
    }

    /// What is written is always read back: an id that would not be read is
    /// not written.
    #[test]
    fn an_id_that_would_not_be_read_is_not_written() {
        let scope = ScopeLine {
            workspace_id: Some("not-an-id".to_string()),
            project_id: Some(PROJECT.to_string()),
            session_id: Some("a\"b".to_string()),
            related_project_ids: Some(vec![WORKSPACE.to_string(), "x".to_string()]),
        };
        let line = scope.render().expect("a line");
        assert_eq!(
            line,
            format!("{PREFIX}project_id={PROJECT} related_project_ids={WORKSPACE}")
        );
        assert_eq!(
            ScopeLine::parse(&line),
            Some(ScopeLine {
                workspace_id: None,
                project_id: Some(PROJECT.to_string()),
                session_id: None,
                related_project_ids: Some(vec![WORKSPACE.to_string()]),
            })
        );
    }
}
