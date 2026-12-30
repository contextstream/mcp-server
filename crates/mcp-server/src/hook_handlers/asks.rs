//! What a session of Claude Code shows its person and waits for: a question
//! with choices, a plan to approve, a permission. As long as such a card stands
//! open, the Agent Hub says so, and a question can be answered there.
//!
//! **Two processes**, both beside the card, which stays usable in the
//! terminal:
//! - [`CARD_HOOK`], which the permission hook starts for each card
//!   ([`card_opened`]), says on the hub what it asks for. It waits a moment
//!   first: most cards are answered at once.
//! - [`ANSWER_HOOK`], which the client runs for a question, says the question
//!   and its choices at once. What its person then writes to the agent on the
//!   hub it gives the client as the answer, which closes the card.
//!
//! **Only a question is answered from the hub.** A plan and a permission are
//! shown there and no more: nothing that is written there approves a call, a
//! plan or a mode.
//!
//! **One speaks for the session at a time**: whoever holds its [`Seat`], and
//! takes back what it said before it leaves.
//!
//! When a card stands no longer, the session's own log says ([`Log`]).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::common;
use super::mid_run_notices::{self as notices, ResolvedHookScope};
use super::orders::{self, Carries, NoLine};

mod card;
mod question;

use card::{Card, Log, QUESTION};
use question::{answered, asks_for, Question};

/// Hook name of what waits beside a question for its answer from the hub.
pub const ANSWER_HOOK: &str = "wait-for-answer";
/// Hook name of the detached process that says on the hub what a card asks for.
pub(super) const CARD_HOOK: &str = "show-card";

/// From this version on the log says when a call begins that its person
/// allowed.
const LOGS_CALLS_SINCE: (u32, u32, u32) = (2, 1, 357);
/// How often it looks whether the card still stands.
const LOOKS_EVERY: Duration = Duration::from_secs(1);
const LOOKS_SOON: Duration = Duration::from_millis(200);
/// A question is said as soon as an answer to it would be heard, and after this
/// long in any case.
const LINE_WAIT_MS: u64 = 1_200;
/// Any other card is said once it stood for this long.
const STANDS_AFTER_MS: u64 = 8_000;
/// The hub shows what a session waits for as long as it hears of it. After 45
/// minutes without a word it does not.
const SAYS_AGAIN_AFTER: Duration = Duration::from_secs(10 * 60);
const TRIES_AGAIN_AFTER: Duration = Duration::from_secs(15);
const ASK_TIMEOUT: Duration = Duration::from_secs(3);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// How often the detached process tries to take back what the hub was told.
const TAKES_BACK_TRIES: usize = 5;
/// What a question may hold to be handed to the detached process, which reads
/// it from a pipe.
const MAX_ASKED: usize = 30_000;

// ============================================================================
// The card that stands open
// ============================================================================

/// The client's process and the name of its session, where its cards can be
/// followed. A subagent's card stands in a log of its own.
fn session_with_cards(input: &Value, cwd: &str) -> Option<(u32, String)> {
    let is_subagent = input.get("agent_id").is_some_and(|id| !id.is_null());
    if is_subagent || Carries::of(input) != Some(Carries::Stop) {
        return None;
    }
    let client = orders::claude_code_since(LOGS_CALLS_SINCE)?;
    Some((client, orders::key_of(input, cwd)?))
}

/// What the hub was last told of the card.
struct Said {
    waiting: Value,
    at: Instant,
    is_heard: bool,
}

/// A card that stands open, and what the hub knows of it.
struct Open {
    card: Card,
    log: Log,
    scope: ResolvedHookScope,
    input: Value,
    cwd: String,
    key: String,
    client: u32,
    /// Held from the first word on.
    seat: Option<Seat>,
    said: Option<Said>,
}

impl Open {
    fn of(card: Card, input: Value) -> Option<Self> {
        let cwd = common::extract_cwd(&input);
        let (client, key) = session_with_cards(&input, &cwd)?;
        let scope = notices::resolve_hook_scope(&input, &cwd);
        if !scope.config.is_configured() || scope.config.workspace_id.is_none() {
            return None;
        }
        let log = PathBuf::from(input.get("transcript_path")?.as_str()?);
        Some(Self {
            card,
            log: Log::open(log)?,
            scope,
            input,
            cwd,
            key,
            client,
            seat: None,
            said: None,
        })
    }

    fn stood_ms(&self) -> u64 {
        notices::now_unix_ms().saturating_sub(self.card.opened_ms)
    }

    /// Whether it stands no longer: its call is over, the session went on
    /// without it, or the client is gone.
    fn is_over(&mut self) -> bool {
        let went_on = |ordered: orders::Ordered| ordered.went_on_since(self.card.opened_ms);
        !notices::process_is_running(self.client)
            || orders::ordered_of(&self.key).is_some_and(went_on)
            || self.log.says_over(&self.card)
    }

    /// Says on the hub what the session waits for since `since_ms`, unless the
    /// hub knows, or another card's process speaks for the session.
    async fn says(&mut self, mut waiting: Value, since_ms: u64) {
        if let Some(said) = self.said.as_ref().filter(|said| said.waiting == waiting) {
            let pause = if said.is_heard {
                SAYS_AGAIN_AFTER
            } else {
                TRIES_AGAIN_AFTER
            };
            if said.at.elapsed() < pause {
                return;
            }
        }
        if self.seat.is_none() {
            self.seat = Seat::take(&self.key);
        }
        if self.seat.is_none() {
            return;
        }
        let known = waiting.clone();
        waiting["for_ms"] = json!(notices::now_unix_ms().saturating_sub(since_ms));
        let is_heard = self.checks_in("working", Some(waiting)).await;
        self.said = Some(Said {
            waiting: known,
            at: Instant::now(),
            is_heard,
        });
    }

    /// Whether the hub knows that the session waits for nothing any more.
    async fn takes_back(&self) -> bool {
        let ordered = orders::ordered_of(&self.key).unwrap_or_default();
        if self.seat.is_none() || ordered.is_over_since(self.card.opened_ms) {
            // The hook of that end has said how the session stands.
            return true;
        }
        let status = if notices::process_is_running(self.client) {
            "working"
        } else {
            "offline"
        };
        self.checks_in(status, None).await
    }

    async fn checks_in(&self, status: &str, waiting: Option<Value>) -> bool {
        let mut says = json!({"status": status});
        if let Some(waiting) = waiting {
            says["waiting"] = waiting;
        }
        super::check_in::check_in(&self.scope.config, &self.input, &self.cwd, says).await
    }

    fn session(&self) -> Option<&str> {
        let ResolvedHookScope {
            coordination_session_id,
            host_session_id,
            ..
        } = &self.scope;
        coordination_session_id
            .as_deref()
            .or(host_session_id.as_deref())
    }

    /// What its own person wrote to the agent, of the messages `ids`, by id.
    /// `None`: the API could not be asked.
    async fn written(&self, ids: &[String]) -> Option<Vec<(String, String)>> {
        let config = &self.scope.config;
        let answer = super::api_http_client()
            .get(format!("{}/api/v1/tracking/queue", config.api_url))
            .query(&[
                ("workspace_id", config.workspace_id.as_deref()?),
                ("session_id", self.session()?),
            ])
            .header("X-API-Key", &config.api_key)
            .timeout(ASK_TIMEOUT)
            .send()
            .await
            .ok()?;
        if !mcp_client::http::taken(&answer) {
            return None;
        }
        let answer: Value = answer.json().await.ok()?;
        let messages = answer.get("data")?.get("messages")?.as_array()?;
        let text = |message: &Value, name: &str| Some(message.get(name)?.as_str()?.to_owned());
        let written = messages
            .iter()
            .filter(|message| message.get("by_you").and_then(Value::as_bool) == Some(true))
            .filter_map(|message| Some((text(message, "id")?, text(message, "words")?)))
            .filter(|(id, _)| ids.contains(id));
        Some(written.collect())
    }

    /// The agent gets what the messages `ids` say as its answer: no other hook
    /// says it again, and the hub shows it as read.
    async fn has_said(&self, ids: &[String]) {
        orders::write(&self.key, |entry| {
            entry.ordered.is_answered();
            for id in ids {
                notices::take_unshown(entry, id);
                entry.ordered.woke_for(id);
            }
        });
        let config = &self.scope.config;
        if !notices::mark_notices(config, ids, "acked", self.session()).await {
            orders::write(&self.key, |entry| notices::confirm_later(entry, ids));
        }
    }
}

// ============================================================================
// Any card: what it asks for
// ============================================================================

/// The permission hook ran: a card opened in the session. A process of its own
/// says so on the hub for as long as it stands.
pub(super) fn card_opened(input: &Value, cwd: &str) {
    let opened_ms = notices::now_unix_ms();
    if session_with_cards(input, cwd).is_none() {
        return;
    }
    let Some(card) = Card::of(input, opened_ms) else {
        return;
    };
    let mut job = json!({
        "hook_event_name": "PermissionRequest", "cwd": cwd, "card": card,
        "session_id": input.get("session_id"), "transcript_path": input.get("transcript_path"),
    });
    let asked = input.get("tool_input").filter(|asked| {
        card.tool == QUESTION
            && common::keeps_words(input, cwd)
            && asked.to_string().len() <= MAX_ASKED
    });
    if let Some(asked) = asked {
        job["tool_input"] = asked.clone();
    }
    notices::spawn_detached_hook(CARD_HOOK, &job);
}

/// `hook show-card`: says on the hub what a card asks for, from the moment it
/// stood for a while until it stands no longer.
pub(super) async fn show() -> anyhow::Result<()> {
    let job = super::read_stdin_json()?;
    let card = job.get("card").cloned();
    let card = card.and_then(|card| serde_json::from_value(card).ok());
    let Some(mut open) = card.and_then(|card| Open::of(card, job)) else {
        return Ok(());
    };
    let waiting = waits_for(&open.card.tool, open.input.get("tool_input"));
    while !open.is_over() {
        let stood = open.stood_ms();
        if stood >= orders::SITS_FOR_MS {
            return Ok(());
        }
        if stood >= STANDS_AFTER_MS {
            open.says(waiting.clone(), open.card.opened_ms).await;
        }
        tokio::time::sleep(LOOKS_EVERY).await;
    }
    if open.card.tool == QUESTION && open.seat.is_none() {
        // The client ends the hook of a question together with its card, which
        // can be before that hook took back what it said.
        open.seat = Seat::take(&open.key);
    }
    for _ in 0..TAKES_BACK_TRIES {
        if open.takes_back().await {
            break;
        }
        tokio::time::sleep(TRIES_AGAIN_AFTER).await;
    }
    Ok(())
}

/// `asked`: what a question says, where its words may be kept.
fn waits_for(tool: &str, asked: Option<&Value>) -> Value {
    if tool != QUESTION {
        return json!({"on": "approval", "question": asks_for(tool)});
    }
    match asked.and_then(Question::all_in) {
        Some(questions) => questions[0].waits(1, questions.len(), false),
        None => json!({"on": "person"}),
    }
}

// ============================================================================
// A question: its answer from the hub
// ============================================================================

/// `hook wait-for-answer`: waits beside a question. When its person answered it
/// on the hub, it says so to the client. In any other case it ends without a
/// word.
pub(super) async fn wait() -> anyhow::Result<()> {
    let input = super::read_stdin_json()?;
    if let Some(answer) = answer_from_the_hub(input).await {
        println!("{answer}");
    }
    Ok(())
}

async fn answer_from_the_hub(input: Value) -> Option<Value> {
    let opened_ms = notices::now_unix_ms();
    let asked = input.get("tool_input")?.clone();
    let questions = Question::all_in(&asked)?;
    let card = Card::of(&input, opened_ms).filter(|card| card.tool == QUESTION)?;
    // Anywhere else the client shows the card only after its hooks.
    if !orders::is_attended() || !common::keeps_words(&input, &common::extract_cwd(&input)) {
        return None;
    }
    let mut open = Open::of(card, input)?;
    let (tells, mut hears) = mpsc::channel(8);
    tokio::spawn(listens(open.scope.clone(), open.key.clone(), tells));
    let mut dismissed = std::pin::pin!(dismissed());
    let (mut is_heard, mut has_line) = (false, true);
    let mut unread: Vec<String> = Vec::new();
    let mut asked_api: Option<Instant> = None;
    let mut said: Vec<String> = Vec::new();
    let mut answers: Vec<String> = Vec::new();
    let mut since_ms = opened_ms;
    loop {
        let soon = if open.said.is_none() {
            LOOKS_SOON
        } else {
            LOOKS_EVERY
        };
        tokio::select! {
            () = &mut dismissed => {
                open.takes_back().await;
                return None;
            }
            written = hears.recv(), if has_line => match written {
                Some(written) => {
                    is_heard = true;
                    unread.extend(written);
                }
                None => has_line = false,
            },
            () = tokio::time::sleep(soon) => {}
        }
        if open.is_over() {
            open.takes_back().await;
            return None;
        }
        if open.stood_ms() >= orders::SITS_FOR_MS {
            return None;
        }
        let may_ask = asked_api.is_none_or(|at| at.elapsed() >= ASK_TIMEOUT);
        if !unread.is_empty() && may_ask {
            asked_api = Some(Instant::now());
            if let Some(written) = open.written(&unread).await {
                asked_api = None;
                unread.clear();
                for ((id, words), question) in written.into_iter().zip(&questions[answers.len()..])
                {
                    said.push(id);
                    answers.push(question.answered_with(&words));
                    since_ms = notices::now_unix_ms();
                }
            }
        }
        if answers.len() == questions.len() {
            tokio::join!(open.has_said(&said), open.takes_back());
            return Some(answered(&asked, &questions, &answers));
        }
        if is_heard || !has_line || open.stood_ms() >= LINE_WAIT_MS {
            let nth = answers.len();
            let waiting = questions[nth].waits(nth + 1, questions.len(), is_heard);
            open.says(waiting, since_ms).await;
        }
    }
}

/// Holds a line to the API open and tells what people write to the agent: ids,
/// none with the first word, which says that the line is open. Ends when the
/// API has no such line.
async fn listens(scope: ResolvedHookScope, key: String, tells: mpsc::Sender<Vec<String>>) {
    // What waited for the agent before the question stood there answers
    // something else.
    let mut known: Option<Vec<String>> = None;
    let mut pause = orders::FIRST_PAUSE;
    loop {
        let begun = Instant::now();
        match orders::open_line(&scope, &key, "answer").await {
            Err(NoLine::Refused) => return,
            Err(NoLine::Lost) => {}
            Ok(mut line) => {
                let mut read = Vec::new();
                let limit = orders::LINE_IS_DEAD_AFTER;
                while let Ok(Ok(Some(chunk))) = tokio::time::timeout(limit, line.chunk()).await {
                    read.extend_from_slice(&chunk);
                    for says in orders::take_events(&mut read) {
                        let Some(written) = orders::written_in(&says) else {
                            if orders::tries_again(&says) {
                                continue;
                            }
                            return;
                        };
                        let is_first = known.is_none();
                        let known = known.get_or_insert_default();
                        let news: Vec<String> = written
                            .into_iter()
                            .filter(|id| !known.contains(id))
                            .collect();
                        known.extend(news.iter().cloned());
                        let news = if is_first { Vec::new() } else { news };
                        if tells.send(news).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        // A line that was open for a while is opened again soon.
        if begun.elapsed() > orders::LINE_IS_DEAD_AFTER {
            pause = orders::FIRST_PAUSE;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// The client ends the hook of a card that its person dismissed, and gives it a
/// second for that.
async fn dismissed() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut ends) = signal(SignalKind::terminate()) {
            ends.recv().await;
            return;
        }
    }
    std::future::pending::<()>().await;
}

// ============================================================================
// The seat
// ============================================================================

/// The file whose lock whoever speaks for a session's card holds, beside the
/// session's `state`.
pub(super) fn seat_of(state: &Path) -> PathBuf {
    state.with_extension("card")
}

/// Whether the hub is being told of a card of the session. What is written to
/// the agent meanwhile can be the answer, so nothing else takes it.
pub(super) fn stands_open(key: &str) -> bool {
    let Some(seat) = notices::session_path(key).map(|state| seat_of(&state)) else {
        return false;
    };
    File::open(seat).is_ok_and(|seat| fs2::FileExt::try_lock_shared(&seat).is_err())
}

/// Lets its holder speak for the session.
struct Seat {
    _lock: File,
}

impl Seat {
    fn take(key: &str) -> Option<Self> {
        let seat = seat_of(&notices::session_path(key)?);
        std::fs::create_dir_all(seat.parent()?).ok()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(seat)
            .ok()?;
        fs2::FileExt::try_lock_exclusive(&lock).ok()?;
        Some(Self { _lock: lock })
    }
}

#[cfg(test)]
#[path = "asks/tests.rs"]
mod tests;
