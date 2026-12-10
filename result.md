# Cold look: 2457ccfb (Agent Hub: `git_branch` and `tool_name` from the hooks)

**NOT TO BE LANDED.** This file is the review's report. Drop its commit before merging.

## Verdict

**READY to ship in 1.0.163 at `18480991`** (branch `review/agent-hub-hooks`). That is 2457ccfb plus my red, green and
measurement commits. 2457ccfb alone is **NOT READY**: it had the three must-fixes below. All three are now fixed and
tested. The fixed head still depends on two calls the operator should confirm:
- Git capture off now governs the branch name.
- The prompt hook reads the branch from the session's working folder, not from the scope folder.

## Must-fix (fixed in 55d82b02; red tests in 2b4c1663)

1. **`branch_at` read `HEAD` and `.git` without a bound and without checking the file type.**
   - A `HEAD` that is a FIFO blocked `read_to_string` forever. That hangs:
     - the prompt hook of Codex and of the named clients, which have no deadline of their own (4b4cba82);
     - the detached poll process, which never ends, so one leaks every 35 s per session.
   - A `HEAD` symlinked to `/dev/zero` grows memory without limit, and a large `.git` pointer was read whole.
   - **Fix:** each file is read only if it is a regular file of at most 4 KiB. This is checked before opening and again
     on the open handle; on Unix the file is opened `O_NONBLOCK`, so a FIFO never blocks.
   - **Tests:**
     - `git_common::tests::a_head_that_is_no_regular_file_is_not_read`
     - `git_common::tests::a_head_or_a_pointer_larger_than_git_writes_is_not_read`
     - `tests/agent_hub_hook_fields.rs::a_codex_prompt_hook_ends_in_a_checkout_whose_head_is_a_fifo`. Before the fix
       the hook was still running at 8 s and was killed; it now ends at once.
2. **The prompt hook read the branch from the scope folder; the poll read it from the working folder.**
   - The prompt hook used `effective_folder`, the repository the session is scoped to. For a session in a scratch
     path, that is the repository its prompt or brief names, not where it works. Scratch paths include Claude Code's
     `.claude/worktrees/<name>`, `/tmp/…` and any path with a `tmp` segment.
   - Result: a worktree session on `agent/feature` was sent as `main` by the prompt hook and as `agent/feature` by the
     poll, so the Hub would flip between them.
   - **Fix:** `hook_context_body` takes the working folder separately. `folder_path` stays the scope folder.
   - **Test:** `agent_hub_hook_fields::the_prompt_hook_names_the_branch_of_the_folder_the_session_works_in`. Before the
     fix the wire showed `"git_branch": "main"`.
3. **The branch was sent while Git capture was off.**
   - `docs/data-handling.md` lists "branch/ref names" under Local Git capture. Its switches are
     `CONTEXTSTREAM_GIT_CAPTURE=off` and `git_capture.enabled=false` in `.contextstream/config.json`. Both hooks ignored
     them.
   - **Fix:** a new `git_common::branch_to_send` applies `capture_disabled(cwd)`, which also honors
     `CONTEXTSTREAM_GIT_CAPTURE_DEFAULT=false`. The docs table now names both fields and the switch.
   - **Tests:**
     - `mid_run_notices::tests::the_poll_sends_no_branch_where_git_capture_is_off`
     - `agent_hub_hook_fields::the_prompt_hook_sends_no_branch_where_git_capture_is_off` (environment variable and
       config file)

## Should-fix

- **Clean names only (fixed in 55d82b02).** A `HEAD` with a newline, an escape sequence or a space produced a "branch"
  carrying them. `tool_name` accepted any text up to 120 bytes. Both now pass through `common::one_name`: trimmed, not
  empty, no whitespace or control characters, at most 200 bytes (branch) or 120 bytes (tool).
  - Tests: `a_branch_is_named_only_by_a_clean_name`, `only_a_tool_name_that_is_a_name_is_sent`.
  - No client sends a non-name in `tool_name` today. Claude Code and Codex send the name; the poll runs only from
    Claude Code, Cline and Codex tool hooks and Antigravity's PreInvocation, and the last has no top-level `tool_name`.
- **Not fixed: product decision.** `CONTEXTSTREAM_COORDINATION_CHECKIN=false` stops `task_summary`,
  `coordination_session_id` and `agent_name` in the prompt hook, but not `git_branch`. The poll ignores that switch for
  every field (that part predates this commit). Decide whether the check-in switch should also cover the Hub fields.
- **Not fixed: product decision.** `tool_name` has no switch of its own. Only switches that stop the whole poll stop
  it: `CONTEXTSTREAM_MID_RUN_NOTICES=0`, `CONTEXTSTREAM_REMINDER_ENABLED=false` and
  `CONTEXTSTREAM_HOOK_ENABLED=false`. A person who wants notices but not tool names cannot choose that.
- **Service side.** `tool_name` is the tool that happened to trigger a poll, at most once per 35 s
  (`CONTEXTSTREAM_NOTICE_POLL_SECS`). The Hub should present it as the last tool seen, not the tool running now.

## Nits (not fixed)

- Cline, Roo and Kilo send `toolName`, but the poll reads only `tool_name`, so their tool is never shown.
- The local MCP server's own poll for clients without hooks (`attach_to_tool_result`) sends neither field.
- `GIT_DIR` and `GIT_WORK_TREE` are ignored. A `.git` folder without `HEAD` ends the walk where git would continue
  upward.

## What leaves, and what stops each field (answers to the hunt)

- **Prompt body:** `editor`, `folder_path`, `git_branch`, `hook_type`, `project_id`, `session_id`, `task_summary`,
  `workspace_id`, plus `coordination_session_id` and `agent_name` when known. Test:
  `the_prompt_hook_body_holds_these_keys_and_no_others`.
- **Poll body:** `consume_notices`, `editor`, `folder_path`, `git_branch`, `hook_type`, `session_id`, `tool_name`,
  `workspace_id`, plus `project_id`, `coordination_session_id`, `agent_name` when known and `task_summary` on the first
  poll.
  - Test: `the_poll_body_holds_these_keys_and_no_others`, fed a full PreToolUse input carrying `tool_input`, a
    description, `tool_use_id`, `transcript_path` and `model`.
  - None of the tool's input leaves in any client's shape.
- **Clients:**
  - Named clients (Gemini CLI, Qwen, Copilot CLI, Kimi, Droid) run only session-start and prompt hooks: they send
    `git_branch` and never `tool_name`.
- **Switches:**
  - `git_branch` is stopped by Git capture off (fixed here) and by anything that stops the request: no API key,
    `CONTEXTSTREAM_REMINDER_ENABLED=false`, `CONTEXTSTREAM_HOOK_ENABLED=false`, and, for the poll,
    `CONTEXTSTREAM_MID_RUN_NOTICES=0`.
  - `tool_name` is stopped by the switches that stop the poll.
  - Guest mode uses the same request with the guest key. This client has no separate "no telemetry" switch for hook
    bodies (`CONTEXTSTREAM_ACTIVATION_EVENTS` covers only the usage headers and events), and `CONTEXTSTREAM_HOSTED_TOOLS`
    does not apply.
- **`POLL_JOB_INPUT_KEYS` (Q4):** only `start_background_poll` reads it, to copy fields into the detached job's stdin.
  No cache key, dedupe or "input changed" check reads it. The state key is the session id or a hash of the folder, and
  the poll is throttled by `last_poll_unix_ms`, so `tool_name` creates no new job and defeats no cache.
- **Cost (Q3):** measured on a tree 60 folders deep under the checkout.
  - `branch_at`: first call 0.25 ms, then about 0.12 ms per call. Outside any repository, 65 folders deep, it also
    takes about 0.12 ms.
  - `branch_to_send` (with the Git capture switch): about 0.22 ms per call.
  - These ran on MachineStream, except the `branch_to_send` number and one repeat of the `branch_at` numbers, which ran
    on this machine. "First call" means the first call in the process, with a warm page cache; I could not drop caches
    without root.
  - No git process, no state file, no write, no fsync. In the poll, the branch is read in the detached process, so the
    tool-call hook's own path is unchanged.
  - Tests: `finding_the_branch_costs_well_under_a_millisecond`, `the_branch_with_its_switch_costs_well_under_a_millisecond`.
- **How `branch_at` resolves (Q2).** Test: `the_branch_is_found_the_way_git_finds_it`.
  - Relative pointer with CRLF and trailing blanks: followed correctly.
  - Pointer to a missing folder: None.
  - Submodule: names the submodule's own `HEAD`, None when detached, as git leaves it after an update.
  - Symlinked `.git`: followed.
  - FIFO `.git`: skipped.
  - Bare repository: None.
  - Missing working folder: the enclosing repository's branch.
  - `/` and blank: None.
  - Non-UTF-8 `HEAD`: None.
  - `refs/remotes/…` and `refs/agents/…`: sent in full.

## Gate (at 55d82b02; fmt and clippy repeated at 18480991)

| Command | Where | Result |
|---|---|---|
| `cargo fmt --all -- --check` | MachineStream | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | MachineStream | pass |
| `cargo test --workspace --all-targets --no-fail-fast` | MachineStream | all pass except `run_progress_hooks::review_a_keep_alive_that_dies_after_claiming_a_prompt_does_not_lose_it` |
| that one test at main `ffbfd35e` and at `2457ccfb` | MachineStream | fails the same way |
| that one test at head, `pool-heavy cargo test -p mcp-server --test run_progress_hooks review_a_keep_alive_that_dies` | this machine | pass (8.4 s) |

The keep-alive test's failure predates this branch and is specific to MachineStream. It fails at the "the limited
keep-alive died" assertion, which uses `prlimit`.

## CHANGELOG line I would write

> Hooks: the prompt hook and the tool-call poll now send ContextStream the name of the branch checked out in the
> session's working folder, and the poll also sends the name of the tool the session is about to use (its name only,
> never its input). Workspace members who can read the project see both in the Agent Hub. `CONTEXTSTREAM_GIT_CAPTURE=off`
> (or `"git_capture": {"enabled": false}` in `.contextstream/config.json`) keeps the branch name on your machine;
> `CONTEXTSTREAM_MID_RUN_NOTICES=0` stops the poll, and with it the tool name. A `HEAD` or `.git` file that is not a
> small regular file is never read.

## Not verified

- **The service.** I could not check that an older service or the guest path accepts bodies carrying unknown fields;
  its code is not in this repository. If one answered 400, the client would not break: any non-2xx from
  `/context/hook` means "no context". The prompt hook would then show its fallback reminder instead of the context on
  every prompt, and the poll would get no notices. Runbook for the operator on a staging API, with a test key:
  1. `curl -s -o /dev/null -w '%{http_code}\n' -X POST "$API/api/v1/context/hook" -H "X-API-Key: $KEY" -H 'Content-Type: application/json' -d '{"hook_type":"mid_run_poll","session_id":"s","editor":"claude","git_branch":"x","tool_name":"Bash","consume_notices":true}'`. Expected: `200`.
  2. Repeat step 1 with `"hook_type":"user_prompt_submit"`, against the oldest API version still serving clients, and
     with a guest key. Expected: `200` each time.
  3. Nothing is written client-side, so there is nothing to undo.
- **Network or FUSE mounts where a stat hangs:** not testable here.
  - `branch_at` stats the same chain of folders that the hook's scope walk (`common::hook_scope`) already stats, plus
    at most one `gitdir:` target.
  - For Claude Code, the 3 s deadline answers regardless.
  - For Codex and the named clients, a hung mount already hangs the existing scope walk. Only a `gitdir:` that points
    to a hung mount is a new path.
- **Windows:** the bounded read has no `O_NONBLOCK` there. A FIFO cannot be a `HEAD` on Windows, and the file-type
  check still applies. Not run on Windows.
