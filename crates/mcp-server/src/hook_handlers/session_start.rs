//! SessionStart hook handler.
//!
//! Injects initial context when a Claude Code, Cursor or Codex session
//! begins (for Codex also when it resumes, clears or compacts).
//! Fetches lessons, decisions, plans, and preferences from ContextStream.

use anyhow::Result;
use mcp_types::{build_harness_teaching, HarnessId, HarnessTeachingDelivery};
use serde_json::Value;
use std::path::Path;

use super::common::{load_config, ApiConfig};
use super::prompt_state;
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// What a session start in a folder where ContextStream is off tells the
/// person: nothing, unless this machine's list of folders cannot be read
/// (ContextStream is then off everywhere and nothing else says why). Told
/// when the session starts, resumes or is cleared, not again when it
/// compacts, and only where the client has a place for a message to the
/// person that the model does not read (`systemMessage`; Cursor has none).
pub(super) fn unreadable_list_notice(
    input: &Value,
    decision: &mcp_session::active::ActiveDecision,
) -> Option<String> {
    let source = input
        .get("trigger")
        .or_else(|| input.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("startup");
    if source == "compact" || super::input_is_cursor(input) {
        return None;
    }
    super::folder::unreadable_list_notice(decision)
}

/// What a session start tells the person, once, after this machine began to
/// follow another choice of the account (`crate::active_account`): which it
/// is, and the command that chooses differently for this machine. Local
/// files only. Told where [`unreadable_list_notice`] is told: not at a
/// compaction, and not to a client with no place for a message to the
/// person (Cursor, and a named client that drops a hook's `systemMessage`),
/// which leaves it for a session that has one. It is told in a folder that
/// is off as well: under the account's `projects` that is where the person
/// sees the change.
pub(super) fn account_choice_notice(input: &Value) -> Option<String> {
    let source = input
        .get("trigger")
        .or_else(|| input.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("startup");
    let no_place_for_it = super::input_is_cursor(input)
        || super::host::named_host().is_some_and(|host| !host.shows_system_message());
    if source == "compact" || no_place_for_it {
        return None;
    }
    crate::active_account::take_notice(&super::folder::context())
}

/// What a session start tells the person, once for each release the
/// background update installed into the copy the editor runs
/// (`crate::helper_update`): that the copy the shell runs is older, and the
/// one command that updates it. Local files only, nothing is run. Told where
/// [`account_choice_notice`] is told: not at a compaction, and not to a
/// client with no place for a message to the person, which leaves it for a
/// session that has one.
fn shell_copy_notice(input: &Value) -> Option<crate::helper_update::PendingNotice> {
    let source = input
        .get("trigger")
        .or_else(|| input.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("startup");
    let no_place_for_it = super::input_is_cursor(input)
        || super::host::named_host().is_some_and(|host| !host.shows_system_message());
    if source == "compact" || no_place_for_it {
        return None;
    }
    crate::helper_update::pending_notice()
}

/// The line this session start tells the person first: that it linked the
/// folder, which is on now (`crate::first_session`). Set by the dispatcher
/// before the handler runs; one hook process serves one session start.
static TOLD_FIRST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Tell the person `line` with this session start's text.
pub(super) fn tell_the_person_first(line: String) {
    *TOLD_FIRST.lock().unwrap_or_else(|err| err.into_inner()) = Some(line);
}

fn take_told_first() -> Option<String> {
    TOLD_FIRST
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
}

/// Handle the SessionStart hook.
pub async fn handle() -> Result<()> {
    if std::env::var("CONTEXTSTREAM_SESSION_INIT_ENABLED")
        .map(|v| v == "false")
        .unwrap_or(false)
    {
        // No start text; a folder linked just now is still told.
        let output = match take_told_first() {
            Some(line) => HookOutput::system_message(line),
            None => HookOutput::empty(),
        };
        write_stdout_json(&output)?;
        return Ok(());
    }

    let input = read_stdin_json()?;
    let session_id = input
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let trigger = input
        .get("trigger")
        .or_else(|| input.get("source"))
        .and_then(|v| v.as_str())
        .unwrap_or("startup");

    // Read cwd from input (not just current_dir). Cursor's `sessionStart`
    // names no `cwd`, only its `workspace_roots`, and the process of a hook
    // in `~/.cursor/hooks.json` need not run in the workspace: the session's
    // folder is its first root, as for every other hook of Cursor's and for
    // the dispatcher's decision of whether ContextStream is on
    // (`super::folder`).
    let cwd = super::common::extract_cwd(&input);

    // Startup, resume or compact (the installed matcher; /clear starts a new
    // session id, which has no state): what the prompt hook showed earlier
    // is not in the model's view now, so its next prompt is delivered in full.
    // Claude Code and Cursor: that is first said with a marker that takes no
    // lock (so it cannot wait or fail); the text is written next, and the
    // window is started over after it (the end of this function), which
    // takes the marker back. A session start stopped at any point before
    // that end leaves the marker, and the next prompt delivered in full; a
    // session state that another hook holds never keeps the text back.
    // Codex and the clients with hook names of their own (`super::host`)
    // keep the reset before the text. Those clients keep a resumed session's
    // earlier messages with that text in them (seen with each one's own
    // program: Droid, Copilot CLI and Kimi Code replay them, Qwen Code keeps
    // the text and drops a second copy itself, Gemini CLI keeps the part
    // after the person's words where the text goes), so a resume does not
    // make all of it new again.
    let named = super::host::named_host();
    let codex = super::input_is_codex(&input);
    let resumed_with_its_text = trigger == "resume" && named.is_some();
    if (codex || named.is_some()) && !resumed_with_its_text {
        super::mid_run_notices::reset_prompt_standing_window(&input, &cwd);
    } else if !codex && named.is_none() {
        super::mid_run_notices::invalidate_prompt_standing_window(&input, &cwd);
    }

    // Keep the gate specific to the host session. Replayed startup/resume
    // events and parallel sessions in this checkout must not reset it.
    // Codex has no hook that reads the gate, and neither has a client with
    // hook names of its own (`super::host`). The gate's state is waited for
    // within the hook's budget for its records: a gate another process holds
    // stays as it was rather than keep the text back.
    prompt_state::cleanup_stale(360);
    if !codex && named.is_none() {
        prompt_state::mark_session_init_required(
            &cwd,
            &input,
            super::mid_run_notices::hook_state_wait(&input),
        );
    }

    // An old ContextStream key in this folder's editor configs: replaced, or
    // for Claude Code overridden for this folder, before anything reads one.
    let old_keys = crate::setup::mcp_config::old_keys::at_session_start(
        &cwd,
        trigger,
        !codex && named.is_none() && !super::input_is_cursor(&input),
        !super::input_is_cursor(&input) && named.is_none_or(|host| host.shows_system_message()),
    );

    let config = super::mid_run_notices::resolve_hook_scope(&input, &cwd).config;

    // Check index status for the current project
    let index_info = match check_index_status(&cwd) {
        IndexInfo::NotIndexed => checkout_sync_status(&cwd).unwrap_or(IndexInfo::NotIndexed),
        known => known,
    };
    if matches!(index_info, IndexInfo::NotLinked) {
        // A folder an earlier session recorded is in the bridge's next audit.
        let _ = crate::watch::request_link_audit();
    }

    // Try to fetch compact restore state and startup context from API in
    // parallel so SessionStart can stay under the hook timeout budget.
    let cursor = super::input_is_cursor(&input);
    let context_fut = async {
        if config.api_key.is_empty() {
            (None, None, None, None)
        } else {
            tokio::join!(
                async {
                    if session_id.is_empty() {
                        None
                    } else {
                        fetch_restore_context(&config, session_id, trigger).await
                    }
                },
                fetch_initial_context(&config),
                fetch_hook_context(
                    &config,
                    session_id,
                    &cwd,
                    cursor,
                    super::client_name(&input),
                ),
                ensure_remote_checks_hints(&config),
            )
        }
    };

    // Reconcile unflushed local edits (P6 content freshness): drain
    // `dirty-files.json` concurrently with the context fetch so it adds no
    // latency to the session-start budget. Best-effort + bounded + non-billed.
    // A guest trial on this machine: one compact status line (no network and
    // no line without a saved trial; bounded and failure-tolerant otherwise).
    let guest_fut = async {
        if config.api_key.is_empty() {
            None
        } else {
            crate::guest_trial::session_start_hook_line(&config.api_url, &config.api_key).await
        }
    };
    // Drain pending edits in a separate process so startup can proceed.
    // The first search waits for uploads in `dirty_drain::drain_now_sync`.
    // The same process asks for the account's choice of where ContextStream
    // is on (`crate::active_account`), so that adds nothing to this hook.
    let drain_fut = async {
        if !super::post_tool_use::spawn_session_start_drain(&cwd) {
            super::dirty_drain::drain_at_session_start(std::time::Duration::from_secs(8)).await;
        }
    };
    let ((restored_context, context, hook_context, refreshed_hints), _, guest_line) =
        tokio::join!(context_fut, drain_fut, guest_fut);

    let harness_id = if super::input_is_cursor(&input) {
        HarnessId::Cursor
    } else if codex {
        HarnessId::Codex
    } else {
        HarnessId::ClaudeCode
    };
    // Claude Code loads `~/.claude/CLAUDE.md` in every session, Codex its
    // global `AGENTS.md`, and a named client its own global rules file;
    // Codex and the named clients also read the project's rules file in the
    // session's folder, which is where their block is under the setting
    // `projects`. When one of them holds the rules block, repeating its
    // workflow and reminders here would consume context on each model call.
    let rules_loaded = if let Some(client) = named {
        client.rules_are_loaded(Path::new(&cwd))
    } else if super::input_is_cursor(&input) {
        false
    } else if codex {
        crate::setup::codex_rules_are_loaded(Path::new(&cwd))
    } else {
        crate::setup::claude_code_rules_are_loaded()
    };
    // A Claude Code session whose rules file holds the block gets the short
    // text: only what the rules cannot say, which is this folder's `init`
    // call, the state of its index, and what the account holds for every
    // turn. Cursor and Codex get what they got before.
    // Codex and the clients with hook names of their own keep the text
    // they had.
    let lean = rules_loaded && !codex && named.is_none() && !super::input_is_cursor(&input);
    let mut output_text = if lean {
        String::new()
    } else {
        String::from("\u{2b21} ContextStream \u{2014} Smart Context & Memory\n")
    };
    if !rules_loaded {
        let reminder = match named {
            Some(client) => client.workflow_reminder(),
            None => {
                build_harness_teaching(Some(harness_id), HarnessTeachingDelivery::HookReminder)
                    .rendered_guidance
            }
        };
        output_text.push('\n');
        output_text.push_str(&reminder);
        output_text.push('\n');
    }
    // How this client reaches the tools, where it does not list them itself.
    if let Some(note) = named.and_then(|client| client.tools_note()) {
        output_text.push('\n');
        output_text.push_str(note);
        output_text.push('\n');
    }
    if let Some(line) = linked_init_line(&cwd, &config, lean) {
        // Opt-in prototype (ticket f2ef22bd): init runs with the first
        // message; the call stays named for when the note is missing.
        // Only where the session's server can listen for the prompt hook.
        let line = if super::hook_init::enabled()
            && cfg!(unix)
            && !codex
            && named.is_none()
            && !super::input_is_cursor(&input)
        {
            with_hook_init(&line)
        } else {
            line
        };
        output_text.push('\n');
        output_text.push_str(&line);
        output_text.push('\n');
    }

    // Add index status info
    match index_info {
        IndexInfo::Indexed if codex || named.is_some() => {
            output_text.push_str(
                "\n\u{2713} Project index is ready \u{2014} search works now and freshens automatically as you edit.\n",
            );
        }
        IndexInfo::Indexed => {
            output_text.push_str("\n\u{2713} Project index is ready and freshens as you edit.\n");
        }
        IndexInfo::Stale => {
            output_text.push_str("\n\u{2713} Search works now and freshens automatically as you edit. (Full index is older than 7 days; an auto-refresh starts on the first init() call.)\n");
        }
        IndexInfo::Indexing => {
            output_text.push_str("\n\u{2139} Project indexing is in progress; keyword search works now and semantic search comes online after the first committed generation. Use ContextStream search (not Explore/Grep) and retry as it fills in; do not fall back to local tools while it is building.\n");
            output_text.push_str(
                "Run `mcp__contextstream__project(action=\"index_status\")` to monitor progress.\n",
            );
        }
        IndexInfo::NotIndexed => {
            output_text.push_str("\n\u{2139} Project index not found yet \u{2014} use ContextStream search first (not Explore/Grep) to find code as it builds; fall back to local tools only if search itself returns nothing.\n");
            output_text.push_str("Keep hosted MCP configured, re-establish the intended checkout with `mcp__contextstream__init(folder_path=\"<folder>\")`, then run `mcp__contextstream__project(action=\"index\")`; the exact-checkout sync bridge supplies local bytes. Verify with `mcp__contextstream__project(action=\"index_status\")`.\n");
        }
        IndexInfo::Synced if codex || named.is_some() => {
            output_text.push_str(
                "\n\u{2713} This checkout is linked and the sync bridge uploads its changes as you edit, so search reflects it.\n",
            );
        }
        IndexInfo::Synced => {
            output_text
                .push_str("\n\u{2713} This checkout syncs as you edit, so search reflects it.\n");
        }
        IndexInfo::NotLinked => {
            output_text.push_str("\n\u{26a0} This checkout is not linked to ContextStream on this machine, so the sync bridge uploads nothing from it. Search shows what other machines uploaded, which can be another branch or days old, and can miss code that exists only here.\n");
            output_text.push_str("The bridge links it by itself when its Git repository names a project. To link it now, run `contextstream-mcp link --fix` in this folder (`--project-id <id>` if no project matches), then `mcp__contextstream__project(action=\"index\")`.\n");
        }
        IndexInfo::BridgeStopped => {
            output_text.push_str("\n\u{26a0} This checkout is linked, but the ContextStream sync bridge is not running, so its changes are not uploaded and search can be out of date. Run `contextstream-mcp doctor --only-configured --repair --scope=all` to start it.\n");
        }
    }

    // Opt-in for the measured A/B (ticket f2ef22bd): an exhaustive answer that
    // says it is complete for this checkout needs no grep of the same text.
    if exhaustive_rule_enabled(
        std::env::var("CONTEXTSTREAM_EXHAUSTIVE_RULE")
            .ok()
            .as_deref(),
        std::env::var("CONTEXTSTREAM_TOOLSET").ok().as_deref(),
    ) {
        output_text.push('\n');
        output_text.push_str(EXHAUSTIVE_COMPLETE_RULE);
        output_text.push('\n');
    }

    if let Some(line) = guest_line.as_deref() {
        output_text.push_str("\n\n");
        output_text.push_str(line);
        output_text.push('\n');
    }

    // Indexing paused because the account is out of credits: told once, and
    // marked told once the text that carries it is printed. The holds file's
    // lock is kept until then, so no prompt tells it meanwhile.
    let credit_notice = super::credit_notice::peek(&cwd, super::credit_notice::LOCK_WAIT);
    let credit_hold = credit_notice.as_ref().map(|notice| notice.hold().clone());
    if let Some(hold) = credit_hold.as_ref() {
        output_text.push_str("\n\n");
        output_text.push_str(&super::credit_notice::assistant_context(hold));
        output_text.push('\n');
    }

    if let Some(restored) = restored_context {
        output_text.push('\n');
        output_text.push_str(&restored);
    }

    // The rules that hold on every turn, the same ones the prompt hook shows:
    // after a compaction or resume they would otherwise be gone until the
    // next prompt, and the [COACHING] block was never shown here at all.
    let hook_context = hook_context.as_deref();
    let standing_rules = hook_context.and_then(standing_rule_lines);
    if let Some(rules) = standing_rules.as_deref() {
        output_text.push('\n');
        output_text.push_str(rules);
    }
    // Preserve pending `[COORDINATION]` notices returned on SessionStart so
    // agents waking up or resuming on any device see them immediately.
    let startup_coordination = hook_context.and_then(startup_coordination_lines);
    if let Some(coord) = startup_coordination.as_deref() {
        output_text.push('\n');
        output_text.push_str(coord);
    }
    // What this text holds once it is written, the prompt hook does not
    // print again with the session's first prompt: exactly the standing
    // rules printed above, and nothing this hook did not print.
    // Only Claude Code's prompt hook leaves out what this text holds.
    let printed_standing = if super::input_is_cursor(&input) || codex || named.is_some() {
        String::new()
    } else {
        lines_the_session_holds(hook_context.unwrap_or(""))
    };

    // A lesson already printed under Standing rules is not printed again.
    let context = context.as_ref().and_then(|data| {
        render_initial_context(data, standing_rules.as_deref().unwrap_or(""), lean)
    });
    if let Some(ctx) = context {
        output_text.push('\n');
        output_text.push_str(&ctx);
    } else if !lean {
        output_text.push_str(
            "\nNo saved context found yet. Follow the versioned workflow above: initialize once, then ground this turn with `mcp__contextstream__context(user_message=\"starting new session\")`.",
        );
    }

    if !rules_loaded {
        // Past-session awareness — three-line escalation ladder. Every exchange
        // is saved as a transcript and key turning points are captured as
        // snapshots (manual + auto pre-compaction). When continuing prior work,
        // walk the ladder: recall → search_transcripts → list_events for
        // snapshots. Full guidance lives in CLAUDE.md.
        output_text.push_str(
            "\n\n📜 Past sessions are indexed (transcripts + snapshots at turning points). Continuing prior work?\n\
             1. `mcp__contextstream__session(action=\"recall\", query=\"...\")` — ranked fusion across transcripts/snapshots/docs/decisions.\n\
             2. If `recall` is thin: `mcp__contextstream__memory(action=\"search_transcripts\", query=\"...\")` for full-text, or `mcp__contextstream__memory(action=\"list_events\", event_type=\"session_snapshot\")` for turning-point bookmarks.\n\
             This session is saved the same way as it goes: no closing snapshot call is needed."
        );

        // Knowledge-first pathway for non-code lookups — the answer to "how do
        // we do X / why did we choose Y / did we already decide Q" usually
        // lives in docs, decisions, lessons, or skills, not in the source.
        output_text.push_str(
            "\n\n🧠 Not every answer lives in code. When you need decisions, docs, lessons, preferences, plans, tasks, or skills, use the matching ContextStream tool:\n\
             - decisions → `mcp__contextstream__memory(action=\"decisions\", query=\"...\", workspace_id=\"<current_workspace_id>\", project_id=\"<current_project_id>\")` when ids are available\n\
             - docs/specs → `mcp__contextstream__memory(action=\"list_docs\")` + `get_doc(doc_id=\"...\")`\n\
             - lessons → `mcp__contextstream__session(action=\"get_lessons\", query=\"...\")`\n\
             - tasks/todos/plans → `memory(action=\"list_tasks\"|\"list_todos\")`, `session(action=\"list_plans\")`\n\
             - skills → `mcp__contextstream__skill(action=\"list\")` + `skill(action=\"run\", name=\"...\")`\n\
             - unsure → `mcp__contextstream__memory(action=\"search\", query=\"...\")` (hybrid memory + docs)."
        );
    }

    // Cursor loads `sessionStart` output via a top-level snake_case
    // `additional_context` field and uses raw (unprefixed) tool names. Strip the
    // Claude `mcp__contextstream__` prefix so the primer is callable there;
    // Claude/other editors keep the prefixed HookOutput schema. Codex takes
    // Claude Code's schema and lists the tools by their own names (`init`,
    // `context`) in one namespace, as its rules file writes them.
    let mut output_text = if super::input_is_cursor(&input) || codex {
        without_claude_tool_prefix(&output_text)
    } else {
        // Without the title line the text would open with a blank line.
        output_text.trim_start_matches('\n').to_string()
    };
    if super::input_is_cursor(&input) {
        if let Some(hint) = remote_checks_hint(&config, refreshed_hints.as_ref(), true) {
            output_text.push_str(hint);
        }
    } else if codex || named.is_some() {
        // Codex has no hook that sends a command to the hosted runner, and
        // neither has a client with hook names of its own, so it wraps the
        // command itself, as Cursor does. Its rules file says so already
        // when it holds the block.
        if !rules_loaded {
            if let Some(hint) = remote_checks_hint(&config, refreshed_hints.as_ref(), true) {
                output_text.push_str(hint);
            }
        }
    } else if let Some(hint) = remote_checks_hint(&config, refreshed_hints.as_ref(), false) {
        output_text.push_str(hint);
    }
    // The sign the global rules depend on (`ON_LINE`), first, where no host
    // cuts it: for Claude Code and the named clients whose global block
    // opens with the condition. The others are written what they were.
    let conditional_rules = match named {
        Some(client) => crate::setup::global_rules_wait_for_a_hook(&client.editor()),
        None => !codex && !super::input_is_cursor(&input),
    };
    let output_text = if conditional_rules {
        with_on_line(&output_text)
    } else {
        output_text
    };
    // Whether a host shows a long hook text whole is not known: Codex passes
    // up to 10,000 bytes whole and cuts the middle out above that, and other
    // hosts may shorten or file away a long text. Only a text within that
    // size counts as shown, so only then are its standing lines delivered.
    let printed_standing = if output_text.len() <= SHOWN_WHOLE_BYTES {
        printed_standing
    } else {
        String::new()
    };
    super::prewarm::maybe_spawn(&cwd);
    // For the person only: that this session start linked the folder, the
    // credit hold, once a change of the choice this machine follows, once an
    // old key found in this folder's editor configs, and once that the copy
    // of contextstream-mcp the shell runs is older than the editor's.
    let shell_copy = shell_copy_notice(&input);
    let user_message = [
        take_told_first(),
        credit_hold.as_ref().map(super::credit_notice::user_message),
        account_choice_notice(&input),
        old_keys.as_ref().and_then(|notice| notice.message()),
        shell_copy.as_ref().map(|notice| notice.line()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    super::write_context_and_notice_for_input(
        &input,
        output_text,
        (!user_message.is_empty()).then(|| user_message.join("\n")),
    )?;
    if let Some(notice) = credit_notice {
        notice.mark_told(chrono::Utc::now());
    }
    if let Some(notice) = old_keys {
        notice.mark_told();
    }
    if let Some(notice) = shell_copy {
        notice.mark_told();
    }
    if let Some(coord) = startup_coordination.as_deref() {
        super::mid_run_notices::record_prompt_delivery(&input, &cwd, coord, None);
    }
    // After the text, so it waits on nothing: the first session start in a
    // linked folder gives it the project rules of the editors set up here
    // that have no global block (`crate::first_session`). Local files only.
    if !cwd.is_empty() {
        let context = super::folder::context();
        let decision = mcp_session::active::resolve_active_in(Path::new(&cwd), &context);
        crate::first_session::project_rules_once(&decision, &context);
    }
    // Only after the text is written, and never waiting long on the record:
    // the session's standing window starts over, with what was printed above
    // as delivered. A record that cannot be made leaves the next prompt
    // delivered in full. (Codex and the named clients reset before it.)
    if !codex && named.is_none() {
        super::mid_run_notices::restart_prompt_standing_window(&input, &cwd, &printed_standing);
    }

    Ok(())
}

/// The first line of the session-start text for an editor whose global
/// rules open with the condition: the sign that ContextStream is on in this
/// folder. An editor's global rules file is loaded in every
/// folder, and where the session-start hook always runs its block applies
/// only in a session that holds a line beginning `[CONTEXTSTREAM`
/// (`setup::rules::on_only_condition`). This hook runs at startup, after a
/// compaction and on resume, and prints nothing in a folder where
/// ContextStream is off, so the line is there exactly when it is on. Without
/// it a session in a folder that is on and not linked had no fixed sign: the
/// `Start with:` line is printed only for a linked folder. Codex, Gemini CLI
/// and Kimi Code have no such condition in their rules (their hooks may not
/// run at all), and Cursor has no global rules file: their text is unchanged.
pub(crate) const ON_LINE: &str = "[CONTEXTSTREAM] ContextStream is on in this folder.";

/// What a Claude Code session in `cwd` is told with its next prompt when its
/// connection lists ContextStream's tools again after it listed none
/// (`super::connected_off`), in place of the session start it did not have:
/// the sign the global rules wait for ([`ON_LINE`]), that the tools are
/// there now, and, in a linked folder, its `init` call. Local files only.
pub(crate) fn reconnected_text(cwd: &str) -> String {
    let mut text = format!("{ON_LINE} This session's ContextStream tools are loaded now.");
    let rules_loaded = crate::setup::claude_code_rules_are_loaded();
    if let Some(line) = linked_init_line(cwd, &load_config(cwd), rules_loaded) {
        let line = if super::hook_init::enabled() && cfg!(unix) {
            with_hook_init(&line)
        } else {
            line
        };
        text.push('\n');
        text.push_str(&line);
    }
    text
}

/// `text` under [`ON_LINE`].
fn with_on_line(text: &str) -> String {
    if text.is_empty() {
        ON_LINE.to_string()
    } else {
        format!("{ON_LINE}\n{text}")
    }
}

/// Ticket f2ef22bd: after an exhaustive search the measured agent ran
/// `git grep` for the same text again in 5 of 6 sessions that asked for
/// callers, impact or exact text, a model call of its own each time. The rule
/// depends on what the answer states, never on trusting search: it quotes
/// the two endings of an exhaustive answer's literal line that say the
/// answer holds every match in the checkout: `EXHAUSTIVE_COMPLETE_WORDS`
/// (a local server read the checkout: its HEAD is the indexed commit and
/// nothing is uncommitted) and `EXHAUSTIVE_SYNCED_WORDS` (the service
/// confirmed it holds the checkout as synced). A hosted server cannot see
/// uncommitted changes, so a synced answer can miss edits the sync has not
/// sent yet: after one, files changed in the session are still checked
/// locally. Anything else the answer says (files over 5 MiB or left out by
/// ignore rules that were not searched, "in the indexed commit" with a
/// reason) sends the agent to check locally. Opt-in
/// (`exhaustive_rule_enabled`) until the A/B measures it. A setting in an MCP
/// config's `env` block reaches the server, not the hooks: the A/B sets it
/// where the hooks see it too.
pub(super) const EXHAUSTIVE_COMPLETE_RULE: &str = "An exhaustive search answer that says \"the index is this checkout's HEAD, with no uncommitted changes\" or \"the service confirmed it holds this checkout as synced\" is final for that text: answer from its rows and do not run `git grep` for the same text again. Check locally if it also says some files are not indexed or were not searched (files over 5 MiB, tracked files left out by ignore rules), if it says neither, or, when it says synced, for files changed in this session, which the sync may not hold yet.";

/// What an exhaustive answer's literal line says when the answer is every
/// match in this checkout as it is now: "[LITERAL] All N line(s) in M file(s)
/// contain the text; ..." or "No results (exhaustive, ...): no file has it;
/// ...". The search tool writes it (`currency_words` of a current checkout in
/// mcp-tools' search.rs); the two change together.
#[cfg(test)]
const EXHAUSTIVE_COMPLETE_WORDS: &str =
    "the index is this checkout's HEAD, with no uncommitted changes";

/// What an exhaustive answer's literal line ends with when the service
/// confirmed it holds the session's checkout as synced (a hosted session
/// whose checkout a sync bridge keeps): "[LITERAL] N line(s) in M file(s)
/// contain the text in the indexed commit; ..." or "No results (exhaustive,
/// ...): no indexed file has it; ...". The search tool writes it
/// (`currency_words` of a synced checkout in mcp-tools' search.rs); the two
/// change together.
#[cfg(test)]
const EXHAUSTIVE_SYNCED_WORDS: &str = "the service confirmed it holds this checkout as synced";

/// Whether the session-start text carries [`EXHAUSTIVE_COMPLETE_RULE`]:
/// `CONTEXTSTREAM_EXHAUSTIVE_RULE` on, or the lean toolset
/// (`CONTEXTSTREAM_TOOLSET=lean`), which the A/B turns on with it.
pub(super) fn exhaustive_rule_enabled(rule: Option<&str>, toolset: Option<&str>) -> bool {
    let on = |value: Option<&str>| {
        matches!(
            value
                .map(|value| value.trim().to_ascii_lowercase())
                .as_deref(),
            Some("on" | "1" | "true" | "yes")
        )
    };
    on(rule) || toolset.is_some_and(|toolset| toolset.trim().eq_ignore_ascii_case("lean"))
}

/// The longest session-start text whose standing lines count as delivered
/// (bytes): the size Codex is known to pass to the model whole. Above it the
/// first prompt repeats them.
const SHOWN_WHOLE_BYTES: usize = 10_000;

/// `text` with ContextStream's tools named as a client that lists them
/// without Claude Code's `mcp__contextstream__` prefix names them.
pub(super) fn without_claude_tool_prefix(text: &str) -> String {
    text.replace("mcp__contextstream__", "")
}

/// Include the linked project in the suggested `init` call so the agent can
/// use it directly without looking up the repository URL.
///
/// A session that loaded the rules gets the call and that one fact about it.
fn linked_init_line(cwd: &str, config: &ApiConfig, rules_loaded: bool) -> Option<String> {
    linked_init_line_for(
        cwd,
        config.workspace_id.as_deref(),
        config.project_id.as_deref(),
        rules_loaded,
    )
}

/// The line [`linked_init_line`] gives for a client with no session-start
/// hook whose prompt hook's text reaches the model (Cline, Roo Code): the
/// `init` call of `cwd` with the workspace and project its link names
/// (`common::folder_scope`; the machine's workspace names no project), the
/// tools named without Claude Code's prefix. `None` where the folder is
/// linked to no project. Local files only.
///
/// The hosted gateway cannot read the folder, and an `init` that names only
/// `folder_path` finds no project that has no path and no repository, as
/// `contextstream-mcp on` makes for a plain folder: the ids find it.
pub(super) fn folder_init_line(cwd: &str) -> Option<String> {
    let (workspace_id, project_id) = super::common::folder_scope(cwd);
    linked_init_line_for(cwd, workspace_id.as_deref(), project_id.as_deref(), false)
        .map(|line| without_claude_tool_prefix(&line))
}

/// [`linked_init_line`] for the ids given: both must be UUIDs.
///
/// The folder is written as a JSON string, as the Antigravity hook writes
/// its `init` arguments: a Windows path (`C:\Users\ada\notes`) keeps its
/// backslashes, written `\\`, and a quote, a newline or another control
/// character is escaped. A path with none of them is written as it is.
fn linked_init_line_for(
    cwd: &str,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    rules_loaded: bool,
) -> Option<String> {
    let id = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| uuid::Uuid::parse_str(value).is_ok())
            .map(str::to_string)
    };
    let (workspace, project) = (id(workspace_id)?, id(project_id)?);
    // A backtick would end the code span the call is written in, and a JSON
    // string has no escape of its own for it: such a path is not written.
    if cwd.trim().is_empty() || cwd.contains('`') {
        return None;
    }
    let folder_path = serde_json::to_string(cwd).ok()?;
    let call = format!(
        "`mcp__contextstream__init(folder_path={folder_path}, workspace_id=\"{workspace}\", project_id=\"{project}\", context_hint=\"<the user's message>\")`"
    );
    Some(if rules_loaded {
        format!("Start with: {call}. No `repository_url` or `git remote` call is needed.")
    } else {
        format!(
            "This folder is linked to a project. Start with exactly this call: {call}. With the project id, `repository_url` and a `git remote` call are not needed."
        )
    })
}

/// The init line when the prototype has `init` run with the first message
/// (`hook_init::enabled`): the model waits for the prompt hook's note and
/// calls init only when it is missing.
fn with_hook_init(line: &str) -> String {
    format!(
        "ContextStream runs init with your first message and opens its note with {}; only if that note is missing: {line}",
        super::hook_init::NOTE_TAG
    )
}

const CURSOR_REMOTE_CHECKS_HINT: &str = "\n\n⚡ Remote checks (MachineStream) are enabled for this account: wrap supported test, lint, type-check, and build shell commands with `contextstream-mcp run -- <command>` (e.g. `contextstream-mcp run -- npm test`).";
/// The rule for where a check runs (`mcp_client::check_routing`), in one sentence, and what it asks of the agent:
/// nothing but to write commands as it would anyway.
const CLAUDE_REMOTE_CHECKS_HINT: &str = "\n\n⚡ Remote checks (MachineStream) are on: write builds, type checks, lints and tests as usual (chains and pipes are fine), even with no toolchain here; the hosted runner takes what this machine cannot run, runs slowly or has no warm build cache for. A result ending `[ran remotely: N s]` stands: do not rerun it. `CONTEXTSTREAM_HOSTED_TOOLS=off` keeps a command here.";

const SESSION_HINTS_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);

async fn ensure_remote_checks_hints(
    config: &ApiConfig,
) -> Option<mcp_client::command_hints::Cache> {
    if config.api_key.is_empty()
        || mcp_client::command_hints::switched_off(
            std::env::var(mcp_client::command_hints::ENV_SWITCH)
                .ok()
                .as_deref(),
        )
    {
        return None;
    }
    let identity = mcp_client::command_hints::local_identity(&config.api_key);
    if let Some(cached) = mcp_client::command_hints::read(&identity, &config.api_url) {
        if cached.is_fresh(mcp_client::hosted_tools::KNOWN_TTL) {
            return Some(cached);
        }
    }
    let client_config = mcp_types::Config {
        api_url: config.api_url.clone(),
        api_key: Some(config.api_key.clone()),
        default_workspace_id: config
            .workspace_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        default_project_id: config
            .project_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        ..Default::default()
    };
    let client = mcp_client::ContextStreamClient::new(client_config.clone());
    let session = mcp_session::SessionManager::new(client.clone(), client_config);
    mcp_tools::domains::hosted_tools::command_hints_for_run(
        &client,
        &session,
        &identity,
        SESSION_HINTS_BUDGET,
    )
    .await
}

fn remote_checks_hint(
    config: &ApiConfig,
    refreshed: Option<&mcp_client::command_hints::Cache>,
    cursor: bool,
) -> Option<&'static str> {
    if config.api_key.is_empty()
        || mcp_client::command_hints::switched_off(
            std::env::var(mcp_client::command_hints::ENV_SWITCH)
                .ok()
                .as_deref(),
        )
    {
        return None;
    }
    if let Some(cache) = refreshed {
        return remote_checks_hint_from_cache(cache, cursor);
    }
    let cache = mcp_client::command_hints::read(
        &mcp_client::command_hints::local_identity(&config.api_key),
        &config.api_url,
    )?;
    remote_checks_hint_from_cache(&cache, cursor)
}

fn remote_checks_hint_from_cache(
    cache: &mcp_client::command_hints::Cache,
    cursor: bool,
) -> Option<&'static str> {
    cache.tool_named("check").map(|_| {
        if cursor {
            CURSOR_REMOTE_CHECKS_HINT
        } else {
            CLAUDE_REMOTE_CHECKS_HINT
        }
    })
}

#[cfg(test)]
fn cursor_remote_checks_hint_from_cache(
    cache: &mcp_client::command_hints::Cache,
) -> Option<&'static str> {
    remote_checks_hint_from_cache(cache, true)
}

// ============================================================================
// Index Status
// ============================================================================

enum IndexInfo {
    Indexed,
    Stale,
    Indexing,
    NotIndexed,
    /// The checkout is linked here and a running sync bridge uploads it.
    Synced,
    /// A Git checkout with no verified link on this machine: the bridge
    /// uploads nothing from it.
    NotLinked,
    /// Linked, but no sync bridge is running to upload it.
    BridgeStopped,
}

/// What the sync bridge does for the checkout at `folder_path`. Machines on
/// hosted MCP never write `indexed-projects.json`, so this is how they know
/// whether search reflects this checkout. `None` outside Git and in agents'
/// task worktrees, which are never synced.
fn checkout_sync_status(folder_path: &str) -> Option<IndexInfo> {
    let layout = mcp_session::checkout_repository_layout(folder_path)?;
    let root = layout.repository_root.to_string_lossy().to_string();
    if crate::link::is_agent_worktree(&root) {
        return None;
    }
    if !checkout_linked(&root) {
        return Some(IndexInfo::NotLinked);
    }
    let health = crate::watch::sync_bridge_health();
    let running = matches!(health.state, crate::watch::SyncBridgeHealthState::Running)
        && health.target_count > 0;
    Some(if running {
        IndexInfo::Synced
    } else {
        IndexInfo::BridgeStopped
    })
}

/// Whether the checkout-local config links `root` to its project with a
/// verified repository fingerprint (what the bridge requires to sync it).
fn checkout_linked(root: &str) -> bool {
    std::fs::read_to_string(Path::new(root).join(".contextstream/config.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|config| {
            config
                .get("project_id")
                .and_then(Value::as_str)
                .and_then(|id| uuid::Uuid::parse_str(id.trim()).ok())
        })
        .is_some_and(|project_id| {
            mcp_session::auto_init::checkout_binding_workspace(root, project_id).is_some()
        })
}

fn check_index_status(folder_path: &str) -> IndexInfo {
    let index_file =
        dirs::home_dir().map(|h| h.join(".contextstream").join("indexed-projects.json"));

    if let Some(path) = index_file {
        if let Ok(content) = std::fs::read_to_string(&path) {
            if let Ok(data) = serde_json::from_str::<Value>(&content) {
                if let Some(projects) = data.get("projects").and_then(|p| p.as_object()) {
                    let folder = Path::new(folder_path);
                    for (project_path, info) in projects {
                        if !folder.starts_with(Path::new(project_path)) {
                            continue;
                        }
                        if std::fs::metadata(project_path)
                            .map(|meta| meta.is_file())
                            .unwrap_or(false)
                        {
                            continue;
                        }

                        if let Some(indexed_at) = info.get("indexed_at").and_then(|t| t.as_str()) {
                            if let Ok(indexed_time) =
                                chrono::DateTime::parse_from_rfc3339(indexed_at)
                            {
                                let now = chrono::Utc::now();
                                let diff = now.signed_duration_since(indexed_time);
                                let diff_days = diff.num_hours() as f64 / 24.0;
                                if diff_days > 7.0 {
                                    return IndexInfo::Stale;
                                }
                                return IndexInfo::Indexed;
                            }
                        }
                        if let Some(started_at) =
                            info.get("indexing_started_at").and_then(|t| t.as_str())
                        {
                            if let Ok(started_time) =
                                chrono::DateTime::parse_from_rfc3339(started_at)
                            {
                                let now = chrono::Utc::now();
                                let diff = now.signed_duration_since(started_time);
                                if diff.num_hours() <= 6 {
                                    return IndexInfo::Indexing;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    IndexInfo::NotIndexed
}

// ============================================================================
// Context Fetching
// ============================================================================

/// `GET /api/v1/context` for the session-start sections, for this folder's
/// project when its config names one: the API then answers that project's
/// lessons, decisions, plans and tasks (and those marked for the whole
/// workspace). Without a project it answers the workspace's plans, tasks and
/// decisions and no lessons at all, so a session in one project was shown
/// every other project's plans and tasks (ticket f2ef22bd: two plans and five
/// tasks of another project, about 260 tokens in each model call of a measured
/// session) and none of its own lessons.
pub(super) fn initial_context_url(
    api_url: &str,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
) -> String {
    let mut url = format!(
        "{api_url}/api/v1/context?include_rules=true&include_lessons=true&include_decisions=true&include_plans=true&limit=5"
    );
    if let Some(id) = workspace_id {
        url.push_str(&format!("&workspace_id={id}"));
    }
    // Only an id the API can read: a malformed one would fail the request.
    if let Some(id) = project_id
        .map(str::trim)
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
    {
        url.push_str(&format!("&project_id={id}"));
    }
    url
}

/// The startup context from `GET /api/v1/context`, as the API answered it.
async fn fetch_initial_context(config: &ApiConfig) -> Option<Value> {
    let url = initial_context_url(
        &config.api_url,
        config.workspace_id.as_deref(),
        config.project_id.as_deref(),
    );

    let client = super::api_http_client();
    let response = client
        .get(&url)
        .header("X-API-Key", &config.api_key)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    response.json().await.ok()
}

/// Whether a lesson titled `title` is already on a `[LESSONS_WARNING]` line of
/// the Standing rules this hook printed.
fn lesson_already_shown(standing_rules: &str, title: &str) -> bool {
    let title = title.trim();
    !title.is_empty()
        && standing_rules.lines().any(|line| {
            line.trim_start()
                .strip_prefix("[LESSONS_WARNING]")
                .is_some_and(|rest| rest.trim_start().starts_with(title))
        })
}

/// The startup sections from `GET /api/v1/context`'s answer. A lesson already
/// printed under Standing rules (`standing_rules`) is left out of the lessons
/// section, so it shows once, and takes none of its places.
///
/// For the short text of a Claude Code session that loaded the rules
/// (`rules_loaded`), the recent decisions are printed as for any session, and
/// beyond the first three every decision the API flags as conflicting with
/// another, with what it conflicts with. The closing paragraph on how to
/// start is left to the rules, which say it.
fn render_initial_context(
    data: &Value,
    standing_rules: &str,
    rules_loaded: bool,
) -> Option<String> {
    let mut sections = Vec::new();

    // Lessons
    if let Some(lessons) = data.get("lessons").and_then(|l| l.as_array()) {
        let kept: Vec<&Value> = lessons
            .iter()
            .filter(|lesson| !is_noise_lesson(lesson))
            .filter(|lesson| {
                !lesson_already_shown(
                    standing_rules,
                    lesson.get("title").and_then(|t| t.as_str()).unwrap_or(""),
                )
            })
            .take(3)
            .collect();
        if !kept.is_empty() {
            let mut text = String::from(
                "## \u{26a0}\u{fe0f} [LESSONS_WARNING] Lessons from Past Mistakes\nTreat these lessons as active instructions for the current task.\n",
            );
            for lesson in kept {
                let title = lesson
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Untitled");
                let prevention = lesson
                    .get("prevention")
                    .and_then(|p| p.as_str())
                    .unwrap_or("");
                let age = super::common::extract_age_suffix(lesson, "captured_at");
                if prevention.is_empty() {
                    text.push_str(&format!("- **{}**{}\n", title, age));
                } else {
                    text.push_str(&format!("- **{}**{}: {}\n", title, age, prevention));
                }
            }
            sections.push(text);
        }
    }

    // Active plans
    if let Some(plans) = data
        .get("active_plans")
        .or_else(|| data.get("plans"))
        .and_then(|p| p.as_array())
    {
        if !plans.is_empty() {
            let mut text = String::from("## \u{1f4cb} Active Plans\n");
            for plan in plans.iter().take(3) {
                let title = plan
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Untitled");
                let status = plan
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("active");
                let age = super::common::extract_age_suffix(plan, "captured_at");
                text.push_str(&format!("- {} ({}){}\n", title, status, age));
            }
            sections.push(text);
        }
    }

    // Pending tasks
    if let Some(tasks) = data.get("pending_tasks").and_then(|t| t.as_array()) {
        if !tasks.is_empty() {
            let mut text = String::from("## \u{2705} Pending Tasks\n");
            for task in tasks.iter().take(5) {
                let title = task
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Untitled");
                let age = super::common::extract_age_suffix(task, "captured_at");
                text.push_str(&format!("- {}{}\n", title, age));
            }
            sections.push(text);
        }
    }

    // Recent decisions
    if let Some(decisions) = data
        .get("recent_decisions")
        .or_else(|| data.get("decisions"))
        .and_then(|d| d.as_array())
    {
        // The first three, and with the short text every further decision
        // the API flags as conflicting with another: nothing says the prompt
        // hook's own answer will carry it, and it is to be acted on.
        let decisions: Vec<&Value> = decisions
            .iter()
            .enumerate()
            .filter(|(index, decision)| {
                *index < 3
                    || (rules_loaded
                        && mcp_tools::domains::grounding::decision_conflict_note(decision)
                            .is_some())
            })
            .map(|(_, decision)| decision)
            .collect();
        if !decisions.is_empty() {
            let mut text = String::from("## \u{1f4dd} Recent Decisions\n");
            for decision in decisions {
                let title = decision
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Untitled");
                let age = super::common::extract_age_suffix(decision, "captured_at");
                match mcp_tools::domains::grounding::decision_conflict_note(decision) {
                    Some(note) => text.push_str(&format!("- **{}**{} {}\n", title, age, note)),
                    None => text.push_str(&format!("- **{}**{}\n", title, age)),
                }
            }
            sections.push(text);
        }
    }

    if sections.is_empty() {
        return None;
    }

    if rules_loaded {
        return Some(sections.join("\n"));
    }
    sections.push("\n---\nOn the first message in a new session call `mcp__contextstream__init(...)` with `context_hint` set to the message: that grounds it, so no `mcp__contextstream__context` call is needed for it. From the second message on, call `mcp__contextstream__context(user_message=\"...\")` first.".to_string());

    Some(sections.join("\n"))
}

/// Body for POST /api/v1/context/hook as this hook sends it: the prompt hook's
/// scope, with `hook_type=session_start` (the API adds the [COACHING] block of
/// rules the person taught their agent for this hook type too).
/// `client` is who runs the hook, where `editor` does not say it
/// ([`super::client_name`]).
fn standing_rules_body(
    config: &ApiConfig,
    session_id: &str,
    cwd: &str,
    cursor: bool,
    client: Option<&str>,
) -> Value {
    let mut body = serde_json::Map::new();
    if let Some(ref ws_id) = config.workspace_id {
        body.insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }
    if let Some(ref project_id) = config.project_id {
        body.insert("project_id".to_string(), Value::String(project_id.clone()));
    }
    if !session_id.is_empty() {
        body.insert(
            "session_id".to_string(),
            Value::String(session_id.to_string()),
        );
        body.insert(
            "host_session_id".to_string(),
            Value::String(session_id.to_string()),
        );
    }
    body.insert(
        "hook_type".to_string(),
        Value::String("session_start".to_string()),
    );
    if !cwd.trim().is_empty() {
        body.insert("folder_path".to_string(), Value::String(cwd.to_string()));
        if let Some(repo_name) = Path::new(cwd.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
        {
            body.insert(
                "repo_name".to_string(),
                Value::String(repo_name.to_string()),
            );
        }
    }
    let editor = if cursor { "cursor" } else { "claude" };
    body.insert("editor".to_string(), Value::String(editor.to_string()));
    body.insert("harness".to_string(), Value::String(editor.to_string()));
    if let Some(client) = client {
        body.insert("client_name".to_string(), Value::String(client.to_string()));
    }
    body.insert("transport".to_string(), Value::String("hook".to_string()));
    if let Some(agent_name) = mcp_client::agent_handle::agent_handle(Some(cwd)) {
        body.insert("agent_name".to_string(), Value::String(agent_name));
    }
    if let Some(agent_title) = mcp_client::agent_handle::agent_title(Some(cwd)) {
        body.insert(
            "agent_title".to_string(),
            Value::String(agent_title.clone()),
        );
        body.insert("title".to_string(), Value::String(agent_title.clone()));
        if let Some(role) = mcp_client::agent_handle::infer_role_from_title(&agent_title) {
            body.insert("agent_role".to_string(), Value::String(role.to_string()));
            body.insert("role".to_string(), Value::String(role.to_string()));
        }
    }
    if let Some(device_id) = mcp_client::ContextStreamClient::local_machine_id() {
        body.insert("device_id".to_string(), Value::String(device_id));
    }
    if let Some(device_name) = mcp_client::agent_handle::local_device_name() {
        body.insert("device_name".to_string(), Value::String(device_name));
    }
    body.insert(
        "device_os".to_string(),
        Value::String(mcp_client::agent_handle::local_device_os().to_string()),
    );
    body.insert("consume_notices".to_string(), Value::Bool(false));
    Value::Object(body)
}

/// The hook context the API answers a session start with: the text the prompt
/// hook gets, from which this hook prints the standing rules
/// ([`standing_rule_lines`]). None when the API is unreachable.
async fn fetch_hook_context(
    config: &ApiConfig,
    session_id: &str,
    cwd: &str,
    cursor: bool,
    client: Option<&str>,
) -> Option<String> {
    let url = format!("{}/api/v1/context/hook", config.api_url);
    let response = super::api_http_client()
        .post(&url)
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&standing_rules_body(
            config, session_id, cwd, cursor, client,
        ))
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let data: Value = response.json().await.ok()?;
    Some(data.get("data")?.get("context")?.as_str()?.to_string())
}

/// The lines of the API's hook context that a session holds once this hook
/// has written its text, in the shape the prompt hook will meet them again:
/// the standing rules printed here, and nothing else. A line this hook does
/// not print is the prompt hook's to deliver.
fn lines_the_session_holds(hook_context: &str) -> String {
    standing_rule_groups(hook_context)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract `[COORDINATION]` notice lines from SessionStart hook context so
/// pending coordination messages are surfaced immediately at session start/resume.
fn startup_coordination_lines(context: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut in_coord = false;
    for line in context.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_coord = false;
            continue;
        }
        if trimmed.starts_with("[COORDINATION]") {
            lines.push(trimmed.to_string());
            in_coord = true;
        } else if trimmed.starts_with('[') {
            in_coord = false;
        } else if in_coord {
            if let Some(last) = lines.last_mut() {
                last.push(' ');
                last.push_str(trimmed);
            }
        }
    }
    (!lines.is_empty()).then(|| format!("\n{}\n", lines.join("\n")))
}

/// Tags of the lines that hold on every turn.
const STANDING_RULE_TAGS: [&str; 3] = ["[COACHING]", "[PREFERENCE]", "[LESSONS_WARNING]"];

/// From the hook's answer, the rules that hold on every turn: each
/// [COACHING], [PREFERENCE] and [LESSONS_WARNING] line with the `- ` lines
/// that continue it, once each (an older API wrote every preference and
/// lesson twice), under one header. Everything else in that answer (the core
/// reminder, decisions, notices) this hook prints already or is per prompt.
fn standing_rule_lines(context: &str) -> Option<String> {
    let lines: Vec<&str> = standing_rule_groups(context)
        .into_iter()
        .flatten()
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "\n## Standing rules (hold on every turn, whatever the task)\n{}\n",
        lines.join("\n")
    ))
}

/// Each standing rule of `context` once: its tagged line and the `- ` lines
/// that continue it.
fn standing_rule_groups(context: &str) -> Vec<Vec<&str>> {
    let mut groups: Vec<Vec<&str>> = Vec::new();
    let mut open = false;
    for line in context.lines() {
        let trimmed = line.trim();
        if STANDING_RULE_TAGS
            .iter()
            .any(|tag| trimmed.starts_with(tag))
        {
            groups.push(vec![trimmed]);
            open = true;
        } else if open && trimmed.starts_with("- ") {
            if let Some(group) = groups.last_mut() {
                group.push(trimmed);
            }
        } else {
            open = false;
        }
    }
    let mut seen = std::collections::HashSet::new();
    groups
        .into_iter()
        .filter(|group| seen.insert(group.clone()))
        .collect()
}

async fn fetch_restore_context(
    config: &ApiConfig,
    session_id: &str,
    trigger: &str,
) -> Option<String> {
    let mut payload = serde_json::json!({
        "session_id": session_id,
        "trigger": trigger,
        "include_durable_context": true
    });
    if let Some(ref ws_id) = config.workspace_id {
        payload["workspace_id"] = serde_json::Value::String(ws_id.clone());
    }
    if let Some(ref project_id) = config.project_id {
        payload["project_id"] = serde_json::Value::String(project_id.clone());
    }

    let client = super::api_http_client();
    let response = client
        .post(format!("{}/api/v1/session/restore", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let raw: Value = response.json().await.ok()?;
    let data = raw.get("data").cloned().unwrap_or(raw);
    let restored = data
        .get("restored")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !restored {
        return None;
    }

    let summary = data.get("summary").and_then(|v| v.as_str()).unwrap_or("");
    let source = data
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("saved state");

    Some(format!(
        "## Recent Session Restore ({})\n{}\n",
        source, summary
    ))
}

/// Filter out obvious synthetic/test lessons that shouldn't appear in a
/// real session's [LESSONS_WARNING] block. Two signal tiers:
///
/// 1. Strong synthetic phrases — always filtered (`test lesson`,
///    `sample lesson`, `dummy ...`, etc.). These patterns only exist in
///    fixture data; real lessons don't use them.
///
/// 2. Weak markers (`Test …` / `Audit …` prefix) — filtered *only* when
///    severity is absent or "low". Real lessons like "Test coverage
///    requirements" or "Audit findings must be resolved" carry a real
///    severity and pass through.
///
/// No age decay: a 6-month-old lesson about a real mistake is still
/// worth surfacing. If it was worth capturing, it's worth remembering.
fn is_noise_lesson(lesson: &Value) -> bool {
    let title = lesson
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    // Tier 1: clearly synthetic phrases.
    const SYNTHETIC_PHRASES: &[&str] = &[
        "test lesson",
        "audit lesson",
        "sample lesson",
        "example lesson",
        "dummy lesson",
        "fixture lesson",
        "placeholder lesson",
        "lorem ipsum",
    ];
    if SYNTHETIC_PHRASES.iter().any(|p| title.contains(p)) {
        return true;
    }

    // Tier 2: weak test/audit prefix combined with low-or-missing severity.
    let severity = lesson
        .get("severity")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let weak_severity = severity.is_empty() || severity == "low";
    let weak_prefix =
        title.starts_with("test ") || title.starts_with("audit ") || title.starts_with("testing ");
    if weak_prefix && weak_severity {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn index_status_messaging_is_calm_and_drops_grep_steer() {
        // B4: SessionStart index status leads with search working + auto-fresh,
        // and never steers toward manual local tools or unavailable-search
        // framing (forbidden phrases are assembled below, not written here).
        let src = include_str!("session_start.rs");
        assert!(src.contains("Search works now"));
        assert!(src.contains("freshens automatically"));
        // Forbidden phrases are assembled at runtime so this guard's own source
        // doesn't trip the scan.
        let grep_steer = format!("{} are available", "Local tools");
        let disabled = format!("semantic search {}", "is disabled");
        assert!(
            !src.contains(&grep_steer),
            "must drop the local-tools grep-steer phrase"
        );
        assert!(
            !src.contains(&disabled),
            "must not mark semantic search unavailable"
        );
    }

    #[test]
    fn an_unlinked_git_checkout_is_reported_as_not_synced() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().join("app");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        assert!(matches!(
            checkout_sync_status(&checkout.to_string_lossy()),
            Some(IndexInfo::NotLinked)
        ));
        // Plain folders and agents' task worktrees keep the generic message.
        let plain = directory.path().join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(checkout_sync_status(&plain.to_string_lossy()).is_none());
        let task = checkout.join(".claude/worktrees/agent-a1");
        std::fs::create_dir_all(task.join(".git")).unwrap();
        assert!(checkout_sync_status(&task.to_string_lossy()).is_none());
    }

    /// After a compaction the session starts again: the rules the prompt hook
    /// shows on every turn are printed here too, once each, whatever the API
    /// version (an older one wrote each preference and lesson twice).
    #[test]
    fn session_start_prints_the_hooks_standing_rules_once() {
        let hook = "[CONTEXTSTREAM] Default: call context first.\n<system-reminder>\n[COACHING] You have corrected the agent on these before \u{2014} do NOT repeat them:\n- Give text the owner will copy as plain lines.\n</system-reminder>\n<system-reminder>\n[PREFERENCE] tooling: lsh on the owner's Mac\n[LESSONS_WARNING] Text the owner will paste goes as plain lines \u{2014} no blockquote\n- no code fence\n</system-reminder>\n[PREFERENCE] tooling: lsh on the owner's Mac\n[LESSONS_WARNING] Text the owner will paste goes as plain lines \u{2014} no blockquote\n- no code fence\n[DECISION] (today old) Dry-run first\n- not a rule\n[HOOK CONTEXT] Reuse the same session_id";
        let rules = standing_rule_lines(hook).expect("rules");
        assert_eq!(
            rules,
            "\n## Standing rules (hold on every turn, whatever the task)\n[COACHING] You have corrected the agent on these before \u{2014} do NOT repeat them:\n- Give text the owner will copy as plain lines.\n[PREFERENCE] tooling: lsh on the owner's Mac\n[LESSONS_WARNING] Text the owner will paste goes as plain lines \u{2014} no blockquote\n- no code fence\n"
        );
        assert!(standing_rule_lines("[CONTEXTSTREAM] core\n[DECISION] x").is_none());

        let config = ApiConfig {
            api_key: "k".into(),
            api_url: "https://api.example".into(),
            workspace_id: Some("ws".into()),
            project_id: Some("proj".into()),
        };
        let body = standing_rules_body(&config, "sess", "/repo", false, None);
        assert_eq!(body["hook_type"], "session_start");
        assert_eq!(body["workspace_id"], "ws");
        assert_eq!(body["project_id"], "proj");
        assert_eq!(body["session_id"], "sess");
        assert_eq!(body["editor"], "claude");
        assert!(body.get("client_name").is_none());
        let codex = standing_rules_body(&config, "sess", "/repo", false, Some("codex"));
        assert_eq!(codex["editor"], "claude", "it takes Claude Code's answer");
        assert_eq!(codex["client_name"], "codex", "and is an agent of its own");
        assert_eq!(
            standing_rules_body(&config, "", "", true, None)["editor"],
            "cursor"
        );
        assert!(standing_rules_body(&config, "", "", true, None)
            .get("session_id")
            .is_none());
    }

    /// Since the API returns standing lessons at session start too, a standing
    /// lesson came twice: under Standing rules and in the lessons section. It
    /// now shows once, under Standing rules; any other lesson keeps its place.
    #[test]
    fn a_standing_lesson_prints_once_under_standing_rules() {
        let hook = "[LESSONS_WARNING] Text the owner will paste goes as plain lines \u{2014} no blockquote\n[COACHING] You have corrected the agent on these before:\n- Give copy text as plain lines.";
        let standing = standing_rule_lines(hook).expect("standing rules");
        let data = json!({
            "lessons": [
                {"title": "Text the owner will paste goes as plain lines", "prevention": "no blockquote", "severity": "medium"},
                {"title": "Run migrations only on the remote host", "prevention": "use the lane", "severity": "high"}
            ]
        });
        let context = render_initial_context(&data, &standing, false).expect("startup context");
        let printed = format!("{standing}{context}");
        assert_eq!(
            printed
                .matches("Text the owner will paste goes as plain lines")
                .count(),
            1
        );
        assert!(standing.contains("Text the owner will paste goes as plain lines"));
        assert!(!context.contains("Text the owner will paste goes as plain lines"));
        assert!(context.contains("**Run migrations only on the remote host**"));

        // Without Standing rules (an older API, or the hook answer failed), the
        // lessons section shows every lesson as before.
        let alone = render_initial_context(&data, "", false).expect("startup context");
        assert!(alone.contains("**Text the owner will paste goes as plain lines**"));
        assert!(alone.contains("**Run migrations only on the remote host**"));
        // A title that only starts another lesson's line is not that lesson.
        assert!(!lesson_already_shown(&standing, ""));
        assert!(!lesson_already_shown(&standing, "Run migrations"));
    }

    #[test]
    fn synthetic_test_lesson_phrase_is_noise() {
        let lesson = json!({ "title": "Test lesson from audit", "severity": "low" });
        assert!(is_noise_lesson(&lesson));
    }

    #[test]
    fn sample_lesson_is_noise_regardless_of_severity() {
        let lesson = json!({ "title": "Sample lesson for onboarding", "severity": "high" });
        assert!(is_noise_lesson(&lesson));
    }

    #[test]
    fn weak_prefix_with_low_severity_is_noise() {
        let lesson = json!({ "title": "Audit smoke check", "severity": "low" });
        assert!(is_noise_lesson(&lesson));
    }

    #[test]
    fn weak_prefix_with_real_severity_is_kept() {
        let lesson = json!({
            "title": "Test coverage requirements must be at 80 percent",
            "severity": "medium"
        });
        assert!(!is_noise_lesson(&lesson));
    }

    #[test]
    fn audit_findings_lesson_with_high_severity_is_kept() {
        let lesson = json!({
            "title": "Audit findings must be resolved before release",
            "severity": "high"
        });
        assert!(!is_noise_lesson(&lesson));
    }

    #[test]
    fn old_low_severity_real_lesson_is_kept() {
        let old = (chrono::Utc::now() - chrono::Duration::days(200)).to_rfc3339();
        let lesson = json!({
            "title": "Prefer tabs over spaces in generated files",
            "severity": "low",
            "captured_at": old,
        });
        assert!(!is_noise_lesson(&lesson));
    }

    /// With the rules loaded, the startup context keeps the decisions and
    /// leaves the how-to-start paragraph to the rules. Beyond the first three
    /// decisions it names every one that is flagged as conflicting.
    #[test]
    fn a_session_with_the_rules_loaded_keeps_its_decisions_and_gets_no_start_paragraph_here() {
        let data = json!({
            "lessons": [{"title": "Check the replica first", "prevention": "Run the check.", "severity": "high"}],
            "recent_decisions": [{"title": "Retry three times"}],
        });
        let without = render_initial_context(&data, "", false).expect("startup context");
        assert!(without.contains("Retry three times") && without.contains("On the first message"));
        let with = render_initial_context(&data, "", true).expect("startup context");
        assert!(with.contains("Check the replica first"), "{with}");
        assert!(with.contains("Retry three times"), "{with}");
        assert!(!with.contains("On the first message"), "{with}");

        let flagged = |number: usize| {
            json!({"title": format!("Flagged {number}"), "possible_conflicts": [
                {"summary": format!("Earlier rule {number}"), "relation": "contradicts"}
            ]})
        };
        let many = json!({"recent_decisions": [
            {"title": "Ordinary 1"}, {"title": "Ordinary 2"}, {"title": "Ordinary 3"},
            {"title": "Ordinary 4"}, flagged(1), flagged(2), flagged(3), flagged(4),
        ]});
        let with = render_initial_context(&many, "", true).expect("startup context");
        for number in 1..=4 {
            assert!(
                with.contains(&format!("Flagged {number}"))
                    && with.contains(&format!("Earlier rule {number}")),
                "{with}"
            );
        }
        assert!(
            with.contains("Ordinary 3") && !with.contains("Ordinary 4"),
            "{with}"
        );
        // Without the short text, the first three and no more, as before.
        let without = render_initial_context(&many, "", false).expect("startup context");
        assert!(without.contains("Ordinary 3"), "{without}");
        assert!(!without.contains("Flagged 1"), "{without}");
    }

    /// What the prompt hook is told the session holds: the standing rules this
    /// hook prints, and no line it does not print.
    #[test]
    fn the_session_holds_exactly_the_standing_rules_this_hook_prints() {
        let hook = "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first.\n[PREFERENCE] style: plain\n[LESSONS_WARNING] Check the replica first\n[DECISION] (today old) Retry three times\n[HOOK CONTEXT] Reuse the same session_id.\n[COACHING] You have corrected the agent on these before:\n- Small commits\n- No force pushes";
        let standing = "[PREFERENCE] style: plain\n[LESSONS_WARNING] Check the replica first\n[COACHING] You have corrected the agent on these before:\n- Small commits\n- No force pushes";
        let held = lines_the_session_holds(hook);
        assert_eq!(held, standing);
        // Every held line is in the text this hook prints.
        let printed = standing_rule_lines(hook).expect("standing rules");
        for line in held.lines() {
            assert!(printed.contains(line), "{line} is held but not printed");
        }
        assert_eq!(lines_the_session_holds(""), "");
    }

    /// With the rules loaded, a decision flagged as conflicting is still named.
    #[test]
    fn a_conflicting_decision_is_named_at_session_start_with_the_rules_loaded() {
        let data = json!({"recent_decisions": [
            {"title": "Plain decision"},
            {"title": "Retry three times", "possible_conflicts": [{"summary": "Never retry a payment job", "relation": "contradicts"}]},
        ]});
        let with = render_initial_context(&data, "", true).expect("the conflict");
        assert!(
            with.contains("Retry three times") && with.contains("Never retry a payment job"),
            "{with}"
        );
        // The decision without a conflict is named as it always was.
        assert!(with.contains("Plain decision"), "{with}");
    }

    /// The remote-checks paragraph was 603 bytes; it says the same in 371.
    #[test]
    fn the_remote_checks_hint_keeps_what_it_asks_in_under_380_bytes() {
        assert!(
            CLAUDE_REMOTE_CHECKS_HINT.len() <= 380,
            "{}",
            CLAUDE_REMOTE_CHECKS_HINT.len()
        );
        for kept in [
            "Remote checks (MachineStream) are on",
            "as usual (chains and pipes are fine)",
            "even with no toolchain here",
            "`[ran remotely: N s]` stands: do not rerun it",
            "`CONTEXTSTREAM_HOSTED_TOOLS=off` keeps a command here",
        ] {
            assert!(CLAUDE_REMOTE_CHECKS_HINT.contains(kept), "{kept}");
        }
    }

    /// Ticket f2ef22bd: the session-start sections are the folder's project's.
    /// Without `project_id` the API answers every project's plans and tasks
    /// and no lessons.
    #[test]
    fn the_session_start_sections_are_asked_for_the_folders_project() {
        let workspace = "550e8400-e29b-41d4-a716-446655440000";
        let project = "11111111-1111-4111-8111-111111111111";
        let api = "https://api.example.invalid";
        assert_eq!(
            initial_context_url(api, Some(workspace), Some(project)),
            format!("{api}/api/v1/context?include_rules=true&include_lessons=true&include_decisions=true&include_plans=true&limit=5&workspace_id={workspace}&project_id={project}")
        );
        // No project, or one that is not an id: the workspace's sections, as before.
        for project in [None, Some(""), Some("web-app"), Some("<id>")] {
            let url = initial_context_url(api, Some(workspace), project);
            assert!(
                url.ends_with(&format!("&workspace_id={workspace}")),
                "{url}"
            );
            assert!(!url.contains("project_id="), "{url}");
        }
        assert!(!initial_context_url(api, None, None).contains("_id="));
        // An id with spaces around it is the id.
        assert!(
            initial_context_url(api, None, Some(&format!(" {project}\n")))
                .ends_with(&format!("&project_id={project}"))
        );
    }

    /// Ticket f2ef22bd: the exhaustive rule is opt-in and leaves the agent
    /// to check whenever the answer does not say, in the search tool's own
    /// words, that it is every match in this checkout.
    #[test]
    fn the_exhaustive_rule_is_opt_in_and_depends_on_what_the_answer_says() {
        assert!(!exhaustive_rule_enabled(None, None));
        assert!(!exhaustive_rule_enabled(Some("off"), Some("complete")));
        assert!(exhaustive_rule_enabled(Some(" ON "), None));
        assert!(exhaustive_rule_enabled(None, Some("lean")));
        assert!(exhaustive_rule_enabled(Some("1"), Some("standard")));
        // The words it waits for, quoted as the answer writes them: a local
        // server's read of the checkout, and a hosted service's confirmation.
        for words in [EXHAUSTIVE_COMPLETE_WORDS, EXHAUSTIVE_SYNCED_WORDS] {
            assert!(
                EXHAUSTIVE_COMPLETE_RULE.contains(&format!("\"{words}\"")),
                "{words}: {EXHAUSTIVE_COMPLETE_RULE}"
            );
        }
        for condition in [
            "is final for that text",
            "do not run `git grep` for the same text again",
            // What the same answer says of files nobody searched.
            "some files are not indexed or were not searched",
            "files over 5 MiB",
            "left out by ignore rules",
            "if it says neither",
            // A hosted server cannot see uncommitted changes: what the sync
            // has not sent yet is checked locally.
            "when it says synced, for files changed in this session",
        ] {
            assert!(EXHAUSTIVE_COMPLETE_RULE.contains(condition), "{condition}");
        }
        assert!(EXHAUSTIVE_COMPLETE_RULE.len() < 600);
    }

    /// Ticket f2ef22bd prototype: with the prompt hook running init, the
    /// session-start line still names the call, for when the note is missing.
    #[test]
    fn the_hook_init_line_keeps_the_call_for_a_missing_note() {
        let call = "Start with: `mcp__contextstream__init(folder_path=\"/work/example-app\")`.";
        let line = with_hook_init(call);
        assert!(line.contains(super::super::hook_init::NOTE_TAG), "{line}");
        assert!(line.contains("only if that note is missing"), "{line}");
        assert!(line.ends_with(call), "{line}");
    }

    #[test]
    fn a_linked_folder_gets_the_init_call_with_its_real_values() {
        let workspace = "550e8400-e29b-41d4-a716-446655440000";
        let project = "11111111-1111-4111-8111-111111111111";
        let config = |workspace: Option<&str>, project: Option<&str>| ApiConfig {
            api_key: "key".to_string(),
            api_url: "https://api.example.invalid".to_string(),
            workspace_id: workspace.map(str::to_string),
            project_id: project.map(str::to_string),
        };
        let line = linked_init_line(
            "/work/gitea",
            &config(Some(workspace), Some(project)),
            false,
        )
        .expect("a linked folder");
        assert!(
            line.contains(&format!(
                "`mcp__contextstream__init(folder_path=\"/work/gitea\", workspace_id=\"{workspace}\", project_id=\"{project}\", context_hint=\"<the user's message>\")`"
            )),
            "{line}"
        );
        // Nothing to look up first: no placeholder id, no repository URL to fetch.
        assert!(
            !line.contains("<id>") && !line.contains("<git remote"),
            "{line}"
        );
        assert!(
            line.contains("a `git remote` call are not needed"),
            "{line}"
        );
        // A session that loaded the rules gets the call and nothing around it.
        let short = linked_init_line("/work/gitea", &config(Some(workspace), Some(project)), true)
            .expect("a linked folder");
        assert_eq!(
            short,
            format!(
                "Start with: `mcp__contextstream__init(folder_path=\"/work/gitea\", workspace_id=\"{workspace}\", project_id=\"{project}\", context_hint=\"<the user's message>\")`. No `repository_url` or `git remote` call is needed."
            )
        );

        // Not linked, or ids that are not ids: the generic workflow stands alone.
        assert_eq!(
            linked_init_line("/work/gitea", &config(Some(workspace), None), false),
            None
        );
        assert_eq!(
            linked_init_line("/work/gitea", &config(None, Some(project)), false),
            None
        );
        assert_eq!(
            linked_init_line("/work/gitea", &config(Some("<id>"), Some(project)), false),
            None
        );
        assert_eq!(
            linked_init_line("", &config(Some(workspace), Some(project)), false),
            None
        );
        // A backtick would end the code span the call is written in.
        assert_eq!(
            linked_init_line("/work/a`b", &config(Some(workspace), Some(project)), false),
            None
        );
        // Spaces and letters beyond ASCII are written as they are.
        assert_eq!(
            linked_init_line(
                "/work/my notes/café",
                &config(Some(workspace), Some(project)),
                true
            ),
            Some(format!(
                "Start with: `mcp__contextstream__init(folder_path=\"/work/my notes/café\", workspace_id=\"{workspace}\", project_id=\"{project}\", context_hint=\"<the user's message>\")`. No `repository_url` or `git remote` call is needed."
            ))
        );
    }

    /// A Windows folder gets its `init` call: the path is written as a JSON
    /// string, its backslashes doubled, as the Antigravity hook writes it.
    /// The ids are what a session needs to find a plain folder's project,
    /// which has no repository.
    #[test]
    fn a_linked_windows_folder_gets_the_init_call_with_its_path_escaped() {
        let workspace = "550e8400-e29b-41d4-a716-446655440000";
        let project = "11111111-1111-4111-8111-111111111111";
        let line =
            linked_init_line_for(r"C:\Users\ada\notes", Some(workspace), Some(project), true)
                .expect("a Windows folder gets its call");
        assert_eq!(
            line,
            format!(
                r#"Start with: `mcp__contextstream__init(folder_path="C:\\Users\\ada\\notes", workspace_id="{workspace}", project_id="{project}", context_hint="<the user's message>")`. No `repository_url` or `git remote` call is needed."#
            )
        );
        // Read back as the JSON string it is, it is the folder again.
        let written = line
            .split("folder_path=")
            .nth(1)
            .and_then(|rest| rest.split(", workspace_id=").next())
            .expect("the folder_path argument");
        assert_eq!(
            serde_json::from_str::<String>(written).unwrap(),
            r"C:\Users\ada\notes"
        );
        // A network share too.
        let share = linked_init_line_for(
            r"\\server\share\notes",
            Some(workspace),
            Some(project),
            false,
        )
        .expect("a share gets its call");
        assert!(
            share.contains(r#"folder_path="\\\\server\\share\\notes", workspace_id"#),
            "{share}"
        );
    }

    /// A quote in the folder's name is escaped, not taken for the end of the
    /// path; a newline is written `\n`, on the call's one line.
    #[test]
    fn a_linked_folder_with_a_quote_in_its_name_gets_the_init_call_escaped() {
        let workspace = "550e8400-e29b-41d4-a716-446655440000";
        let project = "11111111-1111-4111-8111-111111111111";
        let line = linked_init_line_for(
            r#"/work/the "big" one"#,
            Some(workspace),
            Some(project),
            false,
        )
        .expect("a quoted folder gets its call");
        assert!(
            line.contains(&format!(
                r#"`mcp__contextstream__init(folder_path="/work/the \"big\" one", workspace_id="{workspace}", project_id="{project}", context_hint="<the user's message>")`"#
            )),
            "{line}"
        );
        let line = linked_init_line_for("/work/two\nlines", Some(workspace), Some(project), true)
            .expect("a folder with a newline gets its call");
        assert!(
            line.contains(r#"folder_path="/work/two\nlines", workspace_id"#),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn cursor_remote_checks_hint_only_shows_when_check_tool_is_cached() {
        let with_check = mcp_client::command_hints::Cache::new(
            "test-id",
            "https://api.contextstream.io",
            vec![mcp_client::command_hints::CachedTool {
                name: "check".to_string(),
                transport: "stream".to_string(),
                attachments: vec!["checkout_snapshot".to_string()],
                hints: mcp_client::command_hints::Hints {
                    argument: "command".to_string(),
                    cwd_argument: None,
                    never: Vec::new(),
                    patterns: vec!["^npm test$".to_string()],
                },
            }],
        );
        let hint = cursor_remote_checks_hint_from_cache(&with_check);
        assert!(hint.is_some());
        assert!(hint.unwrap().contains("contextstream-mcp run -- <command>"));

        let claude_hint = remote_checks_hint_from_cache(&with_check, false)
            .expect("Claude Code should receive MachineStream remote-checks guidance");
        assert!(claude_hint.contains("MachineStream"));
        // The rule in one sentence, and nothing that makes the agent write
        // its commands differently.
        assert!(
            claude_hint
                .contains("the hosted runner takes what this machine cannot run, runs slowly or has no warm build cache for"),
            "{claude_hint}"
        );
        assert!(
            claude_hint.contains("as usual (chains and pipes are fine)"),
            "{claude_hint}"
        );
        assert!(
            claude_hint.contains("CONTEXTSTREAM_HOSTED_TOOLS=off"),
            "{claude_hint}"
        );
        // The switch that sends everything is the person's to set, not the agent's to type.
        assert!(!claude_hint.contains("always"), "{claude_hint}");
        for gone in ["cargo build", "prefer", "one plain command", "no `;`"] {
            assert!(!claude_hint.contains(gone), "{gone:?} in: {claude_hint}");
        }

        let without_check = mcp_client::command_hints::Cache::new(
            "test-id",
            "https://api.contextstream.io",
            vec![],
        );
        assert!(cursor_remote_checks_hint_from_cache(&without_check).is_none());
        assert!(remote_checks_hint_from_cache(&without_check, false).is_none());
    }

    /// Review S2 and D6 of ticket f2ef22bd: the workspace and the project the
    /// session-start sections are asked for are one scope, read as every hook
    /// reads it (`common::hook_scope`).
    #[test]
    fn the_session_start_ids_are_one_scope() {
        use super::super::common::{nearest_folder_scope, scope_ids};
        let id = |value: &str| Some(value.to_string());
        let (w1, w2, p) = ("w-one", "w-two", "p-one");
        // A folder whose own config names only a workspace, inside a parent
        // bound to a project, has no project: its own config is the nearest.
        let parent = tempfile::tempdir().expect("a folder");
        let child = parent.path().join("child");
        for (folder, config) in [
            (
                parent.path().to_path_buf(),
                serde_json::json!({"workspace_id": w1, "project_id": p}),
            ),
            (child.clone(), serde_json::json!({"workspace_id": w1})),
        ] {
            std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
            std::fs::write(
                folder.join(".contextstream").join("config.json"),
                config.to_string(),
            )
            .unwrap();
        }
        assert_eq!(nearest_folder_scope(&child), Some((id(w1), None)));
        assert_eq!(
            nearest_folder_scope(&child.join("src")),
            Some((id(w1), None))
        );
        assert_eq!(nearest_folder_scope(parent.path()), Some((id(w1), id(p))));
        assert_eq!(
            scope_ids(None, None, nearest_folder_scope(&child)),
            (id(w1), None)
        );
        assert_eq!(
            scope_ids(None, None, Some((id(w1), id(p)))),
            (id(w1), id(p))
        );
        // The environment's workspace takes the folder's project only when
        // the folder's config is of that workspace.
        assert_eq!(
            scope_ids(id(w1), None, Some((id(w1), id(p)))),
            (id(w1), id(p))
        );
        assert_eq!(
            scope_ids(id(w1), None, Some((id(w2), id(p)))),
            (id(w1), None)
        );
        assert_eq!(scope_ids(id(w1), id(p), None), (id(w1), id(p)));
        assert_eq!(scope_ids(None, None, None), (None, None));
        // One workspace whose UUID is written in another case is the same one.
        let (lower, upper) = (
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE",
        );
        assert_eq!(
            scope_ids(id(upper), None, Some((id(lower), id(p)))),
            (id(upper), id(p))
        );
    }

    #[test]
    fn startup_coordination_lines_preserves_pending_coordination_notices() {
        let hook_text = concat!(
            "[CONTEXTSTREAM] core\n",
            "[PREFERENCE] tooling: concise\n",
            "[COORDINATION] (blocking) Schema frozen — ack via coordination(action=\"ack\", notice_id=\"99999999-9999-4999-8999-999999999999\")\n",
            "- follow-up detail\n",
            "[DECISION] unrelated\n"
        );
        let coord = startup_coordination_lines(hook_text).expect("coordination lines preserved");
        assert!(
            coord.contains("[COORDINATION] (blocking) Schema frozen"),
            "{coord}"
        );
        assert!(coord.contains("- follow-up detail"), "{coord}");
        assert!(!coord.contains("[DECISION]"), "{coord}");
        assert!(startup_coordination_lines("[CONTEXTSTREAM] core\n[PREFERENCE] p").is_none());
    }
}
