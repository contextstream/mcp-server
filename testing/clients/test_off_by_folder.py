#!/usr/bin/env python3
"""Tests for off_by_folder.py and stdio_tap.py: what the clients send the
model, what the tap notes, what was written and what each row expects.

No client and no server is run here.
"""
import json
import os
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import off_by_folder as tool  # noqa: E402
import stdio_tap  # noqa: E402

REFUSAL = tool.OFF_FOLDER_REFUSAL


class CodexRequests(unittest.TestCase):
    def test_tools_are_read_from_the_servers_namespace_or_flat(self):
        request = {
            "tools": [
                {"type": "function", "name": "shell"},
                {
                    "type": "namespace",
                    "name": "mcp__contextstream__",
                    "tools": [{"name": "init"}, {"name": "search"}],
                },
                {"type": "namespace", "name": "mcp__github", "tools": [{"name": "init"}]},
                {"type": "function", "name": "mcp__contextstream__memory"},
            ]
        }
        self.assertEqual(tool.codex_contextstream_tools(request), ["init", "search", "memory"])
        self.assertEqual(tool.codex_contextstream_tools({"tools": [{"name": "shell"}]}), [])
        self.assertEqual(tool.codex_contextstream_tools({}), [])

    def test_the_call_names_the_tool_where_codex_offered_it(self):
        namespaced = {
            "tools": [{"name": "mcp__contextstream", "tools": [{"name": "init"}]}]
        }
        item = tool.codex_call_item(namespaced, "init", {"folder_path": "/w"})
        self.assertEqual(item["namespace"], "mcp__contextstream")
        self.assertEqual(item["name"], "init")
        self.assertEqual(json.loads(item["arguments"]), {"folder_path": "/w"})
        self.assertEqual(item["call_id"], tool.CALL_ID)
        flat = {"tools": [{"name": "mcp__contextstream__init"}]}
        item = tool.codex_call_item(flat, "init", {})
        self.assertEqual(item["name"], "mcp__contextstream__init")
        self.assertNotIn("namespace", item)
        self.assertIsNone(tool.codex_call_item(flat, "search", {}))

    def test_the_calls_output_is_read_in_any_shape(self):
        def request(output):
            return {
                "input": [
                    {"type": "message", "role": "user", "content": "hi"},
                    {"type": "function_call_output", "call_id": tool.CALL_ID, "output": output},
                ]
            }

        self.assertEqual(tool.codex_call_output(request("done")), "done")
        self.assertEqual(
            tool.codex_call_output(request([{"type": "input_text", "text": REFUSAL}])), REFUSAL
        )
        self.assertEqual(tool.codex_call_output(request({"content": "x"})), "x")
        other = {"input": [{"type": "function_call_output", "call_id": "other", "output": "x"}]}
        self.assertIsNone(tool.codex_call_output(other))
        self.assertIsNone(tool.codex_call_output({}))


SYSTEM = """You are agy.
<mcp_servers>
The servers you can call, in this form:
```
# <server name>
Eager:
<tool>
```
# github
Eager:
search_code
# contextstream
Eager:
init
search
Lazy:
memory
</mcp_servers>
Be brief."""


def gemini_request(system=SYSTEM, declared=("call_mcp_tool", "view_file"), contents=()):
    return {
        "systemInstruction": {"parts": [{"text": system}]},
        "tools": [{"functionDeclarations": [{"name": name} for name in declared]}],
        "contents": list(contents),
    }


class AgyRequests(unittest.TestCase):
    def test_the_servers_tools_are_read_from_the_system_instruction(self):
        self.assertEqual(
            tool.agy_mcp_servers(SYSTEM),
            {"github": ["search_code"], "contextstream": ["init", "search", "memory"]},
        )
        self.assertEqual(tool.agy_mcp_servers("no servers"), {})
        self.assertEqual(tool.gemini_system_text({"systemInstruction": "plain"}), "plain")

    def test_tools_are_offered_only_when_call_mcp_tool_is_declared(self):
        self.assertEqual(
            tool.agy_contextstream_tools(gemini_request()), ["init", "search", "memory"]
        )
        self.assertEqual(tool.agy_contextstream_tools(gemini_request(declared=("view_file",))), [])
        self.assertEqual(tool.gemini_declared(gemini_request()), ["call_mcp_tool", "view_file"])

    def test_the_calls_answer_or_the_hooks_denial_is_read(self):
        def answered(response):
            part = {"functionResponse": {"name": "call_mcp_tool", "response": response}}
            return gemini_request(contents=[{"role": "user", "parts": [part]}])

        self.assertEqual(tool.agy_call_output(answered({"output": "done"})), "done")
        denied = "Encountered error in tool execution: tool call denied by pre-tool hook: " + REFUSAL
        self.assertEqual(tool.agy_call_output(answered({"error": denied})), "ERROR: " + denied)
        self.assertIsNone(tool.agy_call_output(gemini_request()))


def line(direction, message):
    return {"ev": "line", "dir": direction, "msg": stdio_tap.short(message)}


class Tap(unittest.TestCase):
    def test_the_tap_keeps_names_and_the_calls_but_no_values_of_the_clients_meta(self):
        meta = {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "antigravity", "version": "1.6.0"},
            "io.modelcontextprotocol/clientCapabilities": {"roots": {"listChanged": True}},
            "client/session": "a-session-id",
        }
        kept = stdio_tap.short(
            {"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta}}
        )
        self.assertEqual(kept["protocol"], "2026-07-28")
        self.assertEqual(kept["capabilities"], {"roots": {"listChanged": True}})
        self.assertEqual(kept["meta_keys"], sorted(meta))
        self.assertNotIn("a-session-id", json.dumps(kept))
        self.assertNotIn("antigravity", json.dumps(kept))
        call = stdio_tap.short(
            {"id": 2, "method": "tools/call", "params": {"name": "init", "arguments": {"a": 1}}}
        )
        self.assertEqual((call["name"], call["arguments"]), ("init", {"a": 1}))
        answer = stdio_tap.short(
            {"id": 2, "result": {"content": [{"type": "text", "text": REFUSAL}], "isError": True}}
        )
        self.assertEqual((answer["text"], answer["is_error"]), (REFUSAL, True))
        self.assertTrue(stdio_tap.short({"id": "x", "method": "roots/list"})["roots_exchange"])
        self.assertEqual(stdio_tap.short([1]), {"not_an_object": True})

    def test_a_session_is_summed_up_from_the_taps_notes(self):
        roots = [{"uri": "file:///w/app"}]
        events = [
            {"ev": "start", "cwd": "/w/app", "env_names": ["HOME", "PATH"], "command": ["cs"]},
            {"ev": "spawned", "server_pid": 7, "server_cwd": "/w/app"},
            line(
                "client_to_server",
                {
                    "id": 1,
                    "method": "server/discover",
                    "params": {
                        "_meta": {
                            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                            "io.modelcontextprotocol/clientCapabilities": {"roots": {}},
                        }
                    },
                },
            ),
            line("client_to_server", {"id": 2, "method": "tools/list", "params": {}}),
            line("server_to_client", {"id": "contextstream-1", "method": "roots/list"}),
            line("client_to_server", {"id": "contextstream-1", "result": {"roots": roots}}),
            line("server_to_client", {"id": 2, "result": {"tools": [{"name": "init"}]}}),
            line(
                "client_to_server",
                {"id": 3, "method": "tools/call", "params": {"name": "init", "arguments": {}}},
            ),
            line(
                "server_to_client",
                {"id": 3, "result": {"content": [{"type": "text", "text": "ok"}]}},
            ),
            line("client_to_server", {"id": 4, "method": "tools/call", "params": {"name": "x"}}),
            line("server_to_client", {"id": 4, "error": {"code": -32602, "message": "bad"}}),
            {"ev": "exit", "code": 0},
        ]
        summary = tool.tap_summary(events)
        self.assertEqual(summary["servers"][0]["cwd"], "/w/app")
        self.assertEqual(summary["servers"][0]["server_cwd"], "/w/app")
        self.assertEqual(summary["servers"][0]["exit"], 0)
        self.assertEqual(summary["protocols"], ["2026-07-28"])
        self.assertEqual(summary["client_capabilities"], [{"roots": {}}])
        self.assertEqual(summary["listed"], [1])
        self.assertEqual(summary["roots_asked"], 1)
        self.assertEqual(summary["roots_answers"], [roots])
        self.assertEqual(
            [(call["name"], call["answer"], call["is_error"]) for call in summary["calls"]],
            [("init", "ok", False), ("x", 'JSON-RPC error: {"code": -32602, "message": "bad"}', True)],
        )

    def test_a_list_change_and_the_listing_after_it_are_found(self):
        def at(stamp, event):
            return dict(event, t=stamp)

        events = [
            at(1.0, line("client_to_server", {"id": 1, "method": "tools/list"})),
            at(1.1, line("server_to_client", {"id": 1, "result": {"tools": []}})),
            at(5.0, line("server_to_client", {"jsonrpc": "2.0", "method": tool.LIST_CHANGED})),
            at(5.2, line("client_to_server", {"id": 2, "method": "tools/list"})),
            at(5.3, line("server_to_client", {"id": 2, "result": {"tools": [{"name": "init"}]}})),
        ]
        summary = tool.tap_summary(events)
        self.assertEqual(summary["list_changed_at"], [5.0])
        self.assertEqual(summary["listed_at"], [1.0, 5.2])
        self.assertEqual(summary["listed"], [0, 1])
        self.assertTrue(tool.relisted_after_change(summary))
        self.assertFalse(tool.relisted_after_change(tool.tap_summary(events[:3])))
        self.assertIsNone(tool.relisted_after_change(tool.tap_summary(events[:2])))

    def test_a_listing_answered_with_an_error_is_kept(self):
        events = [
            line("client_to_server", {"id": 1, "method": "tools/list"}),
            line("server_to_client", {"id": 1, "error": {"code": -32603, "message": "no answer"}}),
        ]
        summary = tool.tap_summary(events)
        self.assertEqual(summary["list_errors"], ["no answer"])
        self.assertEqual(summary["listed"], [0])

    def test_notes_that_are_not_json_are_skipped(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "tap.jsonl"
            path.write_text('{"ev": "start"}\nnot json\n\n{"ev": "exit"}\n', encoding="utf-8")
            self.assertEqual([event["ev"] for event in tool.read_jsonl(path)], ["start", "exit"])
            self.assertEqual(tool.read_jsonl(Path(folder) / "missing.jsonl"), [])


class HostedNotes(unittest.TestCase):
    def test_a_request_is_noted_without_the_values_of_its_credentials(self):
        headers = {
            "Authorization": "Bearer cs-secret",
            "X-ContextStream-Client-Session": "0" * 32,
            "x-contextstream-active": "on",
            "MCP-Protocol-Version": "2026-07-28",
            "Mcp-Method": "tools/call",
            "Mcp-Name": "init",
        }
        body = json.dumps({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "init"}})
        answer = json.dumps({"jsonrpc": "2.0", "id": 3, "result": {"content": [], "isError": False}})
        note = tool.hosted_note(headers, body.encode(), 200, answer.encode())
        self.assertEqual(
            note,
            {
                "method": "tools/call",
                "name": "init",
                "active": "on",
                "protocol": "2026-07-28",
                "credential": True,
                "connection_id": True,
                "session_id": False,
                "status": 200,
                "is_error": False,
            },
        )
        self.assertNotIn("cs-secret", json.dumps(note))
        listed = tool.hosted_note(
            {"mcp-method": "tools/list"}, b"not json", 200, json.dumps({"result": {"tools": [{}, {}]}})
        )
        self.assertEqual((listed["method"], listed["tools"], listed["credential"]), ("tools/list", 2, False))

    def test_a_sessions_requests_are_summed_up(self):
        notes = [
            {"method": "server/discover", "active": "on", "credential": True, "connection_id": True},
            {"method": "tools/list", "active": "on", "tools": 30, "credential": True, "connection_id": True},
            {"method": "tools/call", "active": "on", "credential": True, "connection_id": True},
        ]
        summary = tool.hosted_summary(notes)
        self.assertEqual(summary["hosted_requests"], 3)
        self.assertEqual(summary["hosted_methods"], ["server/discover", "tools/list", "tools/call"])
        self.assertEqual(summary["hosted_active"], ["on"])
        self.assertEqual(summary["hosted_listed"], [30])
        self.assertTrue(summary["hosted_call"])
        self.assertEqual(summary["hosted_call_active"], ["on"])
        self.assertTrue(summary["hosted_credential"] and summary["hosted_connection_id"])
        empty = tool.hosted_summary([])
        self.assertEqual((empty["hosted_requests"], empty["hosted_call"]), (0, False))
        self.assertIsNone(empty["hosted_credential"])


class Entries(unittest.TestCase):
    def test_an_entry_is_told_by_its_form(self):
        relay = {"command": "/h/.contextstream/bin/contextstream-mcp", "args": ["relay"], "env": {}}
        self.assertEqual(tool.entry_form(relay), "relay")
        self.assertEqual(tool.entry_form({"url": "https://mcp.example/mcp"}), "hosted")
        self.assertEqual(tool.entry_form({"serverUrl": "https://mcp.example/mcp"}), "hosted")
        self.assertEqual(tool.entry_form({"command": "contextstream-mcp", "args": []}), "local")
        self.assertIsNone(tool.entry_form(None))

    def test_credentials_are_left_out_of_what_is_shown(self):
        entry = {
            "command": "cs",
            "env": {"CONTEXTSTREAM_API_KEY": "k", "CONTEXTSTREAM_MCP_HTTP_URL": "http://x"},
            "http_headers": {"Authorization": "Bearer k", "X-ContextStream-Toolset": "complete"},
        }
        shown = tool.redacted(entry)
        self.assertNotIn('"k"', json.dumps(shown))
        self.assertEqual(shown["env"]["CONTEXTSTREAM_MCP_HTTP_URL"], "http://x")
        self.assertEqual(shown["http_headers"]["X-ContextStream-Toolset"], "complete")
        self.assertEqual(shown["http_headers"]["Authorization"], "<left out>")

    def test_the_line_that_names_a_client_is_found(self):
        output = "Set.\nStart a new OpenAI Codex CLI session: ContextStream there now stays off.\nUndo: x\n"
        self.assertEqual(
            tool.new_session_lines(output),
            ["Start a new OpenAI Codex CLI session: ContextStream there now stays off."],
        )


class TurnedOn(unittest.TestCase):
    def model(self):
        # The model's choices only: no server is started.
        model = object.__new__(tool.Model)
        model.lock = __import__("threading").Lock()
        model.plan = None
        model.notes = []
        model.flipped = False
        return model

    def test_the_folder_is_turned_on_once_then_the_tool_is_called_when_offered(self):
        model = self.model()
        flips = []
        model.start_session({"tool": "init", "arguments": {}, "flip": lambda: flips.append(1)})
        none_offered = {"tools": [{"name": "shell"}]}
        first = model.responses(none_offered).decode()
        self.assertIn(tool.UNKNOWN_TOOL, first)
        self.assertEqual(flips, [1])
        offered = {"tools": [{"name": "mcp__contextstream", "tools": [{"name": "init"}]}]}
        second = model.responses(offered).decode()
        self.assertIn(tool.CALL_ID, second)
        self.assertEqual(flips, [1])
        notes = model.session_notes()
        self.assertEqual([note["contextstream_tools"] for note in notes], [[], ["init"]])
        self.assertTrue(notes[0]["flip"])

        model.start_session({"tool": "init", "arguments": {}, "flip": lambda: flips.append(2)})
        answer = model.gemini({"tools": []})
        self.assertEqual(answer["candidates"][0]["content"]["parts"][0]["functionCall"]["name"], tool.UNKNOWN_TOOL)
        self.assertEqual(flips, [1, 2])
        answer = model.gemini({"tools": []})
        self.assertEqual(answer["candidates"][0]["content"]["parts"][0], {"text": tool.MODEL_DONE})


class Written(unittest.TestCase):
    def test_what_was_added_changed_and_removed_is_found(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "kept.txt").write_text("a", encoding="utf-8")
            (root / "gone.txt").write_text("a", encoding="utf-8")
            (root / "bin").mkdir()
            before = tool.snapshot(root, skip_top=("bin",))
            (root / "kept.txt").write_text("ab", encoding="utf-8")
            (root / "gone.txt").unlink()
            (root / ".contextstream").mkdir()
            (root / ".contextstream" / "config.json").write_text("{}", encoding="utf-8")
            (root / "bin" / "ignored").write_text("x", encoding="utf-8")
            change = tool.changes(before, tool.snapshot(root, skip_top=("bin",)))
            self.assertEqual(change["added"], [".contextstream/", ".contextstream/config.json"])
            self.assertEqual(change["changed"], ["kept.txt"])
            self.assertEqual(change["removed"], ["gone.txt"])
            self.assertEqual(len(tool.written(change)), 4)
            self.assertEqual(tool.snapshot(root / "missing"), {})


def row(expect, **fields):
    session = {
        "expect": expect,
        "tools_offered": 0,
        "call_reached_server": False,
        "model_saw": None,
        "refused_by": None,
        "requests": 0,
        "written_in_folder": [],
        "written_in_named_folder": [],
    }
    session.update(fields)
    return tool.judge(session)


class Judge(unittest.TestCase):
    def test_on_wants_tools_and_a_call_that_reached_the_server(self):
        self.assertEqual(row("on", tools_offered=44, call_reached_server=True), (True, []))
        passed, problems = row("on")
        self.assertFalse(passed)
        self.assertEqual(len(problems), 2)
        passed, problems = row(
            "on", tools_offered=44, call_reached_server=True, model_saw="ERROR: " + REFUSAL
        )
        self.assertEqual(problems, ["the call was refused"])

    def test_off_wants_nothing_offered_reached_sent_or_written(self):
        self.assertEqual(row("off"), (True, []))
        passed, problems = row(
            "off",
            tools_offered=3,
            call_reached_server=True,
            requests=2,
            written_in_folder=[".contextstream/"],
        )
        self.assertFalse(passed)
        self.assertEqual(len(problems), 4)

    def test_a_call_naming_an_off_folder_is_refused_by_the_server_not_the_hook(self):
        self.assertEqual(
            row("refused", model_saw="ERROR: " + REFUSAL, refused_by="server"), (True, [])
        )
        passed, problems = row("refused", model_saw="ERROR: " + REFUSAL, refused_by="hook")
        self.assertEqual(problems, ["refused by hook, not by the server"])
        passed, problems = row("refused", model_saw="done", refused_by=None)
        self.assertEqual(len(problems), 2)

    def test_with_the_relay_an_off_session_reaches_no_hosted_server(self):
        self.assertEqual(row("off", server_kind="relay", hosted_requests=0), (True, []))
        self.assertEqual(
            row("off", server_kind="relay", written_in_contextstream_home=["agy-sessions/"])[1],
            ["files were written in ~/.contextstream"],
        )
        passed, problems = row("off", server_kind="relay", hosted_requests=2, hosted_connections=1)
        self.assertEqual(
            problems,
            ["the hosted server was sent 2 requests", "1 connections reached the hosted server"],
        )
        passed, problems = row(
            "on",
            server_kind="relay",
            tools_offered=30,
            call_reached_server=True,
            hosted_call_active=["off"],
        )
        self.assertEqual(problems, ["the call reached the hosted server marked off"])
        self.assertEqual(
            row("refused", server_kind="relay", model_saw=REFUSAL, refused_by="relay"), (True, [])
        )
        passed, problems = row(
            "refused", server_kind="relay", model_saw=REFUSAL, refused_by="server", hosted_call=True
        )
        self.assertEqual(
            problems, ["refused by server, not by the relay", "the call reached the hosted server"]
        )

    def test_an_unreachable_hosted_server_holds_nothing_up(self):
        told = {
            "server_kind": "relay",
            "server_listed": [0],
            "list_errors": ["could not reach"],
            "exit": 0,
            "seconds": 12.0,
        }
        self.assertEqual(row("unreachable", **told), (True, []))
        # A client that asked for no listing was told nothing, and needed not.
        self.assertEqual(row("unreachable", **dict(told, server_listed=[], list_errors=[])), (True, []))
        self.assertEqual(
            row("unreachable", **dict(told, exit="timeout"))[1], ["the client did not finish"]
        )
        self.assertEqual(
            row("unreachable", **dict(told, seconds=90.0, list_errors=[], tools_offered=2))[1],
            [
                "the session took 90.0 s",
                "2 ContextStream tools were offered",
                "a listing was answered without the line that names the cause",
            ],
        )

    def test_a_session_turned_on_must_be_off_before_and_told_after(self):
        good = {
            "server_kind": "relay",
            "flipped": True,
            "flip_exit": 0,
            "before_flip": {"tools_offered": 0, "hosted_requests": 0},
            "list_changed_sent": True,
        }
        self.assertEqual(row("turned on", **good), (True, []))
        # Whether the client lists the tools again is reported, not judged.
        self.assertEqual(row("turned on", **dict(good, client_relisted=False)), (True, []))
        passed, problems = row(
            "turned on",
            **dict(
                good,
                before_flip={"tools_offered": 3, "hosted_requests": 1},
                list_changed_sent=False,
            ),
        )
        self.assertEqual(len(problems), 3)
        self.assertEqual(row("turned on", server_kind="relay")[1], ["the folder was not turned on"])

    def test_a_listed_tool_in_an_off_folder_is_denied_by_the_hook(self):
        denied = "ERROR: tool call denied by pre-tool hook: " + REFUSAL
        self.assertEqual(
            row("denied", tools_offered=44, model_saw=denied, refused_by="hook"), (True, [])
        )
        passed, problems = row(
            "denied", tools_offered=44, call_reached_server=True, model_saw="done"
        )
        self.assertFalse(passed)
        self.assertEqual(len(problems), 3)
        self.assertEqual(row("maybe")[1], ["no such expectation: maybe"])


class Report(unittest.TestCase):
    def test_the_refusal_line_is_shortened_and_the_table_lines_up(self):
        self.assertEqual(tool.short_answer("ERROR: " + REFUSAL), "ERROR: <refusal line>")
        self.assertEqual(tool.short_answer(None), "-")
        self.assertEqual(len(tool.short_answer("x" * 100)), 48)
        rows = [
            {
                "client": "agy",
                "case": "off, server forced on",
                "expect": "denied",
                "server_started_in": ["home/work/app-off"],
                "tools_offered": 44,
                "call_reached_server": False,
                "refused_by": "hook",
                "model_saw": "ERROR: " + REFUSAL,
                "requests": 3,
                "written_in_folder": [],
                "passed": True,
            },
            {
                "client": "codex",
                "case": "off",
                "expect": "off",
                "server_started_in": [],
                "tools_offered": 0,
                "call_reached_server": False,
                "model_saw": None,
                "requests": 0,
                "written_in_folder": [],
                "passed": False,
            },
        ]
        rows.append(
            {
                "client": "codex",
                "case": "on",
                "expect": "on",
                "server_kind": "relay",
                "server_started_in": ["home/work/app-on"],
                "tools_offered": 30,
                "call_reached_server": True,
                "model_saw": "ok",
                "requests": 4,
                "hosted_requests": 5,
                "written_in_folder": [],
                "passed": True,
            }
        )
        lines = tool.table(rows).splitlines()
        self.assertEqual(len(lines), 5)
        self.assertIn(" hosted ", lines[4])
        self.assertEqual(lines[4][lines[0].index("hosted reqs") :].split()[0], "5")
        self.assertEqual(lines[3][lines[0].index("hosted reqs") :].split()[0], "-")
        self.assertTrue(lines[0].startswith("client"))
        self.assertIn("- (hook refused)", lines[2])
        self.assertIn("<refusal line>", lines[2])
        self.assertTrue(lines[3].endswith("FAIL"))
        self.assertEqual(lines[2].index("denied"), lines[0].index("expect"))


class Config(unittest.TestCase):
    def test_codex_config_is_written_back_as_toml_that_reads_the_same(self):
        document = {
            "model": "gpt",
            "notify": ["a", "b"],
            "features": {"hooks": True},
            "mcp_servers": {
                "contextstream": {
                    "command": "/home/x/.contextstream/bin/contextstream-mcp",
                    "args": [],
                    "startup_timeout_sec": 30,
                    "env": {"CONTEXTSTREAM_API_URL": "http://127.0.0.1:1", "odd key": "v\"q"},
                    "tools": {"init": {"approval_mode": "approve"}},
                }
            },
        }
        self.assertEqual(tomllib.loads(tool.toml_dump(document)), document)
        with self.assertRaises(ValueError):
            tool.toml_value(None)

    def test_the_api_answers_with_the_records_the_checkouts_name(self):
        workspace = tool.api_answer("GET", "/api/v1/workspaces/" + tool.WORKSPACE_ID)
        self.assertEqual((workspace["id"], workspace["name"]), (tool.WORKSPACE_ID, "Harness"))
        project_id = tool.CHECKOUTS["on"]["project_id"]
        project = tool.api_answer("GET", "/api/v1/projects/" + project_id)
        self.assertEqual(
            (project["id"], project["name"], project["workspace_id"]),
            (project_id, "app-on", tool.WORKSPACE_ID),
        )
        self.assertIn("created_at", project)
        other = "/api/v1/projects/" + "1" * 8 + "-1111-4111-8111-" + "1" * 12
        self.assertEqual(tool.api_answer("GET", other), {})
        self.assertEqual(tool.api_answer("POST", "/api/v1/projects/" + project_id), {})
        self.assertEqual(tool.api_answer("GET", "/api/v1/mcp/hosted-tools"), {})


class Environment(unittest.TestCase):
    def test_a_run_gets_the_temporary_home_and_nothing_secret(self):
        environment = tool.base_environment(Path("/w/home"), Path("/w"))
        self.assertEqual(environment["HOME"], "/w/home")
        self.assertEqual(environment["TMPDIR"], "/w/tmp")
        for name in environment:
            self.assertNotRegex(name, "TOKEN|KEY|SECRET")

    def test_a_folder_inside_a_checkout_is_found(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            (root / "repo" / ".git").mkdir(parents=True)
            (root / "repo" / "sub").mkdir()
            self.assertEqual(tool.inside_git_checkout(root / "repo" / "sub"), root / "repo")
            if not any((parent / ".git").exists() for parent in [root, *root.parents]):
                self.assertIsNone(tool.inside_git_checkout(root))


if __name__ == "__main__":
    os.environ.setdefault("PYTHONDONTWRITEBYTECODE", "1")
    unittest.main()
