# Second cold look: the prompt and Stop hooks answer by their own deadline (NOT to be landed: review notes only, drop this file before merging)

**Verdict: READY to ship in the next client release at `2395b264`** (code head of `review/prompt-hook-deadline-2`; this file is the commit above it).
- One must-fix found and fixed here (M1, red `b4bfcbf8`, green `7ba1ba40`).
- The keep-alive test is fixed so that it holds on MachineStream (`2395b264`).
- Three should-fixes are left to the author (S1 to S3). S1's two tests are committed `#[ignore]` (run with `--ignored`); S2 and S3 have none.
- Gate at `2395b264`: all remote. `cargo fmt --all -- --check` clean; `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo test --workspace --all-targets --no-fail-fast` 89 suites, 6,420 passed, 0 failed, 26 ignored (24 as before plus S1's two). At the author's `28157395` the same run had 1 failure, the keep-alive test (see 7).

Branch: `28157395` (author) → `b4bfcbf8` test (red) → `7ba1ba40` fix (green) → `2395b264` test fix → this file. Main is `140f2820` (1.0.163) and has not moved; nothing to rebase.

## Must-fix (fixed here)

**M1. A Cursor or Windsurf prompt used up the out-of-credits notice that its answer cannot show.**
- Cursor's prompt answer is `{"continue": true}`. Windsurf's is its exit code (`editor_line`). Neither carries text.
- The hook still read the notice and marked it told once that answer was printed. It is told once per hold.
- So in Cursor, a hold that started mid-session was never told: the next session start found it told.
- This was already so in 1.0.163, but it breaks B's claim "for every client the prompt hook serves".
- Fix: `answer_carries_text(editor)` gates the credit peek (`user_prompt_submit.rs`). The notice waits for an answer that carries it: Cursor's session start, or a Claude Code prompt in the project.
- Test: `prompt_hook_deadline::review2_a_prompt_answer_that_carries_no_text_does_not_tell_the_credit_notice`. Red at `b4bfcbf8`: "Cursor's prompt answered {"continue":true} and the credit notice is marked told". Green at `7ba1ba40`.

## Should-fix (left to the author)

**S1. The least budget the variable takes leaves the hook no time, and can lose the prompt from the transcript.**
- `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` takes 500 to 4500. Every wait ends `ANSWER_MARGIN` (500 ms) before the deadline.
- At 500, no wait gets any time. An API that answers at once is never asked: `{}` after 18 to 62 ms.
- Measured: at 600 (the author's own test) the hook answers after 106 ms without waiting for the API.
- The transcript capture runs on its own thread, and the process ends once the hook has answered. At these budgets the hook answers at once, and the capture thread can be cut before it has queued the prompt: 1 to 2 of 5 runs lost the prompt from the transcript for good.
- At the default 3 s the capture has 1.5 s or more, enough for its 1 s queue-lock wait.
- Fix, a product call: scale the margin with the budget (for example `min(500 ms, budget / 4)`) or raise the floor to about 1500. And let the capture's queueing finish before the process ends (or queue before the thread starts).
- Tests (ignored):
  - `review2_the_least_budget_the_hook_takes_still_fetches_a_quick_context`
  - `review2_a_prompt_answered_at_once_still_reaches_the_transcript_queue`

**S2. Cursor and Windsurf still record a ContextAgents suggestion they never show.**
- The hint is built, dropped by `editor_line`, and recorded in the shared ledger (`~/.contextstream/agents-auto`, keyed by person and workspace) for 30 minutes.
- So a Cursor prompt keeps the same suggestion from that person's Claude Code sessions.
- This was already so in 1.0.163. The fix is one condition beside M1's (or skip `contextagents_fut` where `!answer_carries_text`).
- No test: it needs a fake agents catalogue.

**S3. Only the deadline path lets go of the client's pipes.**
- At the deadline, `answer.rs` dup2s `/dev/null` over stdout and stderr before `_exit`.
- When the hook answers itself, `main` returns with the pipes still open. A helper thread inside the kernel (the transcript capture, now on a thread of its own; the dirty drain) keeps the process's descriptors, and so the client's pipes, open until it returns.
- Suggest the same `let_go_of_output()` after `give` prints.
- Untested: an uninterruptible disk wait cannot be made without root.

## Nits
- The records after the print run in order: delivery, standing, agents, init gate, credit notice last. The credit notice holds the holds lock from the read to its mark, and the sync bridge waits on that lock with no limit. For Codex and the named clients the earlier records wait with no limit too. Mark the credit notice first.
- At the deadline, with nothing fetched, the first prompt of a session gets `{}`, not the workflow.
  - That is acceptable: the session start printed the workflow and armed the init gate, and PreToolUse denies MCP calls until `init`.
  - The API's per-prompt context (grounding, notices) comes with the next prompt, since nothing was recorded.
  - A context fetch cut by the margin answers `{}` where 1.0.163 gave the static reminder; this only happens when the synchronous steps took over 0.5 s.
- The clock starts at `handle()`, after exec, page-in, CLI parsing and the runtime build; on a stalled disk those are not counted. At the 4.5 s maximum, `PROCESS_END_LIMIT` (4.75 s from `handle()`) leaves 250 ms of Claude Code's 5 s for them.
- Temporary copies cut by the deadline are swept only for `mid-run-notices/` (G). Not swept:
  - `.ingest-credit-holds.json.<pid>.<uuid>.tmp`;
  - the transcript queue's and coaching's copies;
  - run progress's `.prompt.tmp.<pid>.<seq>`.

  `prompt-state.json` is still written in place without a lock: an exit mid-write empties it, and the context gate fails open.
- Gemini CLI: `host::render` takes the held session-start text before the print. If the print fails, it is gone. Pre-existing; the window is tiny.
- Coaching: `send` counts a non-JSON error body (a 502 page) as "the server has it" and clears the reply. A send that the API took but that answered after the margin is sent again with the same turn number, and is paired with a later prompt when no Stop came between. Opt-in feature.
- Cursor and Windsurf still record the notices in their context as delivered. Harmless today, because the mid-run poll runs only for Claude Code and Cline.

## Hunt answers

1. **B, recorded only after printed.**
   - Claude Code: every record is made after the write and flush, by whoever printed: notices delivered, standing lines and full notice copies (compare-and-set on the window), agents suggested, init gate cleared, credit notice told.
     - Deadline between the record and the print: nothing recorded.
     - Closed pipe: the print fails, and nothing is recorded.
     - Killed after the print: the records not made show their lines once more.
   - Nothing the prompt hook sends asks the API to acknowledge. `/context/hook` has no `consume_notices`.
   - Holes found: M1 (fixed) and S2, both in clients whose answer carries no text. The Gemini held text is a nit.
   - "Printed, never recorded" is bounded: a record not made re-shows its line at the next prompt only. It repeats only while the cause repeats (the session's lock held past 500 ms at every prompt, or the answer given just before the deadline every time).
2. **What is abandoned at the deadline.**
   - Locks are `flock` (fs2) and end with the process.
   - State files are copied and renamed whole. Leftover copies: see nits.
   - A run-progress claim is applied under the lock and survives a cut: the next holder applies it.
   - The transcript capture thread is cut when the process ends:
     - before it queued the prompt: lost (S1);
     - during the send: stays queued, and is sent again with its idempotency key (server dedupe not verifiable here).
   - Requests the API took: the context (no ack); coaching (sent again, see nits); hook init (init ran, the gate stays, the model calls init again).
   - The process ends: the deadline thread `_exit`s at deadline + 0.5 s at most (4.75 s from `handle()`). A thread in an uninterruptible disk wait delays only the reaping, because the pipes are released first. On the self-answer path they are not (S3).
3. **The clock.** See the nits.
   - The range is enforced by a clamp: unparseable or negative values give the default (3 s), and "0" gives 500.
   - The Stop budget is clamped to 1000 ms up to the client's own limit.
   - The floor of 500 leaves no time for anything (S1).
4. **Stop.**
   - What must not be cut:
     - the run's turn end (lock wait with no limit);
     - the coaching reply (now kept first, 1 s);
     - the shell changes (3.5 s);
     - the checkpoint event;
     - the reply's transcript (queued first, then up to 8 s of sending).
   - The deadline does not trim these waits; it ends the process. A reply not sent waits in the queue and the next prompt hook sends it, with the same idempotency key. The checkpoint event is not sent. A turn end cut by a lock held past 12 s leaves the run "working" until the next event.
   - Only Claude Code (limit 15 s) and Cursor (limit 10 s) are given the `stop` hook by setup.
   - Codex's Stop event runs `hook run-progress` (5 s), never this handler. Nothing else runs it unless someone wires it by hand. So "unchanged" cannot exceed a limit that setup writes.
5. **The other clients.**
   - A byte comparison of stdout, exit status, stderr, API requests and every state file, two prompts each, main vs branch: SAME (56 hook runs on each side, remote, main `140f2820` vs `2395b264`). The only differences are the random UUID in transcript idempotency keys (`Uuid::new_v4()` on every call) and a timestamp's fractional digits.
   - Clients: Codex, Droid, Qwen, Gemini, Copilot, Kimi, Cline, Roo/Kilo, Windsurf; the Stop hook for Codex and an unknown client; coaching on and off.
   - Released client suites on both sides: same counts, all passing (remote): `hook_output_compatibility` 7, `client_context_hooks` 25, `prompt_hook_standing_once` 30, `hook_guidance_disclosure` 2, `codex_live_progress` 6, `codex_session_hooks` 9, `codex_windows_hooks` 5, `droid_context_hooks` 13, `named_clients_as_released` 4.
   - Semantic change: delivery is now recorded from the text printed (after the standing filter), not from the raw API context. For a notice shown only as a count, the count line still carries its id.
6. **The merge.**
   - `git_branch` is built inside `hook_context_body`, inside the `until_answer` wrapper, from `&cwd` (the session's folder), as the release does.
   - `agent_hub_hook_fields.rs` is unchanged (4 passed). `hook_state_writes_do_not_sync.rs` only gains a test (2 passed). Both ran remotely at `28157395`.
7. **The keep-alive test: the environment is at fault.**
   - MachineStream's test process ignores SIGXFSZ (`SigIgn: 0000000001001000`), and children inherit that. `prlimit --fsize=256` then gives "File too large" (EFBIG) instead of killing, and the keep-alive lives on.
   - `2395b264` restores the signal's default action in the wrapped child. The test now passes there; what it checks is unchanged.
   - This branch does not change what the test protects: the run lock's wait at the default 3 s is still 1 s, and the keep-alive is spawned long before the deadline.
8. **Tests.**
   - Every red commit fails on its own commit for the reason its fix addresses, and passes on its green (remote):
     - `615478c2` → `6ed5145e`, `7584368d`
     - `98c62284` → `7fd94a27`
     - `e55b791f` → `317beb48`
     - `54a32bf4` → `39292f30`
   - The red tests were not edited after their red commits.
   - Timing, 10 runs in a row on MachineStream: all 15 tests passed every run.

   | Test | took (ms, min to max) | limit | headroom |
   |---|---|---|---|
   | slow transcript / transcript drain held | 2506 to 2508 | 3500 | 992 |
   | deadline answered empty, disk stalled (1.5 s budget) | 1504 to 1506 | 2500, floor 1400 | 994 (floor: +104, met at the deadline) |
   | stuck on the disk, 3 rounds (0.8 s) | 803 to 806 | 1800 each | 994 |
   | Stop stuck on the disk (1.5 s) | 1505 to 1506 | 3000 | 1494 |
   | cannot finish (0.6 s) / Cursor (0.6 s) | 105 to 107 | 1600 / 1000 | 1493 / 894 |
   | credit lock without a deadline | 1022 to 1025 | 4000 | 2975 |
   | in time, Stop in time | 18 to 34 | 3000 / 20000 | > 2900 |

   - None is near its limit. The floors are met by the deadline itself, so load cannot make them early.
   - What a loaded box can do: delay the hook process's own start (exec of a large debug binary). That counts against the about 1 s headroom of the four tests that run to a deadline, and against every Claude-format prompt test elsewhere, which now has a 3 s in-process deadline.
   - The 32 test threads run all 15 at once.
9. **Gate:** see the top.

## CHANGELOG lines (Unreleased)

- **The prompt hook answers within 3 s in Claude Code and Cursor, with what it had by then.**
  - Before, a slow API, another hook's lock or a busy disk could run past Claude Code's 5 s, which showed "UserPromptSubmit hook timed out".
  - What a deadline costs you: that prompt carries the context only if the API answered before the deadline, and nothing extra otherwise.
  - Guidance, notices, ContextAgents suggestions and the out-of-credits notice count as shown only once printed, so a cut prompt shows them again next time.
  - A prompt not yet sent to the transcript waits for the next hook.
  - `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` sets the deadline (500 to 4500; below about 1500 there is no time to fetch context).
  - Codex, Cline, Roo, Kilo, Windsurf and the clients with hook names of their own have no deadline, as before.
- **The Stop hook ends by 12 s in Claude Code (limit 15 s) and 7 s in Cursor (limit 10 s).**
  - A reply it has not sent to the transcript by then is sent by your next prompt.
  - That turn's Stop checkpoint is not saved.
  - `CONTEXTSTREAM_STOP_HOOK_BUDGET_MS` sets it, from 1000 up to the client's limit.
- **The out-of-credits notice is marked told only once an answer that shows it has been printed.**
  - A session start or prompt that could not print it tells it again next time.
  - A Cursor or Windsurf prompt, which cannot show it, no longer uses it up: Cursor tells it at the next session start.
- **The coaching turns and credit holds files are no longer synced to disk on each write.** A session removes its own leftover `*.tmp` copies older than an hour.

## Could not verify
- Real Claude Code and Cursor sessions (no editor here): whether a client waits for the process or for its pipes (S3), and the limits as setup writes them.
- Windows (no target here or on the check service). `answer.rs` there uses `std::process::exit` from the deadline thread and does not let go of the pipes; neither has been compiled or run.
- Uninterruptible disk waits (need root); release builds (`panic=abort`); the API's dedupe of transcript resends.
- Process notes:
  - The remote service fell back to this machine for a while ("the micro-compiler host's disk is nearly full"). The first run of my red tests and a helper's first client byte comparison ran here then; their `target/` was removed.
  - Every result reported above was then re-run on MachineStream; none rests on a local run.
