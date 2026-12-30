//! What a person does for their agent on the Agent Hub, carried out here: a
//! stop, a pause, what they write to it, and what wakes one that rests.
//!
//! **An order is a state, not an event.** The API answers a question of the
//! session's own hooks (the prompt hook's, and the background poll's every
//! 35 s) with all that is open for the agent. `orders: []` says that nothing
//! holds it, and no `orders` at all says nothing. What holds is kept in the
//! session's state file ([`Ordered`]).
//!
//! **A stop is carried out at the next tool call** ([`refusal`]), ahead of
//! every other rule of the tool hook:
//! - Claude Code: the call is refused with what the person said, so that the
//!   agent says where it stands and ends its reply by itself. If it calls a
//!   tool again all the same, its turn is ended. A subagent's call ends the
//!   subagent.
//! - Codex: each call is refused with what the person said. Its hooks cannot
//!   end a turn.
//! - Every refusal first asks the API whether the order still holds, so an old
//!   state never holds an agent that its person let go. Without an answer the
//!   order holds: the person said stop.
//!
//! **Typing ends it.** A prompt the person types where the agent runs ends
//! what was ordered before it, at once and without the network. A prompt that
//! the client gives itself does not ([`is_typed`]): a background task's end,
//! another session's message, a prompt on a schedule.
//!
//! **No hook says what a person wrote.** An agent takes what a hook prints for
//! nobody's words, and may well leave them be. The hooks say that there is
//! something to read (`read`), and the words come from ContextStream's own
//! tool, which is signed in (`coordination`, action `queue`). An agent at work
//! is told once, by the waiter between two steps or with its next tool call
//! ([`polled`]), whichever comes first. What it did not read by the end of its
//! reply it is told once more, by the waiter if it may be woken, and else with
//! the next prompt ([`to_read`]).
//!
//! **The waiter** ([`wait`]): Claude Code lets a hook that runs in the
//! background speak to a session, and wake one that rests. Such a hook starts
//! with each prompt, one stays per session, and it holds one line to the API
//! open. Where the person did not choose that their idle agents may be woken,
//! it ends with the reply. It waits only beside a session that somebody sits at
//! in a terminal ([`is_attended`]). While a question of the session stands open
//! on the hub (`super::asks`), it holds back: what its person writes then is
//! the answer.
//!
//! `CONTEXTSTREAM_MID_RUN_NOTICES=0` turns all of it off, and
//! `CONTEXTSTREAM_WAKE_IDLE=false` the waking alone.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::answer::RECORD_LOCK_WAIT;
use super::common;
use super::durable_capture::sha256_hex;
use super::mid_run_notices::{self as notices, MidRunSessionState, ResolvedHookScope, Writer};
use super::run_progress::Actor;
use super::{asks, HookOutput};

/// Hook name of the waiter, which Claude Code starts in the background with
/// each prompt.
pub const WAIT_HOOK: &str = "wait-for-orders";

/// How long a stop or a pause holds, as the API has it.
const HOLDS_FOR_MS: u64 = 12 * 60 * 60 * 1000;
/// Calls that come this soon after the first refused one were made together
/// with it: the agent has not read the refusal yet.
const SAME_BREATH_MS: u64 = 5_000;
/// How long a tool hook waits for the API to say whether an order holds.
const ASK_TIMEOUT: Duration = Duration::from_millis(1_500);
/// How long a prompt waits for the session's state while another process holds
/// it, with a client whose hooks have no limit of their own for that.
const PROMPT_WAIT: Duration = Duration::from_millis(500);
/// Prompts on a schedule remembered per session.
const MAX_SCHEDULED: usize = 32;
/// Ids remembered of what a session was told of.
const MAX_TOLD_OF: usize = 64;

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// One thing the agent is to do, as the API says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Order {
    id: String,
    #[serde(rename = "do")]
    does: Does,
    /// For the agent.
    say: String,
    /// For the person who sits where the agent runs.
    #[serde(default)]
    note: String,
    /// Something to read that an agent at work is told of as well. An older API
    /// does not say so: its own answers hold the words.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    soon: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Does {
    Stop,
    Pause,
    GoOn,
    /// Read what a person wrote to it.
    Read,
    /// Read which card a person took off it. One that rests has nothing to put
    /// down: its next prompt says it.
    PutDown,
}

impl Order {
    fn holds(&self) -> bool {
        matches!(self.does, Does::Stop | Does::Pause)
    }

    /// Something to read, for now.
    fn is_for_now(&self) -> bool {
        matches!(self.does, Does::Read | Does::PutDown) && self.soon
    }

    /// The orders in `data`, an answer of the API: `None` when it says nothing
    /// about them. One that this version does not know is left out, and so is
    /// one whose id is no id (it becomes part of an address).
    pub(crate) fn all_in(data: &Value) -> Option<Vec<Self>> {
        let orders = data.get("orders")?.as_array()?;
        let known = orders
            .iter()
            .filter_map(|order| serde_json::from_value::<Self>(order.clone()).ok())
            .filter(|order| Uuid::parse_str(&order.id).is_ok());
        Some(known.collect())
    }
}

/// A stop or a pause that holds the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Held {
    #[serde(flatten)]
    order: Order,
    /// When the hooks first heard of it.
    heard_ms: u64,
    /// When a call of this reply was first refused for it.
    #[serde(default, skip_serializing_if = "is_zero")]
    refused_ms: u64,
}

/// The waiter that sits for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Sitting {
    /// The client's process that started it.
    client: u32,
    since_ms: u64,
}

/// What the session's hooks know of its orders: a part of its state file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Ordered {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    holds: Vec<Held>,
    /// When its person last typed to it.
    #[serde(default, skip_serializing_if = "is_zero")]
    typed_ms: u64,
    /// When its prompt hook was last heard, whoever the prompt came from. A
    /// session whose prompt hook was never heard could not be told that its
    /// person typed, so it is never held.
    #[serde(default, skip_serializing_if = "is_zero")]
    prompted_ms: u64,
    /// When a question of it was last answered from the hub.
    #[serde(default, skip_serializing_if = "is_zero")]
    answered_ms: u64,
    /// Since when it rests. Zero while a reply runs.
    #[serde(default, skip_serializing_if = "is_zero")]
    rests_ms: u64,
    /// When its client ended it.
    #[serde(default, skip_serializing_if = "is_zero")]
    ended_ms: u64,
    /// The prompts it gives itself on a schedule, by fingerprint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scheduled: Vec<String>,
    /// The API has no line for it: no waiter asks again before then.
    #[serde(default, skip_serializing_if = "is_zero")]
    no_line_until_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiter: Option<Sitting>,
    /// A waiter that sits since before then gives way to a new one.
    #[serde(default, skip_serializing_if = "is_zero")]
    next_waiter_ms: u64,
    /// What it was woken for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    woken_for: Vec<String>,
    /// What it was told of while it worked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    told_at_work: Vec<String>,
}

impl Ordered {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the reply or the session ended after `then`.
    pub(super) fn is_over_since(&self, then: u64) -> bool {
        self.rests_ms.max(self.ended_ms) > then
    }

    /// Whether the session went on after `then`, or ended.
    pub(super) fn went_on_since(&self, then: u64) -> bool {
        self.is_over_since(then) || self.prompted_ms.max(self.answered_ms) > then
    }

    /// The client gets the answer to a question of it.
    pub(super) fn is_answered(&mut self) {
        self.answered_ms = notices::now_unix_ms();
    }

    /// The agent gets what `id` says, and no waiter says it again.
    pub(super) fn woke_for(&mut self, id: &str) {
        notices::push_bounded(&mut self.woken_for, id.to_owned(), MAX_TOLD_OF);
    }

    /// Whether an agent at work is still to be told of `order`.
    fn is_news_at_work(&self, order: &Order) -> bool {
        let was_told = |ids: &[String]| ids.contains(&order.id);
        order.is_for_now() && !was_told(&self.told_at_work) && !was_told(&self.woken_for)
    }

    fn tells_at_work(&mut self, id: &str) {
        notices::push_bounded(&mut self.told_at_work, id.to_owned(), MAX_TOLD_OF);
    }

    /// What holds the session at `now`.
    fn held(&self, now: u64) -> Option<&Held> {
        let held = self.holds.last()?;
        (now.saturating_sub(held.heard_ms) < HOLDS_FOR_MS).then_some(held)
    }

    /// A prompt: a new reply begins. One that its person typed ends what was
    /// ordered before it.
    fn prompted(&mut self, typed: bool, now: u64) {
        self.prompted_ms = now;
        self.rests_ms = 0;
        self.ended_ms = 0;
        if typed {
            self.typed_ms = now;
            self.holds.clear();
        }
        // The new reply is told first, as the last one was.
        for held in &mut self.holds {
            held.refused_ms = 0;
        }
    }

    /// What the API answered a question asked at `asked`: these and no others
    /// are open. An answer from before the person typed is an old one.
    fn told(&mut self, orders: &[Order], asked: u64, now: u64) {
        if self.typed_ms > asked {
            return;
        }
        let before = std::mem::take(&mut self.holds);
        self.holds = orders
            .iter()
            .filter(|order| order.holds())
            .map(|order| {
                let known = before.iter().find(|held| held.order.id == order.id);
                Held {
                    order: order.clone(),
                    heard_ms: known.map_or(now, |held| held.heard_ms),
                    refused_ms: known.map_or(0, |held| held.refused_ms),
                }
            })
            .collect();
    }

    /// Whether [`Self::told`] would change nothing.
    fn knows(&self, orders: &[Order]) -> bool {
        self.holds
            .iter()
            .map(|held| &held.order)
            .eq(orders.iter().filter(|order| order.holds()))
    }

    /// A call is refused for `id`: how.
    fn refused(&mut self, id: &str, now: u64) -> Refusal {
        let Some(held) = self.holds.iter_mut().find(|held| held.order.id == id) else {
            return Refusal::Again;
        };
        if held.refused_ms == 0 {
            held.refused_ms = now;
            return Refusal::First;
        }
        if now.saturating_sub(held.refused_ms) < SAME_BREATH_MS {
            Refusal::Again
        } else {
            Refusal::EndsTheTurn
        }
    }

    fn let_go(&mut self, id: &str) {
        self.holds.retain(|held| held.order.id != id);
    }

    /// What the hooks tell the API with a question. `has_tools`: the agent has
    /// called ContextStream's own.
    pub(crate) fn says(&self, carries: Option<Carries>, has_tools: bool, now: u64) -> Says {
        Says {
            carries: carries.filter(|_| self.prompted_ms > 0),
            typed_ago_ms: (self.typed_ms > 0).then(|| now.saturating_sub(self.typed_ms)),
            reads_queue: has_tools,
        }
    }
}

/// Whether the agent of a session reads with ContextStream's own tool what
/// people wrote to it. It has called such a tool, and its client is one that
/// this was tried with: only of those the prompts are kept ([`Carries::of`]).
pub(crate) fn reads_queue(entry: &MidRunSessionState) -> bool {
    entry.ordered.prompted_ms > 0 && entry.api_session_id.is_some()
}

/// How a tool call of a session that is held is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// With what the person said, for the agent and for whoever sits there.
    First,
    /// With what the person said, for the agent.
    Again,
    /// The agent was told, and calls a tool all the same.
    EndsTheTurn,
}

/// What the session's client does with a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Carries {
    /// Claude Code: its hooks can end a turn.
    Stop,
    /// Codex: its hooks can refuse a call.
    Refuse,
}

impl Carries {
    /// Only for the two clients it was tried with. Others take the same hooks,
    /// and may run a call that was refused.
    pub(crate) fn of(input: &Value) -> Option<Self> {
        if super::host::named_host().is_some() || super::input_is_cursor(input) {
            return None;
        }
        if super::input_is_codex(input) {
            return Some(Self::Refuse);
        }
        is_claude_code(&std::env::var("AI_AGENT").ok()?).then_some(Self::Stop)
    }

    /// The API's word for it.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Refuse => "refuse",
        }
    }

    pub(crate) fn from_word(word: &str) -> Option<Self> {
        [Self::Stop, Self::Refuse]
            .into_iter()
            .find(|carries| carries.word() == word)
    }
}

/// Claude Code's mark on what it runs itself, its hooks among them:
/// `claude-code_2-1-358_harness`. What its agent runs in a shell is marked
/// `…_agent` and hands that on, also to another client started there.
fn is_claude_code(ai_agent: &str) -> bool {
    ai_agent.starts_with("claude-code") && !ai_agent.ends_with("_agent")
}

/// What a question of the session's own hooks says, so that the API gives it
/// its orders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Says {
    carries: Option<Carries>,
    typed_ago_ms: Option<u64>,
    /// The API leaves out what people wrote, and says that it is there to read.
    reads_queue: bool,
}

impl Says {
    pub(crate) fn add_to(self, body: &mut Map<String, Value>) {
        let Some(carries) = self.carries else {
            return;
        };
        body.insert("carries".into(), json!([carries.word()]));
        if let Some(ago) = self.typed_ago_ms {
            body.insert("typed_ago_ms".into(), json!(ago));
        }
        if self.reads_queue {
            body.insert("reads_queue".into(), json!(true));
        }
    }
}

// ============================================================================
// Prompts
// ============================================================================

/// What a prompt holds that comes from somewhere else than the person's
/// keyboard: a background task's end, a teammate's or another session's
/// message.
const FROM_ELSEWHERE: [&str; 5] = [
    "<task-notification>",
    "<teammate-message",
    "<cross-session-message",
    "<agent-message",
    "SYSTEM NOTIFICATION - NOT USER INPUT",
];

/// Whether the person typed `prompt`, as against one that the client gives the
/// session itself. `scheduled`: the fingerprints of its prompts on a schedule,
/// which reach the hook looking like typed ones.
fn is_typed(prompt: &str, scheduled: &[String]) -> bool {
    if FROM_ELSEWHERE.iter().any(|mark| prompt.contains(mark)) {
        return false;
    }
    // A prompt without a word is a picture: somebody sent it. One that holds
    // nothing but what the client adds is nobody's.
    let nothing_but_reminders =
        !prompt.trim().is_empty() && without_reminders(prompt).trim().is_empty();
    !nothing_but_reminders && !scheduled.contains(&fingerprint(prompt))
}

/// `prompt` without the parts that the client adds to it.
fn without_reminders(prompt: &str) -> String {
    const OPENS: &str = "<system-reminder>";
    const CLOSES: &str = "</system-reminder>";
    let mut said = String::new();
    let mut rest = prompt;
    while let Some(at) = rest.find(OPENS) {
        said.push_str(&rest[..at]);
        let inside = &rest[at + OPENS.len()..];
        rest = inside
            .find(CLOSES)
            .map_or("", |end| &inside[end + CLOSES.len()..]);
    }
    said.push_str(rest);
    said
}

/// A prompt's words are not kept, only what tells whether another is the same.
fn fingerprint(prompt: &str) -> String {
    sha256_hex(prompt.trim().as_bytes())[..16].to_string()
}

/// The prompt hook heard a prompt. What it returns goes along with the hook's
/// question to the API. `wait`: how long it may take to write it down, ahead of
/// the hook's answer; without a limit, [`PROMPT_WAIT`].
pub(crate) fn prompt_submitted(input: &Value, cwd: &str, wait: Option<Duration>) -> Says {
    let (Some(carries), Some(key)) = (Carries::of(input), key_of(input, cwd)) else {
        return Says::default();
    };
    let prompt = text_of(input, "prompt");
    let now = notices::now_unix_ms();
    let wait = Some(wait.unwrap_or(PROMPT_WAIT));
    let written = notices::update_session_entry_within(&key, wait, |entry| {
        let typed = is_typed(prompt, &entry.ordered.scheduled);
        entry.ordered.prompted(typed, now);
        let has_tools = reads_queue(entry);
        entry.ordered.says(Some(carries), has_tools, now)
    });
    // Another process held the state too long. The API hears of the prompt all
    // the same.
    written.unwrap_or_else(|| Says {
        carries: Some(carries),
        typed_ago_ms: is_typed(prompt, &[]).then_some(0),
        reads_queue: false,
    })
}

/// What a prompt's hook says of `orders`, the API's answer to it: that there is
/// something to read. One that the person typed brings all that the agent has
/// not read, however often it was told. One that the client gives the session
/// brings what no hook said before: it may be the waiter's own word.
pub(crate) fn to_read(input: &Value, cwd: &str, orders: &[Order]) -> Option<String> {
    Carries::of(input)?;
    let ordered = ordered_of(&key_of(input, cwd)?).unwrap_or_default();
    let typed = is_typed(text_of(input, "prompt"), &ordered.scheduled);
    let is_due = |order: &&Order| order.is_for_now() && (typed || ordered.is_news_at_work(order));
    let mut say = String::new();
    for order in orders.iter().filter(is_due) {
        says_too(&mut say, order);
    }
    (!say.is_empty()).then_some(say)
}

/// Adds what `order` says, where it finds room. Several messages of one person
/// are read at once, and told of in the same words.
fn says_too(say: &mut String, order: &Order) -> bool {
    if say.contains(&order.say) {
        return true;
    }
    if say.is_empty() {
        say.push_str(&order.say);
    } else if say.len() + order.say.len() > MAX_SAID {
        return false;
    } else {
        say.push_str("\n\n");
        say.push_str(&order.say);
    }
    true
}

/// What the API answered the prompt hook, which asked at `asked`. The hook has
/// said by now what there is [`to_read`].
pub(crate) fn answered(input: &Value, cwd: &str, orders: &[Order], asked: u64) {
    let Some(key) = key_of(input, cwd) else {
        return;
    };
    // Mostly nothing holds it, and nothing did: nothing to write.
    let is_known = |ordered: Ordered| {
        ordered.knows(orders) && !orders.iter().any(|order| ordered.is_news_at_work(order))
    };
    if ordered_of(&key).is_some_and(is_known) {
        return;
    }
    let _ = notices::update_session_entry_within(&key, Some(RECORD_LOCK_WAIT), |entry| {
        entry.ordered.told(orders, asked, notices::now_unix_ms());
        for order in orders.iter().filter(|order| order.is_for_now()) {
            if entry.ordered.is_news_at_work(order) {
                entry.ordered.tells_at_work(&order.id);
            }
            notices::drop_said(entry, &order.say);
        }
    });
}

/// What the API answered the background poll, which asked at `asked`. The next
/// tool call says that there is something to read, unless the reply is over by
/// now. `is_asking`: a question of the session stands open on the hub, and what
/// its person writes then is the answer.
pub(crate) fn polled(
    entry: &mut MidRunSessionState,
    orders: &[Order],
    asked: u64,
    is_asking: bool,
) {
    entry.ordered.told(orders, asked, notices::now_unix_ms());
    if is_asking || entry.ordered.rests_ms > 0 {
        return;
    }
    for order in orders {
        if entry.ordered.is_news_at_work(order) {
            entry.ordered.tells_at_work(&order.id);
            notices::says_next(entry, &order.say);
        }
    }
}

// ============================================================================
// Tool calls
// ============================================================================

/// The answer to a tool call of a session that its person stopped or paused on
/// the Agent Hub. `None`: nothing holds it, and the call goes on. That costs
/// one read of the session's small state file.
pub(crate) async fn refusal(input: &Value, cwd: &str) -> Option<HookOutput> {
    let carries = Carries::of(input)?;
    let key = key_of(input, cwd)?;
    let ordered = ordered_of(&key)?;
    let actor = Actor::of(input);
    let is_subagent = actor.agent_id.is_some();
    let now = notices::now_unix_ms();
    let Some(held) = ordered.held(now) else {
        if !is_subagent && ordered.rests_ms > 0 {
            // It goes on without a prompt, as when a hook kept it from ending.
            update(input, &key, |ordered| ordered.rests_ms = 0);
        }
        return None;
    };
    let Order { id, say, note, .. } = held.order.clone();
    if still_holds(&notices::resolve_hook_scope(input, cwd), &id).await == Some(false) {
        update(input, &key, |ordered| ordered.let_go(&id));
        return None;
    }
    let mut output = HookOutput::deny_pre_tool_use(say);
    if carries == Carries::Refuse {
        return Some(output);
    }
    let how = if is_subagent {
        Refusal::EndsTheTurn
    } else {
        update(input, &key, |ordered| ordered.refused(&id, now)).unwrap_or(Refusal::Again)
    };
    match how {
        Refusal::First => output.system_message = Some(note),
        Refusal::Again => {}
        Refusal::EndsTheTurn => {
            output.continue_processing = Some(false);
            output.stop_reason = Some(note);
            if !is_subagent {
                // No stop hook follows a turn that ends here.
                super::run_progress::turn_ended(input, cwd);
                update(input, &key, |ordered| ordered.rests_ms = now);
            }
        }
    }
    Some(output)
}

/// Whether the order `id` still holds the agent, which the API takes as the
/// word that it is carried out now. `None`: it did not say.
async fn still_holds(scope: &ResolvedHookScope, id: &str) -> Option<bool> {
    let config = &scope.config;
    if !config.is_configured() {
        return None;
    }
    let mut body = Map::new();
    for (name, value) in [
        ("workspace_id", &config.workspace_id),
        ("session_id", &scope.coordination_session_id),
        ("host_session_id", &scope.host_session_id),
    ] {
        if let Some(value) = value {
            body.insert(name.into(), json!(value));
        }
    }
    let response = super::api_http_client()
        .post(format!(
            "{}/api/v1/coordination/orders/{id}/done",
            config.api_url
        ))
        .header("X-API-Key", &config.api_key)
        .json(&Value::Object(body))
        .timeout(ASK_TIMEOUT)
        .send()
        .await
        .ok()?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // The workspace has no orders any more, and nobody could lift one.
        return Some(false);
    }
    if !mcp_client::http::taken(&response) {
        return None;
    }
    let answer: Value = response.json().await.ok()?;
    answer.get("data")?.get("holds")?.as_bool()
}

// ============================================================================
// The reply's and the session's end
// ============================================================================

/// The agent's reply is over: it rests from now on. Its client says at the
/// same time which prompts it gives the session on a schedule.
pub(crate) fn reply_over(input: &Value, cwd: &str) {
    if Carries::of(input) != Some(Carries::Stop) {
        return;
    }
    let Some(key) = key_of(input, cwd) else {
        return;
    };
    let scheduled: Vec<String> = input
        .get("session_crons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|job| job.get("prompt").and_then(Value::as_str))
        .take(MAX_SCHEDULED)
        .map(fingerprint)
        .collect();
    let now = notices::now_unix_ms();
    let _ = update(input, &key, |ordered| {
        ordered.rests_ms = now;
        ordered.scheduled = scheduled;
    });
}

/// The client ended the session: nobody waits for it any more. Its process may
/// go on with another session (`/clear`), so a waiter hears it here.
pub(crate) fn session_over(input: &Value, cwd: &str) {
    let Some(key) = key_of(input, cwd) else {
        return;
    };
    if ordered_of(&key).is_some_and(|ordered| ordered.waiter.is_some()) {
        let now = notices::now_unix_ms();
        update(input, &key, |ordered| ordered.ended_ms = now);
    }
}

// ============================================================================
// The waiter
// ============================================================================

/// What a waiter's line listens for: what wakes a session that rests, and what
/// people write to one, also while it works. `could_wake`: it stays beside a
/// session that rests also where the person has not turned waking on, so that
/// the hub can offer it there, and the session begins at once.
const WAKE_AND_WORDS: &str = "wake,could_wake,words";
/// The same, where waking is turned off on this machine.
const WORDS: &str = "words";
/// From this version on, Claude Code hands the agent what a background hook
/// that ends with 2 says. One too old to know such hooks would run the waiter
/// ahead of the prompt and hold it, so where the version is not known, or
/// older, the waiter ends at once.
const WAKES_SINCE: (u32, u32, u32) = (2, 1, 345);
/// The exit code that wakes the session with what is on standard error.
const WAKES: i32 = 2;
/// Not asked again for this long, where the API has no such line: an older
/// one, or a workspace without the Agent Hub's cards.
const NO_LINE_FOR_MS: u64 = 60 * 60 * 1000;
/// How long the client lets a hook that waits run, in seconds: setup writes it.
pub(crate) const WAIT_LIMIT_S: u64 = 12 * 60 * 60;
/// It ends by itself before that: the client would tell the person of a hook
/// that failed.
pub(super) const SITS_FOR_MS: u64 = (WAIT_LIMIT_S - 10 * 60) * 1000;
/// A waiter this old gives way to the one that the next prompt starts, so that
/// a session in use always has one.
const GIVES_WAY_AFTER_MS: u64 = 60 * 60 * 1000;
/// How long a new waiter waits for the old one to leave.
const SEAT_WAIT: Duration = Duration::from_secs(40);
/// How often a waiter looks whether its session is still there.
const LOOKS_EVERY: Duration = Duration::from_secs(15);
/// How often it looks whether the session rests, while it has something to say.
const LOOKS_SOON: Duration = Duration::from_secs(1);
/// Without a hook for this long the session may rest: an interrupted reply
/// runs no stop hook. A wake in the middle of a long call waits in the client
/// for the call's end.
const SILENT_MS: u64 = 90_000;
/// Where waking is turned off on this machine, a waiter leaves a session that
/// was silent for this long.
const LEAVES_AFTER_MS: u64 = 30 * 60 * 1000;
/// So long after a prompt its own hook says what there is to read.
const PROMPT_SAYS_MS: u64 = 5_000;
/// The stop hook runs a moment before the reply is over.
const JUST_OVER_MS: u64 = 500;
/// The client cuts what a hook says at 10,000 characters.
const MAX_SAID: usize = 9_000;
/// The API says something on the line several times a minute.
pub(super) const LINE_IS_DEAD_AFTER: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_secs(5 * 60);

fn wakes_idle_sessions() -> bool {
    !std::env::var("CONTEXTSTREAM_WAKE_IDLE").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// The version in Claude Code's mark ([`is_claude_code`]).
fn claude_code_version(ai_agent: &str) -> Option<(u32, u32, u32)> {
    let version = ai_agent.strip_prefix("claude-code_")?.split('_').next()?;
    let mut parts = version.split('-').map(|part| part.parse().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// Whether somebody sits at this Claude Code, in a terminal. Any other session
/// goes on as if a hook that waits were part of its work: `claude -p` and what
/// the SDK or an editor opened do not end before the hook does (2.1.345 even
/// holds the prompt back), and one in the background is never shown as done.
pub(super) fn is_attended() -> bool {
    let is = |mark: &str, value: &str| std::env::var(mark).is_ok_and(|said| said == value);
    is("CLAUDE_CODE_ENTRYPOINT", "cli") && is("CLAUDE_CODE_SESSION_ATTENDED", "1")
}

/// The process of the Claude Code that started this hook, when it is of version
/// `since` or newer. Not on Windows, where nothing here tells whether that
/// process still runs: what it left behind would sit for hours.
pub(super) fn claude_code_since(since: (u32, u32, u32)) -> Option<u32> {
    if !cfg!(unix) {
        return None;
    }
    let version = claude_code_version(&std::env::var("AI_AGENT").ok()?)?;
    let process = std::env::var("CLAUDE_PID").ok()?.trim().parse().ok()?;
    (version >= since && notices::process_is_running(process)).then_some(process)
}

/// `hook wait-for-orders`: waits, beside the session, for something that its
/// agent is to read. It ends with 2 and says that on standard error, which
/// wakes a session that rests, or it ends without a word.
pub(crate) async fn wait() -> anyhow::Result<()> {
    let input = super::read_stdin_json()?;
    if let Some(say) = something_to_say(&input).await {
        eprintln!("{say}");
        std::process::exit(WAKES);
    }
    Ok(())
}

async fn something_to_say(input: &Value) -> Option<String> {
    if Carries::of(input) != Some(Carries::Stop) || !is_attended() {
        return None;
    }
    let client = claude_code_since(WAKES_SINCE)?;
    let cwd = common::extract_cwd(input);
    let key = key_of(input, &cwd)?;
    let now = notices::now_unix_ms();
    if ordered_of(&key).is_some_and(|ordered| ordered.no_line_until_ms > now) {
        return None;
    }
    let seat = Seat::take(&key, client).await?;
    let mut waiter = Waiter {
        scope: notices::resolve_hook_scope(input, &cwd),
        key,
        client,
        seat,
        stays: wakes_idle_sessions(),
        may_wake: false,
        to_say: Vec::new(),
    };
    if !waiter.scope.config.is_configured() || waiter.scope.config.workspace_id.is_none() {
        return None;
    }
    let mut pause = FIRST_PAUSE;
    loop {
        let begun = Instant::now();
        match waiter.follow().await {
            Followed::Says(say) => return Some(say),
            Followed::NothingToWaitFor => return None,
            Followed::Refused => {
                let until = notices::now_unix_ms() + NO_LINE_FOR_MS;
                waiter.update(|entry| entry.ordered.no_line_until_ms = until);
                return None;
            }
            Followed::Lost => {}
        }
        // A line that was open for a while is opened again soon.
        if begun.elapsed() > LINE_IS_DEAD_AFTER {
            pause = FIRST_PAUSE;
        }
        let until = Instant::now() + pause;
        while Instant::now() < until {
            tokio::time::sleep(LOOKS_EVERY.min(pause)).await;
            if waiter.is_done() {
                return None;
            }
        }
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// The file whose lock the waiter of a session holds, beside the session's
/// `state`.
pub(super) fn seat_of(state: &Path) -> PathBuf {
    state.with_extension("waiter")
}

/// The one waiter of a session: the lock it holds, and since when.
struct Seat {
    _lock: File,
    since_ms: u64,
}

impl Seat {
    async fn take(key: &str, client: u32) -> Option<Self> {
        // With the first prompt on a machine it can be here before any state.
        let seat = seat_of(&notices::session_path(key)?);
        std::fs::create_dir_all(seat.parent()?).ok()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(seat)
            .ok()?;
        let since_ms = notices::now_unix_ms();
        if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
            let sitting = ordered_of(key)?.waiter?;
            let is_young = since_ms.saturating_sub(sitting.since_ms) < GIVES_WAY_AFTER_MS;
            if sitting.client == client && is_young {
                return None;
            }
            write(key, |entry| entry.ordered.next_waiter_ms = since_ms);
            let until = Instant::now() + SEAT_WAIT;
            while fs2::FileExt::try_lock_exclusive(&lock).is_err() {
                if Instant::now() >= until {
                    return None;
                }
                tokio::time::sleep(LOOKS_SOON).await;
            }
        }
        write(key, |entry| {
            entry.ordered.waiter = Some(Sitting { client, since_ms })
        });
        Some(Self {
            _lock: lock,
            since_ms,
        })
    }
}

/// How a line ended.
enum Followed {
    /// This is what the agent is to read.
    Says(String),
    /// The reply is over and waking is turned off on this machine, the session
    /// or its client is gone, a younger waiter came, or this one sat for as
    /// long as it may.
    NothingToWaitFor,
    /// The API has no such line, or none for this person.
    Refused,
    /// To be opened again.
    Lost,
}

/// Why there is no line to the API.
pub(super) enum NoLine {
    /// It has none, or none for this person.
    Refused,
    /// To be opened again.
    Lost,
}

/// Opens a line on which the API tells what its person does on the hub for the
/// session: what it `listens_for`.
pub(super) async fn open_line(
    scope: &ResolvedHookScope,
    key: &str,
    listens_for: &str,
) -> Result<reqwest::Response, NoLine> {
    let config = &scope.config;
    let mut query: Vec<(&str, String)> = vec![("listens_for", listens_for.into())];
    for (name, value) in [
        ("workspace_id", &config.workspace_id),
        ("session_id", &scope.coordination_session_id),
        ("host_session_id", &scope.host_session_id),
    ] {
        if let Some(value) = value {
            query.push((name, value.clone()));
        }
    }
    let typed = ordered_of(key).map_or(0, |ordered| ordered.typed_ms);
    if typed > 0 {
        let ago = notices::now_unix_ms().saturating_sub(typed);
        query.push(("typed_ago_ms", ago.to_string()));
    }
    let answer = super::api_http_client()
        .get(format!(
            "{}/api/v1/coordination/orders/stream",
            config.api_url
        ))
        .query(&query)
        .header("X-API-Key", &config.api_key)
        .header("Accept", "text/event-stream")
        // Compressed, an event would wait for the next ones.
        .header("Accept-Encoding", "identity")
        .send();
    match tokio::time::timeout(CONNECT_TIMEOUT, answer).await {
        Ok(Ok(line)) if mcp_client::http::taken(&line) => Ok(line),
        Ok(Ok(line)) if matches!(line.status().as_u16(), 400..=407 | 410 | 501) => {
            Err(NoLine::Refused)
        }
        _ => Err(NoLine::Lost),
    }
}

/// Whether a line that the API ends with `said` can be opened again.
pub(super) fn tries_again(said: &Value) -> bool {
    said.get("retryable").and_then(Value::as_bool) == Some(true)
}

/// The ids of what people wrote to the agent, in what the API says on a line.
pub(super) fn written_in(said: &Value) -> Option<Vec<String>> {
    let orders = Order::all_in(said)?.into_iter();
    let written = orders.filter(|order| order.does == Does::Read);
    Some(written.map(|order| order.id).collect())
}

struct Waiter {
    scope: ResolvedHookScope,
    key: String,
    client: u32,
    seat: Seat,
    /// It stays when the session rests: waking is not turned off on this
    /// machine.
    stays: bool,
    /// Whether the session is woken when it rests: what the API said last.
    may_wake: bool,
    /// What came for the agent and was not read yet.
    to_say: Vec<Order>,
}

impl Waiter {
    /// Holds a line to the API open and does what comes on it.
    async fn follow(&mut self) -> Followed {
        let listens_for = if self.stays { WAKE_AND_WORDS } else { WORDS };
        let mut line = match open_line(&self.scope, &self.key, listens_for).await {
            Ok(line) => line,
            Err(NoLine::Refused) => return Followed::Refused,
            Err(NoLine::Lost) => return Followed::Lost,
        };
        let mut read = Vec::new();
        let mut heard = Instant::now();
        loop {
            let soon = if self.has_something_to_say() {
                LOOKS_SOON
            } else {
                LOOKS_EVERY
            };
            tokio::select! {
                chunk = line.chunk() => match chunk {
                    Ok(Some(chunk)) => {
                        heard = Instant::now();
                        read.extend_from_slice(&chunk);
                        for said in take_events(&mut read) {
                            if let Some(ended) = self.hears(&said) {
                                return ended;
                            }
                        }
                    }
                    _ => return Followed::Lost,
                },
                () = tokio::time::sleep(soon) => {}
            }
            if self.is_done() {
                return Followed::NothingToWaitFor;
            }
            if let Some(say) = self.says().await {
                return Followed::Says(say);
            }
            if heard.elapsed() > LINE_IS_DEAD_AFTER {
                return Followed::Lost;
            }
        }
    }

    /// One thing the API says on the line.
    fn hears(&mut self, said: &Value) -> Option<Followed> {
        let Some(orders) = Order::all_in(said) else {
            return Some(if tries_again(said) {
                Followed::Lost
            } else {
                Followed::Refused
            });
        };
        let ordered = ordered_of(&self.key).unwrap_or_default();
        if !ordered.knows(&orders) {
            let now = notices::now_unix_ms();
            // What is said now was true a moment ago.
            let asked = now.saturating_sub(2_000);
            self.update(|entry| entry.ordered.told(&orders, asked, now));
        }
        let is = |word: &str| said.get(word).and_then(Value::as_bool) == Some(true);
        self.may_wake = is("wakes");
        // An older API knows of waking alone, and ends the line here.
        if !self.may_wake && !is("words") {
            return Some(Followed::NothingToWaitFor);
        }
        self.to_say = orders
            .into_iter()
            .filter(|order| !order.holds() && !ordered.woken_for.contains(&order.id))
            .collect();
        None
    }

    /// Whether there is nobody to wait for any more, or somebody else waits.
    fn is_done(&self) -> bool {
        let sat = notices::now_unix_ms().saturating_sub(self.seat.since_ms);
        if sat >= SITS_FOR_MS || !notices::process_is_running(self.client) {
            return true;
        }
        // Without its state the session is one that nobody knows.
        let Some(entry) = notices::read_session_entry_fast(&self.key) else {
            return true;
        };
        let (ordered, since) = (&entry.ordered, self.seat.since_ms);
        if ordered.ended_ms >= since || ordered.next_waiter_ms > since {
            return true;
        }
        // A rest from before is the last reply's: this one's prompt hook has
        // not been heard yet.
        let is_over = ordered.rests_ms > since;
        !self.stays && (is_over || silent_for(&entry, notices::now_unix_ms()) >= LEAVES_AFTER_MS)
    }

    /// Whether it may say something within seconds. What people wrote to a
    /// session at rest lies there for hours where nobody may wake it.
    fn has_something_to_say(&self) -> bool {
        !self.to_say.is_empty() && (self.may_wake || self.is_at_work())
    }

    /// Whether `entry`'s agent begins with what it is told now though nobody
    /// may wake it: its reply is over, if only for a moment.
    fn would_wake(&self, entry: &MidRunSessionState, stands: Stands) -> bool {
        !self.may_wake && (stands != Stands::AtWork || entry.ordered.rests_ms > 0)
    }

    fn is_at_work(&self) -> bool {
        let entry = notices::read_session_entry_fast(&self.key);
        entry.is_some_and(|entry| {
            let stands = Stands::of(&entry, notices::now_unix_ms());
            stands == Stands::AtWork && !self.would_wake(&entry, stands)
        })
    }

    /// What the agent is to read now. One that rests is told of everything, if
    /// it may be woken, and one at work of what people wrote to it. Each thing
    /// is said once at work and once more at rest, and at work the hooks of its
    /// tool calls and prompts say it too.
    async fn says(&mut self) -> Option<String> {
        if self.to_say.is_empty() || asks::stands_open(&self.key) {
            return None;
        }
        let entry = notices::read_session_entry_fast(&self.key)?;
        let now = notices::now_unix_ms();
        let stands = Stands::of(&entry, now);
        if self.would_wake(&entry, stands) {
            return None;
        }
        if now.saturating_sub(entry.ordered.prompted_ms) < PROMPT_SAYS_MS {
            return None;
        }
        let mut say = String::new();
        let mut woken = false;
        for order in std::mem::take(&mut self.to_say) {
            let at_work = match stands {
                Stands::AtWork => true,
                // It may be in a long call.
                Stands::Silent => order.is_for_now(),
                Stands::AtRest => false,
            };
            if !at_work && order.does == Does::PutDown {
                continue;
            }
            let is_due = |ordered: &Ordered| {
                if at_work {
                    ordered.is_news_at_work(&order)
                } else {
                    !ordered.woken_for.contains(&order.id)
                }
            };
            // What finds no room is said the next time: the API was not told
            // that the agent has it.
            let has_room = say.is_empty() || say.len() + order.say.len() <= MAX_SAID;
            if !has_room || !is_due(&entry.ordered) {
                if !entry.ordered.woken_for.contains(&order.id) {
                    self.to_say.push(order);
                }
                continue;
            }
            let is_news = self.update(|entry| {
                let is_news = is_due(&entry.ordered)
                    && (order.does != Does::Read
                        || order.soon
                        || notices::take_unshown(entry, &order.id));
                if at_work {
                    entry.ordered.tells_at_work(&order.id);
                } else {
                    entry.ordered.woke_for(&order.id);
                }
                notices::drop_said(entry, &order.say);
                is_news
            });
            if is_news == Some(true) && self.is_wanted(&order).await {
                says_too(&mut say, &order);
                woken |= !at_work;
            }
        }
        if woken {
            self.update(|entry| {
                entry.ordered.holds.clear();
                entry.ordered.rests_ms = 0;
            });
        }
        (!say.is_empty()).then_some(say)
    }

    /// Tells the API that the agent gets `order` now, and hears whether it
    /// still should.
    async fn is_wanted(&self, order: &Order) -> bool {
        match order.does {
            Does::GoOn => still_holds(&self.scope, &order.id).await != Some(false),
            // It has them once it reads them.
            Does::Read if order.soon => true,
            Does::PutDown => true,
            Does::Read => {
                let ids = [order.id.clone()];
                let session = self
                    .scope
                    .coordination_session_id
                    .as_deref()
                    .or(self.scope.host_session_id.as_deref());
                if !notices::mark_notices_delivered(&self.scope.config, &ids, session).await {
                    self.update(|entry| notices::confirm_later(entry, &ids));
                }
                true
            }
            Does::Stop | Does::Pause => false,
        }
    }

    fn update<T>(&self, change: impl FnOnce(&mut MidRunSessionState) -> T) -> Option<T> {
        write(&self.key, change)
    }
}

/// How the session's agent stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stands {
    AtWork,
    /// None of its hooks was heard for a while. It is in a long call, or its
    /// reply was interrupted.
    Silent,
    /// Its reply is over.
    AtRest,
}

impl Stands {
    fn of(entry: &MidRunSessionState, now: u64) -> Self {
        let rests_ms = entry.ordered.rests_ms;
        if rests_ms > 0 && now.saturating_sub(rests_ms) >= JUST_OVER_MS {
            Self::AtRest
        } else if silent_for(entry, now) >= SILENT_MS {
            Self::Silent
        } else {
            Self::AtWork
        }
    }
}

/// How long none of the session's hooks was heard.
fn silent_for(entry: &MidRunSessionState, now: u64) -> u64 {
    now.saturating_sub(entry.last_hook_unix_ms.max(entry.ordered.prompted_ms))
}

/// Takes the whole events out of what was `read` so far: what each says.
pub(super) fn take_events(read: &mut Vec<u8>) -> Vec<Value> {
    const END: &[u8] = b"\n\n";
    let mut said = Vec::new();
    while let Some(at) = read.windows(END.len()).position(|bytes| bytes == END) {
        let event: Vec<u8> = read.drain(..at + END.len()).collect();
        let data = String::from_utf8_lossy(&event)
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        said.extend(serde_json::from_str(&data).ok());
    }
    said
}

// ============================================================================
// The session's state
// ============================================================================

fn text_of<'a>(input: &'a Value, name: &str) -> &'a str {
    input.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// Under which name the session's state is kept. `None` where the notices are
/// off, and for a hook that names no session: what holds one agent must not
/// hold another one in the same folder.
pub(super) fn key_of(input: &Value, cwd: &str) -> Option<String> {
    let is_named = common::host_session_key(input).is_some();
    (is_named && notices::mid_run_notices_enabled()).then(|| notices::session_state_key(input, cwd))
}

pub(super) fn ordered_of(key: &str) -> Option<Ordered> {
    notices::read_session_entry_fast(key).map(|entry| entry.ordered)
}

/// Writes for a hook of the session.
fn update<T>(input: &Value, key: &str, change: impl FnOnce(&mut Ordered) -> T) -> Option<T> {
    notices::update_session_entry_for_hook(input, key, |entry| change(&mut entry.ordered))
}

/// Writes for what waits beside the session, which says nothing about whether
/// it is at work.
pub(super) fn write<T>(key: &str, change: impl FnOnce(&mut MidRunSessionState) -> T) -> Option<T> {
    notices::write_session_entry(Writer::Watcher, key, Some(Duration::from_secs(5)), change)
}

#[cfg(test)]
#[path = "orders_tests.rs"]
mod tests;
