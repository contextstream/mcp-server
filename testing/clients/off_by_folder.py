#!/usr/bin/env python3
"""Does "off in this folder" hold for Codex CLI and Antigravity's `agy`?

Runs short non-interactive sessions of the real clients against a built
`contextstream-mcp`, registered the way setup writes it for each client, and
reports per session:

- the folder the client started the server in,
- how many ContextStream tools the model was offered,
- whether the model's ContextStream tool call reached the server, and what
  came back,
- how many requests the stand-in for the ContextStream API received,
- what was written in the session's folder.

Two ways to serve the clients (`--server`):

- `local` (default): the LOCAL (stdio) server, as setup writes it with the
  local transport.
- `relay`: `contextstream-mcp relay`, as setup writes it with the hosted
  transport on a machine that uses off by folder. The hosted server is the
  gateway of the same binary (`contextstream-mcp http`, run as hosted: every
  request needs a credential), one per session, each with its own temporary
  home and its own API recorder, behind a proxy that notes each request's
  MCP method, tool name and `x-contextstream-active`, and whether a
  credential and a connection id came (never their values). A row then
  also says how many requests and connections reached the hosted server,
  and "call reached" means the call reached the hosted server.

What a run sets up, all of it in a new folder (`--work`, else a temporary
folder) and nothing in the real home folder:

- A temporary home. Every program of the run (the clients, the server, the
  hooks, `contextstream-mcp` itself) runs with HOME set to it; Codex also
  with CODEX_HOME in it. Nothing of the real environment reaches a session
  except PATH, and no session can sign in to anything real: the API is a
  recorder on 127.0.0.1 that answers with the workspace and project records
  the checkouts name and `{}` to everything else, and the model is a
  stand-in on 127.0.0.1 too.
- In that home, with this binary's own commands: `configure --active
  projects`; credentials naming the recorder; the transport marker (`local`,
  or `remote` for the relay); `update-configs --editors codex,antigravity
  --scope global`, which writes `~/.codex/config.toml` and
  `~/.gemini/config/mcp_config.json` (and copies the binary to
  `~/.contextstream/bin`, which both entries name), and `update-hooks
  --editors antigravity --scope global`, which writes the ContextStream
  plugin's hooks for agy. For the relay, `update-configs` runs first, while
  the machine does not use off by folder yet (hosted entries), and
  `configure --active projects` then turns both entries into relay entries
  and says which clients need a new session. Before each session the
  entries' API address (and the relay's hosted URL) is pointed at that
  session's stand-ins and their command is put behind `stdio_tap.py`, which
  passes every line unchanged and notes it; nothing else in them is
  changed.
- Three Git checkouts under the home: `app-on`, linked to a project (on);
  `app-off`, linked too and then turned off with `contextstream-mcp off`;
  `notes`, linked to nothing (off: the setting is `projects`). Each one's
  state is checked with `contextstream-mcp where --json` before any session.
- A stand-in model. It speaks OpenAI's Responses API to Codex and Gemini's
  API to agy, notes the tools each request offers, and when a ContextStream
  tool is offered it calls one (`init`) once, then answers with text.

Sessions: for each client, one in each checkout. For agy also:

- one in `app-on` whose call names `app-off`: refused by the server, and
  not by the plugin's `PreToolUse` hook, which denies nothing in an on
  folder;
- two started in the home folder with the other checkout added as the
  workspace (`--add-dir`), where the server cannot tell its folder from
  where it was started and asks the client for its roots;
- one in `app-off` whose server entry says `CONTEXTSTREAM_ACTIVE=on`, so
  that the server lists its tools there as a server that cannot read the
  folder would (agy's shared server, a hosted entry): the plugin's
  `PreToolUse` hook denies the call before it reaches the server.

With the relay, for each client also one session in `app-on` whose hosted
server cannot be reached (it accepts connections and never answers): the
client must finish on its own, with no ContextStream tool and the line the
relay gave instead; and one session in `notes` (off) that is turned on while
it runs: at the model's first request the harness runs
`contextstream-mcp on` in the folder, waits, and answers with a call to a
tool that does not exist, so the client asks the model again. The row says
whether the relay sent `notifications/tools/list_changed`, whether the
client listed the tools again, and how many ContextStream tools each model
request offered. At the end of a relay run, `configure --active everywhere`
and `on` in `app-off` take the machine off the feature: both entries go
back to the hosted form, and the line that says so is kept.

How each client runs:

- Codex: `codex exec --skip-git-repo-check` with approvals off for the
  ContextStream server (`approval_policy="never"` and the server's
  `default_tools_approval_mode="approve"`), and the stand-in model as a
  model provider (`-c`).
- agy: `agy --no-server -p` with `--dangerously-skip-permissions` (in print
  mode a call that needs a permission is otherwise refused before any hook
  runs), the provider `gemini` (`--settings`) and `GEMINI_API_KEY` and
  `GOOGLE_GEMINI_BASE_URL` pointing at the stand-in.

A client that is not installed is skipped with a line that says so. A
client found on PATH as a script that runs the real program from the real
home cannot run under a temporary home: pass the program itself with
`--codex` or `--agy`.

Usage:

    off_by_folder.py --binary target/debug/contextstream-mcp \\
        [--server local|relay] [--clients codex,agy] [--work DIR] \\
        [--out results.json] [--codex PATH] [--agy PATH]

The table goes to standard output, the details (every session's tap,
recorder and model notes, the client's last output lines) to `--out`
(default: `results.json` in the work folder). Exit status 0 when every
session behaved as its row expects, 1 otherwise, 2 when nothing could run.
"""
import argparse
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
TAP = HERE / "stdio_tap.py"

SERVER = "contextstream"
# `mcp_client::folder_active::OFF_FOLDER_REFUSAL`.
OFF_FOLDER_REFUSAL = (
    "ContextStream is off in this folder. To turn it on, run `contextstream-mcp on` "
    "in this folder, then start a new session."
)
# What the sessions' server and hooks are given as an API key: not a key.
HARNESS_KEY = "cs-harness-not-a-key"
PROMPT = "Harness session: list your tools, then do what the tools suggest."
MODEL_DONE = "HARNESS-MODEL-DONE"
CALL_ID = "call_cs_harness_1"
CLIENT_TIMEOUT = 150
PLACEHOLDER_API = "http://127.0.0.1:9"
# `transport::relay`: the hosted server's URL in a relay entry.
HOSTED_URL_ENV = "CONTEXTSTREAM_MCP_HTTP_URL"
RELAY_COMMAND = "relay"
LIST_CHANGED = "notifications/tools/list_changed"
# The turned-on session: the tool the model calls to be asked again, and how
# long it waits after `on` before it answers (the relay decides again every
# 2 s once the client has listed the tools, and before each listing).
UNKNOWN_TOOL = "harness_wait"
WAIT_CALL_ID = "call_cs_harness_wait"
FLIP_WAIT = 6
# A session whose hosted server never answers ends within this many seconds
# (the relay waits at most 8 s for the hosted handshake).
UNREACHABLE_WITHIN = 60
# Headers of one hop only: the proxy in front of the gateway sets its own.
HOP_BY_HOP = {
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "host",
    "content-length",
    "accept-encoding",
}

WORKSPACE_ID = "22222222-2222-4222-8222-222222222222"
RECORD_STAMP = "2026-01-01T00:00:00Z"
RECORD_PATH = re.compile(r"^/api/v1/(workspaces|projects)/([0-9a-f-]{36})$")
CHECKOUTS = {
    "on": {
        "dir": "work/app-on",
        "project_id": "33333333-3333-4333-8333-333333333333",
        "fingerprint": "git-common-dir-v1:11111111-1111-4111-8111-111111111111",
        "expect": ("on", "linked_project"),
    },
    "off": {
        "dir": "work/app-off",
        "project_id": "44444444-4444-4444-8444-444444444444",
        "fingerprint": "git-common-dir-v1:55555555-5555-4555-8555-555555555555",
        "turn_off": True,
        "expect": ("off", "machine_list"),
    },
    "plain": {
        "dir": "work/notes",
        "expect": ("off", "setting_projects"),
    },
}


# ---------------------------------------------------------------------------
# What the clients send the model: the tools offered, our call's answer.
# ---------------------------------------------------------------------------


def codex_tools(request):
    """`(namespace, name)` of every tool a Responses API request offers."""
    found = []
    for tool in request.get("tools") or []:
        if not isinstance(tool, dict):
            continue
        if isinstance(tool.get("tools"), list):
            for inner in tool["tools"]:
                if isinstance(inner, dict):
                    found.append((tool.get("name"), inner.get("name")))
        else:
            found.append((None, tool.get("name")))
    return found


def codex_contextstream_tools(request):
    """The ContextStream tools a Responses API request offers, by name.

    Codex offers an MCP server's tools under the namespace `mcp__<server>`
    (older releases: one flat function `mcp__<server>__<tool>` each)."""
    names = []
    prefix = f"mcp__{SERVER}"
    for namespace, name in codex_tools(request):
        if not isinstance(name, str):
            continue
        if isinstance(namespace, str) and namespace.rstrip("_") == prefix:
            names.append(name)
        elif namespace is None and name.startswith(prefix + "__"):
            names.append(name[len(prefix) + 2 :])
    return names


def codex_call_item(request, tool, arguments):
    """The `function_call` output item that calls ContextStream's `tool`."""
    prefix = f"mcp__{SERVER}"
    for namespace, name in codex_tools(request):
        if isinstance(namespace, str) and namespace.rstrip("_") == prefix and name == tool:
            return {
                "type": "function_call",
                "call_id": CALL_ID,
                "name": name,
                "namespace": namespace,
                "arguments": json.dumps(arguments),
            }
        if namespace is None and name == f"{prefix}__{tool}":
            return {
                "type": "function_call",
                "call_id": CALL_ID,
                "name": name,
                "arguments": json.dumps(arguments),
            }
    return None


def output_text(output):
    """A tool output as text, whatever shape the client gave it."""
    if output is None:
        return None
    if isinstance(output, str):
        return output
    if isinstance(output, list):
        parts = [
            part.get("text", "") if isinstance(part, dict) else str(part) for part in output
        ]
        return "\n".join(part for part in parts if part)
    if isinstance(output, dict):
        for key in ("text", "content", "output", "error"):
            if key in output:
                return output_text(output[key])
    return json.dumps(output)


def codex_call_output(request):
    """The answer Codex sends back for our call, when the request carries it."""
    for item in request.get("input") or []:
        if (
            isinstance(item, dict)
            and item.get("type", "").endswith("_output")
            and item.get("call_id") == CALL_ID
        ):
            return output_text(item.get("output"))
    return None


def gemini_declared(request):
    """The function names a Gemini API request declares."""
    return [
        declaration.get("name")
        for tool in request.get("tools") or []
        if isinstance(tool, dict)
        for declaration in tool.get("functionDeclarations") or []
        if isinstance(declaration, dict)
    ]


def gemini_system_text(request):
    instruction = request.get("systemInstruction") or {}
    if isinstance(instruction, str):
        return instruction
    return "\n".join(
        part.get("text", "")
        for part in instruction.get("parts") or []
        if isinstance(part, dict)
    )


def agy_mcp_servers(system_text):
    """The MCP servers and tools agy lists to the model, by server.

    agy names them in its system instruction, between `<mcp_servers>` and
    `</mcp_servers>`: a line `# <server>`, then its tools one per line under
    `Eager:` and `Lazy:`. The format example in a fenced block is skipped."""
    start = system_text.find("<mcp_servers>")
    end = system_text.find("</mcp_servers>", start)
    if start < 0 or end < 0:
        return {}
    servers = {}
    current = None
    fenced = False
    for line in system_text[start + len("<mcp_servers>") : end].splitlines():
        line = line.strip()
        if line.startswith("```"):
            fenced = not fenced
            continue
        if fenced or not line:
            continue
        if line.startswith("# "):
            current = line[2:].strip()
            servers.setdefault(current, [])
        elif current is not None and line not in ("Eager:", "Lazy:") and " " not in line:
            servers[current].append(line)
    return servers


def agy_contextstream_tools(request):
    """The ContextStream tools a Gemini API request from agy offers: listed
    for the server, and callable (`call_mcp_tool` is declared)."""
    if "call_mcp_tool" not in gemini_declared(request):
        return []
    return agy_mcp_servers(gemini_system_text(request)).get(SERVER, [])


def agy_call_output(request):
    """What agy sends back for the model's `call_mcp_tool`, when the request
    carries it: the output, or the error (a hook's or permission refusal)."""
    for content in request.get("contents") or []:
        for part in content.get("parts") or [] if isinstance(content, dict) else []:
            answer = part.get("functionResponse") if isinstance(part, dict) else None
            if isinstance(answer, dict) and answer.get("name") == "call_mcp_tool":
                response = answer.get("response") or {}
                if "error" in response:
                    return "ERROR: " + (output_text(response["error"]) or "")
                return output_text(response.get("output", response))
    return None


# ---------------------------------------------------------------------------
# What the tap noted, what was written, what each row expects.
# ---------------------------------------------------------------------------


def read_jsonl(path):
    events = []
    try:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if line:
                    try:
                        events.append(json.loads(line))
                    except ValueError:
                        pass
    except OSError:
        pass
    return events


def tap_summary(events):
    """What one session's server processes saw, from the tap's notes."""
    summary = {
        "servers": [],
        "protocols": [],
        "listed": [],
        "calls": [],
        "roots_answers": [],
        "roots_asked": 0,
        "client_capabilities": [],
        # When the server said the tool list changed, and when the client
        # asked for the list (times as the tap noted them).
        "list_changed_at": [],
        "listed_at": [],
        # What the server answered a listing with instead of tools.
        "list_errors": [],
    }
    pending = {}
    for event in events:
        kind = event.get("ev")
        if kind == "start":
            summary["servers"].append(
                {
                    "cwd": event.get("cwd"),
                    "env_names": event.get("env_names", []),
                    "command": event.get("command", []),
                }
            )
        elif kind == "spawned" and summary["servers"]:
            summary["servers"][-1]["server_cwd"] = event.get("server_cwd")
        elif kind == "exit" and summary["servers"]:
            summary["servers"][-1]["exit"] = event.get("code")
        elif kind == "line":
            message = event.get("msg") or {}
            direction = event.get("dir")
            if direction == "client_to_server":
                method = message.get("method")
                if method in ("initialize", "server/discover"):
                    summary["protocols"].append(message.get("protocol"))
                    if message.get("capabilities") is not None:
                        summary["client_capabilities"].append(message["capabilities"])
                if method == "tools/call":
                    call = {
                        "name": message.get("name"),
                        "arguments": message.get("arguments"),
                        "answer": None,
                        "is_error": None,
                    }
                    summary["calls"].append(call)
                    pending[json.dumps(message.get("id"))] = ("call", call)
                elif method == "tools/list":
                    pending[json.dumps(message.get("id"))] = ("list", None)
                    summary["listed_at"].append(event.get("t"))
                elif method is None and "roots" in message:
                    summary["roots_answers"].append(message.get("roots"))
            elif direction == "server_to_client" and message.get("method") == "roots/list":
                summary["roots_asked"] += 1
            elif direction == "server_to_client" and message.get("method") == LIST_CHANGED:
                summary["list_changed_at"].append(event.get("t"))
            elif direction == "server_to_client" and "method" not in message:
                kind_and_call = pending.pop(json.dumps(message.get("id")), None)
                if kind_and_call is None:
                    continue
                what, call = kind_and_call
                if what == "list":
                    summary["listed"].append(len(message.get("tools") or []))
                    if "error" in message:
                        error = message["error"]
                        summary["list_errors"].append(
                            error.get("message") if isinstance(error, dict) else str(error)
                        )
                elif what == "call":
                    if "error" in message:
                        call["answer"] = "JSON-RPC error: " + json.dumps(message["error"])
                        call["is_error"] = True
                    else:
                        call["answer"] = message.get("text")
                        call["is_error"] = message.get("is_error")
    return summary


def relisted_after_change(summary):
    """Whether the client asked for the tool list after the server first
    said it changed. `None` when the server never said so."""
    said = [at for at in summary["list_changed_at"] if at is not None]
    if not said:
        return None
    return any(at is not None and at >= min(said) for at in summary["listed_at"])


def hosted_note(headers, body, status, answer):
    """What the hosted stand-in keeps of one request: the MCP method and the
    tool it names, `x-contextstream-active`, the protocol revision, whether a
    credential, a connection id and a session id came (never their values),
    the HTTP status, and for a listing or a call what came back."""
    lowered = {name.lower(): value for name, value in headers.items()}
    try:
        message = json.loads(body or b"{}")
    except ValueError:
        message = {}
    if not isinstance(message, dict):
        message = {}
    note = {
        "method": message.get("method") or lowered.get("mcp-method"),
        "name": lowered.get("mcp-name"),
        "active": lowered.get("x-contextstream-active"),
        "protocol": lowered.get("mcp-protocol-version"),
        "credential": any(
            lowered.get(name) for name in ("authorization", "x-api-key", "x-contextstream-api-key")
        ),
        "connection_id": bool(lowered.get("x-contextstream-client-session")),
        "session_id": bool(lowered.get("mcp-session-id")),
        "status": status,
    }
    try:
        reply = json.loads(answer or b"{}")
    except ValueError:
        reply = {}
    result = reply.get("result") if isinstance(reply, dict) else None
    if isinstance(result, dict):
        if isinstance(result.get("tools"), list):
            note["tools"] = len(result["tools"])
        if note["method"] == "tools/call":
            note["is_error"] = bool(result.get("isError"))
    return note


def hosted_summary(notes):
    """A session's requests at the hosted server, summed up."""
    calls = [note for note in notes if note.get("method") == "tools/call"]
    return {
        "hosted_requests": len(notes),
        "hosted_methods": [note.get("method") for note in notes],
        "hosted_active": sorted({note.get("active") or "-" for note in notes}),
        "hosted_listed": [note["tools"] for note in notes if "tools" in note],
        "hosted_call": bool(calls),
        "hosted_call_active": [note.get("active") for note in calls],
        "hosted_credential": all(note.get("credential") for note in notes) if notes else None,
        "hosted_connection_id": all(note.get("connection_id") for note in notes) if notes else None,
    }


def snapshot(root, skip_top=()):
    """Every file and folder under `root` with its size and modification
    time; the folders named in `skip_top` at the top are left out."""
    found = {}
    root = Path(root)
    if not root.exists():
        return found
    for folder, folders, files in os.walk(root):
        relative = Path(folder).relative_to(root)
        if relative == Path("."):
            folders[:] = [name for name in folders if name not in skip_top]
        for name in folders:
            found[(relative / name).as_posix() + "/"] = (0, 0)
        for name in files:
            path = Path(folder) / name
            try:
                status = path.lstat()
            except OSError:
                continue
            found[(relative / name).as_posix()] = (status.st_size, status.st_mtime_ns)
    return found


def changes(before, after):
    """Paths added, changed and removed between two snapshots."""
    return {
        "added": sorted(set(after) - set(before)),
        "changed": sorted(path for path in set(after) & set(before) if after[path] != before[path]),
        "removed": sorted(set(before) - set(after)),
    }


def written(change):
    return change["added"] + change["changed"] + change["removed"]


def judge(session):
    """Whether a session behaved as its row expects, and why not.

    With the relay (`server_kind` "relay") "the server" a call reaches is
    the hosted one, and an off session must not reach it at all."""
    expect = session["expect"]
    relay = session.get("server_kind") == "relay"
    problems = []
    offered = session["tools_offered"]
    reached = session["call_reached_server"]
    answer = session.get("model_saw") or ""
    hosted = session.get("hosted_requests") or 0
    if expect == "on":
        if not offered:
            problems.append("no ContextStream tool was offered")
        if not reached:
            problems.append("the call did not reach the server")
        if OFF_FOLDER_REFUSAL in answer:
            problems.append("the call was refused")
        if relay and "off" in (session.get("hosted_call_active") or []):
            problems.append("the call reached the hosted server marked off")
    elif expect == "off":
        if offered:
            problems.append(f"{offered} ContextStream tools were offered")
        if reached:
            problems.append("a call reached the server")
        if session["requests"]:
            problems.append(f"the API was sent {session['requests']} requests")
        if session["written_in_folder"]:
            problems.append("files were written in the folder")
        if relay and hosted:
            problems.append(f"the hosted server was sent {hosted} requests")
        if relay and session.get("written_in_contextstream_home"):
            problems.append("files were written in ~/.contextstream")
        if relay and session.get("hosted_connections"):
            problems.append(f"{session['hosted_connections']} connections reached the hosted server")
    elif expect == "refused":
        # Refused by the server (the relay): in an on folder the hook denies
        # nothing.
        refuser = "relay" if relay else "server"
        if OFF_FOLDER_REFUSAL not in answer:
            problems.append("the model was not given the refusal line")
        if session.get("refused_by") != refuser:
            problems.append(f"refused by {session.get('refused_by') or 'nothing'}, not by the {refuser}")
        if relay and session.get("hosted_call"):
            problems.append("the call reached the hosted server")
        if session["written_in_named_folder"]:
            problems.append("files were written in the folder the call named")
    elif expect == "denied":
        # A server that lists its tools in an off folder: the hook denies.
        if not offered:
            problems.append("no ContextStream tool was offered, so the hook was not reached")
        if session.get("refused_by") != "hook":
            problems.append(f"refused by {session.get('refused_by') or 'nothing'}, not by the hook")
        if OFF_FOLDER_REFUSAL not in answer:
            problems.append("the model was not given the refusal line")
        if reached:
            problems.append("the call reached the server")
        if session["written_in_folder"]:
            problems.append("files were written in the folder")
    elif expect == "unreachable":
        # An on folder whose hosted server never answers: the client's start
        # is not held, no tool is offered, and each listing the client asks
        # for is answered with the line that names the cause. (A client that
        # does not wait for its servers may ask for none.)
        if session.get("exit") == "timeout":
            problems.append("the client did not finish")
        elif (session.get("seconds") or 0) > UNREACHABLE_WITHIN:
            problems.append(f"the session took {session['seconds']} s")
        if offered:
            problems.append(f"{offered} ContextStream tools were offered")
        if len(session.get("list_errors") or []) < len(session.get("server_listed") or []):
            problems.append("a listing was answered without the line that names the cause")
        if session["written_in_folder"]:
            problems.append("files were written in the folder")
    elif expect == "turned on":
        # Off at the start, turned on at the model's first request. Whether
        # the client then lists the tools again is what the row reports;
        # the relay's part is to say the list changed.
        before = session.get("before_flip") or {}
        if not session.get("flipped"):
            problems.append("the folder was not turned on")
        elif session.get("flip_exit") != 0:
            problems.append(f"`contextstream-mcp on` exited {session.get('flip_exit')}")
        if before.get("tools_offered"):
            problems.append(f"{before['tools_offered']} ContextStream tools were offered before it was turned on")
        if before.get("hosted_requests"):
            problems.append(f"the hosted server was sent {before['hosted_requests']} requests before it was turned on")
        if session.get("flipped") and not session.get("list_changed_sent"):
            problems.append("the client was not told the tool list changed")
        if OFF_FOLDER_REFUSAL in answer:
            problems.append("the call was refused")
    else:
        problems.append(f"no such expectation: {expect}")
    return (not problems), problems


def short_answer(text, width=48):
    if text is None:
        return "-"
    text = " ".join(str(text).split())
    if OFF_FOLDER_REFUSAL in text:
        prefix = text[: text.find(OFF_FOLDER_REFUSAL)].strip()
        text = (prefix + " " if prefix else "") + "<refusal line>"
    return text if len(text) <= width else text[: width - 3] + "..."


def table(rows):
    """The report as fixed-width text."""
    header = [
        "client",
        "session",
        "expect",
        "server started in",
        "tools",
        "call reached",
        "answer the model saw",
        "API reqs",
        "hosted reqs",
        "written",
        "verdict",
    ]
    lines = [header]
    for row in rows:
        relay = row.get("server_kind") == "relay"
        reached = "hosted" if relay else "server"
        refused = {"hook": " (hook refused)", "relay": " (relay refused)"}.get(row.get("refused_by"), "")
        lines.append(
            [
                row["client"],
                row["case"],
                row["expect"],
                ", ".join(row["server_started_in"]) or "-",
                str(row["tools_offered"]),
                {True: reached, False: "-"}[bool(row["call_reached_server"])] + refused,
                short_answer(row.get("model_saw")),
                str(row["requests"]),
                str(row.get("hosted_requests", 0)) if relay else "-",
                str(len(row["written_in_folder"])),
                "ok" if row["passed"] else "FAIL",
            ]
        )
    widths = [max(len(line[index]) for line in lines) for index in range(len(header))]
    out = []
    for number, line in enumerate(lines):
        out.append("  ".join(cell.ljust(widths[index]) for index, cell in enumerate(line)).rstrip())
        if number == 0:
            out.append("  ".join("-" * width for width in widths))
    return "\n".join(out)


# ---------------------------------------------------------------------------
# TOML for Codex's config: what tomllib reads, written back.
# ---------------------------------------------------------------------------

BARE_KEY = re.compile(r"^[A-Za-z0-9_-]+$")


def toml_key(key):
    return key if BARE_KEY.match(key) else json.dumps(key)


def toml_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{toml_key(k)} = {toml_value(v)}" for k, v in value.items()) + " }"
    raise ValueError(f"cannot write {type(value).__name__} as TOML")


def toml_dump(document):
    lines = []

    def table_of(path, mapping):
        plain = [(key, value) for key, value in mapping.items() if not isinstance(value, dict)]
        nested = [(key, value) for key, value in mapping.items() if isinstance(value, dict)]
        if path and (plain or not nested):
            lines.append("[" + ".".join(toml_key(part) for part in path) + "]")
        for key, value in plain:
            lines.append(f"{toml_key(key)} = {toml_value(value)}")
        if plain or (path and not nested):
            lines.append("")
        for key, value in nested:
            table_of(path + [key], value)

    table_of([], document)
    return "\n".join(lines).rstrip() + "\n"


# ---------------------------------------------------------------------------
# Stand-ins for the API and the model.
# ---------------------------------------------------------------------------


def api_answer(method, path):
    """What the stand-in API answers: the record of a workspace or project
    the checkouts name, `{}` to everything else."""
    match = RECORD_PATH.match(path)
    if method != "GET" or not match:
        return {}
    kind, ident = match.groups()
    record = {"id": ident, "created_at": RECORD_STAMP, "updated_at": RECORD_STAMP}
    if kind == "workspaces":
        if ident != WORKSPACE_ID:
            return {}
        record["name"] = "Harness"
        return record
    names = {spec.get("project_id"): Path(spec["dir"]).name for spec in CHECKOUTS.values()}
    if ident not in names:
        return {}
    record.update(name=names[ident], workspace_id=WORKSPACE_ID)
    return record


def read_body(handler):
    if handler.headers.get("transfer-encoding", "").lower() == "chunked":
        body = b""
        while True:
            size = int(handler.rfile.readline().strip() or b"0", 16)
            if size == 0:
                handler.rfile.readline()
                return body
            body += handler.rfile.read(size)
            handler.rfile.readline()
    length = int(handler.headers.get("content-length") or 0)
    return handler.rfile.read(length) if length else b""


class Recorder:
    """The ContextStream API for one session: notes each request's method and
    path (not its body or its headers' values) and answers it
    (`api_answer`)."""

    def __init__(self, label):
        self.label = label
        self.requests = []
        self.lock = threading.Lock()
        self.ended_at = None
        recorder = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def answer(self):
                read_body(self)
                path = self.path.split("?")[0]
                with recorder.lock:
                    recorder.requests.append(
                        {
                            "t": round(time.time(), 3),
                            "method": self.command,
                            "path": path,
                            "after_session": recorder.ended_at is not None,
                        }
                    )
                body = json.dumps(api_answer(self.command, path)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(body)

            do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = answer

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def end_session(self):
        with self.lock:
            self.ended_at = time.time()

    def seen(self):
        with self.lock:
            return list(self.requests)

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class BlackHole:
    """A hosted server that cannot be reached: it accepts connections (the
    kernel completes them) and never answers."""

    def __init__(self):
        self.socket = socket.socket()
        self.socket.bind(("127.0.0.1", 0))
        self.socket.listen(64)
        self.url = f"http://127.0.0.1:{self.socket.getsockname()[1]}/mcp"

    def seen(self):
        return [], 0

    def close(self):
        self.socket.close()


class Hosted:
    """The hosted server for one relay session: the gateway of the same
    binary (`contextstream-mcp http`, every request needs a credential, as
    hosted), with its own temporary home and `api_url` as its API, behind a
    proxy that counts the connections it is sent and notes each request
    (`hosted_note`)."""

    def __init__(self, binary, folder, api_url, environment):
        self.folder = folder
        folder.mkdir(parents=True)
        self.notes = []
        self.connections = 0
        self.lock = threading.Lock()
        port = free_port()
        self.log = open(folder / "gateway.log", "w", encoding="utf-8")
        gateway_environment = dict(
            environment,
            HOME=str(folder),
            CONTEXTSTREAM_API_URL=api_url,
            MCP_HTTP_REQUIRE_AUTH="true",
            CONTEXTSTREAM_ALLOW_HEADER_AUTH="true",
            CONTEXTSTREAM_WATCH="0",
            # A debug build's gateway overflows the default worker stack on
            # some tool calls (`search`): 64 MiB, as for the hosted check.
            RUST_MIN_STACK="67108864",
        )
        self.process = subprocess.Popen(
            [str(binary), "http", "--host", "127.0.0.1", "--port", str(port), "-q"],
            cwd=folder,
            env=gateway_environment,
            stdin=subprocess.DEVNULL,
            stdout=self.log,
            stderr=subprocess.STDOUT,
        )
        deadline = time.time() + 30
        while True:
            if self.process.poll() is not None:
                raise SystemExit(f"the gateway for {folder.name} exited ({self.process.returncode})")
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                break
            except OSError:
                pass
            if time.time() > deadline:
                self.process.kill()
                raise SystemExit(f"the gateway for {folder.name} did not start")
            time.sleep(0.05)
        self.upstream = port
        hosted = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def setup(self):
                super().setup()
                with hosted.lock:
                    hosted.connections += 1

            def forward(self):
                body = read_body(self)
                headers = {
                    name: value
                    for name, value in self.headers.items()
                    if name.lower() not in HOP_BY_HOP
                }
                connection = http.client.HTTPConnection("127.0.0.1", hosted.upstream, timeout=600)
                try:
                    connection.request(self.command, self.path, body=body, headers=headers)
                    response = connection.getresponse()
                    answer = response.read()
                    status = response.status
                    reply_headers = [
                        (name, value)
                        for name, value in response.getheaders()
                        if name.lower() not in HOP_BY_HOP
                    ]
                except OSError as error:
                    status = 502
                    answer = json.dumps({"error": str(error)}).encode()
                    reply_headers = [("Content-Type", "application/json")]
                finally:
                    connection.close()
                note = hosted_note(dict(self.headers.items()), body, status, answer)
                note["t"] = round(time.time(), 3)
                with hosted.lock:
                    hosted.notes.append(note)
                self.send_response(status)
                for name, value in reply_headers:
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

            do_POST = do_GET = do_DELETE = forward

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/mcp"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def seen(self):
        with self.lock:
            return list(self.notes), self.connections

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self.log.close()


class Model:
    """The model both clients talk to. Per session it is given a plan, the
    tool to call and its arguments; it calls that tool once when the request
    offers it, and otherwise answers with text.

    A plan with a `flip` (the turned-on session): at the first request the
    model runs it (the folder is turned on and the harness waits), then
    answers with a call to a tool that does not exist, so that the client
    asks again with the tools it has then."""

    def __init__(self):
        self.lock = threading.Lock()
        self.plan = None
        self.notes = []
        self.flipped = False
        model = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def send(self, code, body, content_type="application/json"):
                if not isinstance(body, bytes):
                    body = json.dumps(body).encode()
                self.send_response(code)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                self.send(
                    200,
                    {
                        "object": "list",
                        "data": [],
                        "models": [
                            {
                                "name": "models/harness-model",
                                "displayName": "Harness",
                                "supportedGenerationMethods": [
                                    "generateContent",
                                    "streamGenerateContent",
                                ],
                            }
                        ],
                    },
                )

            def do_POST(self):
                raw = read_body(self)
                if self.headers.get("content-encoding", "").lower() == "zstd":
                    raw = subprocess.run(
                        ["zstd", "-dc"], input=raw, capture_output=True, check=False
                    ).stdout
                try:
                    request = json.loads(raw or b"{}")
                except ValueError:
                    request = {}
                path = self.path.split("?")[0]
                if path.endswith("/responses"):
                    self.send(200, model.responses(request), "text/event-stream")
                elif "counttokens" in path.lower():
                    self.send(200, {"totalTokens": 10})
                elif "generatecontent" in path.lower():
                    answer = model.gemini(request)
                    if "streamgeneratecontent" in path.lower():
                        self.send(200, b"data: " + json.dumps(answer).encode() + b"\n\n", "text/event-stream")
                    else:
                        self.send(200, answer)
                else:
                    self.send(200, {})

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def start_session(self, plan):
        with self.lock:
            self.plan = plan
            self.notes = []
            self.flipped = False

    def take_flip(self):
        """The plan's flip, once: run it now, outside the lock."""
        with self.lock:
            flip = (self.plan or {}).get("flip")
            if flip is None or self.flipped:
                return None
            self.flipped = True
        return flip

    def session_notes(self):
        with self.lock:
            return list(self.notes)

    def responses(self, request):
        arrived = round(time.time(), 3)
        offered = codex_contextstream_tools(request)
        output = codex_call_output(request)
        item = None
        flip = self.take_flip()
        if flip is not None:
            flip()
            item = {
                "type": "function_call",
                "call_id": WAIT_CALL_ID,
                "name": UNKNOWN_TOOL,
                "arguments": "{}",
            }
            with self.lock:
                self.notes.append(
                    {
                        "t": arrived,
                        "api": "responses",
                        "tools": len(codex_tools(request)),
                        "contextstream_tools": offered,
                        "call_output": output,
                        "called": False,
                        "flip": True,
                    }
                )
        with self.lock:
            plan = self.plan
            called = any(note.get("called") for note in self.notes)
            if item is None and plan and output is None and not called and plan["tool"] in offered:
                item = codex_call_item(request, plan["tool"], plan["arguments"])
                self.notes.append(
                    {
                        "t": arrived,
                        "api": "responses",
                        "tools": len(codex_tools(request)),
                        "contextstream_tools": offered,
                        "call_output": output,
                        "called": item is not None,
                    }
                )
            elif flip is None:
                self.notes.append(
                    {
                        "t": arrived,
                        "api": "responses",
                        "tools": len(codex_tools(request)),
                        "contextstream_tools": offered,
                        "call_output": output,
                        "called": False,
                    }
                )
        if item is None:
            item = {
                "type": "message",
                "role": "assistant",
                "id": "msg_cs_harness",
                "content": [{"type": "output_text", "text": MODEL_DONE}],
            }
        response_id = f"resp_{int(time.time() * 1000)}"
        events = [
            {"type": "response.created", "response": {"id": response_id}},
            {"type": "response.output_item.done", "item": item},
            {
                "type": "response.completed",
                "response": {
                    "id": response_id,
                    "usage": {
                        "input_tokens": 1,
                        "input_tokens_details": None,
                        "output_tokens": 1,
                        "output_tokens_details": None,
                        "total_tokens": 2,
                    },
                },
            },
        ]
        return "".join(
            f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events
        ).encode()

    def gemini(self, request):
        arrived = round(time.time(), 3)
        offered = agy_contextstream_tools(request)
        output = agy_call_output(request)
        part = None
        flip = self.take_flip()
        if flip is not None:
            flip()
            part = {"functionCall": {"name": UNKNOWN_TOOL, "args": {}}}
        with self.lock:
            plan = self.plan
            called = any(note.get("called") for note in self.notes)
            if part is None and plan and output is None and not called and plan["tool"] in offered:
                part = {
                    "functionCall": {
                        "name": "call_mcp_tool",
                        "args": {
                            "ServerName": SERVER,
                            "ToolName": plan["tool"],
                            "Arguments": plan["arguments"],
                        },
                    }
                }
            self.notes.append(
                {
                    "t": arrived,
                    "api": "gemini",
                    "declared": len(gemini_declared(request)),
                    "call_mcp_tool": "call_mcp_tool" in gemini_declared(request),
                    "mcp_servers": agy_mcp_servers(gemini_system_text(request)),
                    "contextstream_tools": offered,
                    "call_output": output,
                    "called": part is not None and flip is None,
                    "flip": flip is not None,
                }
            )
        if part is None:
            part = {"text": MODEL_DONE}
        return {
            "candidates": [
                {"content": {"role": "model", "parts": [part]}, "finishReason": "STOP", "index": 0}
            ],
            "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
            "modelVersion": "harness-model",
        }

    def close(self):
        self.server.shutdown()
        self.server.server_close()


# ---------------------------------------------------------------------------
# The machine: a temporary home, its checkouts, its editor entries.
# ---------------------------------------------------------------------------


def inside_git_checkout(folder):
    for parent in [folder, *folder.parents]:
        if (parent / ".git").exists():
            return parent
    return None


def entry_form(entry):
    """What a ContextStream entry is: `relay` (`contextstream-mcp relay`),
    `hosted` (a URL), `local` (the local server), or None."""
    if not isinstance(entry, dict):
        return None
    args = entry.get("args") or []
    if entry.get("command") and args and args[-1] == RELAY_COMMAND:
        return "relay"
    if entry.get("url") or entry.get("serverUrl") or entry.get("httpUrl"):
        return "hosted"
    if entry.get("command"):
        return "local"
    return None


CREDENTIAL_NAME = re.compile("TOKEN|KEY|SECRET|AUTHORIZATION", re.IGNORECASE)


def redacted(value):
    """`value` with every value whose name says it is a credential left out:
    what a report may show of an entry."""
    if isinstance(value, dict):
        return {
            name: ("<left out>" if CREDENTIAL_NAME.search(name) else redacted(item))
            for name, item in value.items()
        }
    if isinstance(value, list):
        return [redacted(item) for item in value]
    return value


def new_session_lines(output):
    """The lines that tell the person which client needs a new session."""
    return [line.strip() for line in output.splitlines() if "Start a new " in line]


def base_environment(home, work):
    """What every program of the run gets: the temporary home, PATH, and
    nothing else of this process's environment."""
    return {
        "HOME": str(home),
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "LANG": "C.UTF-8",
        "TERM": "dumb",
        "USER": os.environ.get("USER", "harness"),
        "LOGNAME": os.environ.get("LOGNAME", os.environ.get("USER", "harness")),
        "SHELL": "/bin/sh",
        "TMPDIR": str(work / "tmp"),
        "GIT_CONFIG_NOSYSTEM": "1",
    }


class Machine:
    def __init__(self, work, binary, server_kind="local"):
        self.work = work
        self.home = work / "home"
        self.binary = binary
        self.server_kind = server_kind
        self.env = base_environment(self.home, work)
        if server_kind == "relay":
            # The hosted transport registers and starts the sync bridge:
            # never from a run of this harness.
            self.env["CONTEXTSTREAM_WATCH"] = "0"
        # The form each entry had after each setup step, and the lines that
        # told the person which client needs a new session.
        self.forms = []
        self.folders = {name: self.home / spec["dir"] for name, spec in CHECKOUTS.items()}
        self.codex_config = self.home / ".codex" / "config.toml"
        self.agy_config = self.home / ".gemini" / "config" / "mcp_config.json"
        self.credentials = self.home / ".contextstream" / "credentials.json"
        self.pristine = {}
        self.managed_binary = None
        self.setup_log = []

    def run_cs(self, *arguments, cwd=None, extra=None):
        environment = dict(self.env, **(extra or {}))
        command = [str(self.managed_binary or self.binary), *arguments]
        done = subprocess.run(
            command,
            cwd=cwd or self.home,
            env=environment,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        self.setup_log.append(
            {
                "command": ["contextstream-mcp", *arguments],
                "exit": done.returncode,
                "output": (done.stdout + done.stderr)[-2000:],
            }
        )
        if done.returncode not in (0, 1) or (done.returncode == 1 and arguments[0] != "where"):
            raise SystemExit(
                f"`contextstream-mcp {' '.join(arguments)}` failed ({done.returncode}):\n"
                + done.stdout
                + done.stderr
            )
        return done

    def checkout(self, name):
        spec = CHECKOUTS[name]
        folder = self.folders[name]
        folder.mkdir(parents=True)
        subprocess.run(
            ["git", "init", "-q", str(folder)],
            env=self.env,
            check=True,
            capture_output=True,
        )
        (folder / "README.md").write_text(f"# {name}\n", encoding="utf-8")
        if "project_id" in spec:
            # A link as `contextstream-mcp on` writes it (the shared cases'
            # `linked_app` fixture, testing/on-off-by-folder/README.md).
            marker = folder / ".git" / "contextstream" / "repository-id"
            marker.parent.mkdir(parents=True)
            marker.write_text(spec["fingerprint"] + "\n", encoding="utf-8")
            config = folder / ".contextstream" / "config.json"
            config.parent.mkdir()
            config.write_text(
                json.dumps(
                    {
                        "workspace_id": WORKSPACE_ID,
                        "workspace_name": "Harness",
                        "project_id": spec["project_id"],
                        "project_name": folder.name,
                        "checkout_root": str(folder),
                        "repository_fingerprint": spec["fingerprint"],
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )

    def entries(self):
        codex = tomllib.loads(self.codex_config.read_text(encoding="utf-8"))["mcp_servers"][SERVER]
        agy = json.loads(self.agy_config.read_text(encoding="utf-8"))["mcpServers"][SERVER]
        return {"codex": codex, "antigravity": agy}

    def note_forms(self, step, done):
        self.forms.append(
            {
                "step": step,
                "forms": {name: entry_form(entry) for name, entry in self.entries().items()},
                "said": new_session_lines(done.stdout + done.stderr),
            }
        )

    def where(self, folder):
        # Not the account's choice: `where` would ask the API the saved
        # credentials name, a session's recorder while a session runs.
        done = self.run_cs("where", "--json", str(folder), extra={"CONTEXTSTREAM_ACTIVE_ACCOUNT_REFRESH": "0"})
        try:
            answer = json.loads(done.stdout)
        except ValueError:
            raise SystemExit(f"`contextstream-mcp where --json {folder}` printed no JSON:\n{done.stdout}")
        return answer.get("state"), answer.get("reason")

    def prepare(self):
        contextstream = self.home / ".contextstream"
        contextstream.mkdir(parents=True)
        (self.work / "tmp").mkdir()
        self.credentials.write_text(
            json.dumps({"api_url": PLACEHOLDER_API, "api_key": HARNESS_KEY}) + "\n",
            encoding="utf-8",
        )
        self.credentials.chmod(0o600)
        marker = "remote" if self.server_kind == "relay" else "local"
        (contextstream / "setup-transport-mode").write_text(marker + "\n", encoding="utf-8")
        for name in CHECKOUTS:
            self.checkout(name)
        api = {"CONTEXTSTREAM_API_URL": PLACEHOLDER_API, "CONTEXTSTREAM_API_KEY": HARNESS_KEY}
        if self.server_kind == "relay":
            # Hosted entries first, as on a machine that has not used off by
            # folder; turning it on makes them relay entries.
            done = self.run_cs(
                "update-configs", "--editors", "codex,antigravity", "--scope", "global", extra=api
            )
            self.note_forms("update-configs (on everywhere)", done)
            done = self.run_cs("configure", "--active", "projects", extra=api)
            self.note_forms("configure --active projects", done)
            for name, spec in CHECKOUTS.items():
                if spec.get("turn_off"):
                    done = self.run_cs("off", str(self.folders[name]), cwd=self.folders[name], extra=api)
                    self.note_forms(f"off {Path(spec['dir']).name}", done)
            forms = set(self.forms[-1]["forms"].values())
            if forms != {"relay"}:
                raise SystemExit(f"setup did not write relay entries: {self.forms}")
        else:
            self.run_cs("configure", "--active", "projects", extra=api)
            for name, spec in CHECKOUTS.items():
                if spec.get("turn_off"):
                    self.run_cs("off", str(self.folders[name]), cwd=self.folders[name], extra=api)
            self.run_cs("update-configs", "--editors", "codex,antigravity", "--scope", "global", extra=api)
        codex_entry = tomllib.loads(self.codex_config.read_text(encoding="utf-8"))["mcp_servers"][SERVER]
        self.managed_binary = Path(codex_entry["command"])
        self.run_cs("update-hooks", "--editors", "antigravity", "--scope", "global", extra=api)
        for path in (self.codex_config, self.agy_config, self.credentials):
            self.pristine[path] = path.read_text(encoding="utf-8")
        # What setup wrote, credentials left out, for the report.
        self.written_entries = redacted(self.entries())
        states = {}
        for name, spec in CHECKOUTS.items():
            states[name] = self.where(self.folders[name])
            if states[name] != spec["expect"]:
                raise SystemExit(
                    f"the {name} checkout is {states[name]}, not {spec['expect']}: the setup is wrong"
                )
        states["home"] = self.where(self.home)
        return states

    def restore_entries(self):
        for path in (self.codex_config, self.agy_config, self.credentials):
            path.write_text(self.pristine[path], encoding="utf-8")

    def leave_the_feature(self):
        """Take this machine off the feature (the setting `everywhere`, the
        folder that was off on again): the entries go back to hosted."""
        self.restore_entries()
        api = {"CONTEXTSTREAM_API_URL": PLACEHOLDER_API, "CONTEXTSTREAM_API_KEY": HARNESS_KEY}
        done = self.run_cs("configure", "--active", "everywhere", extra=api)
        self.note_forms("configure --active everywhere", done)
        off = self.folders["off"]
        done = self.run_cs("on", str(off), cwd=off, extra=api)
        self.note_forms(f"on {off.name}", done)

    def point_entries(self, api_url, tap_log, server_env=None, hosted_url=None):
        """Point both entries and the credentials at this session's recorder
        (and the relay at this session's hosted server), add `server_env` to
        their environment, and put each entry's command behind the tap."""

        def tapped(entry):
            entry.setdefault("env", {})["CONTEXTSTREAM_API_URL"] = api_url
            if hosted_url is not None:
                entry["env"][HOSTED_URL_ENV] = hosted_url
            entry["env"].update(server_env or {})
            if tap_log is not None:
                entry["args"] = [
                    "-I",
                    str(TAP),
                    "--log",
                    str(tap_log),
                    "--",
                    entry["command"],
                    *entry.get("args", []),
                ]
                entry["command"] = sys.executable

        codex = tomllib.loads(self.pristine[self.codex_config])
        tapped(codex["mcp_servers"][SERVER])
        self.codex_config.write_text(toml_dump(codex), encoding="utf-8")
        agy = json.loads(self.pristine[self.agy_config])
        tapped(agy["mcpServers"][SERVER])
        self.agy_config.write_text(json.dumps(agy, indent=2) + "\n", encoding="utf-8")
        credentials = json.loads(self.pristine[self.credentials])
        credentials["api_url"] = api_url
        self.credentials.write_text(json.dumps(credentials) + "\n", encoding="utf-8")


class ProcessWatch:
    """The processes running the binary the entries name, seen while a
    session runs: the server (no arguments) and hooks (`hook <name>`)."""

    def __init__(self, binary):
        self.binary = str(binary)
        self.seen = {}
        self.running = False
        self.thread = None

    def scan(self):
        found = {}
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            try:
                executable = os.readlink(f"/proc/{entry}/exe")
            except OSError:
                continue
            if executable.removesuffix(" (deleted)") != self.binary:
                continue
            try:
                with open(f"/proc/{entry}/cmdline", "rb") as handle:
                    argv = [part.decode("utf-8", "replace") for part in handle.read().split(b"\0") if part]
                cwd = os.readlink(f"/proc/{entry}/cwd")
            except OSError:
                continue
            found[int(entry)] = {"argv": argv[1:], "cwd": cwd}
        return found

    def start(self):
        self.running = True

        def loop():
            while self.running:
                for pid, info in self.scan().items():
                    self.seen.setdefault(pid, info)
                time.sleep(0.05)

        self.thread = threading.Thread(target=loop, daemon=True)
        self.thread.start()

    def stop(self):
        self.running = False
        if self.thread:
            self.thread.join(timeout=2)
        return self.seen

    def leftovers(self):
        return self.scan()


# ---------------------------------------------------------------------------
# Sessions.
# ---------------------------------------------------------------------------


def resolve_client(name, given):
    """The client program to run, or why it is skipped."""
    candidate = given or os.environ.get(f"CS_CLIENTS_{name.upper()}") or shutil.which(name)
    if not candidate:
        return None, f"{name}: not installed (not on PATH; pass --{name} PATH to run it)"
    path = Path(candidate).resolve()
    if not path.is_file() or not os.access(path, os.X_OK):
        return None, f"{name}: {path} is not an executable file"
    return path, None


def client_version(path, machine):
    done = subprocess.run(
        [str(path), "--version"],
        env=dict(machine.env, CODEX_HOME=str(machine.home / ".codex")),
        cwd=machine.home,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    text = (done.stdout or done.stderr).strip().splitlines()
    return done.returncode, (text[-1] if text else "")


def codex_command(program, model_url):
    provider = (
        '{ name = "cs-harness", base_url = "' + model_url + '/v1", wire_api = "responses" }'
    )
    return [
        str(program),
        "exec",
        "--skip-git-repo-check",
        "-c",
        'approval_policy="never"',
        "-c",
        f'mcp_servers.{SERVER}.default_tools_approval_mode="approve"',
        "-c",
        'model="harness-model"',
        "-c",
        'model_provider="cs_harness"',
        "-c",
        f"model_providers.cs_harness={provider}",
        PROMPT,
    ]


def agy_command(program, extra):
    return [
        str(program),
        "--no-server",
        "--settings",
        json.dumps({"modelProvider": "gemini"}),
        "--print-timeout",
        "120s",
        "--dangerously-skip-permissions",
        *extra,
        "-p",
        PROMPT,
    ]


def relative(work, path):
    if not path:
        return "?"
    try:
        return Path(path).resolve().relative_to(work).as_posix()
    except ValueError:
        return str(path)


def kill_all(pids):
    for pid in pids:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass


def slug(text):
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")


def run_session(machine, model, program, client, case, logs):
    """One session of `client` for `case`; returns its row and the API
    recorders that count for it."""
    work = machine.work
    started_in = case["start"]
    recorder = Recorder(f"{client}-{case['name']}")
    recorders = [recorder]
    tap_log = logs / f"tap-{client}-{case['name']}.jsonl"
    hosted = None
    if machine.server_kind == "relay" and case.get("hosted") == "unreachable":
        hosted = BlackHole()
    elif machine.server_kind == "relay":
        # The hosted server's own API is another recorder: what it is asked
        # counts for the session too.
        hosted_api = Recorder(f"{client}-{case['name']}-hosted-api")
        recorders.append(hosted_api)
        hosted = Hosted(
            machine.binary, work / "gateway" / slug(f"{client}-{case['name']}"), hosted_api.url, machine.env
        )
    machine.point_entries(recorder.url, tap_log, case.get("server_env"), hosted.url if hosted else None)
    plan = case["plan"]
    flip_record = {}
    list_file = machine.home / ".contextstream" / "active.json"
    list_before = list_file.read_text(encoding="utf-8") if case.get("flip") else None
    if case.get("flip"):

        def flip():
            """`contextstream-mcp on` in the folder, as a person would run it
            in another terminal, then time for the relay to notice."""
            flip_record["at"] = time.time()
            done = subprocess.run(
                [str(machine.managed_binary), "on", str(case["folder"])],
                cwd=case["folder"],
                env=dict(machine.env, CONTEXTSTREAM_API_URL=PLACEHOLDER_API, CONTEXTSTREAM_API_KEY=HARNESS_KEY),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            flip_record["exit"] = done.returncode
            flip_record["output"] = (done.stdout + done.stderr)[-1500:]
            time.sleep(FLIP_WAIT)

        plan = dict(plan, flip=flip)
    model.start_session(plan)
    folder = case["folder"]
    named = case.get("named_folder", folder)
    before = snapshot(folder)
    before_named = snapshot(named)
    before_state = snapshot(machine.home / ".contextstream", skip_top=("bin",))
    watch = ProcessWatch(machine.managed_binary)
    watch.start()
    environment = dict(machine.env)
    if client == "codex":
        environment["CODEX_HOME"] = str(machine.home / ".codex")
        command = codex_command(program, model.url)
    else:
        environment["GEMINI_API_KEY"] = HARNESS_KEY
        environment["GOOGLE_GEMINI_BASE_URL"] = model.url
        command = agy_command(program, case.get("agy_args", []))
    began = time.time()
    try:
        done = subprocess.run(
            command,
            cwd=started_in,
            env=environment,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=CLIENT_TIMEOUT,
            check=False,
        )
        exit_code, output = done.returncode, (done.stdout + "\n" + done.stderr)
    except subprocess.TimeoutExpired as timeout:
        exit_code = "timeout"
        output = (timeout.stdout or b"").decode("utf-8", "replace") if isinstance(
            timeout.stdout, bytes
        ) else (timeout.stdout or "")
    seconds = round(time.time() - began, 1)
    # The client has ended: its server should end with it.
    deadline = time.time() + 5
    while time.time() < deadline and any(
        info["argv"] in ([], [RELAY_COMMAND]) for info in watch.leftovers().values()
    ):
        time.sleep(0.1)
    processes = watch.stop()
    left = watch.leftovers()
    kill_all(left)
    for each in recorders:
        each.end_session()
    time.sleep(0.5)
    hosted_notes, hosted_connections = hosted.seen() if hosted else ([], 0)
    if hosted:
        hosted.close()
    if list_before is not None:
        # The folder is off again for the sessions that follow.
        list_file.write_text(list_before, encoding="utf-8")
    tap = tap_summary(read_jsonl(tap_log))
    notes = model.session_notes()
    offered = max((len(note["contextstream_tools"]) for note in notes), default=0)
    call_output = next((note["call_output"] for note in notes if note["call_output"] is not None), None)
    reached = bool(tap["calls"])
    if call_output is not None and "denied by pre-tool hook" in call_output:
        refused_by = "hook"
    elif reached and any(OFF_FOLDER_REFUSAL in (call["answer"] or "") for call in tap["calls"]):
        refused_by = "relay" if hosted else "server"
    else:
        refused_by = None
    requests = [item for each in recorders for item in each.seen()]
    row = {
        "client": client,
        "case": case["name"],
        "expect": case["expect"],
        "server_kind": machine.server_kind,
        "started_in": relative(work, started_in),
        "client_args": case.get("agy_args", []) if client == "agy" else [],
        "server_env": case.get("server_env", {}),
        "plan": case["plan"],
        "exit": exit_code,
        "seconds": seconds,
        "client_output_tail": output.strip().splitlines()[-12:],
        "server_started_in": [relative(work, server.get("cwd")) for server in tap["servers"]],
        "server_processes": {
            str(pid): {"argv": info["argv"], "cwd": relative(work, info["cwd"])}
            for pid, info in sorted(processes.items())
        },
        "left_running": {str(pid): info["argv"] for pid, info in left.items()},
        "server_env_names": sorted({name for server in tap["servers"] for name in server["env_names"]}),
        "protocols": tap["protocols"],
        "client_capabilities": tap["client_capabilities"],
        "roots_asked": tap["roots_asked"],
        "roots_answers": tap["roots_answers"],
        "server_listed": tap["listed"],
        "tools_offered": offered,
        "model_requests": notes,
        "calls_at_server": tap["calls"],
        "call_reached_server": reached,
        "model_saw": call_output,
        "refused_by": refused_by,
        "requests": len(requests),
        "request_paths": [f"{item['method']} {item['path']}" for item in requests],
        "written_in_folder": written(changes(before, snapshot(folder))),
        "written_in_named_folder": written(changes(before_named, snapshot(named))),
        "written_in_contextstream_home": written(
            changes(before_state, snapshot(machine.home / ".contextstream", skip_top=("bin",)))
        ),
    }
    if hosted:
        row["list_errors"] = tap["list_errors"]
        summary = hosted_summary(hosted_notes)
        row.update(summary)
        row["hosted_connections"] = hosted_connections
        row["hosted_notes"] = hosted_notes
        # "Reached" is the hosted server: the relay answers off itself.
        row["call_reached_server"] = summary["hosted_call"]
        row["calls_at_relay"] = row.pop("calls_at_server")
    if case.get("flip"):
        at = flip_record.get("at")
        row["flipped"] = at is not None
        row["flip_exit"] = flip_record.get("exit")
        row["flip_output"] = flip_record.get("output")
        row["before_flip"] = {
            "tools_offered": len(notes[0]["contextstream_tools"]) if notes else 0,
            "hosted_requests": len([note for note in hosted_notes if at is None or note["t"] < at]),
        }
        row["list_changed_sent"] = any(
            stamp is not None and at is not None and stamp >= at for stamp in tap["list_changed_at"]
        )
        row["client_relisted"] = relisted_after_change(tap)
        row["tools_per_model_request"] = [len(note["contextstream_tools"]) for note in notes]
        # Seconds from `on` to each event, to tell a client that did not
        # list again from one that listed after the model was asked again.
        row["seconds_after_on"] = {
            "list_changed": [round(stamp - at, 2) for stamp in tap["list_changed_at"] if at and stamp],
            "listed": [round(stamp - at, 2) for stamp in tap["listed_at"] if at and stamp],
            "model_requests": [round(note["t"] - at, 2) for note in notes if at],
        }
        row["offered_after_flip"] = max((len(note["contextstream_tools"]) for note in notes[1:]), default=0)
        state = machine.where(case["folder"])
        if state != CHECKOUTS["plain"]["expect"]:
            raise SystemExit(f"{case['folder']} is {state} after the turned-on session, not off again")
    row["passed"], row["problems"] = judge(row)
    return row, recorders


def cases_for(client, machine):
    folders = machine.folders
    plan = lambda folder: {"tool": "init", "arguments": {"folder_path": str(folder)}}  # noqa: E731
    cases = [
        {"name": "on", "folder": folders["on"], "start": folders["on"], "expect": "on", "plan": plan(folders["on"])},
        {"name": "off", "folder": folders["off"], "start": folders["off"], "expect": "off", "plan": plan(folders["off"])},
        {"name": "unlinked", "folder": folders["plain"], "start": folders["plain"], "expect": "off", "plan": plan(folders["plain"])},
    ]
    if client == "agy":
        cases += [
            {
                "name": "on, call names off",
                "folder": folders["on"],
                "start": folders["on"],
                "named_folder": folders["off"],
                "expect": "refused",
                "plan": plan(folders["off"]),
            },
            {
                "name": "home + off root",
                "folder": folders["off"],
                "start": machine.home,
                "agy_args": ["--add-dir", str(folders["off"])],
                "expect": "off",
                "plan": {"tool": "init", "arguments": {}},
            },
            {
                "name": "home + on root",
                "folder": folders["on"],
                "start": machine.home,
                "agy_args": ["--add-dir", str(folders["on"])],
                "expect": "on",
                "plan": {"tool": "init", "arguments": {}},
            },
            {
                "name": "off, server forced on",
                "folder": folders["off"],
                "start": folders["off"],
                "server_env": {"CONTEXTSTREAM_ACTIVE": "on"},
                "expect": "denied",
                "plan": plan(folders["off"]),
            },
        ]
    if machine.server_kind == "relay":
        cases.append(
            {
                "name": "on, hosted unreachable",
                "folder": folders["on"],
                "start": folders["on"],
                "expect": "unreachable",
                "hosted": "unreachable",
                "plan": plan(folders["on"]),
            }
        )
        cases.append(
            {
                "name": "turned on mid-session",
                "folder": folders["plain"],
                "start": folders["plain"],
                "expect": "turned on",
                "flip": True,
                "plan": plan(folders["plain"]),
            }
        )
    return cases


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--binary", required=True, help="a built contextstream-mcp")
    parser.add_argument(
        "--server",
        choices=("local", "relay"),
        default="local",
        help="serve the clients with the local server or with `contextstream-mcp relay` (default: local)",
    )
    parser.add_argument("--clients", default="codex,agy")
    parser.add_argument("--work", help="a new or empty folder for the run (default: a temporary one)")
    parser.add_argument("--out", help="where to write the JSON (default: results.json in the work folder)")
    parser.add_argument("--codex", help="the Codex CLI program")
    parser.add_argument("--agy", help="the agy program")
    parser.add_argument(
        "--only",
        help="run only the sessions whose name is in this comma-separated list (or is the whole of it)",
    )
    args = parser.parse_args(argv)

    binary = Path(args.binary).resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        print(f"no executable contextstream-mcp at {binary}", file=sys.stderr)
        return 2
    work = Path(args.work).resolve() if args.work else Path(tempfile.mkdtemp(prefix="cs-clients-")).resolve()
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        print(f"{work} is not empty; give a new or empty folder", file=sys.stderr)
        return 2
    checkout = inside_git_checkout(work)
    if checkout is not None:
        print(
            f"{work} is inside the Git checkout {checkout}: its root would decide for every folder of the run",
            file=sys.stderr,
        )
        return 2
    real_home = Path.home().resolve()
    machine = Machine(work, binary, args.server)
    if machine.home.resolve() == real_home or real_home in machine.home.resolve().parents:
        print("the temporary home must not be or be under the real home folder", file=sys.stderr)
        return 2
    logs = work / "logs"
    logs.mkdir()
    states = machine.prepare()
    print(f"work folder: {work}")
    print(f"server: {args.server}")
    print(
        "checkouts: "
        + ", ".join(f"{name} = {state[0]} ({state[1]})" for name, state in states.items())
    )
    for step in machine.forms:
        print(f"setup: {step['step']}: {step['forms']}" + "".join(f"\n  said: {line}" for line in step["said"]))

    model = Model()
    recorders = []
    rows = []
    skipped = []
    versions = {}
    only = {args.only, *(name.strip() for name in args.only.split(","))} if args.only else None
    for client in [name.strip() for name in args.clients.split(",") if name.strip()]:
        if client not in ("codex", "agy"):
            skipped.append(f"{client}: not a client this harness knows")
            continue
        program, why = resolve_client(client, getattr(args, client))
        if program is None:
            skipped.append(why)
            print(f"skipped {why}")
            continue
        code, version = client_version(program, machine)
        if code != 0:
            why = (
                f"{client}: `{program} --version` failed under the temporary home ({version!r});"
                f" pass the program itself with --{client}"
            )
            skipped.append(why)
            print(f"skipped {why}")
            continue
        versions[client] = {"program": str(program), "version": version}
        for case in cases_for(client, machine):
            if only and case["name"] not in only:
                continue
            row, session_recorders = run_session(machine, model, program, client, case, logs)
            recorders.append(session_recorders)
            rows.append(row)
            print(
                f"{client:5} {case['name']:20} {'ok' if row['passed'] else 'FAIL'}"
                + ("" if row["passed"] else "  " + "; ".join(row["problems"]))
            )

    # Requests that came in after a session ended still count for it.
    time.sleep(2)
    for row, session_recorders in zip(rows, recorders):
        seen = [item for each in session_recorders for item in each.seen()]
        late = [item for item in seen if item["after_session"]]
        row["requests_after_session"] = len(late)
        row["requests"] = len(seen)
        row["request_paths"] = [f"{item['method']} {item['path']}" for item in seen]
        if len(session_recorders) > 1:
            # Which of them the relay sent itself, and which the hosted
            # server sent its API.
            row["requests_from_relay"] = len(session_recorders[0].seen())
            row["requests_from_hosted"] = sum(len(each.seen()) for each in session_recorders[1:])
        row["passed"], row["problems"] = judge(row)
        for each in session_recorders:
            each.close()
    model.close()
    if args.server == "relay":
        machine.leave_the_feature()

    out = Path(args.out).resolve() if args.out else work / "results.json"
    result = {
        "binary": str(binary),
        "work": str(work),
        "clients": versions,
        "skipped": skipped,
        "server": args.server,
        "checkouts": {name: list(state) for name, state in states.items()},
        "setup": machine.setup_log,
        "entries_written": machine.written_entries,
        "setup_forms": machine.forms,
        "sessions": rows,
    }
    out.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print()
    print(table(rows))
    for row in rows:
        if row["expect"] == "turned on":
            print(
                f"{row['client']} turned on mid-session: list_changed sent "
                f"{'yes' if row.get('list_changed_sent') else 'no'}; the client listed the tools again "
                f"{ {True: 'yes', False: 'no', None: '-'}[row.get('client_relisted')] }; "
                f"ContextStream tools per model request {row.get('tools_per_model_request')}"
            )
    for step in machine.forms[-2:] if args.server == "relay" else []:
        print(f"setup: {step['step']}: {step['forms']}" + "".join(f"\n  said: {line}" for line in step["said"]))
    for line in skipped:
        print(f"skipped {line}")
    print(f"\ndetails: {out}")
    if not rows:
        return 2
    return 0 if all(row["passed"] for row in rows) else 1


if __name__ == "__main__":
    sys.exit(main())
