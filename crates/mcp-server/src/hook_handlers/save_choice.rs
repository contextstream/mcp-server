//! "Don't save this conversation", as the hooks hold to it.
//!
//! A person says it to their agent, which passes it to ContextStream's
//! `context` (`save_exchange`). The API then keeps it for the session id the
//! tool was called with. The hooks know the conversation by the editor's id
//! alone, and send what is said in it without asking anybody. So the hook that
//! sees the finished call notes the word here, by the editor's id
//! ([`note_call`]), and every hook asks before it saves anything said
//! ([`super::common::saves`], [`may_be_copied_whole`]). The next prompt hook
//! tells the API under the editor's id too, and takes over what the API
//! answers about the conversation ([`answered`]): the person may have said it
//! in another client.
//!
//! "Don't save" holds before every setting, "save" only takes it back: a hook
//! that the settings keep from saving does not begin to. A word has no end by
//! age, because a conversation can be taken up again weeks later. Nothing is
//! written for a conversation nobody said anything about.
//!
//! State: `~/.contextstream/save-choices.json`, which holds digests of the
//! editor's ids and no word of a conversation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::common::{host_session_key, parse_hook_bool};
use super::durable_capture::{readable_entries, sha256_hex, state_dir, with_locked_json_within};

/// Conversations remembered at once. Past this the ones spoken of longest ago
/// give way here; the API keeps every word.
const MAX_CONVERSATIONS: usize = 512;

/// How long a hook waits for another one that writes to the file.
const LOCK_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Serialize, Deserialize)]
struct Choices {
    /// By the digest of the editor's id for the conversation.
    #[serde(default, deserialize_with = "readable_entries")]
    conversations: BTreeMap<String, Choice>,
}

impl Choices {
    fn put(&mut self, conversation: String, choice: Choice) {
        self.conversations.insert(conversation, choice);
        while self.conversations.len() > MAX_CONVERSATIONS {
            let oldest = self
                .conversations
                .iter()
                .min_by_key(|(_, choice)| choice.at_unix_ms)
                .map(|(conversation, _)| conversation.clone());
            oldest.map(|conversation| self.conversations.remove(&conversation));
        }
    }
}

/// What the person said last about saving a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Choice {
    save: bool,
    /// The API keeps it for the editor's id, or is where it was learned.
    #[serde(default)]
    told: bool,
    /// Something was said while the conversation was not saved.
    #[serde(default)]
    unsaved_part: bool,
    at_unix_ms: i64,
}

impl Choice {
    /// The word, where the API has not kept it for the editor's id yet.
    pub(crate) fn to_tell(&self) -> Option<bool> {
        (!self.told).then_some(self.save)
    }
}

fn state_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("save-choices.json"))
}

fn now_unix_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The conversation a hook's `input` is about. Windsurf calls it a trajectory.
fn conversation(input: &Value) -> Option<String> {
    host_session_key(input)
        .or_else(|| {
            let id = input.get("trajectory_id")?.as_str()?.trim();
            (!id.is_empty()).then(|| id.to_string())
        })
        .map(|id| sha256_hex(id.as_bytes()))
}

/// What was said about saving the conversation of `input`, if anything.
pub(crate) fn said(input: &Value) -> Option<Choice> {
    said_at(&state_path()?, input)
}

fn said_at(path: &Path, input: &Value) -> Option<Choice> {
    let mut choices: Choices = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    choices.conversations.remove(&conversation(input)?)
}

/// Whether the person said not to save the conversation of `input`.
pub(crate) fn is_not_saved(input: &Value) -> bool {
    said(input).is_some_and(|choice| !choice.save)
}

/// Whether the person's word lets a copy of the whole conversation be saved.
/// Not where something was said while it was not saved, though it is by now.
pub(crate) fn may_be_copied_whole(input: &Value) -> bool {
    said(input).is_none_or(|choice| choice.save && !choice.unsaved_part)
}

/// A tool call ended. What the person said with it about saving the
/// conversation holds from here on: "don't save" whatever became of the call,
/// "save" unless the call failed, as its agent then tells the person that
/// nothing changed.
pub(crate) fn note_call(input: &Value, tool_name: &str, tool_input: &Value, failed: bool) {
    let Some(save) = word_of(tool_name, tool_input).filter(|save| !(*save && failed)) else {
        return;
    };
    if let Some(path) = state_path() {
        // Before the word is kept: no upload may go by it with what was done
        // until now.
        if save && is_not_saved(input) {
            super::hook_rules::saved_again(input);
        }
        note_at(&path, input, save, now_unix_ms());
    }
}

/// What a call of `context` says about saving the conversation.
fn word_of(tool_name: &str, tool_input: &Value) -> Option<bool> {
    if !is_context(tool_name) {
        return None;
    }
    // One of Cursor's two events after a call has the arguments as text.
    let parsed: Option<Value> = tool_input
        .as_str()
        .and_then(|arguments| serde_json::from_str(arguments).ok());
    let word = parsed.as_ref().unwrap_or(tool_input).get("save_exchange")?;
    word.as_bool().or_else(|| parse_hook_bool(word.as_str()?))
}

/// ContextStream's `context` under each name an editor has for it
/// (`mcp__contextstream__context`, `MCP:context`, `context`). No other
/// server's tool takes a `save_exchange`.
fn is_context(tool_name: &str) -> bool {
    tool_name
        .trim()
        .to_ascii_lowercase()
        .strip_suffix("context")
        .is_some_and(|server| !server.ends_with(|last: char| last.is_ascii_alphanumeric()))
}

fn note_at(path: &Path, input: &Value, save: bool, now: i64) {
    // An agent may repeat the word with every call.
    if said_at(path, input).is_some_and(|choice| choice.save == save) {
        return;
    }
    let Some(conversation) = conversation(input) else {
        return;
    };
    let _ = with_locked_json_within(path, LOCK_WAIT, |choices: &mut Choices| {
        let before = choices.conversations.get(&conversation);
        if before.is_some_and(|before| before.save == save) {
            return;
        }
        let unsaved_part = !save || before.is_some_and(|before| before.unsaved_part);
        choices.put(
            conversation,
            Choice {
                save,
                told: false,
                unsaved_part,
                at_unix_ms: now,
            },
        );
    });
}

/// What the API answered a prompt hook about saving the conversation of
/// `input` (`saving`), when `asked_with` was all the hook knew of it.
pub(crate) fn answered(input: &Value, asked_with: Option<&Choice>, saving: &Value) {
    if let Some(path) = state_path() {
        let now = now_unix_ms();
        // As in [`note_call`]: the word was taken back in another client.
        if asked_with.is_some_and(|known| !known.save)
            && after_answer(asked_with, saving, now).is_some_and(|choice| choice.save)
        {
            super::hook_rules::saved_again(input);
        }
        answered_at(&path, input, asked_with, saving, now);
    }
}

fn answered_at(path: &Path, input: &Value, asked_with: Option<&Choice>, saving: &Value, now: i64) {
    let (Some(conversation), Some(choice)) =
        (conversation(input), after_answer(asked_with, saving, now))
    else {
        return;
    };
    let _ = with_locked_json_within(path, LOCK_WAIT, |choices: &mut Choices| {
        // Something was said while the API was asked: that holds.
        if choices.conversations.get(&conversation) == asked_with {
            choices.put(conversation, choice);
        }
    });
}

/// What to note after the API's answer; `None` where it changes nothing.
fn after_answer(asked_with: Option<&Choice>, saving: &Value, now: i64) -> Option<Choice> {
    let save = saving.get("choice")?.as_bool()?;
    // A word that could not be kept goes out again with the next prompt.
    if !saving.get("kept")?.as_bool()? {
        return None;
    }
    match asked_with {
        Some(known) if known.save == save => (!known.told).then(|| Choice {
            told: true,
            ..known.clone()
        }),
        Some(known) if !known.told => None,
        // "Save" takes nothing back where nothing was said.
        None if save => None,
        known => Some(Choice {
            save,
            told: true,
            unsaved_part: !save || known.is_some_and(|known| known.unsaved_part),
            at_unix_ms: now,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save-choices.json");
        (dir, path)
    }

    fn talk(id: &str) -> Value {
        json!({ "session_id": id })
    }

    fn choice(save: bool, told: bool, unsaved_part: bool, at_unix_ms: i64) -> Choice {
        Choice {
            save,
            told,
            unsaved_part,
            at_unix_ms,
        }
    }

    #[test]
    fn a_word_is_read_from_a_call_of_context_as_each_editor_gives_it() {
        for (tool, given, word) in [
            (
                "mcp__contextstream__context",
                json!({"save_exchange": false}),
                Some(false),
            ),
            (
                "mcp__claude_ai_ContextStream__context",
                json!({"save_exchange": true}),
                Some(true),
            ),
            ("MCP:context", json!({"save_exchange": false}), Some(false)),
            ("context", json!({"save_exchange": "false"}), Some(false)),
            (
                "context",
                json!(r#"{"user_message": "Hi", "save_exchange": false}"#),
                Some(false),
            ),
            // Nothing said about it, or not by this tool.
            ("context", json!({"user_message": "Hi"}), None),
            ("context", json!({"save_exchange": null}), None),
            ("context", json!("save_exchange"), None),
            (
                "mcp__contextstream__init",
                json!({"save_exchange": false}),
                None,
            ),
            ("showcontext", json!({"save_exchange": false}), None),
            ("Bash", json!({"command": "save_exchange=false"}), None),
        ] {
            assert_eq!(word_of(tool, &given), word, "{tool} {given}");
        }
    }

    #[test]
    fn a_word_holds_for_its_conversation_until_the_other_is_said() {
        let (_dir, path) = file();
        let (ours, other) = (talk("ours"), talk("other"));
        assert_eq!(said_at(&path, &ours), None);

        note_at(&path, &ours, false, 1);
        assert_eq!(said_at(&path, &ours), Some(choice(false, false, true, 1)));
        assert_eq!(said_at(&path, &other), None);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("ours"), "{text}");

        // The same word again leaves it as it is, and the file unwritten.
        std::fs::write(&path, text.replace("\"told\":false", "\"told\":true")).unwrap();
        note_at(&path, &ours, false, 2);
        assert_eq!(said_at(&path, &ours), Some(choice(false, true, true, 1)));

        // Saved again, it still has a part that was not.
        note_at(&path, &ours, true, 3);
        assert_eq!(said_at(&path, &ours), Some(choice(true, false, true, 3)));
        // "Save" alone says nothing of an unsaved part.
        note_at(&path, &other, true, 4);
        assert_eq!(said_at(&path, &other), Some(choice(true, false, false, 4)));
    }

    #[test]
    fn a_conversation_goes_by_its_editors_own_id() {
        let (_dir, path) = file();
        note_at(&path, &json!({"conversation_id": "c"}), false, 1);
        note_at(&path, &json!({"trajectory_id": "t"}), false, 1);
        // Without an id there is nothing to note it for.
        note_at(&path, &json!({"cwd": "/shop"}), false, 1);
        for id in ["conversation_id", "trajectory_id"] {
            assert!(said_at(&path, &json!({ id: id[..1].to_string() })).is_some());
        }
        assert_eq!(said_at(&path, &json!({"cwd": "/shop"})), None);
        let kept: Choices = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(kept.conversations.len(), 2);
    }

    #[test]
    fn the_conversations_spoken_of_longest_ago_give_way() {
        let mut choices = Choices::default();
        for at in 0..MAX_CONVERSATIONS as i64 + 3 {
            // The digests' order is not the order they came in.
            let key = sha256_hex(at.to_string().as_bytes());
            choices.put(key, choice(false, true, true, at));
        }
        let mut kept: Vec<i64> = choices
            .conversations
            .values()
            .map(|choice| choice.at_unix_ms)
            .collect();
        kept.sort_unstable();
        assert_eq!(kept.len(), MAX_CONVERSATIONS);
        assert_eq!(kept[0], 3);
    }

    #[test]
    fn an_entry_that_cannot_be_read_costs_no_other() {
        let (_dir, path) = file();
        note_at(&path, &talk("ours"), false, 1);
        let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        file["conversations"]["broken"] = json!("no");
        std::fs::write(&path, file.to_string()).unwrap();
        assert!(said_at(&path, &talk("ours")).is_some());
    }

    #[test]
    fn the_api_is_told_until_it_keeps_the_word() {
        let (_dir, path) = file();
        let ours = talk("ours");
        note_at(&path, &ours, false, 1);
        let asked_with = said_at(&path, &ours);
        assert_eq!(asked_with.as_ref().unwrap().to_tell(), Some(false));
        for (saving, told) in [
            // An API that keeps no choices answers nothing about them.
            (Value::Null, false),
            (json!({"choice": false, "kept": false}), false),
            (json!({"choice": true, "kept": true}), false),
            (json!({"choice": false, "kept": true}), true),
        ] {
            answered_at(&path, &ours, asked_with.as_ref(), &saving, 2);
            assert_eq!(
                said_at(&path, &ours),
                Some(choice(false, told, true, 1)),
                "{saving}"
            );
        }
        assert_eq!(said_at(&path, &ours).unwrap().to_tell(), None);
    }

    #[test]
    fn a_word_said_in_another_client_is_taken_over() {
        let (_dir, path) = file();
        let ours = talk("ours");
        let kept = |save: bool| json!({"choice": save, "kept": true});

        // "Save" where nothing was said changes nothing.
        answered_at(&path, &ours, None, &kept(true), 1);
        assert!(!path.exists());
        for (save, at) in [(false, 2), (true, 3)] {
            let asked_with = said_at(&path, &ours);
            answered_at(&path, &ours, asked_with.as_ref(), &kept(save), at);
            assert_eq!(said_at(&path, &ours), Some(choice(save, true, true, at)));
        }
    }

    #[test]
    fn a_word_said_while_the_api_was_asked_holds() {
        let (_dir, path) = file();
        let ours = talk("ours");
        note_at(&path, &ours, false, 1);
        for (asked_with, save) in [(None, false), (said_at(&path, &ours), false)] {
            note_at(&path, &ours, true, 2);
            answered_at(
                &path,
                &ours,
                asked_with.as_ref(),
                &json!({"choice": save, "kept": true}),
                3,
            );
            assert_eq!(said_at(&path, &ours), Some(choice(true, false, true, 2)));
        }
    }
}
