# hook-deadline-3: result

> NOT to be landed. The copy at the repository root (`result.md`) is
> committed only so the work's state travels with the branch; drop that commit before landing.

Status: Job 1 and Job 2 done; final checks: see "Checks run" (kept current).

- Branch: `fix/hook-deadline-3`, rebased onto `origin/main` 83f17050 (chore(release): prepare MCP 1.0.164).
  `origin/main`'s tree is byte-identical to the brief's base `release/1.0.164-work` ff05af69 (main took that
  work squashed as 2b9de58b), so only this branch's own 47 commits were replayed. None of them were ever on origin.
  The tree after the replay is the tree the checks ran on (3e79a57b, before the status commit).
- Head of the code: d8d6e043 (the status-file commit follows it).

## Job 1: PreToolUse answers and ends by a deadline of its own

**The deadline** (2e27e3d1 red, 03a7bc84 green). Claude Code and Cursor (the clients that stop the hook at 5 s)
get `CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS`, 3000 unless set, clamped to 500..4500. Codex, Windsurf, Cline/Roo/Kilo
and the named clients do not. At the deadline the hook prints the editor's plain allow, plus a notice or
suggestion it took to show and the records already kept. A state-changing call is marked as such by a record. The
process ends at most 0.5 s after the deadline, and within 4.75 s of its start.
Test: `a_tool_hook_stuck_on_the_disk_answers_and_ends_by_its_deadline` (the prompt state is a FIFO no one writes),
`a_tool_hook_without_its_variable_keeps_a_deadline_of_three_seconds`, `only_the_clients_that_stop_the_tool_hook_get_its_deadline`.

**(a) Server-side consume.** No API change is needed. `consume_notices: true` is sent only by the detached
background poll, which stores what the server hands over in the session's state (`pending`) before any hook shows
it. So the deadline never cuts a consume. What a deadline could lose was the hook's own take from `pending`.
That take is now lent (00ab2fbe): the notice sits in `lent` with the lending process's pid. It goes back to
`pending` when that process has died or after 30 s. The record made after the print removes it.
Test: `a_notice_the_hook_did_not_print_is_shown_with_a_later_call` (cut between decision and print with a full
stdout pipe), `a_notice_the_deadline_answers_with_is_shown_once`.

**(b) Records only after print**: one pair per site. Each site is a plan (read, no write) and a `Record` made by
whoever prints the answer, the hook or its deadline:

| pair | site | test |
|---|---|---|
| e0d281b0 / 00ab2fbe | mid-run notice taken to show (lent) | `a_notice_the_hook_did_not_print_is_shown_with_a_later_call` |
| 3752ba07 / 069dc0ea | context tip claimed, context requirement cleared | `a_context_tip_the_hook_did_not_print_is_still_owed`, `the_context_requirement_is_cleared_once_the_context_call_is_let_through`, `the_deadlines_allow_of_the_context_call_clears_the_requirement` |
| 619a9384 / 0b9e1773 | once-per-session reminder, edit safety card claim | `a_once_per_session_reminder_the_hook_did_not_print_is_shown_with_a_later_call`, `an_edit_safety_card_the_hook_did_not_print_is_shown_with_a_later_edit` |
| be22966e / 76073f3d | shell search nudge cooldown, index warm-up window | `a_shell_search_nudge_the_hook_did_not_print_is_shown_with_the_next_search`, `an_index_warm_up_stop_the_hook_did_not_print_is_the_next_calls_answer` |
| ed8d3893 / 6a255a98 | grounding reminder counted toward the three | `a_grounding_reminder_the_hook_did_not_print_is_not_counted` |
| 2cca2bf6 / 2250caa8 | ContextAgents suggestion in the shared ledger | `a_contextagents_suggestion_the_hook_did_not_print_is_not_used_up` |
| 099efe75 / e278d6aa | Cursor: its allow is `{"permission":"allow"}` alone, so none of the above is made or recorded for it (no safety-card fetch either) | `a_cursor_answer_that_carries_no_text_records_none_of_it_as_told` |
| 32b61e88 / 88dbefa7, e193a84f / d8d6e043 | the grounding state the count rewrites after the print is replaced whole, and sweeps its old copies | `a_tool_hook_ended_while_writing_the_grounding_state_leaves_it_whole`, `the_grounding_state_sweeps_its_own_old_leftover_copies` |

Each guard was taken out one at a time on MachineStream, and its test failed each time. The guard was then restored.

**(c) One print.** All 28 exit points, the gate's block and the command rewrite's line go through `reply()` and
`answer::give`, the same path the deadline uses (03a7bc84). A Windsurf block exits 2 after its print.

**(d) Gates.** A call that names a gate (push, PR, complete) or is a team memory action gets the deadline only after
that check lets it through. So a block it decides is printed when it is decided, and the deadline never turns
it into an allow. Tests (85d82807), with a 0.8 s budget:

- `a_block_the_gate_decides_near_or_past_the_deadline_is_the_answer`: the gate blocks at 0.6 s and at 1.4 s, in
  Claude Code and in Cursor. The answer is the deny with the gate's message.
- `a_team_memory_block_decided_past_the_deadline_is_the_answer`: the guard learns its block at 1.4 s.
- `a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit`: the gate's API never answers.

Taking out "start the deadline only after these checks" fails both block tests.

What the hook answers while the gate is still deciding at the deadline:

- **Nothing yet.** No deadline is running for that call. The gate's own limits (2.5 s, and its requests' timeouts)
  end its wait and let the call through, as it does offline (released behaviour). The deadline is then already
  past and answers the plain allow at once, about 2.5 s in, inside every client's limit.
- **Claude Code**, should its 5 s come first anyway: a timed-out hook is a non-blocking error and the call goes
  on, as released. Safe because the gate fails open by design. The hook never fakes a block or an allow the gate
  did not decide.
- **Cursor**, should its 5 s come first: the same reasoning. What Cursor does with a timed-out hook could not be
  observed here (no editor).
- **Windsurf, Cline, Codex**: no deadline, so the gate behaves as released.

A local soft block decided after the deadline has already answered is not shown; that call got the allow. A
client kill would give the same result.

**(e) Released behaviour for clients without a deadline.** A harness (not committed) ran the hook 150 times per
side: Windsurf, Cline, Codex, Claude Code and Cursor × 15 scenarios × 2. It captured stdout, exit code, stderr,
every API request (method, path, body) and every state file under the home. It compared the base ff05af69 (its
tree = `origin/main` 83f17050) with the final tree 3e79a57b, after normalising timestamps, uuids, hashes, ports
and file order:

- Windsurf, Cline, Codex and Claude Code are identical.
- Cursor differs only in edit-card, grounding and skill-share, the intended e278d6aa: no safety-card fetch, no
  grounding count, no once-per-session claim. Its stdout is the same.

The same comparison at 00c2cba (before Job 2) was identical for all five.

## Job 2

| pair | finding | test |
|---|---|---|
| ee0b76a7 / 90367e13, 525c0e11 | S1: the least prompt budget (500 ms) never asked the API, and the process could end before the prompt was queued | the review's two tests un-ignored; `review2_a_prompt_answered_at_once_still_reaches_the_transcript_queue`, run-progress test |
| deb0fc37 / aad11220 | S2: Cursor/Windsurf prompts used up a ContextAgents suggestion they cannot show | `a_prompt_answer_that_carries_no_text_does_not_use_up_a_contextagents_suggestion` |
| bc9768e1 / cf0b2ce2 | S3: a hook that answers by itself kept the client's pipes until its records were done | `a_hook_that_answers_by_itself_lets_go_of_its_output_before_it_ends` |
| c473cd71 / f0419036 | found on the way: a transcript send cut by the deadline counted as a failed try and printed "failed to persist" (red only intermittently: a timer race) | `a_transcript_send_the_deadline_cuts_is_not_counted_as_a_failure` |
| 94b08c4c / 006e7c04 | nit: Cursor/Windsurf recorded the notices in their prompt context as delivered | `a_notice_in_a_prompt_answer_that_carries_no_text_is_not_counted_as_delivered` |
| b84aef2d / 56f71426 | nit: the credit notice's record ran last, holding the holds lock while earlier records waited (unbounded for Codex/named clients) | `the_credit_notice_is_marked_before_the_records_that_wait_for_other_hooks` |
| 8cb2d3e2 / 770c00bb | nit: a coaching send answered with a 502 page counted as delivered; 5xx/408/429 now keep the reply | `a_coaching_send_answered_with_an_error_page_is_kept`, unit `only_a_server_that_has_the_turn_or_refused_it_for_good_answered` |
| 6a74e873 / b39b63aa | nit: a cut coaching send went again with a later prompt under the same turn number; it now goes again exactly as first sent | `a_coaching_send_the_deadline_cut_goes_again_as_it_was_first_sent`, unit `a_send_that_did_not_settle_goes_again_with_its_first_message` |
| 3fbbc0ff / f28e13c1 | nit: `prompt-state.json` written in place (a cut write emptied every session's context gate) | `a_hook_ended_while_writing_the_context_gates_state_leaves_it_whole` (RLIMIT_FSIZE kills the hook mid-write) |
| 11005f69 / c025a322 | nit: leftover copies of the credit holds, coaching state, transcript queue and context gate state were never swept | `the_prompts_state_files_sweep_their_own_old_leftover_copies` |
| 3ef9df51 / 98e31e50, c1eec288 | nit: the deadline clock started at `handle()`, not at process start | `the_{prompt,tool,stop}_hooks_deadline_counts_from_its_process_start` (a shell sleeps 1.5 s, then execs the hook), unit `a_process_age_is_read_from_its_start_after_boot`; c1eec288 gives one setup check (800 ms floor on an 800 ms budget) the few ms the earlier start takes |
| 63b66063 / 8751e8d5 | nit: Gemini CLI's held session-start text was removed before the print | `a_held_session_start_text_the_prompt_hook_could_not_print_is_kept` |
| — | nit: the first prompt's deadline answers `{}` with nothing fetched | documented only: acceptable, as the review says (session start printed the workflow, and the init gate holds MCP calls) |

## Still open, and why

- Parallel tool calls of one session can each show the context tip or a once-per-session reminder: the plan
  reads without a lock, and showing twice is better than never.
- A `context(...)` call whose hook was killed before printing leaves the requirement up, which costs one more
  tip later.
- An older binary that rewrites a session's mid-run state drops `lent`, losing the notices lent at that moment.
  It also drops coaching's `sent_with`, which falls back to the old pairing. This happens only while two versions run side by side.
- When the deadline printed first, `answer::give` returns without the hook's records. The deadline's own records
  run, but the process may end before them if the hook's thread exits first (rare, minor).
- Run progress's `.prompt.tmp.*` copies are removed only by its directory's weekly prune. A transcript queue
  whose session never writes again keeps its copies, as it keeps the queue file itself (pre-existing: that
  directory has no prune).
- The process start is read from `/proc/self/stat` on Linux only. macOS and Windows count from the first line of
  `main` (exec and page-in are not counted there).
- Coaching resend: the retry is byte-identical, but whether the server de-duplicates `(session_id, turn_number)`
  could not be checked (no server here).
- Windsurf's allow-with-context goes to stderr with exit 0, as released. Whether Windsurf shows it is unknown,
  and Windsurf has no deadline, so it is unchanged.
- Cursor sends no `session_id`, so its tip claim records nothing (unchanged). Cursor's shell tool is named
  `Shell`, so the shell nudge never fired there; the gate on it is for consistency.

## CHANGELOG lines

- Claude Code and Cursor: the tool-call hook now answers within its own time limit
  (`CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS`, default 3000 ms, 500–4500), so the editor no longer reports a timed-out
  hook. A push, PR or team-memory block the verification gate decides is always the answer.
- Hook time limits count from the hook process's start, so a slow start no longer pushes an answer past the
  editor's limit.
- A coordination notice, tip, reminder, edit safety card, grounding reminder or ContextAgents suggestion counts
  as shown only once an answer that carries it has been printed. Cursor's tool-call answers, which cannot carry
  text, no longer use them up.
- Opt-in coaching: a turn whose send failed (a gateway error, a timeout) is sent again unchanged with the next prompt.
- `prompt-state.json` and `grounding-state.json` are replaced atomically, and leftover temporary copies of hook
  state files are cleaned up.
- Gemini CLI: the session-start text is no longer lost when the prompt's answer cannot be printed.
- The prompt hook with its least budget (500 ms) still fetches context, and lets go of the editor's output as soon
  as its answer is printed.

## Not verified here

- No editor on this machine: Claude Code's, Cursor's, Windsurf's and Gemini CLI's real handling of these answers
  and timeouts.
- Windows and macOS: the fallback process start, `dup2` of the output being a no-op on Windows, and SIGPIPE.
- No real-stack suite: this repository has no `scripts/ci/test-*.sh`.

## Checks run

All on MachineStream, from the checkout.

- `cargo fmt --all -- --check`: (pending, final tree)
- `cargo clippy --workspace --all-targets -- -D warnings`: (pending, final tree)
- `cargo test --workspace --all-targets --no-fail-fast`: (pending, final tree)
- Timing tests, 10 runs each: (pending)

## Runbook (credentialed steps, not done here)

1. `git push origin fix/hook-deadline-3`
2. `gh pr create --base main --head fix/hook-deadline-3 --title "fix(hooks): the tool-call hook answers by a deadline of its own; review 2's findings and nits"`,
   with this file's Job 1 / Job 2 sections as the body.
3. Before merging, drop the commits that add or change `result.md`:
   `git rebase -i origin/main`, or `git revert` it on the branch.
4. Merge, then add the CHANGELOG lines to the next release's section.
