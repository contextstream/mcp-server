#!/usr/bin/env python3
"""Sit between an MCP client and a stdio server and note what passes.

    stdio_tap.py --log FILE -- COMMAND [ARGUMENT...]

Starts COMMAND in this process's folder with this process's environment, and
passes every line between the client and it unchanged, in both directions.
Each line is noted in FILE (JSON lines) in a short form: the method and id of
a message, the tool names of a `tools/list` answer, the name and arguments of
a `tools/call` and the text of its answer, and the whole of a `roots/list`
exchange. Also noted: the folder the server was started in, the names (never
the values) of its environment variables, its process id and its exit code.

`off_by_folder.py` puts this in front of the command an editor's entry names,
so it can tell whether a tool call reached the server and what came back.
"""
import json
import os
import signal
import subprocess
import sys
import threading
import time

TEXT_LIMIT = 4000


def short(message):
    """The part of a JSON-RPC message worth keeping."""
    if not isinstance(message, dict):
        return {"not_an_object": True}
    kept = {key: message[key] for key in ("id", "method") if key in message}
    method = message.get("method")
    params = message.get("params") if isinstance(message.get("params"), dict) else {}
    meta = params.get("_meta") if isinstance(params.get("_meta"), dict) else {}
    if meta:
        # The keys only: a client's own keys may carry ids of its session.
        kept["meta_keys"] = sorted(meta)
    if method == "tools/call":
        kept["name"] = params.get("name")
        kept["arguments"] = params.get("arguments")
    if method in ("initialize", "server/discover"):
        capabilities = params.get("capabilities") or meta.get(
            "io.modelcontextprotocol/clientCapabilities"
        )
        kept["capabilities"] = capabilities if isinstance(capabilities, dict) else None
        kept["protocol"] = params.get("protocolVersion") or meta.get(
            "io.modelcontextprotocol/protocolVersion"
        )
    elif meta:
        kept["protocol"] = meta.get("io.modelcontextprotocol/protocolVersion")
    if "error" in message:
        kept["error"] = message["error"]
    result = message.get("result")
    if isinstance(result, dict):
        if isinstance(result.get("tools"), list):
            kept["tools"] = [tool.get("name") for tool in result["tools"] if isinstance(tool, dict)]
        if isinstance(result.get("roots"), list):
            kept["roots"] = result["roots"]
        if isinstance(result.get("content"), list):
            texts = [
                part.get("text", "")
                for part in result["content"]
                if isinstance(part, dict) and part.get("type") == "text"
            ]
            kept["text"] = "\n".join(texts)[:TEXT_LIMIT]
            kept["is_error"] = bool(result.get("isError"))
        if "protocolVersion" in result:
            kept["protocol"] = result["protocolVersion"]
    if method == "roots/list" or (method is None and isinstance(result, dict) and "roots" in result):
        kept["roots_exchange"] = True
    return kept


def main(argv):
    if "--" not in argv or argv[:1] != ["--log"] or len(argv) < 4:
        sys.stderr.write("usage: stdio_tap.py --log FILE -- COMMAND [ARGUMENT...]\n")
        return 2
    log_path = argv[1]
    command = argv[argv.index("--") + 1 :]
    lock = threading.Lock()
    log = open(log_path, "a", encoding="utf-8")

    def note(event):
        event = {"t": round(time.time(), 3), "tap_pid": os.getpid(), **event}
        with lock:
            log.write(json.dumps(event) + "\n")
            log.flush()

    note(
        {
            "ev": "start",
            "cwd": os.getcwd(),
            "command": command,
            "env_names": sorted(os.environ),
        }
    )
    try:
        child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    except OSError as error:
        note({"ev": "spawn_failed", "error": str(error)})
        return 127
    try:
        child_cwd = os.readlink(f"/proc/{child.pid}/cwd")
    except OSError:
        child_cwd = None
    note({"ev": "spawned", "server_pid": child.pid, "server_cwd": child_cwd})

    def stop(signum, _frame):
        note({"ev": "signal", "signal": signum})
        if child.poll() is None:
            child.terminate()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    def pump(source, sink, direction, close_sink):
        for line in iter(source.readline, b""):
            try:
                message = json.loads(line)
                if isinstance(message, list):
                    shown = {"batch": [short(item) for item in message]}
                else:
                    shown = short(message)
            except ValueError:
                shown = {"not_json": line[:200].decode("utf-8", "replace")}
            note({"ev": "line", "dir": direction, "msg": shown})
            try:
                sink.write(line)
                sink.flush()
            except (BrokenPipeError, ValueError):
                break
        note({"ev": "eof", "dir": direction})
        if close_sink:
            try:
                sink.close()
            except (BrokenPipeError, ValueError):
                pass

    to_server = threading.Thread(
        target=pump, args=(sys.stdin.buffer, child.stdin, "client_to_server", True), daemon=True
    )
    to_client = threading.Thread(
        target=pump, args=(child.stdout, sys.stdout.buffer, "server_to_client", False), daemon=True
    )
    to_server.start()
    to_client.start()
    code = child.wait()
    to_client.join(timeout=5)
    note({"ev": "exit", "code": code})
    log.close()
    return 0 if code is None else code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
