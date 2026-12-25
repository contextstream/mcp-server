//! The scope line: the last line of the text of an `init` or `context` answer.
//!
//! Some clients give a hook only the text of a tool result: a stdio server
//! returns no structured content for `init`, and `context` answers in its text
//! alone on every transport. The text therefore ends with one line that names
//! what the session resolved, in a form that is read without guessing:
//!
//! ```text
//! contextstream-scope: workspace_id=<id> project_id=<id> session_id=<id> related_project_ids=<id>,<id> progress=<json>
//! ```
//!
//! `progress` is who the session's runs are reported as (the answer's
//! `run_progress`: its `session` and `agent`), as compact JSON whose spaces
//! are written `\u0020`, so that it is one word.
//!
//! A key is left out when its value is not known. `related_project_ids` is
//! there whenever the answer knows the working set, and empty when no project
//! is related: that is how a reader learns a project left the set.
//!
//! The line of a `context` answer names its tool first:
//!
//! ```text
//! contextstream-scope: tool=context workspace_id=<id> project_id=<id>
//! ```
//!
//! It names the related projects only when they are not the ones this session
//! was told last, and the session only when the call named none, since it is
//! written on every turn. The two readers
//! ([`ScopeLine::parse`] for `init`, [`ScopeLine::parse_context`]) do not take
//! each other's line: most of a `context` text is stored text, where a line of
//! an earlier `init` can stand.
//!
//! The text of a result can quote other text (a stored note, a transcript of
//! an earlier answer, a row's excerpt), so a line that looks like this one is
//! not taken for it. [`ScopeLine::parse`] reads the text's final line only,
//! from its first character, and only when every word is a known key named
//! once with a well-formed id (a `progress` value that is too long or no run
//! identity is left out, and the ids are still read); anything else is no
//! scope line. Both tools write
//! the line themselves, as the last line of their first text block, always:
//! when `init` knows no usable id it writes [`NONE_LINE`], which names no
//! scope, and `context` writes its line without one, so stored text is never
//! that line. A note added to the text after the tool ran goes before it
//! ([`append_before_scope_line`]).

use serde_json::{json, Map, Value};

/// What every scope line starts with.
pub const PREFIX: &str = "contextstream-scope: ";

/// The line `init` ends its text with when it knows no usable id. It names no
/// scope: the server's session has just been left with no workspace and no
/// project, and a reader forgets the scope it had recorded.
pub const NONE_LINE: &str = "contextstream-scope: none";

/// The first word of the line a `context` answer ends with.
const CONTEXT_WORD: &str = "tool=context";

/// Add `addition` to the end of a tool's text, but before the scope line the
/// text ends with, if it ends with one: the scope line stays the last line.
pub fn append_before_scope_line(text: &mut String, addition: &str) {
    let end = text.trim_end().len();
    let start = text[..end].rfind('\n').map_or(0, |index| index + 1);
    if !text[start..end].starts_with(PREFIX) {
        text.push_str(addition);
        return;
    }
    let line = text[start..end].to_string();
    let head = text[..start].trim_end().to_string();
    *text = format!("{head}{addition}\n\n{line}");
}

/// The ids of one scope line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeLine {
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    /// `None` when the answer says nothing of the working set; an empty list
    /// when it says no project is related.
    pub related_project_ids: Option<Vec<String>>,
    /// Who the session's runs are reported as: `{"session": ..., "agent":
    /// {...}}`.
    pub progress: Option<Value>,
}

/// The keys of a scope line, in the order they are written.
const KEYS: [&str; 5] = [
    "workspace_id",
    "project_id",
    "session_id",
    "related_project_ids",
    "progress",
];

/// The most bytes the `progress` value may take.
const MAX_PROGRESS_BYTES: usize = 1024;

/// A run identity as the line carries it: an object with a `session` that is
/// a well-formed session id and an `agent` object, small enough to be one.
fn well_formed_progress(value: &Value) -> bool {
    value
        .get("session")
        .and_then(Value::as_str)
        .is_some_and(well_formed_session_id)
        && value.get("agent").is_some_and(Value::is_object)
        && value.to_string().len() <= MAX_PROGRESS_BYTES
}

/// A workspace or project id as the line carries it: a UUID in its
/// hyphenated form.
fn well_formed_id(value: &str) -> bool {
    value.len() == 36 && uuid::Uuid::try_parse(value).is_ok()
}

/// A session id as the line carries it: up to 128 letters, digits, `-`,
/// `_`, `.` or `:` (what the hooks accept as a session id).
fn well_formed_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// What follows [`PREFIX`] on the final line of `text`, when that line begins
/// with it.
fn final_line(text: &str) -> Option<&str> {
    text.trim_end().rsplit('\n').next()?.strip_prefix(PREFIX)
}

impl ScopeLine {
    /// The line an `init` answer ends with, or `None` when no id is known. An
    /// id the line would not be read back with ([`ScopeLine::parse`]) is left
    /// out.
    pub fn render(&self) -> Option<String> {
        self.words().map(|words| format!("{PREFIX}{words}"))
    }

    /// The line a `context` answer ends with. It is written without an id,
    /// too: then it names no scope, and it is still the text's own last line.
    pub fn render_for_context(&self) -> String {
        match self.words() {
            Some(words) => format!("{PREFIX}{CONTEXT_WORD} {words}"),
            None => format!("{PREFIX}{CONTEXT_WORD}"),
        }
    }

    /// The words of the line, `None` when no id is known.
    fn words(&self) -> Option<String> {
        let mut words: Vec<String> = Vec::new();
        for (key, value, well_formed) in [
            (
                KEYS[0],
                &self.workspace_id,
                well_formed_id as fn(&str) -> bool,
            ),
            (KEYS[1], &self.project_id, well_formed_id),
            (KEYS[2], &self.session_id, well_formed_session_id),
        ] {
            if let Some(value) = value.as_deref().map(str::trim).filter(|v| well_formed(v)) {
                words.push(format!("{key}={value}"));
            }
        }
        if words.is_empty() {
            return None;
        }
        if let Some(related) = self.related_project_ids.as_ref() {
            let ids: Vec<&str> = related
                .iter()
                .map(|id| id.trim())
                .filter(|id| well_formed_id(id))
                .collect();
            words.push(format!("{}={}", KEYS[3], ids.join(",")));
        }
        if let Some(progress) = self.progress.as_ref().filter(|v| well_formed_progress(v)) {
            // Compact JSON has spaces only inside its strings, where `\u0020`
            // means the same. The bound is on the word as written, as the
            // reader applies it: an identity that does not fit is left out.
            let word = progress.to_string().replace(' ', "\\u0020");
            if word.len() <= MAX_PROGRESS_BYTES {
                words.push(format!("{}={word}", KEYS[4]));
            }
        }
        Some(words.join(" "))
    }

    /// The scope line the text of `tool`'s answer ends with. `init` and
    /// `context` end their text with one; the text of every other tool is not
    /// read for it, whatever it ends with.
    pub fn of_answer(tool: &str, text: &str) -> Option<Self> {
        match tool {
            "init" => Self::parse(text),
            "context" => Self::parse_context(text),
            _ => None,
        }
    }

    /// The scope line a `context` answer's `text` ends with: read as
    /// [`ScopeLine::parse`] reads the one of `init`, after the word that names
    /// the tool.
    pub fn parse_context(text: &str) -> Option<Self> {
        let words = final_line(text)?.strip_prefix(CONTEXT_WORD)?;
        Self::from_words(words.strip_prefix(' ')?)
    }

    /// The scope line `text` ends with, if its final line is one. White
    /// space after that line is allowed; before it, on the same line, it is
    /// not. The line is `PREFIX` and then words separated by one space, each
    /// `key=value` with a key of [`KEYS`] named at most once, every id well
    /// formed and at least one of the three ids present; a `progress` value
    /// over [`MAX_PROGRESS_BYTES`] as written, or that is no run identity, is
    /// left out. Any other final line is no scope line, and nothing before it
    /// is read.
    pub fn parse(text: &str) -> Option<Self> {
        Self::from_words(final_line(text)?)
    }

    fn from_words(words: &str) -> Option<Self> {
        let mut scope = Self::default();
        let mut seen: Vec<&str> = Vec::new();
        for word in words.split(' ') {
            let (key, value) = word.split_once('=')?;
            if !KEYS.contains(&key) || seen.contains(&key) {
                return None;
            }
            seen.push(key);
            match key {
                "workspace_id" | "project_id" => {
                    if !well_formed_id(value) {
                        return None;
                    }
                    let id = Some(value.to_string());
                    if key == "workspace_id" {
                        scope.workspace_id = id;
                    } else {
                        scope.project_id = id;
                    }
                }
                "session_id" => {
                    if !well_formed_session_id(value) {
                        return None;
                    }
                    scope.session_id = Some(value.to_string());
                }
                "progress" => {
                    // Left out by its length as written, before it is read,
                    // and when it is no run identity; the ids are still read.
                    scope.progress = (value.len() <= MAX_PROGRESS_BYTES)
                        .then(|| serde_json::from_str::<Value>(value).ok())
                        .flatten()
                        .filter(well_formed_progress);
                }
                _ => {
                    let ids: Vec<String> = if value.is_empty() {
                        Vec::new()
                    } else {
                        value.split(',').map(str::to_string).collect()
                    };
                    if !ids.iter().all(|id| well_formed_id(id)) {
                        return None;
                    }
                    scope.related_project_ids = Some(ids);
                }
            }
        }
        (scope.workspace_id.is_some() || scope.project_id.is_some() || scope.session_id.is_some())
            .then_some(scope)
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
        if let Some(progress) = self.progress.as_ref() {
            fields.insert("run_progress".to_string(), progress.clone());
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
                progress: None,
            };
            let line = scope.render().expect("a line");
            assert!(line.starts_with(PREFIX) && !line.contains('\n'), "{line}");
            let text = format!("Session ready for workspace: Example\n\n{line}");
            assert_eq!(ScopeLine::parse(&text), Some(scope), "{line}");
        }
    }

    /// `init` and `context` read their own line and not each other's: stored
    /// text in one can quote an earlier answer of the other.
    #[test]
    fn each_of_the_two_tools_reads_its_own_line() {
        let scope = ScopeLine {
            workspace_id: Some(WORKSPACE.to_string()),
            project_id: Some(PROJECT.to_string()),
            related_project_ids: Some(vec![WORKSPACE.to_string()]),
            ..Default::default()
        };
        let of_init = format!("Session ready\n\n{}", scope.render().expect("a line"));
        let of_context = format!("[PREFERENCE] tabs\n\n{}", scope.render_for_context());
        assert!(
            of_context.ends_with(&format!(
                "\n{PREFIX}tool=context workspace_id={WORKSPACE} project_id={PROJECT} related_project_ids={WORKSPACE}"
            )),
            "{of_context}"
        );
        assert_eq!(ScopeLine::of_answer("init", &of_init), Some(scope.clone()));
        assert_eq!(ScopeLine::of_answer("context", &of_context), Some(scope));
        assert_eq!(ScopeLine::of_answer("context", &of_init), None);
        assert_eq!(ScopeLine::of_answer("init", &of_context), None);
        assert_eq!(ScopeLine::of_answer("project", &of_init), None);
        assert_eq!(ScopeLine::of_answer("project", &of_context), None);
        // Only the final line, whole.
        for text in [
            format!("{of_context}\nanother line"),
            format!("{of_context} note=moved"),
            of_context.replace("tool=context ", "tool=context  "),
            of_context.replace("tool=context ", "tool=contexts "),
        ] {
            assert_eq!(ScopeLine::parse_context(&text), None, "{text}");
        }
    }

    /// Without an id the line of `context` names no scope, and it still ends
    /// the text, so that no stored line stands there.
    #[test]
    fn a_context_line_is_written_without_an_id_too() {
        let line = ScopeLine::default().render_for_context();
        assert_eq!(line, format!("{PREFIX}tool=context"));
        assert_eq!(ScopeLine::parse_context(&line), None);
        let mut text = format!("[TIME] now\n\n{line}");
        append_before_scope_line(&mut text, "\n[VERSION] an update");
        assert_eq!(text, format!("[TIME] now\n[VERSION] an update\n\n{line}"));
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
            progress: None,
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
                progress: None,
            })
        );
    }

    /// The run identity is one word of the line (no space is written in it)
    /// and is read back as it was given, spaces in the agent's name
    /// included. A `progress` word that is not a run identity is left out
    /// and the line's ids are still read; a word that is no `key=value` at
    /// all still makes the line no scope line.
    #[test]
    fn the_run_identity_is_read_back_and_a_bad_one_is_left_out() {
        let progress = json!({"session": "s-0a1b2c3d", "agent": {"id": "claude-code:0a1b2c3d", "name": "Claude Code 0a1b", "runtime": "mcp"}});
        let scope = ScopeLine {
            workspace_id: Some(WORKSPACE.to_string()),
            progress: Some(progress.clone()),
            ..Default::default()
        };
        let line = scope.render().expect("a line");
        assert!(!line.contains("Code 0a1b"), "{line}");
        assert_eq!(ScopeLine::parse(&line), Some(scope));
        assert_eq!(
            ScopeLine::parse(&line).unwrap().to_value()["run_progress"],
            progress
        );
        // A `progress` word that is not a run identity is left out; the ids
        // of the line are still read.
        for bad in [
            "progress={\"session\":\"s-1\"}",
            "progress=[1]",
            "progress=not-json",
        ] {
            let text = format!("{PREFIX}workspace_id={WORKSPACE} {bad}");
            let read = ScopeLine::parse(&text).unwrap_or_else(|| panic!("{bad}"));
            assert_eq!(read.workspace_id.as_deref(), Some(WORKSPACE), "{bad}");
            assert_eq!(read.progress, None, "{bad}");
        }
        // A word that is no `key=value` at all still makes no line.
        let split = format!(
            "{PREFIX}workspace_id={WORKSPACE} progress={{\"session\":\"has space\",\"agent\":{{}}}}"
        );
        assert_eq!(ScopeLine::parse(&split), None);
    }

    /// A `progress` value is refused by its length as written, before it is
    /// read: white space between its JSON tokens can make it long however
    /// short its content is. The ids of the line are still read.
    #[test]
    fn a_progress_value_longer_than_its_bound_is_refused_before_it_is_read() {
        let padded = format!(
            "{{\"session\":\"s-1\",{}\"agent\":{{}}}}",
            "\t".repeat(MAX_PROGRESS_BYTES)
        );
        assert!(serde_json::from_str::<Value>(&padded).is_ok());
        let text = format!("{PREFIX}workspace_id={WORKSPACE} progress={padded}");
        let read = ScopeLine::parse(&text).expect("the ids are read");
        assert_eq!(read.workspace_id.as_deref(), Some(WORKSPACE));
        assert_eq!(read.progress, None);
        // Within the bound the same value is read.
        let short = "{\"session\":\"s-1\",\t\"agent\":{}}";
        let text = format!("{PREFIX}workspace_id={WORKSPACE} progress={short}");
        assert!(ScopeLine::parse(&text).is_some_and(|line| line.progress.is_some()));
    }

    /// `init` never writes a line its own hooks refuse: the bound applies to
    /// the `progress` word as written (each space is six bytes there), and
    /// an identity that does not fit is left out while the ids are written.
    /// The cases: a client whose self-reported name is mostly spaces, and a
    /// `run_progress` the API sent when live progress is off on the machine
    /// (any object, of any size).
    #[test]
    fn a_written_line_is_always_read_back_whatever_the_identity() {
        let spaced = format!("a{}b", " ".repeat(62));
        let mostly_spaces = json!({"session": "s-0a1b2c3d", "agent": {
            "id": format!("{spaced}:0a1b2c3d"), "name": format!("{spaced} 0a1b"),
            "runtime": "mcp", "client": spaced}});
        let from_the_api = [
            json!({"enabled": false}),
            json!({"session": "s-1", "agent": {"name": "x".repeat(2 * MAX_PROGRESS_BYTES)}}),
            json!({"session": "s-1", "agent": {"name": " ".repeat(400)}}),
        ];
        for progress in std::iter::once(mostly_spaces).chain(from_the_api) {
            let scope = ScopeLine {
                workspace_id: Some(WORKSPACE.to_string()),
                project_id: Some(PROJECT.to_string()),
                progress: Some(progress.clone()),
                ..Default::default()
            };
            let line = scope.render().expect("a line");
            let read = ScopeLine::parse(&line).unwrap_or_else(|| panic!("refused: {line}"));
            assert_eq!(read.workspace_id.as_deref(), Some(WORKSPACE), "{line}");
            assert_eq!(read.project_id.as_deref(), Some(PROJECT), "{line}");
            match line.split_once(" progress=") {
                Some((_, word)) => {
                    assert!(word.len() <= MAX_PROGRESS_BYTES, "{} bytes", word.len());
                    assert_eq!(read.progress.as_ref(), Some(&progress));
                }
                None => assert_eq!(read.progress, None),
            }
        }
    }
}
