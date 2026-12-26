//! What people said about saving their conversations, as far as this process
//! heard it.
//!
//! "Save this conversation" and "do not save it" are said of one conversation:
//! the one whose session id `context` was called with. The API keeps the word
//! for that id, and every client of the conversation hears it from there. But
//! one process can serve several conversations (an editor with more than one
//! chat), and one conversation can go by several ids (an agent leaves the id
//! out, or gets a new one after a compaction). So the two words count
//! differently here:
//!
//! - "Save" counts for the conversation it was said of and for no other.
//! - "Do not save" also counts for the other calls of this process, which may
//!   belong to the same conversation, until an `init` names another session.
//!
//! What the API has not confirmed is said again with the next call.

use mcp_client::SaveChoice;
use mcp_types::api::Saving;
use serde::{Deserialize, Serialize};

/// The most conversations something is remembered of.
const MOST: usize = 32;

/// What is known about saving the conversation of a call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Known {
    /// Nothing was said here. The settings decide, or what the API keeps.
    #[default]
    Nothing,
    /// It was said of this conversation. `kept`: the API has it under the id
    /// of the call.
    Said { save: bool, kept: bool },
    /// "Do not save" was said of another conversation of this process, which
    /// may be this one under another id.
    NotWithAnother,
}

impl Known {
    /// Whether the conversation is to be saved. `None`: the settings decide.
    pub fn save(self) -> Option<bool> {
        match self {
            Self::Nothing => None,
            Self::Said { save, .. } => Some(save),
            Self::NotWithAnother => Some(false),
        }
    }

    /// What a request of the conversation says about it. The API is not told
    /// of a conversation that somebody else may have: it would keep that.
    pub fn for_request(self) -> SaveChoice {
        SaveChoice {
            save: self.save(),
            tell: matches!(self, Self::Said { kept: false, .. }),
        }
    }
}

/// The conversation of a call: the id it goes by, and the ids that are the
/// session's own, which all name the same one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Call<'a> {
    pub id: &'a str,
    /// The call named the session. One that does not may belong to any.
    pub named: bool,
    pub own: &'a [&'a str],
}

impl Call<'_> {
    fn is_own(&self, id: &str) -> bool {
        id.is_empty() || self.own.contains(&id)
    }

    fn is_of(&self, said: &Said) -> bool {
        said.session == self.id || (self.is_own(self.id) && self.is_own(&said.session))
    }
}

/// The words, the newest last.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SaveChoices(Vec<Said>);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Said {
    session: String,
    save: bool,
    kept: bool,
    /// An `init` has named another session since: the word is about its own
    /// conversation alone.
    apart: bool,
}

impl SaveChoices {
    pub(crate) fn known(&self, call: Call<'_>) -> Known {
        let of_this = self.0.iter().rposition(|said| call.is_of(said));
        let not_another = self
            .0
            .iter()
            .rposition(|said| !said.save && !said.apart && !call.is_of(said));
        match (of_this.map(|at| (at, &self.0[at])), not_another) {
            // It was said of this conversation to save it, and later of some
            // conversation not to: a call without an id may belong to that.
            (Some((at, said)), Some(later)) if said.save && !call.named && later > at => {
                Known::NotWithAnother
            }
            (Some((_, said)), _) => Known::Said {
                save: said.save,
                kept: said.kept && said.session == call.id,
            },
            (None, Some(_)) if call.is_own(call.id) => Known::Said {
                save: false,
                kept: false,
            },
            (None, Some(_)) => Known::NotWithAnother,
            (None, None) => Known::Nothing,
        }
    }

    /// The person says it of the conversation `id` now.
    pub(crate) fn say(&mut self, id: &str, save: bool) {
        self.0.retain(|said| said.session != id);
        if self.0.len() >= MOST {
            self.forget_one();
        }
        self.0.push(Said {
            session: id.to_string(),
            save,
            ..Said::default()
        });
    }

    /// The API answered a call that went out knowing `asked`. `by_settings` is
    /// what holds where nothing was said: hearing that again is no news.
    pub(crate) fn answered(
        &mut self,
        call: Call<'_>,
        asked: Known,
        saving: Saving,
        by_settings: bool,
    ) {
        // Something else was said while the call ran.
        if self.known(call).save() != asked.save() {
            return;
        }
        if asked == Known::Nothing && saving.choice == by_settings {
            return;
        }
        let known = self.0.iter_mut().find(|said| said.session == call.id);
        match known {
            Some(said) if said.save == saving.choice => said.kept = saving.kept,
            _ => {
                self.say(call.id, saving.choice);
                if let Some(said) = self.0.last_mut() {
                    said.kept = saving.kept;
                }
            }
        }
    }

    /// The conversation of `call` goes on under the id `now`.
    pub(crate) fn goes_on_as(&mut self, call: Call<'_>, now: &str) {
        if let Known::Said { save, kept: false } = self.known(call) {
            self.say(now, save);
        }
    }

    /// Another conversation begins, by an id of its own.
    pub(crate) fn another_begins(&mut self) {
        for said in &mut self.0 {
            said.apart = true;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Makes room: the API answers with what it keeps when it is asked again,
    /// and a "do not save" is the last to go.
    fn forget_one(&mut self) {
        let kept = |save: bool| {
            self.0
                .iter()
                .position(|said| said.kept && said.save == save)
        };
        let one = kept(true).or_else(|| kept(false)).unwrap_or(0);
        self.0.remove(one);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &[&str] = &["ours"];

    /// A call that names the session `id`; an empty one names none.
    fn call(id: &str) -> Call<'_> {
        Call {
            id: if id.is_empty() { "ours" } else { id },
            named: !id.is_empty(),
            own: OWN,
        }
    }

    fn said(save: bool, kept: bool) -> Known {
        Known::Said { save, kept }
    }

    fn saving(choice: bool, kept: bool) -> Saving {
        Saving { choice, kept }
    }

    #[test]
    fn a_save_counts_for_its_own_conversation_and_no_other() {
        let mut choices = SaveChoices::default();
        assert_eq!(choices.known(call("first")), Known::Nothing);

        choices.say("first", true);

        assert_eq!(choices.known(call("first")), said(true, false));
        assert_eq!(choices.known(call("second")), Known::Nothing);
        assert_eq!(choices.known(call("")), Known::Nothing);
    }

    #[test]
    fn a_do_not_save_counts_for_every_call_that_may_belong_to_it() {
        let mut choices = SaveChoices::default();
        choices.say("first", false);

        assert_eq!(choices.known(call("first")), said(false, false));
        // The session's own id: it is most likely the same conversation.
        assert_eq!(choices.known(call("")), said(false, false));
        assert_eq!(choices.known(call("ours")), said(false, false));
        // A named one may be somebody else's. The API is not told of it.
        let second = choices.known(call("second"));
        assert_eq!(second, Known::NotWithAnother);
        assert_eq!(
            second.for_request(),
            SaveChoice {
                save: Some(false),
                tell: false
            }
        );

        // Its person says so: that one is saved, and the first still is not.
        choices.say("second", true);
        assert_eq!(choices.known(call("second")), said(true, false));
        assert_eq!(choices.known(call("first")), said(false, false));
        assert_eq!(choices.known(call("third")), Known::NotWithAnother);
    }

    #[test]
    fn a_call_without_an_id_follows_a_later_do_not_save() {
        let mut choices = SaveChoices::default();
        choices.say("ours", true);
        assert_eq!(choices.known(call("")), said(true, false));

        choices.say("another", false);

        // It may be of either conversation, and the API is told of neither.
        assert_eq!(choices.known(call("")), Known::NotWithAnother);
        // One that names its session is of that one.
        assert_eq!(choices.known(call("ours")), said(true, false));

        choices.say("ours", true);
        assert_eq!(choices.known(call("")), said(true, false));
    }

    #[test]
    fn an_init_of_another_session_leaves_the_word_with_its_own() {
        let mut choices = SaveChoices::default();
        choices.say("ours", false);
        choices.say("first", false);

        choices.another_begins();

        assert_eq!(choices.known(call("first")), said(false, false));
        assert_eq!(choices.known(call("ours")), said(false, false));
        assert_eq!(choices.known(call("new")), Known::Nothing);
    }

    #[test]
    fn a_conversation_goes_on_under_another_of_its_ids() {
        let own = |id| Call {
            id,
            named: true,
            own: &["ours", "theirs"],
        };
        for save in [true, false] {
            let mut choices = SaveChoices::default();
            choices.say("theirs", !save);
            choices.say("ours", save);
            choices.goes_on_as(own("theirs"), "theirs");
            // Now it is the only one of its own.
            let only = Call {
                id: "theirs",
                named: true,
                own: &["theirs"],
            };
            assert_eq!(choices.known(only), said(save, false));
        }
    }

    #[test]
    fn what_the_api_has_not_confirmed_is_said_again() {
        let mut choices = SaveChoices::default();
        choices.say("first", false);
        let asked = choices.known(call("first"));
        assert!(asked.for_request().tell);

        choices.answered(call("first"), asked, saving(false, false), true);
        assert!(choices.known(call("first")).for_request().tell);

        choices.answered(call("first"), asked, saving(false, true), true);
        let kept = choices.known(call("first"));
        assert_eq!(kept, said(false, true));
        assert!(!kept.for_request().tell);

        // The session's own id hears it with its next call.
        let own = choices.known(call(""));
        assert!(own.for_request().tell);
        choices.answered(call(""), own, saving(false, true), true);
        assert_eq!(choices.known(call("")), said(false, true));

        // Said again, it is told again.
        choices.say("first", false);
        assert!(choices.known(call("first")).for_request().tell);
    }

    #[test]
    fn the_api_brings_what_was_said_elsewhere() {
        for by_settings in [true, false] {
            for choice in [true, false] {
                let mut choices = SaveChoices::default();
                choices.answered(
                    call("first"),
                    Known::Nothing,
                    saving(choice, true),
                    by_settings,
                );
                let known = choices.known(call("first"));
                if choice == by_settings {
                    assert_eq!(known, Known::Nothing, "what the settings say already");
                } else {
                    assert_eq!(known, said(choice, true));
                }
            }
        }

        // Another client took the word back since.
        let mut choices = SaveChoices::default();
        choices.say("first", false);
        let told = choices.known(call("first"));
        choices.answered(call("first"), told, saving(false, true), true);
        let kept = choices.known(call("first"));
        choices.answered(call("first"), kept, saving(true, true), true);
        assert_eq!(choices.known(call("first")), said(true, true));
    }

    #[test]
    fn the_answer_to_an_older_call_undoes_nothing() {
        let mut choices = SaveChoices::default();
        choices.say("first", true);
        let asked = choices.known(call("first"));
        choices.say("first", false);

        choices.answered(call("first"), asked, saving(true, true), false);

        assert_eq!(choices.known(call("first")), said(false, false));
    }

    #[test]
    fn room_is_made_with_what_the_api_keeps() {
        let mut choices = SaveChoices::default();
        let ids: Vec<String> = (0..MOST).map(|n| format!("session-{n}")).collect();
        for (n, id) in ids.iter().enumerate() {
            choices.say(id, n == 2);
            let asked = choices.known(call(id));
            // The first is the only one the API does not have.
            choices.answered(call(id), asked, saving(n == 2, n > 0), true);
        }

        // The one to be saved goes first, then the oldest the API has.
        choices.say("one-more", false);
        choices.say("and-another", false);

        assert_eq!(choices.0.len(), MOST);
        let left = |id: &str| choices.0.iter().any(|said| said.session == id);
        assert!(!left(&ids[2]) && !left(&ids[1]));
        assert!(left(&ids[0]) && left(&ids[3]) && left("one-more"));
    }
}
