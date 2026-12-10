# hook-deadline-3: result

> NOT to be landed. The copy at the repository root (`result.md`) is
> committed only so the work's state travels with the branch; drop that commit before landing.

Status: done. Job 1 and Job 2 are complete, and every final check passed on MachineStream (see "Checks run").
Some commands ran on this machine against the brief; see "Commands that ran on this machine".

- Branch: `fix/hook-deadline-3`, rebased onto `origin/main` 83f17050 (chore(release): prepare MCP 1.0.164).
  `origin/main`'s tree is byte-identical to the brief's base `release/1.0.164-work` ff05af69 (main took that
  work squashed as 2b9de58b), so only this branch's own 47 commits were replayed. None of them were ever on origin.
  The tree after the replay is the tree the checks ran on (3e79a57b, before the status commit).
- Head of the code: d8d6e043. The two status-file commits (d00c9db0 and the one that adds this line) sit on
  top of it and change only `result.md`.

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

Each guard was taken out one at a time, and its test failed each time. The guard was then restored. The
Cursor pair's four guards were first checked by a command that ran on this machine. They were checked again on
MachineStream (see "Checks run").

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

All ran on MachineStream, from the checkout, on the final tree: code head d8d6e043, on `origin/main` 83f17050.
`origin/main` had not moved at the last fetch (2026-12-10, 13:1x UTC).

- `cargo fmt --all -- --check`: exit 0, no diff. The last call was an exact-tree cache hit of the remote run.
- `cargo clippy --workspace --all-targets -- -D warnings`: exit 0, no warnings (also an exact-tree cache hit).
- `cargo test --workspace --all-targets --no-fail-fast`: exit 0, `[ran remotely: 430.1 s]`.
  - 90 test binaries: 6462 passed, 0 failed, 24 ignored.
  - All 24 `#[ignore]`s predate this branch. It adds none, and it un-ignores the review's two S1 tests.
- **Timing suites, ten runs in a row**: `cargo test -p mcp-server --test prompt_hook_deadline --test
  tool_hook_deadline --test stop_hook_deadline --test hooks_keep_their_budget -- --skip nothing_<i>`, for i = 1..10.
  - The `--skip` only varies the command, so the runner does not answer from its cache.
  - 10/10 passed, 53 tests each time (26 + 21 + 3 + 3), about 23 s per run after the first build.
- **Headroom**: the same command with `--nocapture`, ten more runs. The tree had an `eprintln!` of the measured
  time before each timing assert. That was not committed: the files were restored, and `git status` was clean
  after. 10/10 passed. Times are in ms over the ten runs. Rows with 20 or 30 samples are asserts inside a
  loop over clients or calls.

| suite / test | limit | n | measured | margin |
|---|---|---|---|---|
| `hooks_keep_their_budget` `a_pre_search_drain_keeps_the_hooks_budget_while_the_index_registry_is_held` | < 4500 | 10 | 1507–1512 | 2988 |
| `hooks_keep_their_budget` `a_pre_search_hook_ends_within_its_budget_while_an_upload_is_on_its_way` | < 4800 | 10 | 2992–2999 | 1801 |
| `hooks_keep_their_budget` `a_pre_tool_hook_ends_within_its_budget_while_the_sessions_notice_state_is_held` | < 3000 | 10 | 1012–1013 | 1987 |
| `prompt_hook_deadline` `a_prompt_hook_that_cannot_finish_answers_empty_by_its_deadline` | < 1600 | 10 | 444–446 | 1154 |
| `prompt_hook_deadline` `a_prompt_hook_in_time_prints_its_context_once` | < 3000 | 10 | 22–29 | 2971 |
| `prompt_hook_deadline` `a_slow_transcript_does_not_cost_the_prompt_the_context_it_fetched` | < 3500 | 10 | 2494–2496 | 1004 |
| `prompt_hook_deadline` `a_transcript_drain_another_hook_holds_does_not_cost_the_prompt_its_context` | < 3500 | 9 | 2493–2496 | 1004 |
| `prompt_hook_deadline` `what_the_deadline_answered_empty_is_not_counted_as_shown` | >= 1400 | 10 | 1493–1501 | 93 |
| `prompt_hook_deadline` `what_the_deadline_answered_empty_is_not_counted_as_shown` | < 2500 | 10 | 1493–1501 | 999 |
| `prompt_hook_deadline` `a_prompt_hook_stuck_on_the_disk_still_answers_and_ends` | < 1800 | 30 | 793–800 | 1000 |
| `prompt_hook_deadline` `what_the_hook_had_when_the_disk_stalled_is_printed_and_only_that_counts_as_delivered` | >= 1400 | 10 | 1493–1501 | 93 |
| `prompt_hook_deadline` `what_the_hook_had_when_the_disk_stalled_is_printed_and_only_that_counts_as_delivered` | < 2500 | 10 | 1493–1501 | 999 |
| `prompt_hook_deadline` `only_the_clients_that_stop_the_hook_get_its_deadline` | < 1000 | 10 | 441–451 | 549 |
| `prompt_hook_deadline` `a_held_credit_notice_lock_does_not_hold_a_prompt_without_a_deadline` | < 4000 | 10 | 1023–1027 | 2973 |
| `prompt_hook_deadline` `the_prompt_hooks_deadline_counts_from_its_process_start` | < 2500 | 10 | 1514–1516 | 984 |
| `stop_hook_deadline` `a_stop_hook_stuck_on_the_disk_answers_and_ends_by_its_deadline` | < 3000 | 10 | 1505–1506 | 1494 |
| `stop_hook_deadline` `the_stop_hooks_deadline_counts_from_its_process_start` | < 2500 | 10 | 1992–1994 | 506 |
| `tool_hook_deadline` `a_tool_hook_stuck_on_the_disk_answers_and_ends_by_its_deadline` | < 1800 | 20 | 794–805 | 995 |
| `tool_hook_deadline` `a_tool_hook_without_its_variable_keeps_a_deadline_of_three_seconds` | < 4500 | 10 | 2997–3000 | 1500 |
| `tool_hook_deadline` `a_tool_hook_without_its_variable_keeps_a_deadline_of_three_seconds` | >= 2950 | 10 | 2997–3000 | 47 |
| `tool_hook_deadline` `a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit` | < 4000 | 20 | 2517–2537 | 1463 |
| `tool_hook_deadline` `a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit` | >= 2400 | 20 | 2517–2537 | 117 |
| `tool_hook_deadline` `the_deadlines_allow_of_the_context_call_clears_the_requirement` | >= 700 | 10 | 794–805 | 94 |
| `tool_hook_deadline` `the_tool_hooks_deadline_counts_from_its_process_start` | < 2500 | 10 | 1989–1996 | 504 |

  Every upper limit has at least 504 ms to spare. The lower bounds (`>=`) check that a hook waited for its
  deadline, or that the gate waited for its own limit. Neither can answer earlier, so a loaded machine only
  moves those times further from the floor. Their small margin is the process start's 10 ms clock tick plus
  slack, not headroom against load. In one run, one sample of `a_transcript_drain_...` was lost to interleaved
  output. That test passed in all ten runs.
- **Guards checked again on MachineStream** (13:07–13:10 UTC). Each guard was taken out alone, its test was run
  with one plain `cargo test` call, and the file was restored. Every test failed as it should:
  - **Process age** (3ef9df51 / 98e31e50, `answer::tests::a_process_age_is_read_from_its_start_after_boot`):
    - the command name is read up to the *last* `)`;
    - the 60 s cap;
    - a tick rate of 0 or less gives no age.
  - **Gemini held text** (63b66063 / 8751e8d5):
    - the text is given up only after the print (`the_session_start_text_reaches_gemini_cli_with_the_next_message`
      fails: the text is shown again);
    - the text is kept until then (`a_held_session_start_text_the_prompt_hook_could_not_print_is_kept` fails).
      That is the code before the fix, so this also reproduces the red commit.
  - **Cursor** (099efe75 / e278d6aa, `a_cursor_answer_that_carries_no_text_records_none_of_it_as_told`): the
    grounding count, the shell nudge, the edit safety card and the surface nudge.
- The byte comparison for (e) ran on MachineStream: `[ran remotely: 67.2 s / 152.6 s / 76.1 s]`.

## Commands that ran on this machine (against the brief)

- **What ran here.** Between 11:06 and 11:27 UTC, some of my `cargo` commands ran here, not on MachineStream.
  These were the commands inside a `for` loop over a shell variable
  (`for t in ...; do cargo test -p mcp-server --test $t ...; done`) and inside shell functions used for guard
  checks (`run() { cargo test ...; }`). The routing hook could not read them, and they carry no
  `[ran remotely]` line.
- **What they did.** They compiled `mcp-server` and its dependencies into the checkout's `target/` (3.4 GB) and
  filled `~/.cargo/registry` (329 MB). No compiler was KILLED.
- **Evidence.**
  - Both directories were first created at 11:06, and cargo's own usage file was last written at 11:27.
  - Nothing was compiled here before 11:06. The earlier commands whose output was filtered through `grep` ran
    remotely: they left nothing here.
  - Two test homes from those local runs (11:10 and 11:28) were left in my tmp.
- **What I did.** I found it at 12:53 and deleted all of it: `target/`, `~/.cargo/registry`, `~/.cargo/.global-cache`,
  `.package-cache*` and the two test homes. All of it was mine. From then on, I typed each cargo command plainly,
  one per call.
- **Whether results depend on it.** Every result in "Checks run" comes from MachineStream:
  - the full workspace test (12:44) is marked `[ran remotely: 430.1 s]`;
  - fmt, clippy and the timing runs ran after the cleanup;
  - every guard check whose first run was here was run again remotely, as listed above.

## Runbook (credentialed steps, not done here)

1. `git push origin fix/hook-deadline-3`
2. `gh pr create --base main --head fix/hook-deadline-3 --title "fix(hooks): the tool-call hook answers by a deadline of its own; review 2's findings and nits"`,
   with this file's Job 1 / Job 2 sections as the body.
3. Before merging, drop the status commits that add or change `result.md`. They are the branch's top commits,
   so the code head is d8d6e043: `git push --force-with-lease origin d8d6e043:refs/heads/fix/hook-deadline-3`
   (or, locally, `git reset --hard d8d6e043` and push). Check that `git diff d8d6e043 HEAD --stat` shows only `result.md`.
4. Merge, then add the CHANGELOG lines above to the next release's section (after 1.0.164).
5. Optional: the local branch `backup/pre-rebase-1` (the branch before its rebase onto `origin/main`) can be deleted.
