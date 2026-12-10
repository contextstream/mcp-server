# Review result: prompt hook deadline and unsynced hook state (NOT to be landed: review notes only, drop this file before merging)

**Verdict: NOT READY** for the next client release, at `fb677bff` (code) on `review/prompt-hook-timeout`.
Three findings are fixed here (A, C, D). One must-fix is left: **B**. Its red test,
`what_the_deadline_answered_empty_is_not_counted_as_shown`, still fails at `fb677bff`.
Branch: `4b4cba82` (author) → `075b1025` test (red) → `fb677bff` fix (green for A, C and D) → result.md commit.

## Must-fix

**A. The deadline discarded an answer the hook already had.** Fixed in `fb677bff`.
- Test: `tests/prompt_hook_deadline.rs::a_slow_transcript_does_not_cost_the_prompt_the_context_it_fetched`.
- What happened: the context came back in about 50 ms, but the transcript's request did not answer. The hook's
  `tokio::join!` waits for every member, and the transcript capture had 3.8 s
  (`PROMPT_CAPTURE_BUDGET`, sized for the 5 s limit). The 3 s deadline therefore printed `{}`.
- On 4b4cba82: "the hook had its context and answered empty after 3.005s". Before the deadline existed, the same
  prompt got its context at 3.8 s.
- So a slow transcript endpoint emptied every prompt. Because of B, the notices recorded at fetch time were then
  never shown.
- Fix:
  - Waits the answer does not need now end `ANSWER_MARGIN` (500 ms) before the deadline: the transcript, and the
    prompt's wait for the run's lock (`user_prompt_submit.rs:57`, `:600`, `:774`).
  - What the transcript doesn't send stays queued for the next hook.
  - With less than one request's time (400 ms) the drain is not started (`transcript_capture.rs:542`). Otherwise
    an untried send counts toward the 12 tries after which a queued message is dropped, and prints to stderr. The
    author's `a_prompt_hook_that_cannot_finish_answers_empty_by_its_deadline` caught this (stderr not empty).
  - Codex and the named clients have no deadline and are unchanged.
- Still open:
  - The context fetch (2 s), the dirty drain (2 s), ContextAgents (1.5 s) and the opt-in hook_init (2.5 s) are not
    bounded by the deadline. They start after up to about 1 s of state-lock waits, so with locks contended and a slow
    API they can still run into it.
  - General fix (left to the author): `tokio::time::timeout_at(deadline - margin)` on every join member, with the
    context falling back to `fallback_reminder()`.

**B. The deadline prints `{}` after the hook has recorded what it was going to show.** Not fixed (too large).
- Test: `tests/prompt_hook_deadline.rs::what_the_deadline_answered_empty_is_not_counted_as_shown`, red at fb677bff.
- Scenario: a credit hold exists and another process holds its lock. The hook records the standing lines as shown
  (`user_prompt_submit.rs:855`), then waits on the credit notice's lock, which it does with no time limit
  (`credit_hold.rs:148`; that lock's writer fsyncs while holding it, `:121`).
- Result: the deadline prints `{}`. The next prompt says "Standing guidance (8 lines) was shown under a minute ago
  and still applies", although the person never saw it.
- Everything recorded before the print, and so lost when the deadline answers instead:
  - standing lines (left out for the 10 min window) and full copies of notices (30 min);
  - `[COORDINATION]`/lessons/preferences marked delivered as soon as they are fetched (`:660`; the mid-run poll
    never shows them);
  - ContextAgents suggestions (`auto.rs:979`);
  - the credit notice ("told once", lost for good);
  - the coaching reply (opt-in).
- The 5 s client kill had the same flaw, but it showed the person an error. Now it is silent and comes at 3 s.
  The commit message's "left for the next hook, as it was when Claude Code killed it" is not true for these records.
- Suggested fix:
  - publish the answer to be printed into a slot after each record (throttle, credit take), and have the deadline
    print the slot when it is set;
  - move `record_prompt_delivery` after the print;
  - give the credit take a bounded lock wait.

## Should-fix

- **C. A crash-emptied `session-init-state.json` was never written again.** Fixed in fb677bff.
  - Test: `prompt_state::tests::an_init_gate_state_a_crash_left_empty_or_cut_short_is_started_over`. On 4b4cba82:
    "EOF while parsing a value".
  - Without the fsync, a power cut can leave the renamed file empty. XFS, the RHEL default, keeps the size that had
    reached the disk.
  - Readers took that as no gate. But every writer failed to parse it for good: no session start armed the gate, no
    init cleared it, and the once-per-session context tip showed with every tool call.
  - Fix: an unparseable file is written over (`prompt_state.rs:149`), as `locked_json` already does.
- **D. With a budget under about 1.2 s, prompts were lost from live run progress** (CHANGELOG 1.0.160). Fixed in
  fb677bff.
  - Test: `tests/run_progress_hooks.rs::review_a_prompt_hook_with_its_least_budget_still_leaves_word_when_it_misses_the_lock`.
    On 4b4cba82: "ended after 504ms without recording the prompt or leaving word".
  - Cause: the deadline ended the hook inside its 1 s wait for the run's lock, before it wrote the marker. The wait
    now ends before the deadline. At the default 3 s it is unchanged.
- **E. Cline/Roo/Kilo (`ClineLike`) get the 3 s deadline with no 5 s limit to beat.** No test written.
  - Setup writes their wrappers with no timeout, and they get the whole context with every prompt. On a slow prompt
    they now lose it for nothing.
  - The 5 s limit is ours only for Claude Code and Cursor (`setup/hooks.rs` CLAUDE/CURSOR specs).
  - Restricting the deadline to those clients is one line, but which clients get it is a product call.
- **F. Remaining fsyncs on hook paths** (call chains traced; not measured).
  - Opt-in coaching fsyncs `coaching-turns.json` on every prompt and every Stop, on the runtime thread
    (`coaching_turn.rs:152`).
  - `credit_hold::write_holds` fsyncs under the lock that the prompt hook waits on with no time limit.
  - The dirty drain, the index status and the readiness ledger fsync only when there is work (drain thread, waited
    ≤2 s / 1.5 s / 3.5 s).
- **G. `*.tmp` leftovers pile up.** No test (the window is too narrow to hit on purpose).
  - An `_exit` between creating `<state>.<uuid>.tmp` and the rename leaves the file for good. No sweeper exists:
    `prune_stale_sessions` skips files that are not `.json`. Same with a client kill.
  - Fix: remove `*.tmp` files older than an hour when pruning.
- **H. Power cut (accepted by design; say so in the CHANGELOG).** Each state file can be left empty or at its old
  version:
  - mid-run notice state: notices and guidance shown again (harmless);
  - run-progress session file: `run_progress::read` gives `None`, so the session's live runs stop reporting, and a
    prompt marker's claim can reach the disk without the state it was applied to;
  - transcript queue: prompts not yet sent are lost (the API's dedupe covers resends, not losses);
  - mirror receipts: the next plan capture creates a second doc instead of updating the first;
  - init gate: see C.
  - Process death (the deadline's `_exit`, a kill) loses none of these: the rename is atomic and the claim design holds.

## Nits

- Budget parsing: `"0"` gives 500 ms but `"-1"` gives the 3 s default. Values that don't parse are ignored silently.
- The deadline thread prints with `println!`. If stdout is already closed, that thread panics before `_exit`. The
  answer is then claimed and nobody prints, and the process runs to its natural end. Only happens after the client
  has gone.
- `_exit` cannot end a thread stuck in an uninterruptible disk wait (D state):
  - The `dup2` lets go of the pipes, which helps only a client that waits for EOF on them.
  - The normal answer path does not `dup2`.
  - Untestable without root.
  - What does work: `a_prompt_hook_stuck_on_the_disk_still_answers_and_ends` (the hook's thread blocked in `open()`
    of a FIFO, interruptible) passes. The process answers, ends, and closes its pipes.
- Legacy `prompt-state.json` is written in place without a lock (`std::fs::write`; existed before this change). A
  deadline `_exit` mid-write empties it, and readers fall back to the default (the gate fails open).
- Every Claude-format prompt content test now runs under an in-process 3 s deadline that can't be switched off (the
  budget's maximum is 4500 ms). Nothing flaked here under concurrent load, but a loaded release box may.
  `a_resumed_session_is_not_handed_the_whole_prompt_text_again` uses named clients, which this change doesn't put
  under the deadline, and passed 5 of 5 here.
- Init gate read without rewrite (hunt item 2): clean.
  - `updated_at` only feeds the 7-day retention and the 8192-entry eviction, and the 1 h touch is far inside both.
  - Two sessions at the hour mark both take the lock and write the same value.
  - Nothing reads the field as a sign that a session is alive.
- PreToolUse/Stop (hunt item 6): not built.
  - The fsync change covers their state files; F lists what still fsyncs on their paths.
  - The smallest safe deadline is 3 s for PreToolUse (5 s limit; an empty answer allows the call, which is what a
    timeout does anyway) and 12 s for Stop (15 s limit; an empty answer lets the turn end).
  - Both would hit B's problem: PreToolUse claims the tip and clears the context gate before printing.

## Tests run (all remote on MachineStream unless stated)

| Command | Tree | Result |
|---|---|---|
| `cargo fmt --all -- --check` | 4b4cba82, fb677bff | clean |
| `cargo clippy --workspace --all-targets -- -D warnings` | 4b4cba82, fb677bff | clean |
| `cargo test --workspace --all-targets --no-fail-fast` | 4b4cba82 | 87 suites, 6,381 passed, 24 ignored, **1 failed**: `run_progress_hooks::review_a_keep_alive_that_dies_after_claiming_a_prompt_does_not_lose_it` ("the limited keep-alive died"), which **also fails on main ffbfd35** on this host, so it is environmental and not from this change. No "No space left on device". |
| same | fb677bff | 87 suites, 6,385 passed, 24 ignored, **2 failed**: B's red test (left red on purpose) and the same environmental keep-alive test |
| `cargo test -p mcp-server --test prompt_hook_deadline` ×10 in a row (B skipped; a different no-op `--skip` each time, so the remote result cache could not answer) | fb677bff | 10/10 passed, 2.51 s each |
| `prompt_hook_standing_once`, `hook_output_compatibility`, `hook_guidance_disclosure`, `client_context_hooks`, run alongside the full gate | fb677bff | all passed |
| `client_context_hooks a_resumed_session_is_not_handed_the_whole_prompt_text_again` ×5 | fb677bff | 5/5 passed |
| new tests | 4b4cba82 | A, B, C, D red as described; the FIFO test passes |

Could not verify:
- whether Claude Code waits for the process or for its pipes;
- D-state behaviour;
- the server-side dedupe of transcript resends;
- the release box's earlier `-p mcp-server` run with "No space left on device" (no such error here).

## CHANGELOG lines (for the next version, not 1.0.162)

- **The prompt hook answers by its own deadline, 3 s unless set.** On a busy machine the hook's waits for the API, for
  other hooks' locks and for the disk added up past Claude Code's 5 s, and the person saw "UserPromptSubmit hook timed
  out". By 3 s the hook now answers with what it has, or with nothing added. The transcript's send and the wait for a
  live run's lock end before the deadline: an unsent prompt stays queued, and the run's prompt is left as a marker.
  `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` sets the deadline (500 to 4500). Codex and the clients with hook names of their
  own are unchanged.
- **Hook state files are no longer synced to disk.** They are still replaced whole by a rename. One fsync on a busy
  disk took up to 20 s. After a power cut a state file can be empty or at its previous version: notices and guidance
  are shown again, and a session's live-run progress and transcript messages not yet sent can be lost. An init gate
  state left unreadable is written over.
- **Reading the init gate no longer rewrites the shared `session-init-state.json`** on every tool call. A session's
  entry is refreshed at most once an hour.
