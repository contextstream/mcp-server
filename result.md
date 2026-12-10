# Fourth cold look: the tool hook's deadline after fix/hook-deadline-4 (NOT to be landed: review notes only)

## Verdict

**READY TO LAND at `9e9c187c` (code), if the orchestrator accepts the cost in hunt 1(b) and the CHANGELOG states it. If it does not, NOT READY: the bounded block in 1(b) is the work.**

- Branch `review/hook-deadline-4`, head `0b2e8743` = the author's code head `9e9c187c` + three commits of mine that add **ignored** red tests only (no code change). Land them or not; they document the open decisions.
- Nothing found that turns a block the hook *decided* into an allow (M2(a) is closed in the process). S1's fix holds: every guard is tested (one call site is not, nit N1). S2 and S3 hold as far as Linux shows.
- No must-fix in the code under the rule as built. Three should-fixes (two new this round, small), one pre-existing finding (telemetry: every tool-hook compliance event is lost, on 1.0.164 too), nits.
- Gate green on `9e9c187c` and on the merge with `21a9ba39` (no conflicts). Six deadline suites: 5 numbered rounds, 69/69 each.

## Hunt 1(b), in numbers: which calls wait without deadline cover, and on what

The tool hook starts its deadline only when no rule ahead of every block is still open (`Rulings::settled`, `pre_tool_use.rs:2532`; first `settle()` at `:2940`). Everything before that point is not covered: a read there that does not return leaves the call to the client's own 5 s (Claude Code: "hook ... timed out", and the call runs). 1.0.164 had **no** tool-hook deadline at all, so no class below is worse than released; three classes (MCP, writes, Glob) are worse than the base `0fbc4651`, where the deadline answered allow for them at 0.8 s (measured, see the tests).

Default configuration (run progress off as shipped, routing on, no queue wrappers named). Claude Code unless said.

| Call class | Uncovered until | What it waits on there (all reads unless said) | Network / locks | New vs base `0fbc4651` |
|---|---|---|---|---|
| **Bash, every line** (routing on unless `CONTEXTSTREAM_HOSTED_TOOLS`/`CONTEXTSTREAM_REMOTE_CHECKS` is off in the hook's env; it does not matter whether the account has remote checks, `:2818`) | `deadline.rule(Routing, Lets)` `:2975` | `routed_bash` `command_rewrite.rs:38`: `load_config` = up to 8 `.contextstream/config.json` up the tree, up to 8 `.mcp.json` up the tree, `~/.mcp.json`, `~/.contextstream/credentials.json` (until a key is found; with the key in env only the 8 config.json), then the hints cache (stat + read) and its marker (stat), `current_exe`: about 10 to 20 lookups. A line a tool's hints take: + `check_routing::route` (check-times store, PATH probes, cache folders) and, for a check kept here, `check_timing::stamp` (**mkdir, prune, write**). | none (a gate line: + git and 2 API calls of 2.5 s each, as released) | no (review 3's M1) |
| Bash with run progress on (opt-in) | same | + `run_progress::tool_started` `:2943`: read, then **`update` under the session's lock with no time limit**, and `ensure_beater` (lock, no limit) | **unbounded lock** | no (since M1) |
| **Edit, Write, MultiEdit, NotebookEdit** (also Cursor's writes) | `:2884–2897`, then the first `settle()` | `~/.claude/settings.json`, once per target path (`durable_paths::classify` → `configured_auto_memory_dir`) | none | **yes** |
| Writes to a handoff path or into Claude auto memory | the write loop's decision `:3570`/`:3620` | everything from `:2943` to there: notices (lock), ContextAgents (may ask the API), config, models cache, init and context state, subagent state, the **whole transcript** (handoff intent) | may | yes (was the M2 loss) |
| **Glob, Task(Explore)**, SemanticSearch, Read/search on a discovery path | `:2851–2865` | `~/.contextstream/indexed-projects.json`; folder not indexed: + the prompt-state sweep (`cleanup_stale(180)`: read_dir + unlink of old copies, **rewrite of prompt-state.json** when an entry is >3 h old) and the window read | none | **yes** |
| **MCP calls** (any server, ContextStream's included, except init/context/automatic agents run) | `:2843–2848` | Claude Code: `session-init-state.json`; **once an hour per session the entry is rewritten** (lock ≤100 ms, temp write + rename, `prompt_state.rs:268`). Cursor: the sweep above, then `prompt-state.json` | none | **yes** |
| ContextStream calls the plan predicates flag | `:3366`/`:3390` | everything from `:2943` (as the handoff row; no transcript) | may | yes (was the M2 loss) |
| Gate calls, `team_*` memory actions | their decisions | the gate (git, API), account context (API) | API | no |
| **Read, Grep, WebFetch, WebSearch, TodoWrite, Task (other), Cursor's shell** | nothing | covered from `:2940` | — | — |

What share of a session: **not measured on the owner's sessions** (none here). The one Claude Code session on this machine (this review, counted with runbook step 1 near its end) made 142 tool calls: 131 Bash (92 %), 6 Read, 5 Write; 136 of 142 (96 %) had an uncovered prefix under this branch. In an ordinary coding session Bash, Edit/Write, Glob and MCP calls together are the large majority; only Read/Grep/TodoWrite/Web/Task are covered from the start. Runbook step 1 counts the owner's own.

**Plainly:** every Claude Code `Bash` call (the largest class) again has no deadline while the routing reads its configuration and hints, exactly as on 1.0.164 for those reads; the rest of the call (notices, ContextAgents, state reads and writes, nudges) is covered. Shown with one stalled file (`tool_hook_undecided_deadline.rs`): a `Read` answers `{}` by its 0.8 s deadline; `Bash ls -la` with the same stalled `<cwd>/.contextstream/config.json` is still running when killed at 8 s. The owner's complaint is back for Bash only when one of those small reads stalls (a cold read on a saturated disk); the causes 1.0.163/1.0.164 named (fsync'd writes, other hooks' locks, the API) are not in that prefix as shipped, except: the stamp write (kept checks), the hourly init touch and the sweep's rewrite (S-A), and the run-progress lock when opted in (S-B).

**The bounded wait that keeps both the block and the cover** (the orchestrator's rule: a decision that cannot be made in time is a block with a reason). Implementable at every site with the machinery already there: start the deadline at the first `settle()` for every call with a deadline, and let `Rulings::settled()` return, for the first rule still `Open`, a block text of that rule ("ContextStream could not check <what> in time (the disk did not answer); the call did not run; run it again") instead of `None`. The deadline thread prints whatever is published while the hook's thread is stuck anywhere; once it prints, S1 makes that final. Per site:

| Site | Bounded block implementable? | Cost / note |
|---|---|---|
| Gate | yes | The gate itself allows when its API fails or times out (2.5 s per request, released). A slow API would now block where a failing one allows: align or accept. |
| Routing (rewrite) | yes | No sound pure pre-filter (the hints are the account's regexes, read from disk), so during such a stall **every** Claude Code Bash line is blocked once, also for users with no remote checks. Waiting instead only helps when the read returns between 3 s and 5 s; past 5 s the rewrite is lost anyway. Narrowing option: setup marks the hook command when remote checks are set up (an env var), and the routing is `Lets` at once otherwise. |
| Team guard | yes | API; it allows on error (released). |
| Init gate | yes | During a stall of `session-init-state.json` every MCP call is blocked once. |
| Plan checks | yes, trivially | Pure (`:2869`): never undecided. Publishing the block at once prints it even where the hook would answer an earlier allow (the context tip `:3227`, the scope warning `:3339`): stricter, never looser. |
| Write guards | yes | `settings.json` stalled: every write blocked once; handoff: the transcript read. |
| Index warm-up | yes | Glob blocked once; the stop already says "use search". |

Tests for it, committed **ignored** (`8b9c532c`, `0b2e8743`), `tool_hook_undecided_deadline.rs`: Bash (folder config stalled), MCP (Claude Code `session-init-state.json`, Cursor `prompt-state.json`), Edit (`~/.claude/settings.json`), Glob (`indexed-projects.json`); each asks for a deny with a reason by 1.8 s at a 0.8 s budget.
- Head `9e9c187c`: 4/4 red, each hook still running at 8 s (the Read control in the Bash test passes: `{}` in time).
- Base `0fbc4651`: 4/4 red: MCP (both clients), Edit and Glob answered **allow** at ~0.8 s; Bash still running at 8 s.

## Hunt 1(a): any path from a block to an allow

None inside the process. Checked:
- Every block site is a `Rule`, and each early predicate is the same expression as its site or a superset: init gate (`init_gate_applies` = the site's conditions), plan checks (the same two pure functions on the same `contextstream_action`), write guards (`is_conventional_handoff_file_path` ⊇ the handoff block; `classify` = the memory block, `local_memory_writes_allowed` only narrows), warm-up (the same status and window reused). Team guard and gate as at the base.
- A rule can become `Blocks` only while it is `Open` or was decided early as that block, so no block is decided after the deadline started; `settle()` publishes before it starts the deadline, and every block site calls `deadline.rule(…, Blocks)` (which publishes) before its compliance report and its `give`.
- Precedence: `Rulings` order = the code's order; a non-rule allow earlier in the code (context tip, scope warning) only prints while the later rule is still `Open`, i.e. the hook's own print, as released.
- The rewrite: Routing is `Open` whenever `routed_bash` can rewrite (`off_in_env` is checked by both).
- Both clients' six kinds: the author's 12 cases pass, 5 rounds.
- Remaining loss: a decision that is not made before the **client's** 5 s (1(b)), as on 1.0.164.

## Must-fix
None in the code (see verdict: the 1(b) decision is the orchestrator's).

## Should-fix
- **S-A (new this round). Two state writes moved ahead of the deadline.** The early init read (`pre_tool_use.rs:2843–2848`) runs `is_session_init_required`, which once an hour per session rewrites the entry under its lock (`prompt_state.rs:268–275`: ≤100 ms lock wait, temp write, rename); for Cursor MCP calls (`:2844–2846`) and for discovery calls in an unindexed folder (`:2855–2856`) the sweep `cleanup_stale(180)` (`prompt_state.rs:806–831`) unlinks old copies and rewrites `prompt-state.json` when an entry is older than 3 h. At the base both ran under the deadline. A create + rename is exactly what stalls on a busy disk. Fix: before the deadline only read (treat entries the sweep would drop as absent in memory, no touch); make the touch and the sweep records after the print (`deadline.kept`) or move them after `settle()`. No test: a slow write cannot be made without root here.
- **S-B (since review 3's M1; opt-in).** `run_progress::tool_started` (`pre_tool_use.rs:2943`) runs before the routing decides, and takes the session's lock with no limit (`run_progress.rs:1402` `update` → `update_within(path, None, …)`) and `ensure_beater` (no limit): every Claude Code Bash call of a user with run progress on is uncovered for another hook's lock. Fix: call it after `deadline.rule(Rule::Routing, …)` (on the gate and rewrite paths as a record after the print), or bound it with `RECORD_LOCK_WAIT`.
- **S-C (pre-existing, its own finding). No tool-hook compliance event reaches the API, on 1.0.164 too.** `compliance::emit` (`compliance.rs:337–356`) `tokio::spawn`s the POST on the hook's current-thread runtime (`main.rs:1027`); `block_on` returns as soon as the handler is done, without polling what it spawned, and `shutdown_timeout` drops it. Only `pre_tool_use.rs` emits (22 sites), all after the last await that would yield.
  - Probe (loopback API, `CONTEXTSTREAM_CLIENT=claude`, workspace set, init-gate deny / context call / init call, default and 4500 budget): head `9e9c187c` and released `83f17050`: **no** `/api/v1/analytics/compliance/events` in 12 runs; with `main` driving the runtime 500 ms longer after the hook (probe patch, reverted): an event in every run.
  - So the tip's move (`9e9c187c`) changes nothing observable, and is right once delivery works (a deadline-taken answer never returns from `give`, so no "tip shown").
  - Test, ignored: `tool_hook_compliance_events.rs::review4_the_init_gates_compliance_event_reaches_the_api` (`2c6b5ec6`), red on the head ("the API saw [POST /api/v1/context/hook]").
  - Fix for an author: keep the sends' handles; once the hook's own answer is printed, drive them for a bounded time (e.g. `min(300 ms, process_end - now)`) before the shutdown; never before the print; or send from a detached helper. Say in the CHANGELOG that dashboards had no hook compliance rows before.

## Nits
- **N1.** `main.rs:1255` (`hook_done()` in `run_hook`) has no test: removed, the six suites stay 69/69. Only the unit tests cover `hook_done` itself.
- **N2 (S2).** A limit a person sets is kept as set (unit-tested), but on macOS/Windows it counts from `main`: a set 4500 misses Claude Code's 5 s once more than 0.5 s passes before `main`, and a set 3000 does not get the 1 s margin the default gets. The CHANGELOG's "A limit you set is kept" should say it counts from when the program starts there.
- **N3.** `waits_for_routing` (`:2818`) holds every Claude Code Bash line for the routing's reads even for an account with no remote checks (no key, no hints cache): see 1(b), narrowing option.
- **N4 (merge).** With `CONTEXTSTREAM_QUEUE_WRAPPERS` set, the wrapper change adds PATH probes to the routing for a line led by a named wrapper: more of the uncovered Bash prefix. None by default.
- **N5.** On an error return after a block was published (none reachable today: only `reply()?`), `hook_done` takes the answer and the process exits 1 with nothing printed; the published block would be the better answer. Deterministic now (before S1 it raced).

## Hunt 2: S1
- **Hang for ever:** no. The waiter (`give`/`hook_done` when the deadline took the answer) sleeps until `DEADLINE_ENDS_BY` and then calls `end_now` itself, so a deadline thread that dies or blocks in its print/records cannot hold the process; the deadline thread cannot panic on its path (all `Result`s or poison-recovering locks), a panicking record ends its records thread and `recv_timeout` returns at once. `DEADLINE_ENDS_BY` is set in the same `READY` critical section as the swap, so a waiter never sees `ANSWERED` taken by the deadline without it; `ANSWERED` taken by the hook itself (`give` then `hook_done`, or `hook_done` twice) finds it unset and returns. Deadline thread never started: the hook prints itself. SIGTERM/SIGKILL: the process ends. A thread in the kernel with the deadline thread dead: the client's 5 s, as before.
- **Print twice:** no (one swap under one lock). **Print nothing:** only when nothing was published (never after `settle()`), or on an error return (N5).
- Guards removed one at a time (`cargo test -p mcp-server --lib hook_handlers::answer`, MachineStream):
  | Guard removed | Result |
  |---|---|
  | `give`'s wait (`leave_the_end_to_the_deadline` → `drop`) | 1 red: `a_hook_that_gives_after_the_deadline…` exit 3 (31.6 s) |
  | `hook_done`'s wait | 1 red: `a_hook_done_after_the_deadline…` exit 4 (6.3 s) |
  | `hook_done`'s take (`swap` → `load`) | 1 red: `a_hook_done_before_its_deadline…` printed the deadline's answer (6.0 s) |
  | the deadline's `DEADLINE_ENDS_BY.set` | 2 red (9.0 s) |
  | `main`'s `hook_done()` call | six suites 69/69 green (45.0 s): N1 |

## Hunt 3: S2
- `START_IS_READ = cfg!(target_os = "linux")` (`answer.rs`); `process_age` is Linux-only, elsewhere `process_started` is `main`'s first call (`main.rs:998`, before CLI parsing and the runtime). Defaults: tool and prompt 2 s, stop 11 s (Claude Code) / 6 s (Cursor); a set value is used as set (clamped as on Linux); an unparsable one gets the shortened default. `end_now` is `_exit` on macOS, `process::exit` on Windows; `let_go_of_output` is a no-op on Windows.
- **Is 2 s enough for the prompt hook on a healthy machine?** 1.0.164 measured nothing against a real API: its only figures are the fast path's comment "~20–50 ms" (server side, cached) and review 2's loopback runs; its CHANGELOG says "below about 1500 there is no time to fetch context". At 2 s the margin is 500 ms (`answer_margin`), so the API gets at most 1.5 s from `main` minus the steps before it (run-progress record, the context gate's sweep and mark, scope and config reads). A fresh process pays DNS + TCP + TLS each prompt (no reuse across processes): typically 0.1–0.5 s, so 2 s should fetch context on a healthy machine with a near region; it is not measured.
- **Only a real Mac/Windows machine shows:** the time from the client's spawn to `main` (dyld, Gatekeeper/XProtect or Defender on the first run of an updated binary, cold page-in); the API round trip from the user's region; whether Claude Code counts its 5 s from spawn; whether `process::exit` from the deadline thread on Windows can block in DLL detach; Windows' pipe hand-off without `let_go_of_output`.

## Hunt 4: telemetry
See S-C. Cause established (not a loopback artefact): the spawned sends are never polled.

## Hunt 5: merge with the queue-wrapper change
- Scratch branch `scratch/merge-wrappers-21a9ba39` (local, not pushed) = `9e9c187c` merged with `origin/review/run-queue-wrappers-refused-names` @ `21a9ba39`: merge commit `035da4ed`, **no conflicts** (only `main.rs` is touched by both, in different functions). The author merged `3d61f7d3`, an older head; this is the READY one.
- On the merge: `hosted_run` 19 passed, `remote_checks` 5, the six deadline suites 69 (54.5 s); workspace 6512 passed, 0 failed, 24 ignored (373.4 s).
- The merged `routed_bash` adds `queue_wrappers_in_env` and PATH probes (N4); the routing rule still covers it (Open until `:2975`).

## Hunt 6: gate (all on MachineStream, `[ran remotely: N s]` on every call)
| Command | On | Result |
|---|---|---|
| `cargo fmt --all -- --check` | `9e9c187c` | clean (4.8 s) |
| `cargo clippy --workspace --all-targets -- -D warnings` | `9e9c187c` | clean (85.7 s) |
| `cargo test --workspace --all-targets --no-fail-fast` | `9e9c187c` | 6485 passed, 0 failed, 24 ignored (440.4 s) |
| six deadline suites `-- --skip zz_no_such_test_1` … `_5` | `9e9c187c` | 69/69 each round (113.2, 29.6, 29.5, 29.5, 29.5 s) |
| `cargo fmt --all -- --check` | `0b2e8743` | clean (3.9 s) |
| `cargo clippy --workspace --all-targets -- -D warnings` | `0b2e8743` | clean (86.7 s) |
| `cargo test --workspace --all-targets --no-fail-fast` | `0b2e8743` | 6485 passed, 0 failed, 29 ignored (the 24 + my 5) (436.4 s) |

The ignored count is 24 on `--all-targets` (the author's 25 was without `--all-targets`); all 24 are the opt-in/credential tests that predate this branch.

## Every other command (all cargo on MachineStream unless said)
- `cargo test -p mcp-server --lib hook_handlers::answer` ×4 with one guard removed each (table above).
- `cargo test -p mcp-server --no-fail-fast <six suites>` with `main`'s `hook_done()` removed: 69/69 (45.0 s).
- Probe `cargo test -p mcp-server --test zz_review4_probe_compliance` (uncommitted file, kept in `tmp/probe/`): head 11.9 s (no events); with a `main` patch that panicked (my probe bug: `tokio::time::sleep` built outside the runtime) 8.0 s and 8.3 s; with the fixed probe patch 10.7 s (every event arrived); released `83f17050` from a worktree, `cd … && remote cargo test …` 24.1 s (no events). Patch reverted.
- `cargo test -p mcp-server --no-fail-fast --test tool_hook_undecided_deadline --test tool_hook_compliance_events -- --include-ignored`: 5 red as intended (18.7 s); after reworking the Bash case, 4 red (16.4 s); base `0fbc4651` worktree 4 red (13.0 s, answers above).
- `cargo fmt --all -- --check` 3 more times (a diff in my new file, fixed by hand; then clean), `cargo clippy -p mcp-server --all-targets -- -D warnings` clean (71.7 s).
- Merge: `cd tmp/wt-merge && remote cargo test …` (54.5 s) and `remote cargo test --workspace --all-targets --no-fail-fast` (373.4 s).
- Nothing compiled or tested on this machine. No real-stack suite applies (this repository has none for the hooks). `git fetch origin` at start and before the end: `origin/main` = `83f17050`, `origin/fix/hook-deadline-4` = `46ca6ebd`, wrapper branch = `21a9ba39`: no rebase needed.

## Could not verify
- macOS and Windows (S2), real clients (Claude Code's and Cursor's behaviour at their own timeout, and whether they wait for the exit or the pipes), slow writes (S-A: needs root or FUSE), the owner's tool-call mix and disk.

## CHANGELOG (the author's lines, with these changes)
- Keep: review 3's M1 line; the S1 line; the S2 line with "A limit you set is kept, and counts from when the program starts there."
- Replace the M2 line with: "Claude Code and Cursor: the tool hook never answers allow for a call its own rules block (the init gate, the plan checks, the handoff-file and auto-memory guards, the index warm-up stop). Its deadline starts only once those rules have decided, so until then a call waits as in 1.0.164, up to the client's own limit: every Claude Code shell line until the remote-check routing has read its settings, every MCP call until the init gate's state is read, every file write until Claude's settings are read, and Glob or Explore until the index status is read."

## Runbook (needs the owner's machines; nothing here needs production credentials)
1. **The owner's tool-call mix** (Claude Code): `python3 -I -c 'import json,glob,collections;c=collections.Counter();[c.update(b["name"] for l in open(f) for d in [json.loads(l)] if d.get("type")=="assistant" and isinstance(d.get("message",{}).get("content"),list) for b in d["message"]["content"] if b.get("type")=="tool_use") for f in glob.glob(__import__("os").path.expanduser("~/.claude/projects/*/*.jsonl"))];print(c.most_common(20),sum(c.values()))'`. Expected: a count per tool name. Share uncovered = Bash + Edit/Write/MultiEdit/NotebookEdit + Glob + Task(Explore) + `mcp__*`. Read-only; nothing to undo.
2. **macOS/Windows pre-`main` time and the 2 s budgets:** as in the author's runbook steps 1–2; also set `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` unset and check that a prompt in a fresh session gets context (the hook's text) on a healthy machine, ten prompts.
3. **Telemetry (after S-C is fixed):** on a staging account, make the init gate block one MCP call and check that one `RULE_INIT_REQUIRED` row arrives; before the fix, expect none (confirms the probe outside loopback).
4. **Cursor at its own timeout:** the author's step 4.
