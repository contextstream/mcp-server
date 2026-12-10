# fix/hook-deadline-4: review 3's M2, S1–S3 and nits (NOT to be landed)

This file is a report for the reviewer. It is the branch's last commit and
must be dropped before the branch lands.

## Verdict (of my own work)

**Ready for a fourth look; not verified on macOS, Windows or a real client.**

- **M2 is fixed as decided.** A call one of the tool hook's own rules may
  still block or rewrite waits for every such decision before its deadline
  starts. A block decided before or after the budget is the answer; the
  deadline never answers allow for it. "Blocks give way at the deadline" was
  not shipped.
  - 12 red cases (6 block kinds × Claude Code and Cursor) plus review 3's
    test are green.
  - Two "decided before the hook stalls" cases are green.
  - Calls no rule can block keep the deadline. All existing deadline tests
    pass with their assertions unchanged (S3 moved their runners' clock, as
    asked).
- **S1 is fixed at its cause.** Once the deadline takes the answer, only the
  deadline ends the process. Reproduced and tested.
- **S2:** where a hook's process start is not read (macOS, Windows), the
  default budgets are 1 s shorter. Reading the start there needs FFI that
  cannot be compiled or run here (see "Not verified").
- **S3:** every timing runner starts its clock before `spawn()`.
- **Nits:** the two untested guards each have a test. The tip's telemetry is
  reported after the print. The rest are documented below as the review
  lists them.
- **Cost of M2:** for calls a rule may block, the deadline covers less than
  before (see "Deadline coverage"). A decision read that hangs leaves such a
  call to the client's own 5 s timeout, as on 1.0.164.
- **Merge:** the merge with the wrapper change's reviewed head 3d61f7d3 is
  clean. `hosted_run`, `remote_checks`, the six deadline suites and the
  workspace suite pass on it. "Every exit goes through one print" still
  holds for the tool hook, and the one exception the review found (S1) is
  closed.

**Gate (all on MachineStream, code head `9e9c187c`).** Every gate run really
ran: each round's command differs only by a `--skip zz_no_such_test_N` that
matches no test, and each ended with `[ran remotely: N s]` and no cache-hit
line.

| Gate step | Result |
|---|---|
| `cargo fmt --all -- --check` | clean (4.1 s) |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean (32.4 s) |
| `cargo test --workspace --no-fail-fast` | 98 binaries: 6485 passed, 0 failed, 25 ignored (376.4 s) |
| The six deadline suites (`tool_hook_deadline`, `prompt_hook_deadline`, `stop_hook_deadline`, `hooks_keep_their_budget`, `tool_hook_rewrite_deadline`, `tool_hook_block_deadline`), ten real rounds | 69/69 passed in each of the 10 rounds (29.5–30.1 s per round) |

Each round is one call that runs all six suites (six test binaries), so each
suite ran ten times.

## Code head

- Code head: `9e9c187c` (this file is the next commit on top of it).
- Base: `0fbc4651` (review 3's base), on `83f17050` = v1.0.164.
- `origin/main` is still `83f17050` (fetched again at 16:21Z), so no rebase
  was needed.
- Not carried: `fe9176c` (review 3's result.md).

### My commits (oldest first)

| Commit | What |
|---|---|
| `f6f236a9` | test: every block the tool hook decides past its deadline is still the answer (red). Six kinds × Claude Code and Cursor; review 3's test un-ignored. |
| `ab493e1a` | test: a block decided before the tool hook stalls is the deadline's answer (red); calls no rule blocks keep the deadline (guard) |
| `9c63d90f` | fix: the tool hook's deadline waits for every block its own rules may still decide (green) |
| `83e222b8` | test: the block published as it is decided, and the deadline's state-change record, each have a test (nit: the two untested guards) |
| `90adc624` | test: a hook that finds its answer taken by the deadline lets the deadline finish its records (red) (S1) |
| `db6666f1` | fix: a process whose answer the deadline took is the deadline's to end (green) (S1) |
| `5177a11a` | test: the deadline suites start their clock before the hook is spawned (S3) |
| `c10f7fbe` | fix: where a hook's process start is not read, its default budget is a second shorter (S2) |
| `9e9c187c` | fix: the context tip's compliance event is reported once the hook's answer is printed (nit) |

## M2: blocks decided past the deadline

### The decision, as built

- The tool hook keeps one ruling per rule that can block or rewrite. The
  rules, in precedence order, are `Rule` in `pre_tool_use.rs`: Gate, Routing,
  TeamGuard, InitGate, PlanChecks, WriteGuards, IndexWarmUp.
- Each ruling is Open, Lets or Blocks. A rule that cannot apply to the call
  starts as Lets.
- `Rulings::settled()` finds the answer once every rule ahead of the first
  block (or every rule, for an allow) has decided.
- `ToolDeadline::settle()` publishes that answer (with the notice and the
  records it carries) and starts the deadline. Before that, the deadline
  does not run.
- A block decided after the deadline started cannot happen: a call whose
  rule may block has that rule Open, so the deadline has not started.
- `give` no longer publishes. A block is published where it is decided
  (`deadline.rule(.., Blocks)`), before its compliance report, which reads
  the disk. That is the guard tested in `83e222b8`.
- Two decisions are taken first when the client has a deadline, so that the
  deadline still covers the rest of those calls:
  - **The init gate's state, for MCP calls.** It reads
    `session-init-state.json` (Claude Code), or sweeps and reads
    `prompt-state.json` (Cursor, kept by folder).
  - **The index warm-up for local discovery tools.** Glob, SemanticSearch,
    codebase_search, Explore, Task(explore), and search on a discovery path.
    It reads the index status, and the warm-up window only when the index is
    not ready.
- Nothing between those reads and where the rules used to apply changes that
  state, and only the gate and the team guard (still waited for) answer such
  a call earlier.

### Every block, deny, ask and rewrite site

Line numbers are for the head (`9e9c187c`) and the base (`0fbc4651`).

| # | Kind | Decided at (head) | At the base (`0fbc4651`) | After the change | Tests |
|---|---|---|---|---|---|
| 1 | Verification gate (push / PR / complete) | `pre_tool_use.rs:2956` | `:2659`. The deadline waited for it (`waits_for_gate`). | Unchanged: Rule::Gate is Open while `names_a_gate`. | `a_block_the_gate_decides_near_or_past_the_deadline_is_the_answer`, `a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit` (existing) |
| 2 | Remote-check rewrite (Claude Code `Bash` → `contextstream-mcp run`) | `:2971` (`answer::give(rewritten)`) | `:2675`. The deadline waited for it (M1, `7960490c`). | Unchanged: Rule::Routing is Open while routing may apply. | `tool_hook_rewrite_deadline.rs` (Claude Code only; Cursor has no routing) |
| 3 | Team-memory guard | `:3102` | `:2813`. The deadline waited for it. | Unchanged: Rule::TeamGuard. | `a_team_memory_block_decided_past_the_deadline_is_the_answer` (existing) |
| 4 | Init gate (MCP call before `init`/`context`) | `:3139`; read first at `:2843–2849` with a deadline | `:2867`, **decided after the deadline started**. | Decided before the deadline starts; the block is the deadline's answer. | `an_init_gate_block_decided_past_the_deadline_is_the_answer` (both clients); `an_init_gate_block_decided_before_the_hook_stalls_is_the_deadlines_answer` (Claude Code); `review3_…` |
| 5 | Plan check: plan saved as a generic event | `:3366` | `:3088`, **after the deadline started**. | Rule::PlanChecks is Open from the start when the pure predicate flags the call. | `a_plan_saved_as_an_event_block_decided_past_the_deadline_is_the_answer` (both); `a_block_decided_before_its_report_stalls_…` |
| 6 | Plan check: thin or missing steps | `:3390` | `:3111`, **after**. | As 5. | `a_thin_plan_block_decided_past_the_deadline_is_the_answer` (both); report-stall test |
| 7 | Handoff-file write guard | `:3570` (`handoff_file_write_decision`, `:1918`) | `:3276`, **after**. | Rule::WriteGuards is Open from the start when a target is a conventional handoff path. | `a_handoff_file_block_decided_past_the_deadline_is_the_answer` (both); report-stall test |
| 8 | Claude auto-memory write guard | `:3620` | `:3337`, **after**. | Rule::WriteGuards is Open when `classify` says ClaudeAutoMemory. | `an_auto_memory_block_decided_past_the_deadline_is_the_answer` (both); report-stall test |
| 9 | Index warm-up stop | `:2851–2864` read first and `:2925` set, with a deadline; `:3810` in place | `:3513`, **after**. | Decided before the deadline starts; the block and its window record are the deadline's answer. | `an_index_warm_up_stop_decided_past_the_deadline_is_the_answer` (both); `an_index_warm_up_stop_decided_before_the_hook_stalls_…` |

- **Ask:** the tool hook has no "ask" decision (grep for `Ask` and `ask`:
  none).
- **Search redirects** (`search_first_redirect_decision`, `:800`) are
  AllowWithContext, not blocks. They come after every rule and are covered
  by the deadline as any allow.
- **Windsurf's exit 2** (`:2439`) follows a printed block (`give` returned
  true).
- Clients: the deadline exists for Claude Code (not Codex) and Cursor only,
  and not for named hosts (`stops_the_tool_hook`, `:2659`). Cline, Windsurf,
  Codex and named hosts are unchanged: no deadline, the released order.

### Deadline coverage after the change

**Covered from the hook's start (the deadline runs at once):** every call no
rule can block or rewrite. That is every non-MCP, non-ContextStream call that
is:

- not a gate call;
- not a Claude Code `Bash` call while the remote-check routing is on;
- not a local discovery tool;
- not a write tool.

Examples: Read, Grep, WebFetch, and Cursor's shell calls.

Tested by:
- `a_tool_hook_stuck_on_the_disk_answers_and_ends_by_its_deadline`
- the notice and record tests in `tool_hook_deadline.rs`

**Covered after one decision read:**

- **MCP calls**, ContextStream's own included, except `init`, `context`
  and an automatic agents run (Claude Code and Cursor). Covered once the
  init state is read:
  Claude Code reads `session-init-state.json`; Cursor sweeps stale folders,
  then reads `prompt-state.json`. If the gate lets the call through, the
  deadline covers the rest: notices, ContextAgents, the pre-search drain,
  state writes. Test: `an_mcp_call_the_init_gate_lets_through_still_answers_by_the_deadline`.
- **Local discovery tools.** Covered once the index status is read, and,
  when the index is not ready, the warm-up window (with the sweep). Test:
  `calls_the_warm_up_stop_and_the_write_guards_let_through_still_answer_by_the_deadline`.
- **Write tools** to other paths. Covered once the predicate that tells
  whether a write may hit a guard has read Claude's settings for the
  auto-memory folder (`classify`). Test: the write half of
  `calls_the_warm_up_stop_and_the_write_guards_let_through_still_answer_by_the_deadline`.
- **Claude Code `Bash` lines no tool takes** (routing on). Covered once the
  routing has decided; it reads its configuration, the tools' hints and the
  check timings. This is as at the base (M1). Test:
  `a_line_no_tool_takes_still_answers_by_the_deadline`.

**Wait until the rule decides (no deadline before it):**

- Writes to a conventional handoff path or into Claude's auto memory: until
  the write loop has decided. The handoff decision may read the transcript
  and the memory preference.
- ContextStream calls the plan predicates flag: until the plan checks.
- Gate calls, team-memory actions, and Claude Code `Bash` lines a tool
  takes (answered with the rewrite): until their decisions, as at the base.

### Decision paths that hang (Job 1.4)

- A decision read that never returns (a stalled disk under the init state,
  the index status, Claude's settings, the transcript, or the gate's git
  call) leaves the deadline unstarted. The client's own limit applies, as on
  1.0.164.
  - **Claude Code** at 5 s: a non-blocking error, and the call runs.
  - **Cursor:** its behaviour on a timeout was not observable here.
  - The verification gate keeps its own 2.5 s limit, which allows, as
    released.
- **No bounded block-side wait before the decision.** Each pending read
  could still have said allow, so any time limit on it turns into "the call
  runs" or "the call is blocked" without knowing which is right. That
  changes released behaviour either way. The brief allows a bounded wait
  only where it is certain and tested, and here it is not.
- **After the decision, the block is the deadline's answer.** This is
  certain and tested: the "decided before the hook stalls" tests and the
  report-stall test. The latter has the plan, handoff and memory blocks
  decided, then the compliance report's read of `session-models.json`
  stalls; the deadline answers the block in time.

## S1: an exit with nothing printed, or with the deadline's records cut

Commits: `90adc624` (red), `db6666f1` (green).

- **Reproduced.** `a_hook_that_finds_its_answer_taken_by_the_deadline_lets_the_deadline_finish`
  in `tool_hook_deadline.rs`:
  - The deadline (0.8 s) prints a pending notice.
  - Its record of that print waits on the notice state's lock, which another
    process takes once the notice is lent and holds until 1.15 s.
  - The hook's own thread gets past a slow disk at 0.9 s and finds the answer
    taken. `give` returned false, `main` returned, and the process ended with
    the record cut.
  - The next call showed the notice again. The red run failed with
    "shown twice".
- **Not reproduced:** the "nothing printed" form, the µs window between the
  deadline's swap and its write. It cannot be hit reliably without a hook in
  the production code. The same fix closes it by construction (below).
- **The fix, at the cause.** The process is ended only by the thread that
  took the answer.
  - The deadline sets `DEADLINE_ENDS_BY` (its `end_by`) in the same step, and
    under the same lock, as its swap of `ANSWERED`.
  - `give` that finds the answer taken by the deadline waits until the
    deadline ends the process (by `end_by` at the latest) and never returns.
  - The new `answer::hook_done()` is called by `main` (`run_hook`) before
    every end of a hook's process, the error exit included. If the deadline
    took the answer, it waits the same way. If the deadline has not taken
    it, it takes it, so the deadline never starts a print that the end of
    the process would cut.
- **Tests:**
  - The reproduction is green.
  - Three child-process unit tests in `answer.rs`: `give` after the
    deadline, `hook_done` after the deadline, and `hook_done` before the
    deadline. Each case runs in a child process of the test binary, because
    it ends its process. Each is red without its guard: 2 failed with the
    waits removed, 1 failed with `hook_done`'s take removed.
- **Effect on timing:** a process whose answer the deadline took now ends
  when the deadline's records are done, instead of when the hook's own
  thread finished first. The bound is unchanged:
  min(deadline + 0.5 s, start + 4.75 s).
- Clients without a deadline are unchanged: `hook_done` only takes the
  unused answer.

## S2: the clock on macOS and Windows

Commit: `c10f7fbe`.

- **Reading the process start is not done.**
  - macOS would need `proc_pidinfo(PROC_PIDTBSDINFO)` (`pbi_start_tvsec`) or
    `sysctl(KERN_PROC_PID)`.
  - Windows would need `GetProcessTimes`: `windows-sys` is already a
    dependency, but needs the `Win32_System_Threading` feature.
  - Both are unsafe FFI that no target here can compile or run, and the brief
    rules out untested unsafe code.
- **Instead, the default budgets are shortened there by a stated margin:
  `UNSEEN_START_MARGIN` = 1 s.**

  | Hook | Linux (start read) | macOS, Windows, other systems |
  |---|---|---|
  | Tool hook | 3 s | 2 s |
  | Prompt hook | 3 s | 2 s |
  | Stop hook, Claude Code | 12 s | 11 s |
  | Stop hook, Cursor | 7 s | 6 s |

  - With 3 s, the answer missed the client's 5 s once more than 2 s passed
    before `main`, and the process end once more than 1.5 s passed.
  - With 2 s, the margins are 3 s for the answer and 2.5 s for the end.
  - A budget the person sets is not shortened.
- **Where it lives:**
  - `answer::START_IS_READ` = `cfg!(target_os = "linux")`.
  - `answer::default_budget(budget, start_is_read)` is a pure `const fn`.
  - `pre_tool_hook_budget_from`, `prompt_hook_budget_from` and
    `stop_hook_budget` take `start_is_read`.
  - Unit tests cover both branches on Linux. With the shortening removed,
    2 failed.
- **Not exercised:**
  - The `START_IS_READ = false` binary. It is only compiled, by CI's
    `cargo check` on macos-15 and windows-2025, and never run.
  - Real pre-`main` times on those systems.
  - Explicit budgets and the 4.75 s process-end limit still count from
    `main` there.
  - A Linux process whose `/proc` start cannot be read, or is older than
    60 s, counts from `main` without the margin, because `START_IS_READ` is
    per platform, not per run.

## S3: the tests' clock

Commit: `5177a11a`.

- Every timing runner now takes `started` before `spawn()`:
  - `tool_hook_deadline.rs`: `tool_hook` (behind `answered`),
    `cut_before_print` and `late_hook`;
  - `prompt_hook_deadline.rs`: four sites (three runners and the pipes
    test);
  - `stop_hook_deadline.rs`: two;
  - `hooks_keep_their_budget.rs`: one;
  - `tool_hook_rewrite_deadline.rs`: `tool_hook`.
- `tool_hook_block_deadline.rs` was written that way.
- A floor can no longer fail early. An upper bound gets stricter only by the
  spawn's own time. The tightest, `the_tool_hooks_deadline_counts_from_its_process_start`
  (< 2.5 s for a 2 s deadline), keeps about 500 ms.

## Nits

- **The two guards with no test** (`83e222b8`):
  - The block published as it is decided (it was the `publish` in `give`):
    `a_block_decided_before_its_report_stalls_is_the_deadlines_answer`.
    Without the guard, the hook hung with nothing printed (exit None after
    8 s).
  - The deadline's `mark_state_changed` record:
    `the_deadlines_allow_records_that_a_call_changed_state`. Red without it.
- **Compliance events before the print:**
  - The init gate's "blocked" Fail and the plan checks' Fails are now emitted
    after the block is published, and with M2 that block is the deadline's
    answer, so "blocked" is true.
  - The tip's `tip_shown` is now reported after the hook's own answer is
    printed (`9e9c187c`).
  - `record_local_practice_if_proven` records only Pass events about the
    agent's own call (init, context, scope, session continuity). They do not
    depend on what the hook printed, so it stays where it is.
  - See also "Telemetry probe": no compliance event reached a loopback API at
    all.
- **The grounding state's read-modify-write has no lock:** predates the
  branch; unchanged.
- **Windows `rename` over a file held without delete-sharing:** unchanged;
  a lost count, not a lost answer.
- **Clients without a deadline:** the prompt hook can live up to 1.5 s after
  its answer while the transcript queue's lock is held. Unchanged; it
  matters only to a client that waits for the exit. S1 does not change this.
- **Prompt-marker copies:** acceptable as the review says; unchanged.

## Telemetry probe (no event reached the API)

- **Setup.** A temporary test, `crates/mcp-server/tests/zz_probe_compliance.rs`,
  deleted and never committed. Run twice on MachineStream (7.2 s and 1.4 s).
- **Loopback API:** `TcpListener::bind("127.0.0.1:0")`, so
  `http://127.0.0.1:<ephemeral port>`. It answers every request `200`
  `{"data":{}}` and keeps each request line.
- **Hook:** `contextstream-mcp hook pre-tool-use` with the environment
  cleared, then:
  - `PATH`;
  - `HOME=<tempdir>`, `CLAUDE_CONFIG_DIR=<tempdir>/.claude`,
    `XDG_CONFIG_HOME=<tempdir>/.config`;
  - `CONTEXTSTREAM_WATCH=0`;
  - `CONTEXTSTREAM_API_URL=http://127.0.0.1:<port>`,
    `CONTEXTSTREAM_API_KEY=loopback-test-key`;
  - `CONTEXTSTREAM_WORKSPACE_ID=ws-probe`;
  - on the second run, also `CONTEXTSTREAM_CLIENT=claude`.
  - No budget variable, so 3 s.
- **State:** `<tempdir>/.contextstream/session-init-state.json` with
  `sessions[sha256("probe-session")] = {require_init: true, context_tip_shown: false, updated_at: now}`.
- **Call 1:** `{"session_id":"probe-session","hook_event_name":"PreToolUse","cwd":"<tempdir>/work","tool_name":"mcp__github__list_issues","tool_input":{"repo":"a/b"}}`.
  It printed the init gate's deny. Its `RULE_INIT_REQUIRED` Fail was
  expected.
- **Call 2:** `{"session_id":"probe-session-2",…,"tool_name":"mcp__contextstream__context","tool_input":{"user_message":"x","session_id":"s-1"}}`.
  It printed `{}`.
- **Seen:** after waiting 500 ms past each hook's exit, in both runs, one
  request in total, `POST /api/v1/context/hook`. Nothing to
  `/api/v1/analytics/compliance/events`.
- **Why the payload should have been built:** `is_configured` needs only
  the key; the workspace comes from the environment; `claude` maps to
  ClaudeCode in `HarnessId::from_alias`.
- **Not established why.** My unverified guess: `compliance::emit` spawns
  its POST with `tokio::spawn` on the hook's current-thread runtime. A task
  spawned after the handler's last await is never polled, because
  `block_on` returns as soon as the handler's future completes and
  `shutdown_timeout` then drops it. Both events are spawned after the last
  await.
- About 15 minutes spent; not chased further. It predates the branch.

## Merge check

- **Scratch branch:** `scratch/merge-wrappers-3d61f7d3` in
  `tmp/wt-main`. The worktree and the branch were deleted afterwards. It merges `9e9c187c` with `3d61f7d3`,
  the first parent of `origin/review/run-queue-wrappers-opt-in` (`684a3262`).
  Merge commit `9489287e`, not pushed.
- **Conflicts: none.**
  - The only file both sides touch is `crates/mcp-server/src/main.rs`. The
    wrapper change edits `run`'s `long_about` (line 298); mine edits
    `run_hook` (line 1252). Git merged them on its own.
  - The follow-up `origin/fix/run-queue-wrappers-refused-names` (`00385e12`)
    touches `command_rewrite.rs`, `check_routing.rs`, `hosted_run.rs`,
    `tests/hosted_run.rs` and the README. This branch touches none of them,
    and `git merge-tree` of the scratch merge with it is clean.
- **On the merge:**
  - `hosted_run`: 15 passed.
  - `remote_checks`: 5 passed.
  - The six deadline suites: 69 passed.
  - The workspace: 98 binaries, 6503 passed, 0 failed, 25 ignored
    (382.1 s). That is 18 more than on the branch alone: the wrapper
    change's own new tests.
- **"Every exit goes through one print" on the merge.** For the tool hook it
  holds:
  - `command_rewrite.rs` prints and exits nothing.
  - The hook's only `process::exit` is Windsurf's code after a printed block
    (`:2439`).
  - Every other end goes through `main`'s `run_hook`, which now calls
    `hook_done` first. That closes the one exception review 3 found (S1).
  - A handler error before any answer still exits 1 with nothing printed, as
    released.

## Every command and its result

All cargo commands ran on MachineStream (`[ran remotely: N s]` at the end)
unless marked. Times are UTC on 2026-12-10.

**Rule slips (mine):** six calls were not the plain single cargo command
the brief asks for. Each cargo command in them still ended with its
remote marker.
- 14:37 `cargo test … 2>&1 | tail -60`
- 14:38 `cd …/wt-main && remote cargo test … 2>&1 | tail -40` (background)
- 14:47 a Python edit and `cargo clippy …` in one call
- 14:51 `cargo fmt --all && … cargo test …`
- 14:52 `cargo fmt --all && cargo test …`
- 14:58 `cargo fmt --all --check && echo fmt-ok`

**Local runs:**
- `cargo fmt --all` (write mode) runs rustfmt here (no build).
- One `cargo clippy -p mcp-server --all-targets -- -D warnings` started at 15:07 and
  fell back here ("the worker answered 502"), 1 min 12 s, no warnings. It
  was re-run remotely at 15:24 (12.8 s, clean).

| UTC | Command | Where | Result | What it was |
|---|---|---|---|---|
| 14:37:10 | `cargo test -p mcp-server --test tool_hook_block_deadline --test tool_hook_rewrite_deadline 2>&1 \| tail -60` | MachineStream 29.1 s | 0 passed, 6 failed (1 binaries) | M2 red on the base (Claude Code cases only: each test stopped at its first client). Rule slip: piped to tail. |
| 14:38:05 | `cargo fmt --all -- --check` | MachineStream 3.9 s | clean | fmt check |
| 14:38:12 | `cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline --test tool_hook_rewrite_deadline` | MachineStream 5.2 s | 2 passed, 7 failed (2 binaries) | M2 red on the base, both clients: 6 kinds × 2 clients fail with the deadline's `{}`; review3 test red; the 2 passing are the rewrite suite's own |
| 14:38:33 | `(scratch merge) remote cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline --test tool_hook_rewrite_deadline 2>&1 \| tail -40` | background, see below | | the new tests on released 1.0.164 (83f17050, wt-main): 6/6 block tests pass, review3 passes, `a_line_no_tool_takes…` fails (no deadline there), as expected. MachineStream 43.9 s |
| 14:43:19 | `cargo clippy -p mcp-server --all-targets -- -D warnings` | MachineStream 33.5 s | clean | clippy, M2 fix |
| 14:43:56 | `cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline --test tool_hook_rewrite_deadline --te … _hook_deadline --test hooks_keep_their_budget` | MachineStream 44.8 s | 62 passed, 0 failed (6 binaries) | M2 green: six suites |
| 14:45:33 | `cargo test -p mcp-server --test tool_hook_block_deadline` | MachineStream 19.3 s | 2 passed, 8 failed (1 binaries) | ab493e1a red on the base (fix stashed): 2 'decided before the stall' + the 6 past-deadline cases red; 2 guards pass |
| 14:46:06 | `cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline --test tool_hook_rewrite_deadline --test tool_hook_deadline` | MachineStream 27.8 s | 34 passed, 0 failed (3 binaries) | M2 green with ab493e1a's tests |
| 14:46:38 | `cargo test -p mcp-server --lib hook_handlers::pre_tool_use` | MachineStream 24.2 s | 100 passed, 0 failed (1 binaries) | pre_tool_use unit tests |
| 14:47:32 | `cargo clippy -p mcp-server --all-targets -- -D warnings` | MachineStream 9.1 s | clean | clippy. Rule slip: in one call with a Python edit |
| 14:47:45 | `cargo fmt --all -- --check` | MachineStream 3.9 s | clean | fmt check (diff found) |
| 14:47:52 | `cargo fmt --all` | here (rustfmt only) | clean | format in place (rustfmt; no build) |
| 14:48:01 | `cargo fmt --all -- --check` | MachineStream 3.8 s | clean | fmt check |
| 14:48:07 | `cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline --test tool_hook_rewrite_deadline --te … _hook_deadline --test hooks_keep_their_budget` | MachineStream 22.3 s | 37 passed, 0 failed (4 binaries) | four suites after fmt |
| 14:49:49 | `cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline --test tool_hook_deadline -- a_block_d … its_report_stalls the_deadlines_allow_records` | MachineStream 5.3 s | 2 passed, 0 failed (2 binaries) | the two guard tests (83e222b8), green |
| 14:50:02 | `cargo test -p mcp-server --test tool_hook_block_deadline -- a_block_decided_before_its_report_stalls` | MachineStream 37.5 s | 0 passed, 1 failed (1 binaries) | guard check: block publish removed → red (hook hangs, nothing printed, 8 s) |
| 14:50:47 | `cargo test -p mcp-server --test tool_hook_deadline -- the_deadlines_allow_records` | MachineStream 6.4 s | 0 passed, 1 failed (1 binaries) | guard check: mark_state_changed record removed → red |
| 14:51:06 | `cargo fmt --all && git diff --stat && cargo test -p mcp-server --no-fail-fast --test tool_hook_block_deadline  … its_report_stalls the_deadlines_allow_records` | MachineStream 10.6 s | 2 passed, 0 failed (2 binaries) | guard tests green again. Rule slip: chained with fmt |
| 14:52:39 | `cargo fmt --all && cargo test -p mcp-server --test tool_hook_deadline -- a_hook_that_finds_its_answer_taken` | MachineStream 1.7 s | 0 passed, 1 failed (1 binaries) | S1 red: 'shown twice'. Rule slip: chained with fmt |
| 14:52:50 | `cargo test -p mcp-server --test tool_hook_deadline -- a_hook_that_finds_its_answer_taken` | MachineStream, cache hit (not a run) | 0 passed, 1 failed (1 binaries) | S1 red again: cache hit, not a run |
| 14:57:47 | `cargo fmt --all` | here (rustfmt only) | clean | format in place (rustfmt; no build) |
| 14:57:48 | `cargo test -p mcp-server --lib hook_handlers::answer` | MachineStream 10.2 s | 4 passed, 0 failed (1 binaries) | S1 fix: answer unit tests |
| 14:58:06 | `cargo test -p mcp-server --test tool_hook_deadline -- a_hook_that_finds_its_answer_taken` | MachineStream 8.6 s | 1 passed, 0 failed (1 binaries) | S1 reproduction green |
| 14:58:21 | `cargo test -p mcp-server --lib hook_handlers::answer` | MachineStream 8.6 s | 2 passed, 2 failed (1 binaries) | guard check: S1 waits removed → 2 red |
| 14:58:36 | `cargo test -p mcp-server --lib hook_handlers::answer::tests::a_hook_done_before` | MachineStream 8.3 s | 0 passed, 1 failed (1 binaries) | guard check: hook_done's take removed → red |
| 14:58:54 | `cargo fmt --all --check && echo fmt-ok` | MachineStream 3.8 s | clean | fmt check. Rule slip: `&& echo` |
| 14:59:02 | `cargo clippy -p mcp-server --all-targets -- -D warnings` | MachineStream 9.5 s | clean | clippy, S1 |
| 14:59:14 | `cargo test -p mcp-server <six suites>` | MachineStream 33.9 s | 69 passed, 0 failed (6 binaries) | six suites, S1 |
| 15:00:28 | `cargo fmt --all --check` | MachineStream 3.8 s | clean | fmt check |
| 15:00:34 | `cargo test -p mcp-server --test tool_hook_deadline --test prompt_hook_deadline --test stop_hook_deadline --tes … heir_budget --test tool_hook_rewrite_deadline` | MachineStream 25.7 s | 58 passed, 0 failed (5 binaries) | five suites, S3 |
| 15:03:34 | `cargo fmt --all` | here (rustfmt only) | clean | format in place (rustfmt; no build) |
| 15:03:40 | `cargo test -p mcp-server --lib budget` | MachineStream 12.5 s | 16 passed, 0 failed (1 binaries) | S2 unit tests |
| 15:03:55 | `cargo test -p mcp-server --lib deadline_stays_inside` | MachineStream 0.2 s | 2 passed, 0 failed (1 binaries) | S2: prompt and stop budget tests |
| 15:04:00 | `cargo test -p mcp-server --lib budget` | MachineStream 9.7 s | 14 passed, 2 failed (1 binaries) | guard check: S2 shortening removed → 2 red |
| 15:04:13 | `cargo clippy -p mcp-server --all-targets -- -D warnings` | MachineStream 9.3 s | clean | clippy, S2 |
| 15:06:18 | `cargo test -p mcp-server --test zz_probe_compliance` | MachineStream 7.2 s | 0 passed, 1 failed (1 binaries) | telemetry probe (deleted), run 1 |
| 15:06:39 | `cargo test -p mcp-server --test zz_probe_compliance` | MachineStream 1.4 s | 0 passed, 1 failed (1 binaries) | telemetry probe, run 2 (CONTEXTSTREAM_CLIENT=claude) |
| 15:06:59 | `cargo clippy -p mcp-server --all-targets -- -D warnings` | **here (fallback)** | see notes | clippy, tip change: fell back here (worker 502), 1 min 12 s, no warnings |
| 15:23:40 | `cargo clippy -p mcp-server --all-targets -- -D warnings` | MachineStream 12.8 s | clean | same clippy again, remote |
| 15:24:06 | `cargo test -p mcp-server --test tool_hook_deadline --test tool_hook_block_deadline` | MachineStream 18.7 s | 34 passed, 0 failed (2 binaries) | tool suites with the tip change |
| 16:01:08 | `(scratch merge) remote cargo test -p mcp-server --test hosted_run --test remote_checks` | MachineStream 32.4 s | 20 passed, 0 failed (2 binaries) | merge check |
| 16:01:47 | `(scratch merge) remote cargo test -p mcp-server <six suites>` | MachineStream 30.4 s | 69 passed, 0 failed (6 binaries) | merge check |
| 16:02:20 | `(scratch merge) remote cargo test --workspace --no-fail-fast` | background, see below | | merge check: workspace, 98 binaries, 6503 passed, 0 failed, 25 ignored. MachineStream 382.1 s |
| 16:08:47 | `cargo fmt --all -- --check` | MachineStream 4.1 s | clean | gate: fmt |
| 16:08:53 | `cargo clippy --workspace --all-targets -- -D warnings` | MachineStream 32.4 s | clean | gate: workspace clippy |
| 16:09:28 | `cargo test --workspace --no-fail-fast` | background, see below | | gate: workspace, 98 binaries, 6485 passed, 0 failed, 25 ignored. MachineStream 376.4 s |
| 16:15:54 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_1` | MachineStream 30.1 s | 69 passed, 0 failed (6 binaries) | gate round 1 |
| 16:16:27 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_2` | MachineStream 29.5 s | 69 passed, 0 failed (6 binaries) | gate round 2 |
| 16:16:59 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_3` | MachineStream 29.5 s | 69 passed, 0 failed (6 binaries) | gate round 3 |
| 16:17:31 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_4` | MachineStream 29.6 s | 69 passed, 0 failed (6 binaries) | gate round 4 |
| 16:18:02 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_5` | MachineStream 29.6 s | 69 passed, 0 failed (6 binaries) | gate round 5 |
| 16:18:34 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_6` | MachineStream 29.6 s | 69 passed, 0 failed (6 binaries) | gate round 6 |
| 16:19:07 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_7` | MachineStream 29.6 s | 69 passed, 0 failed (6 binaries) | gate round 7 |
| 16:19:38 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_8` | MachineStream 29.5 s | 69 passed, 0 failed (6 binaries) | gate round 8 |
| 16:20:10 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_9` | MachineStream 29.5 s | 69 passed, 0 failed (6 binaries) | gate round 9 |
| 16:21:13 | `cargo test -p mcp-server <six suites> -- --skip zz_no_such_test_10` | MachineStream 29.6 s | 69 passed, 0 failed (6 binaries) | gate round 10 |

**Other commands (git, all local, none pushed):**
- `git fetch origin` at 15:5xZ and 16:21Z: `origin/main` = `83f17050` both
  times.
- `git worktree add tmp/wt-main 83f17050`: released main, for the run of the
  new tests on 1.0.164.
- `git checkout -b scratch/merge-wrappers-3d61f7d3 9e9c187c` then
  `git merge --no-ff 3d61f7d3` in `tmp/wt-main`: clean, merge commit
  `9489287e`.
- `git merge-tree --write-tree 9489287e origin/fix/run-queue-wrappers-refused-names`:
  clean.
- The commits listed above: none amended, none rebased, nothing pushed.

## Not verified

- macOS and Windows: the shortened default (S2) runs nowhere here; it is
  compiled there by CI only. Real pre-`main` times are not measured.
  `end_now` there is `process::exit`.
- Cursor's behaviour when a hook times out, and so what a hanging decision
  read (Job 1.4) costs a Cursor user.
- The "nothing printed" form of S1 (closed by construction, not
  reproduced). S1's child-process unit tests are unix-only. On Windows the
  wait in `give`/`hook_done` is compiled by CI's `cargo check` but never
  run.
- The follow-up `fix/run-queue-wrappers-refused-names`: only a dry merge
  (`git merge-tree`), no tests run on it.
- Whether hook compliance events reach the API at all (telemetry probe).
- The tip telemetry change (`9e9c187c`) has no test of its own, for the same
  reason.
- Real clients: everything here is through the binary with recorded
  inputs; no Claude Code or Cursor ran.

## Runbook (needs real clients, other systems or production; none done here)

1. **macOS, Claude Code.** Put a just-built `contextstream-mcp` on PATH so
   that Gatekeeper and XProtect assess it on first run. With
   `CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS` unset, start a session and make
   one tool call. Log the time from the client's spawn to the first line of
   `main`, for example with `log stream --predicate 'process == "contextstream-mcp"'`
   or a wrapper that prints `date +%s.%N` before `exec`. Expect the answer
   inside 5 s while that time is under 3 s; report the times seen. Repeat
   after a reboot (cold page-in).
2. **Windows, Claude Code.** As 1, with Defender's first-run scan of a new
   binary.
3. **The start reading itself** (if wanted later): on a Mac and a Windows
   machine, build and run `proc_pidinfo` and `GetProcessTimes` behind cfg,
   with the same 60 s cap and unit tests of the pure conversion. Then drop
   the margin there.
4. **Cursor.** Make the init gate's state file slow, as the block tests do,
   past Cursor's limit, and record what Cursor does with the call: blocked,
   run or error. Do the same for a hook that is simply slow (no rule).
5. **Telemetry.** On a staging account (not production), with
   `CONTEXTSTREAM_WORKSPACE_ID` set, make the init gate block one MCP call
   and check whether a `RULE_INIT_REQUIRED` event arrives at
   `/api/v1/analytics/compliance/events`. If none arrives, the probe's
   finding holds outside the loopback too.

## CHANGELOG lines

- (Review 3's M1) Claude Code: a shell line the remote-check routing hands
  to `contextstream-mcp run` is never answered by the tool hook's deadline;
  the hook waits for the routing's decision, as before.
- Claude Code and Cursor: a tool call the hook's own rules may block (the
  init gate, the plan checks, the handoff-file and auto-memory guards, the
  index warm-up stop) gets the tool hook's deadline only once those rules
  have decided. A block is never turned into an allow by the deadline, and
  a decision the disk holds up waits as in 1.0.164, up to the client's own
  limit.
- Hooks: once a hook's deadline has printed its answer, the process ends
  only after that answer's records are made, so a notice it showed is not
  shown again.
- macOS and Windows: the prompt and tool hooks' default time limit is 2 s
  (3 s on Linux), and the stop hook's is 1 s shorter, because the time
  before the hook's program starts is not counted there. A limit you set is
  kept.
