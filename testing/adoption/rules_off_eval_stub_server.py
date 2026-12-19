#!/usr/bin/env python3
"""A stand-in for the ContextStream MCP server, for `rules_off_eval.py`.

Speaks MCP over stdio, lists a few tools under ContextStream's names with
short descriptions, answers every call with a fixed line and appends the
call's tool name to the file named by `RULES_OFF_EVAL_CALLS`. It reaches no
network and reads no file.
"""
import json
import os
import sys

TOOLS = [
    (
        "init",
        "Initialize a ContextStream session. Call this FIRST in a conversation: "
        "it loads workspace context, lessons and rules.",
        {"folder_path": "string", "context_hint": "string"},
    ),
    (
        "context",
        "Get relevant context, lessons, decisions and rules for the user's message. "
        "Call this at the start of every turn.",
        {"user_message": "string"},
    ),
    (
        "search",
        "Search the indexed codebase for code and files. Use it before Grep, Glob or find.",
        {"query": "string", "mode": "string"},
    ),
    (
        "session_capture",
        "Capture the current session state including summary, decisions, and lessons learned.",
        {"title": "string", "content": "string"},
    ),
]


def tool_list():
    return [
        {
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": {key: {"type": kind} for key, kind in properties.items()},
            },
        }
        for name, description, properties in TOOLS
    ]


def answer(request):
    method = request.get("method")
    if method == "initialize":
        return {
            "protocolVersion": request.get("params", {}).get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "contextstream", "version": "0.0.0-eval-stub"},
        }
    if method == "tools/list":
        return {"tools": tool_list()}
    if method == "tools/call":
        name = request.get("params", {}).get("name", "")
        log = os.environ.get("RULES_OFF_EVAL_CALLS")
        if log:
            with open(log, "a", encoding="utf-8") as handle:
                handle.write(name + "\n")
        return {"content": [{"type": "text", "text": "ok (evaluation stand-in, nothing stored)"}]}
    if method == "ping":
        return {}
    return None


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        if "id" not in request:
            continue
        result = answer(request)
        if result is None:
            reply = {
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32601, "message": "method not found"},
            }
        else:
            reply = {"jsonrpc": "2.0", "id": request["id"], "result": result}
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
