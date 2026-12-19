//! Clients that run ContextStream's session-start and prompt hooks under
//! hook names of their own.
//!
//! The `session-start` and `user-prompt-submit` hooks tell Codex from Claude
//! Code by what the client sends. That does not carry further: Qwen Code and
//! Factory Droid send Claude Code's fields. So setup writes each of these
//! clients a hook name that says who runs it (`droid-session-start`), and
//! this module holds what differs between them: what the client sends, what
//! it takes back, and what it calls ContextStream's tools.
//!
//! Each client's facts were measured with its own program and a local
//! stand-in for the model (2026-12-03); the version is named with each.
//!
//! One rule holds for all of them: the hook never costs the person their
//! message. Every one of these clients refuses the message when its prompt
//! hook exits with code 2 or answers `decision: "block"`, so a hook here
//! answers with context or with `{}`, and always exits 0.

use anyhow::Result;
use mcp_types::{build_harness_teaching_with_tool_prefix, HarnessId, HarnessTeachingDelivery};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use super::HookOutput;
use crate::setup::editors::Editor;

/// What Claude Code calls ContextStream's tools, and what the handlers write.
const CLAUDE_TOOL_PREFIX: &str = "mcp__contextstream__";

/// A client with hook names of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookHost {
    /// Factory Droid 1.26.0.
    Droid,
    /// GitHub Copilot CLI 1.0.119.
    Copilot,
    /// Gemini CLI 0.72.0.
    Gemini,
    /// Qwen Code 0.29.3.
    Qwen,
    /// Kimi Code CLI 2.9.0.
    Kimi,
}

/// The two hooks each of these clients gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEvent {
    /// Once when a session starts (for most of them again when it resumes).
    SessionStart,
    /// With each message of the person's.
    Prompt,
}

impl HostEvent {
    pub const ALL: [HostEvent; 2] = [HostEvent::SessionStart, HostEvent::Prompt];

    /// The hook that serves this event for Claude Code, whose handler these
    /// clients share.
    pub const fn shared_hook_name(self) -> &'static str {
        match self {
            HostEvent::SessionStart => "session-start",
            HostEvent::Prompt => "user-prompt-submit",
        }
    }

    /// Claude Code's name for the event: what the shared handlers read.
    pub const fn claude_event(self) -> &'static str {
        match self {
            HostEvent::SessionStart => "SessionStart",
            HostEvent::Prompt => "UserPromptSubmit",
        }
    }

    /// Seconds setup lets the client wait for this hook before it goes on
    /// without the hook's text: the session start reads more than a message
    /// does.
    pub const fn timeout_secs(self) -> u64 {
        match self {
            HostEvent::SessionStart => 15,
            HostEvent::Prompt => 10,
        }
    }

    /// How long the hook gives itself: it answers with nothing and ends
    /// before the client's own time for it runs out. A client ends a hook
    /// that runs over by ending the shell that started it, not the helper:
    /// Gemini CLI 0.72.0 then still waits for the helper to close its
    /// output, and Droid 1.26.0 shows the person a hook error.
    fn deadline(self) -> Duration {
        std::env::var("CONTEXTSTREAM_HOOK_DEADLINE_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(self.timeout_secs() - 3))
    }
}

/// How a client takes a hook's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerShape {
    /// `{"hookSpecificOutput":{"hookEventName":"<event>","additionalContext":"..."}}`.
    Specific,
    /// `{"additionalContext":"..."}`.
    TopLevel,
}

impl HookHost {
    pub const ALL: [HookHost; 5] = [
        HookHost::Droid,
        HookHost::Copilot,
        HookHost::Gemini,
        HookHost::Qwen,
        HookHost::Kimi,
    ];

    /// What this client's hook names start with.
    pub const fn id(self) -> &'static str {
        match self {
            HookHost::Droid => "droid",
            HookHost::Copilot => "copilot",
            HookHost::Gemini => "gemini",
            HookHost::Qwen => "qwen",
            HookHost::Kimi => "kimi",
        }
    }

    /// The hook setup writes for `event`: `droid-session-start`.
    pub fn hook_name(self, event: HostEvent) -> String {
        format!("{}-{}", self.id(), event.shared_hook_name())
    }

    pub const fn harness_id(self) -> HarnessId {
        match self {
            HookHost::Droid => HarnessId::FactoryDroid,
            HookHost::Copilot => HarnessId::CopilotCli,
            HookHost::Gemini => HarnessId::GeminiCli,
            HookHost::Qwen => HarnessId::QwenCode,
            HookHost::Kimi => HarnessId::KimiCode,
        }
    }

    pub const fn editor(self) -> Editor {
        match self {
            HookHost::Droid => Editor::FactoryDroid,
            HookHost::Copilot => Editor::CopilotCli,
            HookHost::Gemini => Editor::GeminiCli,
            HookHost::Qwen => Editor::QwenCode,
            HookHost::Kimi => Editor::KimiCode,
        }
    }

    /// The client `editor` is, when it has hook names of its own.
    pub fn for_editor(editor: &Editor) -> Option<Self> {
        Self::ALL.into_iter().find(|host| host.editor() == *editor)
    }

    /// The client's own name for `event`, which it keys its hook config by.
    pub const fn event_name(self, event: HostEvent) -> &'static str {
        match (self, event) {
            (HookHost::Copilot, HostEvent::SessionStart) => "sessionStart",
            (HookHost::Copilot, HostEvent::Prompt) => "userPromptSubmitted",
            (HookHost::Gemini, HostEvent::Prompt) => "BeforeAgent",
            (_, HostEvent::SessionStart) => "SessionStart",
            (_, HostEvent::Prompt) => "UserPromptSubmit",
        }
    }

    /// What the client puts before a tool's name when it lists ContextStream's
    /// tools to the model (the server is registered as `contextstream`).
    pub const fn tool_prefix(self) -> &'static str {
        match self {
            // `contextstream___init`.
            HookHost::Droid => "contextstream___",
            // `contextstream-init`.
            HookHost::Copilot => "contextstream-",
            // `mcp_contextstream_init`.
            HookHost::Gemini => "mcp_contextstream_",
            // `mcp__contextstream__init`, as Claude Code.
            HookHost::Qwen | HookHost::Kimi => CLAUDE_TOOL_PREFIX,
        }
    }

    const fn answer_shape(self) -> AnswerShape {
        match self {
            // Copilot CLI drops `hookSpecificOutput` and plain text; only a
            // top-level `additionalContext` reaches the model.
            HookHost::Copilot => AnswerShape::TopLevel,
            _ => AnswerShape::Specific,
        }
    }

    /// Whether the hook says itself that its text is a note from the system.
    /// These clients put the text into the conversation as a message of the
    /// person's with nothing around it; the others wrap it in a tag of their
    /// own (`<hook_context>`, `<qwen:user-prompt-submit-context>`,
    /// `<hook_result>`, Copilot's `<system_reminder>` around a prompt hook's
    /// text), and Gemini CLI and Qwen Code would also turn `<` and `>` of a
    /// tag written here into `&lt;` and `&gt;`.
    const fn frames_its_text(self, event: HostEvent) -> bool {
        matches!(
            (self, event),
            (HookHost::Droid, _) | (HookHost::Copilot, HostEvent::SessionStart)
        )
    }

    /// Whether the client shows a hook's `systemMessage` to the person next
    /// to delivering its context (Gemini CLI: `ℹ <message>`). The others
    /// drop it, or show it as a hook warning.
    pub(super) const fn shows_system_message(self) -> bool {
        matches!(self, HookHost::Gemini)
    }

    /// Whether the session-start hook's text waits for the prompt hook to
    /// hand it over. Gemini CLI 0.72.0 writes a session-start hook's text in
    /// front of the prompt of a run without a terminal, as one string, and a
    /// resumed session leaves out every message of the person's that starts
    /// with `<hook_context>`: the person's own words would go with it. What
    /// its `BeforeAgent` hook says is a part of its own after the prompt.
    const fn holds_session_start_text_for_the_prompt(self) -> bool {
        matches!(self, HookHost::Gemini)
    }

    /// A line for the start of a session about how the client reaches
    /// ContextStream's tools, where it does not list them to the model
    /// directly. The rules file cannot say it: it is one file for several
    /// clients.
    pub fn tools_note(self) -> Option<&'static str> {
        match self {
            HookHost::Droid => Some(
                "Droid lists ContextStream's tools as deferred. Load them once with `ToolSearch(query=\"select:contextstream___init,contextstream___context,contextstream___search\")`, then call them by those names; load another tool the same way when a call below names it.",
            ),
            HookHost::Qwen => Some(
                "Qwen Code reaches ContextStream's tools through its tool bridge. Load them once with `tool_search(query=\"select:mcp__contextstream__init,mcp__contextstream__context,mcp__contextstream__search\")`, then run one with `tool_call(name=\"mcp__contextstream__context\", arguments={...})`; load another tool the same way when a call below names it.",
            ),
            _ => None,
        }
    }

    /// The workflow reminder a hook shows when the client's rules file does
    /// not carry it, with the tools named as this client lists them.
    pub fn workflow_reminder(self) -> String {
        build_harness_teaching_with_tool_prefix(
            Some(self.harness_id()),
            HarnessTeachingDelivery::HookReminder,
            self.tool_prefix(),
        )
        .rendered_guidance
    }

    /// Whether the global rules file this client loads in every session, or
    /// the project rules file it reads in a session in `folder`, holds
    /// ContextStream's block: its sessions there carry the workflow already.
    pub fn rules_are_loaded(self, folder: &std::path::Path) -> bool {
        crate::setup::editor_rules_are_loaded(&self.editor(), folder)
    }

    /// `text` with ContextStream's tools named as this client lists them:
    /// Claude Code's names for them, and the short names the hooks' texts
    /// also use (`memory(action="list_docs")`).
    pub fn name_tools(self, text: &str) -> String {
        let prefix = self.tool_prefix();
        if prefix == CLAUDE_TOOL_PREFIX {
            with_full_tool_names(text, prefix)
        } else {
            with_full_tool_names(&text.replace(CLAUDE_TOOL_PREFIX, prefix), prefix)
        }
    }
}

/// ContextStream's tools that the hooks' texts call by their short names.
const SHORT_TOOL_NAMES: [&str; 13] = [
    "capsule",
    "context",
    "coordination",
    "entity",
    "graph",
    "init",
    "instruct",
    "media",
    "memory",
    "project",
    "search",
    "session",
    "skill",
];

/// What a call of one of them goes on with after its name. A hook's text
/// also carries lessons and notes a person wrote, where `search(` can be a
/// function of their own: only a name followed by one of ContextStream's
/// argument names is taken for a call of ContextStream's.
const CALL_OPENINGS: [&str; 5] = [
    "(action=",
    "(kind=",
    "(mode=",
    "(folder_path=",
    "(user_message=",
];

/// `text` with `prefix` in front of each short tool name that starts a call.
/// A name that already has a prefix, or is the end of a longer word, stays.
fn with_full_tool_names(text: &str, prefix: &str) -> String {
    let mut named = String::with_capacity(text.len() + 512);
    let mut rest = text;
    let mut before: Option<char> = None;
    'text: while let Some(next) = rest.chars().next() {
        let starts_a_name = !before
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '\'' | '"'));
        if starts_a_name {
            for name in SHORT_TOOL_NAMES {
                let Some(after) = rest.strip_prefix(name) else {
                    continue;
                };
                if CALL_OPENINGS
                    .iter()
                    .any(|opening| after.starts_with(opening))
                {
                    named.push_str(prefix);
                    named.push_str(name);
                    before = name.chars().last();
                    rest = after;
                    continue 'text;
                }
            }
        }
        named.push(next);
        before = Some(next);
        rest = &rest[next.len_utf8()..];
    }
    named
}

/// The client and event a hook name of this module's names:
/// `droid-user-prompt-submit` is Droid's prompt hook.
pub fn split_hook_name(name: &str) -> Option<(HookHost, HostEvent)> {
    HookHost::ALL.into_iter().find_map(|host| {
        let event = name.strip_prefix(host.id())?.strip_prefix('-')?;
        HostEvent::ALL
            .into_iter()
            .find(|candidate| candidate.shared_hook_name() == event)
            .map(|event| (host, event))
    })
}

/// The client and event this hook process was started for. A hook process
/// serves one event, so one value is enough.
static NAMED: OnceLock<(HookHost, HostEvent)> = OnceLock::new();

/// The client whose hook this process is, when its hook name says so.
pub(crate) fn named() -> Option<(HookHost, HostEvent)> {
    NAMED.get().copied()
}

/// The client alone.
pub(crate) fn named_host() -> Option<HookHost> {
    named().map(|(host, _)| host)
}

/// Run the hook `host` installed for `event`. It ends with an answer the
/// client accepts and with exit code 0 whatever happens inside: an error or
/// a panic in ContextStream's code is no reason to keep a message from the
/// model (Gemini CLI refuses the message for any exit code but 0 and 1 that
/// comes with text, a panic's included).
///
/// In a folder where ContextStream is off the answer is the `{}` of the
/// machine-wide switch ([`off_folder_answer`]), except at a session start
/// that links the folder or tells the person one line. A session whose start
/// linked its folder keeps the connection it made while the folder was off,
/// and its hooks answer `{}` until it starts again ([`stays_quiet`]). The
/// folder is learned from the hook's input once the deadline runs, so an
/// input that never comes is not waited for past it.
pub(super) async fn run(host: HookHost, event: HostEvent) -> Result<()> {
    let _ = NAMED.set((host, event));
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        std::process::exit(0);
    }));
    if super::editor_hooks_disabled() {
        println!("{{}}");
        return Ok(());
    }
    let deadline = event.deadline();
    std::thread::spawn(move || {
        std::thread::sleep(deadline);
        if claim_the_answer() {
            println!("{{}}");
        }
        // The client waits for this process to close its output, so what
        // is left of it after the answer is not worth the person's wait.
        // (State files are written whole and locked with locks the system
        // lets go of when a process ends.)
        let _ = std::io::Write::flush(&mut std::io::stdout());
        std::process::exit(0);
    });
    let folder = super::folder::of_hook(true, None);
    let input = adapt_input_for(host, event, folder.input.clone().unwrap_or(Value::Null));
    if let Some(decision) = folder.off() {
        let answer = off_folder_answer(host, event, &input, decision).await;
        if claim_the_answer() {
            println!("{answer}");
        }
        return Ok(());
    }
    if stays_quiet(event, &input) {
        if claim_the_answer() {
            println!("{{}}");
        }
        return Ok(());
    }
    // On in this folder (`super::dispatch_hook` does the same).
    super::common::allow_machine_workspace_fill_in();
    let result = match event {
        HostEvent::SessionStart => super::session_start::handle().await,
        HostEvent::Prompt => super::user_prompt_submit::handle().await,
    };
    // As for every client's session start and prompt (`super::dispatch_hook`).
    crate::helper_update::start_if_due();
    if let Err(error) = result {
        eprintln!("ContextStream {} hook: {error}", host.hook_name(event));
        if claim_the_answer() {
            println!("{{}}");
        }
    }
    Ok(())
}

/// The one line a named client's hook prints in a folder where ContextStream
/// is off. At a session start in a folder that is plainly one of the
/// person's projects, the folder is linked (`crate::first_session`): on from
/// the session's next start, which a client that shows the person a message
/// the model does not read says, and the others leave unsaid. Else, where
/// the client has that place, one line at most, as Claude Code's hook says
/// it (the list cannot be read; the account's choice changed; else, once for
/// a folder that looks like a project, how to turn ContextStream on there).
async fn off_folder_answer(
    host: HookHost,
    event: HostEvent,
    input: &Value,
    decision: &mcp_session::active::ActiveDecision,
) -> String {
    use crate::first_session::Client;
    if event != HostEvent::SessionStart {
        return "{}".to_string();
    }
    let context = super::folder::context();
    let client = if host.shows_system_message() {
        Client::ShowsMessages
    } else {
        Client::NoPlace
    };
    let notice = match crate::first_session::link_at_session_start(
        input, client, decision, &context,
    )
    .await
    {
        Some(linked) => linked.line,
        None if client == Client::ShowsMessages => {
            super::session_start::unreadable_list_notice(input, decision)
                .or_else(|| super::session_start::account_choice_notice(input))
                .or_else(|| {
                    crate::first_session::offer_at_session_start(input, client, decision, &context)
                })
        }
        None => None,
    };
    match notice {
        Some(notice) => serde_json::json!({ "systemMessage": notice }).to_string(),
        None => "{}".to_string(),
    }
}

/// Whether the hook answers `{}` in a folder where ContextStream is on: its
/// session start linked the folder, and the session keeps the connection it
/// made while the folder was off (`crate::first_session::quiet_session`).
/// A session start that connects again (a resume) ends that.
fn stays_quiet(event: HostEvent, input: &Value) -> bool {
    let context = super::folder::context();
    if !crate::first_session::quiet_session(&context, input) {
        return false;
    }
    if event == HostEvent::SessionStart && crate::first_session::starts_a_connection(input) {
        crate::first_session::end_quiet_session(&context, input);
        return false;
    }
    true
}

/// Whether the one answer this hook process gives has been taken.
static ANSWERED: AtomicBool = AtomicBool::new(false);

/// Take the one answer this process gives its client. `false` when it is
/// taken already: the handler and the deadline never both write.
pub(super) fn claim_the_answer() -> bool {
    !ANSWERED.swap(true, Ordering::SeqCst)
}

/// The client's id for the conversation the hook runs in.
static SESSION: OnceLock<Option<String>> = OnceLock::new();

/// What the shared handlers read, from what the named client sent: Claude
/// Code's field names, the event by Claude Code's name, and the person's
/// message as one string. Input that is no object, and a hook no client is
/// named for, are returned as they came.
pub(crate) fn adapt_input(input: Value) -> Value {
    match named() {
        Some((host, event)) => {
            let input = adapt_input_for(host, event, input);
            let _ = SESSION.set(super::common::host_session_key(&input));
            input
        }
        None => input,
    }
}

fn adapt_input_for(host: HookHost, event: HostEvent, mut input: Value) -> Value {
    let Some(object) = input.as_object_mut() else {
        return input;
    };
    let text = |object: &serde_json::Map<String, Value>, field: &str| {
        object
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    // Copilot CLI sends `sessionId` and no event name.
    if text(object, "session_id").is_none() {
        if let Some(id) = text(object, "sessionId") {
            object.insert("session_id".to_string(), Value::String(id));
        }
    }
    object.insert(
        "hook_event_name".to_string(),
        Value::String(event.claude_event().to_string()),
    );
    // Kimi Code sends the message as a list of parts.
    if let Some(Value::Array(parts)) = object.get("prompt") {
        let joined = parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        object.insert("prompt".to_string(), Value::String(joined));
    }
    if host == HookHost::Gemini {
        // A headless Gemini CLI run puts the session-start hook's own text
        // in front of the message it hands the prompt hook.
        if let Some(prompt) = object.get("prompt").and_then(Value::as_str) {
            let own = without_leading_hook_context(prompt);
            if own.len() != prompt.len() {
                let own = own.to_string();
                object.insert("prompt".to_string(), Value::String(own));
            }
        }
    }
    if host == HookHost::Copilot && text(object, "source").as_deref() == Some("new") {
        object.insert("source".to_string(), Value::String("startup".to_string()));
    }
    input
}

/// `prompt` without the `<hook_context>...</hook_context>` blocks Gemini CLI
/// put in front of it.
fn without_leading_hook_context(prompt: &str) -> &str {
    const OPEN: &str = "<hook_context>";
    const CLOSE: &str = "</hook_context>";
    let mut rest = prompt;
    while let Some(after_open) = rest.trim_start().strip_prefix(OPEN) {
        match after_open.find(CLOSE) {
            Some(end) => rest = &after_open[end + CLOSE.len()..],
            None => break,
        }
    }
    if rest.len() == prompt.len() {
        prompt
    } else {
        rest.trim_start()
    }
}

/// The answer the named client accepts for `output`, when a client is named.
/// `None` as well when this process has given its answer already.
pub(super) fn render(output: &HookOutput) -> Option<Option<String>> {
    let (host, event) = named()?;
    if !claim_the_answer() {
        return Some(None);
    }
    let mut context = context_for(host, output);
    if host.holds_session_start_text_for_the_prompt() {
        let session = SESSION.get().cloned().flatten();
        match event {
            HostEvent::SessionStart => {
                if let Some(text) = context.take() {
                    held_text::keep(host, session.as_deref(), &text);
                }
            }
            HostEvent::Prompt => {
                if let Some(held) = held_text::read(host, session.as_deref()) {
                    context = Some(match context {
                        Some(own) => format!("{held}\n\n{own}"),
                        None => held,
                    });
                }
            }
        }
    }
    Some(Some(answer_for(host, event, context.as_deref(), output)))
}

/// This process's answer is printed (`super::answer`, through which a
/// named client's prompt answer is printed): what it carried for the client
/// is given (the session-start text a prompt's answer took along).
pub(super) fn answer_printed() {
    held_text::given();
}

/// The text `output` carries for the model, with ContextStream's tools named
/// as `host` lists them.
fn context_for(host: HookHost, output: &HookOutput) -> Option<String> {
    output
        .hook_specific_output
        .as_ref()
        .and_then(|specific| specific.additional_context.as_deref())
        .or(output.additional_context.as_deref())
        .map(str::trim_end)
        .filter(|text| !text.trim().is_empty())
        .map(|text| host.name_tools(text))
}

/// What `host` is sent for `output`: the context it carries, in the one shape
/// the client hands on to the model, and nothing else. Whatever could keep
/// the person's message from the model (`decision`, `continue`, a permission
/// decision) is left out, and an answer without context is `{}`.
#[cfg(test)]
fn render_for(host: HookHost, event: HostEvent, output: &HookOutput) -> String {
    answer_for(host, event, context_for(host, output).as_deref(), output)
}

/// The answer that hands `context` to `host`'s model.
fn answer_for(
    host: HookHost,
    event: HostEvent,
    context: Option<&str>,
    output: &HookOutput,
) -> String {
    let mut answer = serde_json::Map::new();
    if let Some(text) = context {
        let text = if host.frames_its_text(event) {
            format!("<system-reminder>\n{text}\n</system-reminder>")
        } else {
            text.to_string()
        };
        match host.answer_shape() {
            AnswerShape::Specific => {
                answer.insert(
                    "hookSpecificOutput".to_string(),
                    json!({
                        "hookEventName": host.event_name(event),
                        "additionalContext": text,
                    }),
                );
            }
            AnswerShape::TopLevel => {
                answer.insert("additionalContext".to_string(), Value::String(text));
            }
        }
    }
    if host.shows_system_message() {
        if let Some(message) = output
            .system_message
            .as_deref()
            .filter(|message| !message.trim().is_empty())
        {
            answer.insert(
                "systemMessage".to_string(),
                Value::String(message.to_string()),
            );
        }
    }
    Value::Object(answer).to_string()
}

/// A session-start hook's text, kept until the session's next prompt hook
/// hands it to the model (see
/// [`HookHost::holds_session_start_text_for_the_prompt`]). One file a
/// session, readable by the person alone, under ContextStream's own folder.
mod held_text {
    use super::HookHost;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    /// A text nobody took in this time belongs to a session that is over.
    const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

    fn folder() -> Option<PathBuf> {
        super::super::durable_capture::state_dir().map(|dir| dir.join("held-hook-text"))
    }

    fn file(host: HookHost, session: &str) -> Option<PathBuf> {
        let name = hex::encode(Sha256::digest(format!("{}:{session}", host.id())));
        folder().map(|dir| dir.join(format!("{name}.txt")))
    }

    /// Keep `text` for the session's next prompt hook. Without a session id,
    /// or when the file cannot be written, the text is dropped: the prompt
    /// hook's own text still carries the workflow.
    pub(super) fn keep(host: HookHost, session: Option<&str>, text: &str) {
        let Some(path) = session.and_then(|session| file(host, session)) else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        forget_old(dir);
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        let written = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(text.as_bytes())?;
            std::fs::rename(&temporary, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
    }

    /// The file of the text this process's answer carries, given up once
    /// that answer is printed ([`given`]).
    static CARRIED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

    /// The text kept for this session. It is kept until the answer that
    /// carries it is printed ([`given`]): an answer never printed (the
    /// client has gone, the output fails) leaves it for the next prompt.
    pub(super) fn read(host: HookHost, session: Option<&str>) -> Option<String> {
        let path = file(host, session?)?;
        let text = std::fs::read_to_string(&path).ok()?;
        if text.trim().is_empty() {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        *CARRIED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
        Some(text)
    }

    /// The answer that carries the text [`read`] gave is printed: it is no
    /// longer kept.
    pub(super) fn given() {
        let carried = CARRIED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(path) = carried {
            let _ = std::fs::remove_file(path);
        }
    }

    fn forget_old(dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > KEPT_FOR);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_name_names_its_client_and_event() {
        for host in HookHost::ALL {
            for event in HostEvent::ALL {
                assert_eq!(split_hook_name(&host.hook_name(event)), Some((host, event)));
            }
        }
        assert_eq!(
            split_hook_name("droid-user-prompt-submit"),
            Some((HookHost::Droid, HostEvent::Prompt))
        );
        // Claude Code's and Codex's own hooks, Antigravity's, and a name
        // that only starts like a client's.
        for other in [
            "session-start",
            "user-prompt-submit",
            "agy-session-start",
            "droid-stop",
            "droidsession-start",
            "qwen-",
        ] {
            assert_eq!(split_hook_name(other), None, "{other}");
        }
    }

    #[test]
    fn every_client_is_an_editor_setup_knows_under_the_same_harness() {
        for host in HookHost::ALL {
            assert_eq!(host.editor().harness_id(), host.harness_id(), "{host:?}");
            assert_eq!(HookHost::for_editor(&host.editor()), Some(host));
        }
        assert_eq!(HookHost::for_editor(&Editor::ClaudeCode), None);
        assert_eq!(HookHost::for_editor(&Editor::Codex), None);
    }

    fn context(text: &str) -> HookOutput {
        HookOutput {
            hook_specific_output: Some(super::super::HookSpecificOutput {
                hook_event_name: Some("UserPromptSubmit".to_string()),
                additional_context: Some(text.to_string()),
                ..Default::default()
            }),
            ..HookOutput::empty()
        }
    }

    fn rendered(host: HookHost, event: HostEvent, output: &HookOutput) -> Value {
        serde_json::from_str(&render_for(host, event, output)).expect("JSON")
    }

    #[test]
    fn each_client_gets_the_one_shape_it_hands_to_the_model() {
        let output = context("call `mcp__contextstream__context(user_message=\"...\")`");
        for host in HookHost::ALL {
            for event in HostEvent::ALL {
                let answer = rendered(host, event, &output);
                let text = match host {
                    HookHost::Copilot => {
                        assert!(answer.get("hookSpecificOutput").is_none(), "{answer}");
                        answer["additionalContext"].as_str().unwrap()
                    }
                    _ => {
                        assert!(answer.get("additionalContext").is_none(), "{answer}");
                        assert_eq!(
                            answer["hookSpecificOutput"]["hookEventName"],
                            host.event_name(event),
                            "{host:?}"
                        );
                        answer["hookSpecificOutput"]["additionalContext"]
                            .as_str()
                            .unwrap()
                    }
                };
                assert!(
                    text.contains(&format!("{}context(", host.tool_prefix())),
                    "{host:?}: {text}"
                );
                assert_eq!(
                    text.starts_with("<system-reminder>\n"),
                    host.frames_its_text(event),
                    "{host:?} {event:?}: {text}"
                );
            }
        }
        // Gemini CLI names its prompt event and its tools its own way.
        let answer = rendered(HookHost::Gemini, HostEvent::Prompt, &output);
        assert_eq!(answer["hookSpecificOutput"]["hookEventName"], "BeforeAgent");
        assert!(answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("`mcp_contextstream_context("));
    }

    #[test]
    fn a_short_tool_name_that_starts_a_call_gets_the_clients_prefix() {
        let text = "list docs via memory(action=\"list_docs\"), then `search(mode=\"auto\")` \
                    or `mcp__contextstream__entity(kind=\"ticket\")`. Left alone: `context()`, \
                    'session'(smart_search), my_search(mode=\"x\"), db.session(action=\"y\"), \
                    research(mode=\"z\") and a search(query) of the person's own.";
        assert_eq!(
            HookHost::Copilot.name_tools(text),
            "list docs via contextstream-memory(action=\"list_docs\"), then \
             `contextstream-search(mode=\"auto\")` or `contextstream-entity(kind=\"ticket\")`. \
             Left alone: `context()`, 'session'(smart_search), my_search(mode=\"x\"), \
             db.session(action=\"y\"), research(mode=\"z\") and a search(query) of the \
             person's own."
        );
        // Where the client's names are Claude Code's, the short ones still
        // get them.
        let qwen = HookHost::Qwen.name_tools(text);
        assert!(
            qwen.contains("via mcp__contextstream__memory(action="),
            "{qwen}"
        );
        assert!(qwen.contains("`mcp__contextstream__entity(kind="), "{qwen}");
        // A name that has its prefix keeps the one.
        for host in HookHost::ALL {
            let once = host.name_tools(text);
            assert_eq!(host.name_tools(&once), once, "{host:?}");
            assert!(
                !once.contains(&format!("{0}{0}", host.tool_prefix())),
                "{host:?}: {once}"
            );
        }
    }

    #[test]
    fn nothing_that_could_refuse_the_message_is_ever_sent() {
        let mut output = context("text");
        output.decision = Some("block".to_string());
        output.reason = Some("no".to_string());
        output.continue_processing = Some(false);
        output.stop_reason = Some("stop".to_string());
        output.suppress_output = Some(true);
        output.system_message = Some("for the person".to_string());
        if let Some(specific) = output.hook_specific_output.as_mut() {
            specific.permission_decision = Some("deny".to_string());
            specific.permission_decision_reason = Some("no".to_string());
        }
        for host in HookHost::ALL {
            let answer = rendered(host, HostEvent::Prompt, &output);
            let text = answer.to_string();
            for field in [
                "decision",
                "reason",
                "continue",
                "stopReason",
                "suppressOutput",
                "permissionDecision",
            ] {
                assert!(!text.contains(&format!("\"{field}\"")), "{host:?}: {text}");
            }
            assert_eq!(
                answer.get("systemMessage").is_some(),
                host == HookHost::Gemini,
                "{host:?}"
            );
        }
        // A block with no context at all is an empty answer, not a block.
        let block = HookOutput::block("no");
        for host in HookHost::ALL {
            assert_eq!(render_for(host, HostEvent::Prompt, &block), "{}");
            assert_eq!(
                render_for(host, HostEvent::SessionStart, &HookOutput::empty()),
                "{}"
            );
        }
    }

    #[test]
    fn a_top_level_context_is_taken_as_well() {
        // A handler that ran before the event's name was known writes its
        // text at the top level.
        let output = HookOutput {
            additional_context: Some("text".to_string()),
            ..HookOutput::empty()
        };
        let answer = rendered(HookHost::Qwen, HostEvent::SessionStart, &output);
        assert_eq!(answer["hookSpecificOutput"]["additionalContext"], "text");
        assert_eq!(
            answer["hookSpecificOutput"]["hookEventName"],
            "SessionStart"
        );
    }

    #[test]
    fn what_each_client_sends_reads_as_claude_codes_input() {
        // Kimi Code 2.9.0: the message is a list of parts.
        let kimi = adapt_input_for(
            HookHost::Kimi,
            HostEvent::Prompt,
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "session_11111111-2222-4333-8444-555555555555",
                "cwd": "/work/project",
                "client_type": "kimi_code_cli",
                "prompt": [
                    {"type": "text", "text": "rename the helper"},
                    {"type": "image", "url": "file:///tmp/shot.png"},
                    {"type": "text", "text": "and its test"}
                ],
                "is_steer": false
            }),
        );
        assert_eq!(kimi["prompt"], "rename the helper\nand its test");
        assert_eq!(kimi["cwd"], "/work/project");

        // Copilot CLI 1.0.119: camelCase, no event name.
        let copilot = adapt_input_for(
            HookHost::Copilot,
            HostEvent::SessionStart,
            json!({
                "sessionId": "11111111-2222-4333-8444-555555555555",
                "timestamp": 1796310742759u64,
                "cwd": "/work/project",
                "source": "new",
                "initialPrompt": "say hi"
            }),
        );
        assert_eq!(
            copilot["session_id"],
            "11111111-2222-4333-8444-555555555555"
        );
        assert_eq!(copilot["hook_event_name"], "SessionStart");
        assert_eq!(copilot["source"], "startup");
        let resumed = adapt_input_for(
            HookHost::Copilot,
            HostEvent::SessionStart,
            json!({"sessionId": "s", "cwd": "/work", "source": "resume"}),
        );
        assert_eq!(resumed["source"], "resume");

        // Gemini CLI 0.72.0: its own event name, and in a headless run the
        // session-start hook's text in front of the message.
        let gemini = adapt_input_for(
            HookHost::Gemini,
            HostEvent::Prompt,
            json!({
                "session_id": "s",
                "cwd": "/work/project",
                "hook_event_name": "BeforeAgent",
                "timestamp": "2026-12-03T15:16:09.887Z",
                "prompt": "<hook_context>ContextStream &lt;note&gt;\nline two</hook_context>\n\nsay hi"
            }),
        );
        assert_eq!(gemini["hook_event_name"], "UserPromptSubmit");
        assert_eq!(gemini["prompt"], "say hi");
        let typed = adapt_input_for(
            HookHost::Gemini,
            HostEvent::Prompt,
            json!({"prompt": "what does <hook_context> mean here"}),
        );
        assert_eq!(typed["prompt"], "what does <hook_context> mean here");

        // No object, no change.
        assert_eq!(
            adapt_input_for(HookHost::Droid, HostEvent::Prompt, json!("text")),
            json!("text")
        );
    }

    #[test]
    fn the_workflow_reminder_names_the_tools_as_the_client_lists_them() {
        for host in HookHost::ALL {
            let reminder = host.workflow_reminder();
            assert!(reminder.contains("CONTEXTSTREAM WORKFLOW"), "{host:?}");
            assert!(
                reminder.contains(&format!("`{}init(", host.tool_prefix())),
                "{host:?}: {reminder}"
            );
        }
        assert!(!HookHost::Droid
            .workflow_reminder()
            .contains("mcp__contextstream__"));
        // The note about deferred tools uses the same names.
        for host in HookHost::ALL {
            if let Some(note) = host.tools_note() {
                assert!(
                    note.contains(&format!("{}init", host.tool_prefix())),
                    "{host:?}"
                );
                assert_eq!(host.name_tools(note), note, "{host:?}");
            }
        }
    }
}
