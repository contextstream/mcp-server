<!-- mcp-name: io.github.contextstream/mcp-server -->

<p align="center">
  <img src="assets/contextstream-logo.png" alt="ContextStream" width="64" />
</p>

<h1 align="center">ContextStream MCP Server</h1>

<p align="center"><strong>The context platform for AI agents.</strong></p>

## Your agent knows code. Give it the decisions, graph, and warm builds behind yours.

Connect your code, docs, and conversations so your agents get sub-100ms semantic
code search, live dependency graphs, saved team decisions, and warm isolated
remote builds via [MachineStream](https://machinestream.io) — all in one free account.

<a href="https://contextstream.io/benchmarks">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/contextstream/mcp-server/main/assets/benchmarks-dark.png">
    <img src="https://raw.githubusercontent.com/contextstream/mcp-server/main/assets/benchmarks-light.png" width="100%" alt="ContextStream benchmarks: LongMemEval-S 96.8% (484 of 500), LoCoMo 95.7%, code search 98.77% best answer in the top 10, agent tasks 96% (23 of 24, up from 58% without it)">
  </picture>
</a>

The numbers, their sources, and what they do not claim are under [Benchmarks](#benchmarks).

<a id="install-in-30-seconds"></a>

## Start free with MCP

**10,000 monthly credits (~83 MachineStream remote build minutes). No credit card required.**

Works with Claude Code, Cursor, Codex, GitHub Copilot, Gemini CLI, Qwen Code,
Kimi Code, Muse Code, ZCode, Zed, and [more MCP clients](docs/clients.md), on
Claude, GPT, Gemini, Kimi, GLM, Qwen, and other models.
Create your account or sign in during MCP onboarding. No separate website signup needed.

**macOS and Linux**

```sh
curl -fsSL https://contextstream.io/scripts/mcp.sh | bash
```

**Windows PowerShell**

```powershell
irm https://contextstream.io/scripts/mcp.ps1 | iex
```

Paste the command into your terminal and follow onboarding to connect your
project and supported editor. Restart your editor after setup.

### Try it without signing up

Choose **Try it now as a guest** during onboarding, or ask your agent to start a
guest trial if ContextStream is not connected yet. The trial runs inside your
editor with the full tool set and the same free trial credits as the web, with
no browser and no account. When you want to keep going, create a free account
(10,000 credits a month) or go Pro in one click: your workspace, project, memory
and decisions stay, and there is nothing to reinstall or reconnect.

For scripted installs, add `--yes --guest`:

```sh
curl -fsSL https://contextstream.io/scripts/mcp.sh | bash -s -- --yes --guest
```

`contextstream-mcp setup --yes --guest` does the same when the binary is already
installed. To keep your trial work, run `contextstream-mcp upgrade` (add `--pro`
for Pro), or ask your agent to upgrade; it opens a one-time link in your browser.

[What gets installed and indexed?](docs/data-handling.md) ·
[Supported clients](docs/clients.md) ·
[Setup guide](https://contextstream.io/docs/editors/setup) ·
[Prefer to start on the web?](https://contextstream.io/lp/mcp-marketplace?utm_source=github&utm_medium=directory&utm_campaign=mcp_organic_2026q3&utm_content=card_cta)

## Make the next session useful

Ask your connected agent:

> Use ContextStream to find the files relevant to my next change. Cite the
> sources and retrieve any saved project decisions that should guide the work.

Then ask it to save a real decision and its reason. Start a new session and
retrieve that decision without explaining it again. Indexing supplies code
context; it cannot recover every undocumented decision.

## Give any AI app the project: Live Capsule

Ask your agent to "make a live capsule". One `capsule(action="live")` call
returns:

- a **live link** (`/c/<token>/live`) to paste into ChatGPT or Claude: small,
  current pages about the file tree, files, symbols, decisions, lessons, plans
  and docs, which the chat reads by following links;
- an **MCP link** (`/c/<token>/mcp`) to add once as a custom connector in
  Claude, ChatGPT, Gemini, Cursor or any MCP app. The app shows it as
  "Live Capsule". It needs no sign-in, because the link is its own key.

By default a link shows no file contents and no personal items, and it expires
after 7 days. Including code or personal items, or a longer expiry (up to 30
days), happens only when you ask for it. You can revoke a link at any time.
When someone pastes a live link, the agent reads it with
`capsule(action="live_read")`.

Use `capsule(action="create", review=...)` in a local MCP session to make a
Review Capsule from Git changes with secret redaction. Capsules and handoffs
can show the verification state of the indexed tree.

## Check your changes with MachineStream

ContextStream accounts include [MachineStream](https://machinestream.io) — warm,
isolated remote build VMs across 15 languages (1,159 checksum-verified toolchain
versions, zero Dockerfiles). Starter includes 10,000 monthly credits (~83 build
minutes); paid plans bill **2 credits/sec** (metered in 0.5-second increments,
rounded up per check), while idle VMs, dependency installs, exact cached repeats,
and local fallbacks cost **$0**.

Turn on remote checks with `contextstream-mcp remote-checks on` (add `--more-engines`
for Java/Kotlin, .NET, Ruby, PHP, C/C++, Bun, Deno, Dart, Elixir, Zig, and Swift) or
`session(action="remote_checks", enabled=true)`. In a local MCP session,
`check` runs supported tests, lints, type checks and builds on your dedicated VM using
a snapshot of your checkout. The call names the folder it is about (`cwd`), so an agent
in a git worktree gets that worktree checked, and the answer says which checkout it was.
From a shell, use `contextstream-mcp run -- <command>`.
If the worker declines the check, `run` runs the command on your machine for free.
[MachineStream pricing](https://machinestream.io/pricing) ·
[Supported toolchains](https://machinestream.io/docs/support).

- **Run the checks your edit needs.** Use `verify` (also callable as
  `ms_verify`) in a local MCP session. It uses the project's dependency and test
  graph to choose checks. It widens the run for changes such as lockfiles,
  migrations, auth code, shared fixtures or configuration, and when the graph
  finds broad impact or cannot map the changes to tests. Ask for `scope="full"`
  to run the full detected suite before completing a task. Checks run remotely
  when available, with a local fallback, and stop at the first failure. To
  choose checks by directory, open **Verification Map** in the workspace's
  **Capsules** panel. The next targeted plan uses the most specific matching
  rules alongside the graph's checks. The panel flags stale rules.
- **Check more commands in one run.** Supported `&&` chains use one checkout
  upload and stop on the first failure. The MCP reports stages as they run
  when the client supplies a progress token. Try
  `npx prisma generate && npx tsc --noEmit`,
  `npx next typegen && npx tsc --noEmit` or
  `npx svelte-kit sync && npx svelte-check`. Checks also cover tools such as
  `tsgo`, Oxlint, Oxfmt in check mode, `vue-tsc --noEmit`, `astro check`,
  `ty check`, Pyrefly, Basedpyright, `cargo fmt --check` and `go tool staticcheck`.
  Run Prettier with `--check`, `-c`, `--list-different` or `-l` through
  `npx`, `pnpm exec`, `yarn exec`, `npm exec` or the project's
  `node_modules/.bin`. Use the project's pinned Prettier version. The worker
  declines write flags such as `--write` and `-w`.
- **See what broke.** When base-tree results are available, failure diagnostics
  put new failures ahead of existing ones. The report can cite a matching
  lesson, decision or commit.
- **Check consumers of a shared contract.** After a successful remote
  `check` from a local MCP session, ContextStream can check indexed consumers
  in the same workspace. It applies eligible changed contract files to each
  reachable consumer's default branch in the worker and returns compiler
  errors with your result. The worker needs the consumer's default-branch
  tree from a previous check. A consumer whose change cannot be applied is
  reported as unverified.
- **Prepare before the first check.** Supported local editor hooks can send a
  free `:prepare` call in the background to set up the worker's checkout and
  dependencies: when a session starts, after an edit to a dependency manifest,
  and with your message after a break. The machine pauses after 15 idle
  minutes, so your message starts waking it before the agent's first check.
  A message does so only when it is yours (not a harness notification), the
  hosted runner ran one of the checkout's commands in the last 7 days,
  nothing has used the machine for 10 minutes, and a hosted run came after
  the last wake a message started: a chat with no remote check in it wakes
  the machine once, however long it runs. The wake never makes the prompt
  hook's answer later: its local reads start with the hook's own context
  request and can run past the answer, and when they have not finished by
  the time the hook ends, that message's wake is skipped. On a file system
  that holds a read or write in the kernel, such as some FUSE mounts, the hook's
  process, though not its answer, can stay until it returns. A wake
  from a message sends what `:prepare` sends, for the checkout the message
  was sent in, so a snapshot of it with your current changes can be
  uploaded then, at most once per hosted run (twice for a hosted run from
  before the computer's clock was set back by more than 10 minutes). A busy
  worker or failed preparation leaves the next check to start as usual.
  Remote checks can report up to 32 local tool versions. They use
  `go version` for Go and try `java --version` followed by `java -version`
  for Java.
- **Only when it helps.** A check goes to the hosted runner only when your
  machine cannot run it, has shown it is slow there, or has no warm build
  cache for it; everything else runs locally as typed. So does a build whose
  files the rest of its line uses, as in `npm run build && npm run deploy`: a
  remote build leaves its files on the runner. Set
  `CONTEXTSTREAM_HOSTED_TOOLS=always` to send every supported check, or
  `CONTEXTSTREAM_HOSTED_TOOLS=off` to send none.
  `contextstream-mcp run --remote-only -- <command>` never runs the command
  on your machine: without a remote result it says why and exits with 78. A
  command can end with 78 itself; the last line on stderr is
  `[ran remotely: ...]` then, and `contextstream: not run: ...` or
  `contextstream: no result: ...` without a result. The flag goes before the
  command and needs client 1.0.206 or newer.
- **Check saves in the background.** Speculative checks are off until you
  opt in. With remote checks enabled, set `CONTEXTSTREAM_SPECULATIVE_CHECKS=on`
  for the editor hooks, or set `speculative_checks` with `enabled` in
  `PUT /api/v1/mcp/hosted-tools/enabled` for your account. After a supported
  edit and a pause, the hook can run up to three checks. A matching cached
  result costs no credits. The hosted service defaults to 100 speculative
  credits per account per hour in addition to the client's limits below.
  Explicit checks can still run when the speculative budget is spent.
- **Require a passing receipt.** Workspace owners and admins can set a gate
  for pushes, pull-request creation or completion through the API.
  Gates start off.
  The policy can require specific check families. An enabled gate names
  what is missing when the exact Git tree lacks a fresh passing receipt.
  Git's managed `pre-push` hook checks the trees being pushed, including
  from a terminal. Setup installs it where Git capture is enabled.
  [Set up verification gates](docs/clients.md#remote-checks-and-verification-hooks).

### Remote check environment variables

Set these in the environment of the local MCP process, editor hooks or shell
that runs the check.

| Variable | Default | What it controls |
|---|---|---|
| `CONTEXTSTREAM_HOSTED_TOOLS` | Unset, so available hosted tools can be used | `off` disables hosted check execution, command routing, background preparation, speculative checks and local receipt gates. `CONTEXTSTREAM_REMOTE_CHECKS=off` does the same. |
| `CONTEXTSTREAM_QUEUE_WRAPPERS` | Unset, so no command is read as a wrapper | Comma-separated names of local queue wrappers: programs that take no options or arguments of their own, wait for a free slot on a shared machine, then run the rest of the line as the command (`queue-slot cargo test`). A check that starts with a listed wrapper that is a program on `PATH` is routed as the check alone and sent without the wrapper. When it runs locally, it runs as typed and waits for its slot. Set it where both your editor's hooks and the shell that runs the command see it (for Claude Code, the environment Claude Code starts in). Names use ASCII letters, digits, `.`, `_` and `-`; other entries are ignored. So is an entry that names `env`, `timeout`, a shell, `sudo` or another program that runs as another user, or `xargs`: none of them is a queue wrapper. The MCP `check` tool sends its command as given. |
| `CONTEXTSTREAM_CONTRACT_CHECK` | On | `off` skips the consumer check. |
| `CONTEXTSTREAM_SPECULATIVE_CHECKS` | Follows the account setting, which starts off | `on` opts in locally when `check` is available. `off` overrides the account setting. |
| `CONTEXTSTREAM_SPECULATIVE_DEBOUNCE_MS` | `3000` | Milliseconds to wait after a supported edit. `0` removes the wait. |
| `CONTEXTSTREAM_SPECULATIVE_HOURLY_CAP` | `30` | Local speculative credits per hour across repositories for the configured credential and API. `0` stops background execution. |
| `CONTEXTSTREAM_SPECULATIVE_REPO_HOURLY_CAP` | `15` | Local speculative credits per repository per hour. `0` stops background execution. |
| `CONTEXTSTREAM_CHECKOUT_SNAPSHOT` | Allowed when a local call needs a snapshot | `off` disables checkout snapshots for hosted checks, speculative checks and `:prepare`. |
| `CONTEXTSTREAM_CHECKOUT_SNAPSHOT_REPOS` | All repositories eligible | Limit snapshots to repositories whose origin URL or checkout folder name starts with a listed prefix. Use commas or spaces between prefixes. |
| `CONTEXTSTREAM_HOSTED_ENV` | On | `off` omits the streamed environment description and tool-version probes. |
| `CONTEXTSTREAM_HOOK_ENABLED` | On for installed editor hooks | `off` disables editor hook activity, including automatic preparation, speculative checks and editor-side gates. Git hooks have separate controls. |
| `CONTEXTSTREAM_SESSION_INIT_ENABLED` | On | `false` disables the session-start hook, including its `:prepare` trigger, and the prompt hook's `:prepare` trigger. |
| `CONTEXTSTREAM_REMINDER_ENABLED` | On | `false` disables the prompt hook: the context it adds to each message and its `:prepare` trigger. |
| `CONTEXTSTREAM_POSTWRITE_ENABLED` | On | `false` disables the post-write indexing path and its `:prepare` trigger. Speculative scheduling happens before this switch is read. |
| `CONTEXTSTREAM_GIT_CAPTURE` | Follows the repository setting, then the global default | `off` stops Git event capture and skips managed hook installation. An already installed `pre-push` hook can still check receipts. |
| `CONTEXTSTREAM_GIT_CAPTURE_DEFAULT` | On | Sets the fallback for Git capture when the repository and `CONTEXTSTREAM_GIT_CAPTURE` leave it unset. |
| `CONTEXTSTREAM_CAPSULE_ENABLED` | On for regular sessions | `off` hides the capsule tool in those sessions, including Review Capsule creation. |
| `CONTEXTSTREAM_SEARCH_AUTO_ROUTE` | Server | First-page auto code searches in a project use `/search/explore` and keep its order. Set `client` and restart the process serving search to restore client routing. For hosted HTTP set it on the gateway. For local stdio set it on the local MCP process. |
| `MCP_HTTP_REQUIRE_AUTH` | On, except on a loopback address | For a self-hosted HTTP gateway. When on, every caller must send its own API key or token. `false` lets callers without one use the gateway's own ContextStream credential. |
| `CONTEXTSTREAM_HTTP_LOCAL_FILES` | Off for HTTP connections | `allow` is a self-hosted gateway setting for access to the gateway's own filesystem. Use a local client to check your checkout. |

The hooks also read the usual connection settings. `CONTEXTSTREAM_API_KEY`,
`CONTEXTSTREAM_WORKSPACE_ID` and `CONTEXTSTREAM_PROJECT_ID` have no built-in
value. The hooks can read them from local configuration. A key and address in a
project's `.mcp.json` are used only when Git lists that file as untracked in the
checkout, or when they are the ones saved on this machine: a file that came with
a repository or an archive does not choose where your session goes.
`CONTEXTSTREAM_API_URL` defaults to `https://api.contextstream.io` when local
configuration supplies no address.

[What remote checks and verification send](docs/data-handling.md#remote-checks-and-verification).

## Benchmarks

Each benchmark runs through the production API, is registered before its results
are read, and is published with its method, confidence interval, and losses.

| Benchmark | ContextStream | Compared with |
|---|---|---|
| **LongMemEval-S**, all 500 questions | **96.8%** (484/500); 96.0% on the half held out from tuning | Above Mastra (94.87%) and supermemory (85.4%) on the same official GPT-4o judge. Level with agentmemory's self-reported 96.2%, which is inside our 95% interval |
| **LoCoMo**, all 1,540 questions | **95.7%** (1474/1540); 95.8% held out; 97.8% on the audited answer key | Above every system in the EverMemOS paper's same-judge table: EverMemOS 93.05%, Zep 85.22%, MemOS 80.76%, MemU 66.67%, Mem0 64.20% |
| **Code search**, 177 judged developer queries | **98.77%** best answer in the top 10; **100%** a useful file in the top 10 | Embedding-only search 72.84% and ripgrep 42.59% on the same queries and judgments |
| **Agent tasks**, 8 tasks × 3 trials | **23/24** passed (96%); 9/9 on tasks that need team knowledge | 14/24 (58%) and 0/9 with the repository alone |

**61 ms median server-side search time** (127 ms p95) in the October 27 production
run. End to end it was 223 ms, because the client ran in a different region from the
one serving the workspace. Your latency depends on your distance from that region.

Competitor figures are as each vendor or the EverMemOS paper published them; we did
not re-run them, and readers and judges differ across rows. The code-search baselines
come from the August 1 run on the same queries. The agent-task result uses one
repository and one agent model, so treat it as directional.
[Results, methodology, and limitations](https://contextstream.io/benchmarks).

## Data controls

**Scoped access. Traceable sources. Configurable capture.**
Indexing sends eligible source contents to ContextStream for hosted search.
Transcript saving and local Git metadata capture are on by default and can be
turned off. Review [data handling and controls](docs/data-handling.md) before
connecting sensitive projects.

Live run progress from the hooks (a run that starts when your agent takes up a
ticket, or after two minutes of work it reported nothing on, stays live while
the session works and ends with it, without the agent having to report) is off
by default. Turn it on for yourself with
`CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` in the environment your editor starts
with; [what it sends](docs/data-handling.md#live-run-progress-from-the-hooks).
For Codex, run `contextstream-mcp update-hooks` with it set and approve the
two hooks it adds with `/hooks` in Codex CLI.

<details>
<summary><strong>Other installation options and troubleshooting</strong></summary>

### npm (Node.js 20+)

```bash
npx -y @contextstream/mcp-server@latest setup
```

The npm launcher downloads the native Rust binary for your platform and verifies
its SHA-256 checksum. Pin an exact package version for production automation.

### Hosted MCP without a local process

For clients supporting Streamable HTTP and OAuth, the hosted endpoint is:

```text
https://mcp.contextstream.io/mcp?default_context_mode=fast
```

[Supported clients](docs/clients.md) lists one-line add commands for Claude
Code, Codex, Gemini CLI, Qwen Code, Copilot CLI, and Droid, and one-click
install for VS Code. Use the [MCP documentation](https://contextstream.io/docs/mcp)
for other clients and stdio alternatives. A hosted connection alone does not
sync your local checkout.

Tools the ContextStream API defines are also listed over HTTP. The hosted
server lists and calls those the API runs without a stream or an attachment.
Use a local connection for `check`.

### Preview or diagnose setup

```bash
contextstream-mcp setup --dry-run
contextstream-mcp doctor
contextstream-mcp doctor --repair
contextstream-mcp journal show   # read the most recent local journal if recording was enabled (removed after 7 days without a write)
```

### Scripted and CI setup

For automation, wrap the install in `pipefail` so it fails when the download
fails, instead of reporting success after installing nothing:

```bash
bash -o pipefail -c 'curl -fsSL https://contextstream.io/scripts/mcp.sh | bash'
```

`setup --yes` reads the key from `CONTEXTSTREAM_API_KEY` or saved credentials,
and needs `--workspace-id` when the account has more than one workspace:

```bash
export CONTEXTSTREAM_API_KEY=...   # or: printf %s "$KEY" | contextstream-mcp configure --api-key-stdin
contextstream-mcp setup --yes --editors=claude --workspace-id=<UUID> --project-path=.
```

### Package Bouncer (opt-in)

A hook for Claude Code and Cursor that checks the packages an install command names
against their public registry before the command runs. It covers npm, pnpm, yarn, bun,
npx, pip, uv, uvx, pipx, poetry and cargo, including `claude mcp add ... -- npx ...`.

- It **denies** a package the registry does not have, naming the popular package it
  looks like. An agent may have invented the name, and anyone can register it.
- It **asks** before a barely downloaded lookalike of a popular package.
- It **allows** everything else, including whenever a lookup fails or takes too long.

It skips projects and commands that use a private registry (`.npmrc`, `pip.conf`, uv or
poetry sources, `--registry`, `--index-url`). `CONTEXTSTREAM_PACKAGE_BOUNCER=off`
turns it off.

Claude Code: add this entry to `PreToolUse` in `~/.claude/settings.json`, next to the
hooks setup installed. `update-hooks` leaves it alone.

```json
{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "contextstream-mcp hook package-bouncer", "timeout": 8 }] }
```

Cursor (`~/.cursor/hooks.json`):

```json
{ "version": 1, "hooks": { "beforeShellExecution": [{ "command": "contextstream-mcp hook package-bouncer" }] } }
```

</details>

## Open source and contributing

This repository contains the MIT-licensed Rust MCP server, client, editor setup,
and release tooling. The hosted backend is separate and is not included here.
See the [architecture](docs/architecture.md), [release integrity](docs/release.md),
and [latest release](https://github.com/contextstream/mcp-server/releases/latest).

```bash
cargo build --locked -p mcp-server --bin contextstream-mcp
cargo test --locked --workspace
```

Use the pinned Rust toolchain. For contribution checks and commit sign-off, read
[CONTRIBUTING.md](CONTRIBUTING.md). Report vulnerabilities using
[SECURITY.md](SECURITY.md). See [LICENSE](LICENSE), [NOTICE](NOTICE), and
[GOVERNANCE.md](GOVERNANCE.md) for licensing, trademarks, and project governance.

---

**Let humans be human.**

[Docs](https://contextstream.io/docs/mcp) ·
[MachineStream](https://machinestream.io) ·
[Coflow](https://coflow.stream) ·
[Pricing](https://contextstream.io/pricing) ·
[Integrations](https://contextstream.io/docs/integrations) ·
[Benchmarks](https://contextstream.io/benchmarks)

### Optional deep project learning

Deep project learning starts off for new accounts. Interactive `setup` offers it
once per account (or once when terms change) and remembers if you decline; plain
`contextstream-mcp setup --yes` preserves your current choice.

```bash
contextstream-mcp configure --account-learning status   # show current consent state
contextstream-mcp configure --account-learning on       # open privacy page in browser (or print URL)
contextstream-mcp configure --account-learning off      # withdraw consent and queue deletion
```

`--deep-learning` is accepted as an alias for `--account-learning`. Only a person
can grant consent by ticking the unchecked box on the signed-in privacy page
(`https://contextstream.io/dashboard/account/privacy`); agents and API keys cannot
consent for you. Doctor and init show status only. See
[data handling and controls](docs/data-handling.md).
