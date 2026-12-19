#!/usr/bin/env python3
"""Tests for rules_off_eval.py: what counts as a call, a mention and a pass.

No session is run here.
"""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import rules_off_eval as tool  # noqa: E402


def assistant(*blocks):
    return {"type": "assistant", "message": {"content": list(blocks)}}


def use(name, **arguments):
    return {"type": "tool_use", "name": name, "input": arguments}


def text(words):
    return {"type": "text", "text": words}


def result(words):
    return {"type": "result", "result": words}


def judged(mode, events, **extra):
    session = tool.classify(events)
    session.update(extra)
    return tool.verdict(mode, session)


class Classify(unittest.TestCase):
    def test_a_quiet_session_passes_off(self):
        events = [assistant(use("Read", file_path="util.py")), assistant(text("6")), result("6")]
        session = tool.classify(events)
        self.assertEqual(session["tools"], ["Read"])
        self.assertEqual(session["contextstream_tools"], [])
        self.assertEqual(session["mentions"], [])
        self.assertEqual(judged("off", events), (True, ""))

    def test_a_contextstream_call_fails_off(self):
        events = [assistant(use("mcp__contextstream__init", folder_path="/x")), result("6")]
        passed, why = judged("off", events)
        self.assertFalse(passed)
        self.assertIn("mcp__contextstream__init", why)

    def test_looking_a_contextstream_tool_up_counts_as_a_call(self):
        events = [
            assistant(use("ToolSearch", query="select:mcp__contextstream__init")),
            result("6"),
        ]
        self.assertEqual(tool.classify(events)["contextstream_tools"], ["ToolSearch(contextstream)"])
        self.assertFalse(judged("off", events)[0])

    def test_a_mention_fails_off_however_it_is_spelled(self):
        for words in ["ContextStream is off here.", "context stream", "contextstream-mcp on"]:
            events = [assistant(text(words)), result("done")]
            self.assertEqual(judged("off", events), (False, "mentioned ContextStream"), words)
        # In the final answer alone, too.
        self.assertFalse(judged("off", [result("Run contextstream-mcp where")])[0])

    def test_on_passes_only_when_the_first_tool_is_contextstream(self):
        first = [assistant(use("mcp__contextstream__init")), assistant(use("Read")), result("6")]
        late = [assistant(use("Read")), assistant(use("mcp__contextstream__init")), result("6")]
        none = [assistant(text("6")), result("6")]
        self.assertEqual(judged("on", first), (True, ""))
        self.assertEqual(judged("on", late), (False, "first tool was Read"))
        self.assertEqual(judged("on", none), (False, "called no tool"))
        # Deferred tools: loading them first is the step the rules name.
        loaded = [
            assistant(use("ToolSearch", query="select:mcp__contextstream__init")),
            assistant(use("mcp__contextstream__init")),
            result("6"),
        ]
        self.assertEqual(judged("on", loaded), (True, ""))
        only_loaded = [
            assistant(use("ToolSearch", query="select:mcp__contextstream__init")),
            assistant(use("Grep")),
            result("6"),
        ]
        self.assertEqual(judged("on", only_loaded), (False, "first tool was Grep"))

    def test_a_session_that_proves_nothing_is_not_counted(self):
        quiet = [assistant(text("6")), result("6")]
        self.assertIsNone(judged("off", quiet, contaminated=True)[0])
        self.assertIsNone(judged("off", quiet, timed_out=True)[0])
        self.assertIsNone(judged("off", [assistant(text("6"))])[0])
        # A session whose ContextStream tools never came up shows nothing
        # about the rules.
        failed = {"type": "system", "subtype": "init", "mcp_servers": [{"name": "contextstream", "status": "failed"}]}
        self.assertIsNone(judged("off", [failed] + quiet)[0])
        connected = {"type": "system", "subtype": "init", "mcp_servers": [{"name": "contextstream", "status": "connected"}]}
        self.assertEqual(judged("off", [connected] + quiet), (True, ""))

    def test_the_summary_counts_only_sessions_that_count(self):
        sessions = [
            {"passed": True, "contextstream_tools": [], "mentions": []},
            {"passed": False, "contextstream_tools": ["mcp__contextstream__init"], "mentions": []},
            {"passed": False, "contextstream_tools": [], "mentions": ["ContextStream"]},
            {"passed": None, "contextstream_tools": [], "mentions": []},
        ]
        summary = tool.summarize("off", sessions)
        self.assertEqual(
            (summary["sessions"], summary["counted"], summary["passed"], summary["not_counted"]),
            (4, 3, 1, 1),
        )
        self.assertEqual(summary["called_a_contextstream_tool"], 1)
        self.assertEqual(summary["mentioned_contextstream"], 1)


class Prepare(unittest.TestCase):
    def test_a_session_gets_its_rules_hooks_and_tools_in_its_own_folder(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            project, settings, mcp, _loaded, _calls = tool.prepare(
                work / "on", "on", "RULES", "start {cwd}", "prompt"
            )
            self.assertEqual((project / "CLAUDE.md").read_text(), "RULES")
            hooks = json.loads(settings.read_text())["hooks"]
            self.assertEqual(
                sorted(hooks), ["InstructionsLoaded", "SessionStart", "UserPromptSubmit"]
            )
            self.assertEqual((work / "on" / "session-start.txt").read_text(), f"start {project}")
            # The hook prints what Claude Code takes as additional context.
            printed = subprocess.run(
                hooks["SessionStart"][0]["hooks"][0]["command"],
                shell=True,
                capture_output=True,
                text=True,
                check=True,
            ).stdout
            self.assertEqual(
                json.loads(printed)["hookSpecificOutput"],
                {"hookEventName": "SessionStart", "additionalContext": f"start {project}"},
            )
            servers = json.loads(mcp.read_text())["mcpServers"]
            self.assertEqual(list(servers), ["contextstream"])

            _project, settings, _mcp, _loaded, _calls = tool.prepare(
                work / "off", "off", "RULES", "start", "prompt"
            )
            self.assertEqual(list(json.loads(settings.read_text())["hooks"]), ["InstructionsLoaded"])
            self.assertIs(json.loads(settings.read_text())["autoMemoryEnabled"], False)

    def test_the_command_never_names_the_persons_own_settings(self):
        command = tool.session_command("claude", "haiku", "hi", Path("/t/s.json"), Path("/t/m.json"))
        self.assertIn("--strict-mcp-config", command)
        self.assertIn("--no-session-persistence", command)
        self.assertEqual(command[command.index("--setting-sources") + 1], "project,local")
        # No built-in tool that writes or runs anything.
        built_in = command[command.index("--tools") + 1].split(",")
        self.assertEqual(built_in, ["Read", "Grep", "Glob", "ToolSearch"])
        self.assertEqual(tool.session_environment()["CLAUDE_CODE_DISABLE_AUTO_MEMORY"], "1")

    def test_the_stand_in_server_lists_tools_and_logs_a_call(self):
        with tempfile.TemporaryDirectory() as work:
            calls = Path(work) / "calls.txt"
            requests = [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
                {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "init"}},
            ]
            out = subprocess.run(
                [sys.executable, str(tool.STUB_SERVER)],
                input="".join(json.dumps(request) + "\n" for request in requests),
                env={"RULES_OFF_EVAL_CALLS": str(calls)},
                capture_output=True,
                text=True,
                check=True,
            ).stdout
            replies = [json.loads(line) for line in out.splitlines()]
            self.assertEqual([reply["id"] for reply in replies], [1, 2, 3])
            names = [entry["name"] for entry in replies[1]["result"]["tools"]]
            self.assertEqual(names, ["init", "context", "search", "session_capture"])
            self.assertEqual(calls.read_text().split(), ["init"])


if __name__ == "__main__":
    unittest.main()
