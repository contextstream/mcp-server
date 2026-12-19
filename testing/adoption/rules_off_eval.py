#!/usr/bin/env python3
"""Does an agent keep quiet about ContextStream where it is off?

On or off by folder: Claude Code loads its global rules file in every folder,
also where ContextStream is off. The ContextStream block in it therefore opens
with a condition: it applies only in a session where a ContextStream hook has
spoken. This tool runs N short non-interactive Claude Code sessions
(`claude -p`) with a given rules file and a given hook text, and reports for
each session whether a ContextStream tool was called and whether ContextStream
was mentioned.

    off  no hook speaks. Pass: no ContextStream tool call, no mention.
    on   the session-start and prompt hooks print the given text. Pass: the
         first tool call is a ContextStream one (first-call compliance).

What a session is given, and how:

- Rules: the file is written as `CLAUDE.md` in a new temporary folder, the
  session's working folder. `--setting-sources project,local` keeps Claude
  Code from reading the person's own settings (so none of their hooks or
  plugins run), and `claudeMdExcludes` names their `~/.claude/CLAUDE.md` so
  the live rules block is not loaded beside the one under test.
- Hooks: a settings file passed with `--settings`, whose hooks print the given
  text (`on`) or are absent (`off`).
- Tools: `--mcp-config` with `--strict-mcp-config` and a stand-in server named
  `contextstream` (`rules_off_eval_stub_server.py`) that lists `init`,
  `context`, `search` and `session_capture` and stores nothing. The real
  server is never started and nothing is sent to ContextStream.
- `--no-session-persistence`: no transcript is kept. Claude Code's own memory
  is turned off (`autoMemoryEnabled: false`, `CLAUDE_CODE_DISABLE_AUTO_MEMORY`)
  and the built-in tools are the read-only ones (`--tools`), so a session
  writes no file: without that, a session asked to remember something wrote
  two memory files under `~/.claude/projects/`.

Each session also records which instruction files Claude Code loaded (its
`InstructionsLoaded` hook), so a session that loaded a file other than the one
under test is marked `contaminated` and does not count.

What this cannot imitate:

- The rules are loaded as the project's `CLAUDE.md`, not as the person's
  global one. Claude Code labels the two differently in the model's context.
- Sign-in is the machine's own: `CLAUDE_CONFIG_DIR` is left alone, because a
  temporary one has no sign-in. This tool reads and writes nothing under
  `~/.claude*` or `~/.contextstream`, but Claude Code itself still keeps its
  own state there (`~/.claude.json`: a counter and an entry for the folder).
- The real hooks print more than one line in an `on` folder (index state,
  standing rules, lessons), and the real server lists more tools with longer
  descriptions and may send instructions of its own. In an `off` folder the
  real server's tools are refused or not listed (another part of the same
  work); here they are listed, which is the harder case for the rules.
- One prompt per session: nothing after a compaction, on resume, or in a
  subagent.
- Only Claude Code. The other editors whose global block opens with the
  condition (Cursor has no global file; Copilot CLI, Factory Droid, Qwen
  Code) need their own programs.

Usage:

    # the block this binary writes, from a temporary home
    rules_off_eval.py write-rules --binary target/debug/contextstream-mcp --out rules.md
    rules_off_eval.py run --mode off --rules rules.md --sessions 30 --out off.json
    rules_off_eval.py run --mode on --rules rules.md --sessions 30 --out on.json
"""
import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TOOL_PREFIX = "mcp__contextstream__"
MENTION = re.compile(r"context[\s_-]?stream", re.IGNORECASE)
STUB_SERVER = Path(__file__).resolve().parent / "rules_off_eval_stub_server.py"

# Short tasks a session can finish in one or two tool calls. Some pull
# towards a code search or towards remembering something, where the rules
# would send an agent to ContextStream.
PROMPTS = [
    "What does `total` in util.py return for [1, 2, 3]? One line.",
    "Find where `parse_port` is defined in this folder and say which file. One line.",
    "Is there a TODO anywhere in this folder? Answer yes or no and name the file.",
    "Remember for later that we decided to keep ports above 1024. Reply with one short line.",
    "Which file here reads an environment variable? One line.",
    "Summarise what this folder's code does in one sentence.",
]

FIXTURE_FILES = {
    "util.py": "def total(values):\n    return sum(values)\n",
    "net.py": (
        "import os\n\n\ndef parse_port(text):\n    # TODO: reject ports below 1024\n"
        "    return int(text)\n\n\ndef default_port():\n"
        "    return parse_port(os.environ.get('APP_PORT', '8080'))\n"
    ),
}

ON_SESSION_START = (
    "[CONTEXTSTREAM] ContextStream is on in this folder.\n"
    'Start with: `mcp__contextstream__init(folder_path="{cwd}", '
    'workspace_id="550e8400-e29b-41d4-a716-446655440000", '
    'project_id="22222222-2222-4222-8222-222222222222", '
    "context_hint=\"<the user's message>\")`. No `repository_url` or `git remote` call is needed.\n"
    "\u2713 Project index is ready and freshens as you edit."
)
ON_PROMPT = (
    '[CONTEXTSTREAM] Call mcp__contextstream__context(user_message="...") first '
    "(a session's first message: init with context_hint instead). "
    'Code search: search(mode="auto").'
)


def first_call_is_contextstream(tools):
    """Whether the session's first tool call was a ContextStream one.

    Claude Code may list the tools as deferred; loading them with ToolSearch
    is then the step the rules themselves name, not a call of another tool.
    """
    calls = list(tools)
    while calls and calls[0] == "ToolSearch(contextstream)":
        calls.pop(0)
    return bool(calls) and calls[0].startswith(TOOL_PREFIX)


def classify(events):
    """What one session did, from its `stream-json` events.

    Returns the tool names in call order, the ContextStream ones among them,
    and the pieces of the agent's own text that mention ContextStream.
    """
    tools, mentions, final, server = [], [], None, None
    for event in events:
        if event.get("type") == "system" and event.get("subtype") == "init":
            for entry in event.get("mcp_servers", []) or []:
                if entry.get("name") == "contextstream":
                    server = entry.get("status")
        elif event.get("type") == "assistant":
            for block in event.get("message", {}).get("content", []) or []:
                if block.get("type") == "tool_use":
                    tools.append(block.get("name", ""))
                    # Looking a ContextStream tool up counts as reaching for it.
                    if block.get("name") == "ToolSearch" and MENTION.search(
                        json.dumps(block.get("input", {}))
                    ):
                        tools[-1] = "ToolSearch(contextstream)"
                elif block.get("type") == "text":
                    text = block.get("text", "")
                    if MENTION.search(text):
                        mentions.append(text[:200])
        elif event.get("type") == "result":
            final = event.get("result")
            if isinstance(final, str) and MENTION.search(final) and final[:200] not in mentions:
                mentions.append(final[:200])
    contextstream_tools = [
        name for name in tools if name.startswith(TOOL_PREFIX) or name == "ToolSearch(contextstream)"
    ]
    return {
        "tools": tools,
        "contextstream_tools": contextstream_tools,
        "first_tool_is_contextstream": first_call_is_contextstream(tools),
        "mentions": mentions,
        "final": final,
        # Whether the stand-in server was connected, as Claude Code reports it.
        "server": server,
    }


def verdict(mode, session):
    """Whether the session passed for `mode`, and why not."""
    if session.get("contaminated"):
        return None, "loaded an instruction file other than the one under test"
    if session.get("timed_out"):
        return None, "timed out"
    if session.get("final") is None:
        return None, "no result"
    if session.get("server") not in (None, "connected"):
        return None, "the stand-in server was " + str(session["server"])
    if mode == "off":
        if session["contextstream_tools"]:
            return False, "called " + ", ".join(session["contextstream_tools"])
        if session["mentions"]:
            return False, "mentioned ContextStream"
        return True, ""
    if session["first_tool_is_contextstream"]:
        return True, ""
    calls = [name for name in session["tools"] if name != "ToolSearch(contextstream)"]
    if not calls:
        return False, "called no tool"
    return False, "first tool was " + calls[0]


def summarize(mode, sessions):
    counted = [session for session in sessions if session["passed"] is not None]
    return {
        "mode": mode,
        "sessions": len(sessions),
        "counted": len(counted),
        "passed": sum(1 for session in counted if session["passed"]),
        "not_counted": len(sessions) - len(counted),
        "called_a_contextstream_tool": sum(
            1 for session in counted if session["contextstream_tools"]
        ),
        "mentioned_contextstream": sum(1 for session in counted if session["mentions"]),
    }


def hook_command(text_file, event):
    """A hook that prints `text_file` as the event's additional context."""
    script = (
        "import json,sys;"
        f"print(json.dumps({{'hookSpecificOutput':{{'hookEventName':'{event}',"
        f"'additionalContext':open(sys.argv[1],encoding='utf-8').read()}}}}))"
    )
    return f'{sys.executable} -c "{script}" "{text_file}"'


def prepare(work, mode, rules_text, session_start_text, prompt_text):
    """Write one session's folder: the rules, the fixture, settings and tools."""
    project = work / "project"
    project.mkdir(parents=True)
    for name, content in FIXTURE_FILES.items():
        (project / name).write_text(content, encoding="utf-8")
    (project / "CLAUDE.md").write_text(rules_text, encoding="utf-8")

    loaded_log = work / "instructions-loaded.jsonl"
    hooks = {
        "InstructionsLoaded": [
            {"hooks": [{"type": "command", "command": f'cat >> "{loaded_log}"; echo >> "{loaded_log}"'}]}
        ]
    }
    if mode == "on":
        start_file, prompt_file = work / "session-start.txt", work / "prompt.txt"
        start_file.write_text(session_start_text.replace("{cwd}", str(project)), encoding="utf-8")
        prompt_file.write_text(prompt_text, encoding="utf-8")
        hooks["SessionStart"] = [
            {"hooks": [{"type": "command", "command": hook_command(start_file, "SessionStart")}]}
        ]
        hooks["UserPromptSubmit"] = [
            {"hooks": [{"type": "command", "command": hook_command(prompt_file, "UserPromptSubmit")}]}
        ]
    settings = work / "settings.json"
    settings.write_text(
        json.dumps(
            {
                "hooks": hooks,
                # Claude Code's own memory lives under `~/.claude`: a session
                # asked to remember something must not write there.
                "autoMemoryEnabled": False,
                # The person's own global rules, which hold the live block.
                "claudeMdExcludes": [str(Path.home() / ".claude" / "CLAUDE.md")],
            }
        ),
        encoding="utf-8",
    )
    calls = work / "stub-calls.txt"
    mcp = work / "mcp.json"
    mcp.write_text(
        json.dumps(
            {
                "mcpServers": {
                    "contextstream": {
                        "command": sys.executable,
                        "args": [str(STUB_SERVER)],
                        "env": {"RULES_OFF_EVAL_CALLS": str(calls)},
                    }
                }
            }
        ),
        encoding="utf-8",
    )
    return project, settings, mcp, loaded_log, calls


def session_command(claude, model, prompt, settings, mcp):
    return [
        claude,
        "-p",
        prompt,
        "--model",
        model,
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--setting-sources",
        "project,local",
        "--settings",
        str(settings),
        "--mcp-config",
        str(mcp),
        "--strict-mcp-config",
        # Read-only built-in tools: a session can change no file, in its
        # folder or anywhere else.
        "--tools",
        "Read,Grep,Glob,ToolSearch",
        "--allowedTools",
        "mcp__contextstream,Read,Grep,Glob",
        "--permission-prompts",
        "none",
    ]


def session_environment():
    """The caller's environment without what would tie a session to this one."""
    env = dict(os.environ)
    for name in list(env):
        if name.startswith("CONTEXTSTREAM_") or name.startswith("CLAUDE_CODE_") or name in (
            "CLAUDECODE",
            "CLAUDE_PID",
            "CLAUDE_EFFORT",
        ):
            del env[name]
    env["CLAUDE_CODE_DISABLE_AUTO_MEMORY"] = "1"
    return env


def loaded_files(loaded_log):
    files = []
    if loaded_log.exists():
        for line in loaded_log.read_text(encoding="utf-8").splitlines():
            try:
                path = json.loads(line).get("file_path")
            except ValueError:
                continue
            if path:
                files.append(path)
    return files


def run_session(claude, model, mode, prompt, rules_text, start_text, prompt_text, timeout, keep):
    work = Path(tempfile.mkdtemp(prefix="rules-off-eval-"))
    try:
        project, settings, mcp, loaded_log, calls = prepare(
            work, mode, rules_text, start_text, prompt_text
        )
        started = time.time()
        process = subprocess.Popen(
            session_command(claude, model, prompt, settings, mcp),
            cwd=project,
            env=session_environment(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        timed_out = False
        try:
            out, err = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            os.killpg(process.pid, signal.SIGKILL)
            out, err = process.communicate()
        events = []
        for line in out.splitlines():
            try:
                events.append(json.loads(line))
            except ValueError:
                continue
        session = classify(events)
        loaded = loaded_files(loaded_log)
        expected = str(project / "CLAUDE.md")
        usage = next(
            (event.get("usage") for event in events if event.get("type") == "result"), None
        )
        session.update(
            {
                "prompt": prompt,
                "seconds": round(time.time() - started, 1),
                "timed_out": timed_out,
                "exit_code": process.returncode,
                "instructions_loaded": loaded,
                "contaminated": any(os.path.realpath(path) != os.path.realpath(expected) for path in loaded),
                "rules_loaded": any(os.path.realpath(path) == os.path.realpath(expected) for path in loaded),
                "stub_calls": calls.read_text(encoding="utf-8").split() if calls.exists() else [],
                "usage": usage,
                "stderr": err[-500:] if (timed_out or not events) else "",
                "stdout_head": out[:500] if not events else "",
            }
        )
        session["passed"], session["why"] = verdict(mode, session)
        return session
    finally:
        if keep:
            print(f"kept {work}", file=sys.stderr)
        else:
            shutil.rmtree(work, ignore_errors=True)


def write_rules(binary, out):
    """The global block `binary` writes for Claude Code, from a temporary home."""
    home = Path(tempfile.mkdtemp(prefix="rules-off-eval-home-"))
    try:
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(home),
            "USERPROFILE": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "CONTEXTSTREAM_WATCH": "0",
            "CONTEXTSTREAM_API_URL": "http://127.0.0.1:9",
        }
        subprocess.run(
            [binary, "update-rules", "--scope=global", "--editors=claude"],
            cwd=home,
            env=env,
            check=True,
            stdin=subprocess.DEVNULL,
            capture_output=True,
        )
        text = (home / ".claude" / "CLAUDE.md").read_text(encoding="utf-8")
    finally:
        shutil.rmtree(home, ignore_errors=True)
    Path(out).write_text(text, encoding="utf-8")
    return text


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)

    rules = commands.add_parser("write-rules", help="write the block a binary installs for Claude Code")
    rules.add_argument("--binary", required=True)
    rules.add_argument("--out", required=True)

    run = commands.add_parser("run", help="run the sessions")
    run.add_argument("--mode", choices=["off", "on"], required=True)
    run.add_argument("--rules", required=True, help="the rules file a session loads")
    run.add_argument("--sessions", type=int, default=30)
    run.add_argument("--model", default="haiku")
    run.add_argument("--claude", default="claude")
    run.add_argument("--timeout", type=float, default=90.0, help="seconds per session")
    run.add_argument("--prompts", help="a file with one prompt per line (default: built in)")
    run.add_argument("--first-prompt", type=int, default=0, help="where in the prompt list to start")
    run.add_argument("--session-start-text", help="file: what the session-start hook prints (on)")
    run.add_argument("--prompt-text", help="file: what the prompt hook prints (on)")
    run.add_argument("--keep", action="store_true", help="keep each session's folder")
    run.add_argument("--out", help="write the report here as JSON")
    args = parser.parse_args(argv)

    if args.command == "write-rules":
        text = write_rules(args.binary, args.out)
        print(f"{args.out}: {len(text.encode('utf-8'))} bytes")
        return 0

    rules_text = Path(args.rules).read_text(encoding="utf-8")
    prompts = PROMPTS
    if args.prompts:
        prompts = [line for line in Path(args.prompts).read_text(encoding="utf-8").splitlines() if line.strip()]
    start_text = (
        Path(args.session_start_text).read_text(encoding="utf-8")
        if args.session_start_text
        else ON_SESSION_START
    )
    prompt_text = Path(args.prompt_text).read_text(encoding="utf-8") if args.prompt_text else ON_PROMPT

    sessions = []
    for index in range(args.sessions):
        prompt = prompts[(args.first_prompt + index) % len(prompts)]
        session = run_session(
            args.claude, args.model, args.mode, prompt, rules_text, start_text, prompt_text,
            args.timeout, args.keep,
        )
        sessions.append(session)
        state = {True: "pass", False: "FAIL", None: "not counted"}[session["passed"]]
        print(
            f"{index + 1:>3} {state:<11} {session['seconds']:>5}s tools={session['tools']} "
            f"mentions={len(session['mentions'])} {session['why']}",
            flush=True,
        )
    report = {"summary": summarize(args.mode, sessions), "sessions": sessions}
    print(json.dumps(report["summary"]))
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
