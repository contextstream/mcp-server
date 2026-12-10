# Result: prompt hook deadline, round 2 (NOT to be landed: review notes only, drop this file before merging)

**Verdict: B is fixed, and so are the Stop deadline, E, F and G. PreToolUse still has no deadline.**
- B holds for every client the prompt hook serves:
  - nothing is recorded as shown until it has been printed;
  - at the deadline the hook prints the last answer it had.
- B's mechanism does not cover PreToolUse cleanly. What is missing is listed below.
- Head `39292f30` on `fix/prompt-hook-deadline-2`. Main (`140f2820`, release 1.0.163) and `origin/release/1.0.163-work` (same commit) are merged in.
  - Only `user_prompt_submit.rs` conflicted: the release passes `&cwd` to `fetch_hook_context`, and this branch wraps that call in `until_answer`. I kept both.

## What each item became

| Item | Outcome | Red | Green |
|---|---|---|---|
| B: record only what was printed; print what was ready | Fixed for Claude Code, Cursor, Codex, the named clients and the editors without a limit | 615478c2 | 6ed5145e, plus 7584368d (named clients: render once; records wait as released) |
| Credit step: bounded wait | Waits for the lock until the deadline (1 s without one). The lock is kept until the notice is marked told | 615478c2 | 6ed5145e |
| Bound the context fetch, file sync, ContextAgents and hook init | Each is cut 0.5 s before the deadline. File sync already ran on a thread of its own | 615478c2 | 6ed5145e |
| New: the transcript's lock waits held the hook's one runtime thread, so the fetch beside it was never driven (API answered at once, prompt got the fallback at 2.52 s) | The transcript now runs on its own thread. The coaching clear's lock wait ends before the answer | e55b791f | 317beb48 |
| E: deadline only where the client enforces a limit | Only Claude Code and Cursor get it. Cline, Roo, Kilo and Windsurf do not | 615478c2 | 6ed5145e |
| F: no fsync in coaching or the credit-hold writer | Removed | 615478c2 | 6ed5145e |
| G: a session's own `*.tmp` older than 1 h | Removed under the state's lock when its window opens. Another session's copy is kept unless it is a day old (stale-session prune) | 615478c2 | 6ed5145e |
| Stop 12 s | Claude Code 12 s, Cursor 7 s (their limits are 15 s and 10 s). Codex and unknown clients: none, as released | 98c62284 | 7fd94a27 |
| New: session start marked the credit notice told before printing | Peek under the lock, print, then mark told | 54a32bf4 | 39292f30 |
| PreToolUse 3 s | Not done, see below | | |

How B works (`hook_handlers/answer.rs`):
- The hook publishes each version of its answer together with the records that version makes.
- Whoever prints first, the hook or the deadline thread, prints one version. It makes that version's records only after the write and flush.
- The process ends 0.5 s after the deadline at the latest, and always within 4.75 s.
- A record that is not made shows a line again. Nothing is ever lost.

## Still not bounded, and why

1. **PreToolUse has no deadline.** B needs the following first:
   - **The mid-run poll consumes notices on the server as it returns them** (`consume_notices: true`, `mid_run_notices.rs:2379`). A deadline after the poll returns would lose them. Needed: poll without consuming, then ack as a record after the print. That is an API change or an extra call.
   - **Local records made before the decision is printed:**
     - `notice_for_hook` (`pre_tool_use.rs:2584`)
     - the ContextAgents `step_hint` mark (`:2594`)
     - `clear_context_required` (`:2694`, `:2727`)
     - `claim_session_context_tip` (`:2731`)
     - `claim_once_per_session` (`:3262`)
     - `claim_shell_search_nudge` (`:3316`)
     - the grounding marks

     Each needs the plan/record split the standing throttle got.
   - **Print paths:** 28 `emit` sites, the `println!`s in `write_output` (`:2345`–`:2391`) and the rewrite's `println!` (`:2519`) must all go through `answer::give`.
   - **Gates:** a block decided by the verification gate (`:2492`) has to be published the moment it is decided. A deadline that comes before the decision prints allow, which is what Claude Code's 5 s kill already does.
2. **Clients without a deadline wait as released:** Codex, the named clients, Cline, Roo, Kilo, Windsurf and others (E). Their records still wait until after the print: Codex and the named clients wait as long as it takes, the others 500 ms.
3. **Stop for Codex and unknown clients:** no deadline, as released.
4. **The prompt hook's work before the join is synchronous:**
   - the run-progress lock wait, which ends 0.5 s before the deadline and leaves a marker;
   - reads of config and state files.

   A stalled disk there gets the empty answer at the deadline. Nothing was ready, and nothing is recorded.
5. **Two fixed lock waits remain on the runtime thread:** the hook init's gate touch (at most 100 ms, opt-in) and the coaching clear (at most 500 ms, ends before the answer).

## CHANGELOG lines (Unreleased)

- **The prompt hook answers within 3 s in Claude Code and Cursor, with what it had by then, and nothing it did not print counts as shown.** A prompt hook waiting on a slow API, another hook's lock or a busy disk ran into Claude Code's 5 s limit and showed `UserPromptSubmit hook ... timed out`. At its deadline (`CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS`, 3 s unless set) it now prints the context it has and exits 0. Standing guidance, coordination notices, ContextAgents suggestions and the out-of-credits notice count as shown only once printed, so a cut-off prompt shows them again next time instead of never. Cline, Roo, Kilo, Windsurf, Codex and clients with hook names of their own have no deadline, as before.
- **The Stop hook answers and ends by a deadline of its own:** 12 s in Claude Code (limit 15 s), 7 s in Cursor (limit 10 s), set by `CONTEXTSTREAM_STOP_HOOK_BUDGET_MS`. What it has not sent waits in the transcript's queue.
- **The session start marks the out-of-credits notice told only once it has printed it.**
- **The coaching turns and credit holds files are replaced without an fsync, and a session removes its own leftover `*.tmp` copies older than an hour.**

## Checks (head 39292f30)

- `cargo fmt --all -- --check`: clean (remote).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean (remote).
- `cargo test --workspace --all-targets --no-fail-fast`: everything passes but `run_progress_hooks::review_a_keep_alive_that_dies_after_claiming_a_prompt_does_not_lose_it` (remote).
  - It fails the same way on main `140f2820` (remote): "the limited keep-alive died". It needs `prlimit --fsize` to kill the keep-alive, which does not happen on MachineStream.
- Timing tests, 10 runs in a row on MachineStream, all passed every run. That is 16 tests each run:
  - all 13 in `prompt_hook_deadline`;
  - both in `stop_hook_deadline`;
  - `run_progress_hooks::review_a_prompt_hook_with_its_least_budget_still_leaves_word_when_it_misses_the_lock`.
- An earlier 10-run loop, before the last two fixes, ran on this shared machine by mistake: a `bash -c` loop is not taken remotely, and it ran outside `pool-heavy`. All runs passed.

## Could not verify

- Real Claude Code and Cursor sessions: there is no editor here. The limits (5 s prompt, 15 s and 10 s Stop) are the ones setup writes.
- Windows: there is no Windows target here or on the check service. The non-unix code (`answer.rs`: no pipe release, `process::exit`) has only been read, never compiled.
- Release builds (`panic=abort`): only debug test builds were run.
- Whether the keep-alive test passes outside MachineStream: I did not run it locally.
