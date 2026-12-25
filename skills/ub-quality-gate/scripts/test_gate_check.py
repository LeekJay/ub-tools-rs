#!/usr/bin/env python3
"""Unit tests for coverage reuse between crapper and mutator in gate_check.py."""

from __future__ import annotations

import io
import json
import pathlib
import sys
import unittest
from contextlib import redirect_stdout
from unittest import mock

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import gate_check  # noqa: E402


def _ok_mutator_payload() -> dict:
    return {
        "version": 1,
        "tool": "mutator",
        "summary": {
            "baseline_failed": False,
            "executed_killed": 2,
            "executed_survived": 0,
            "executed_timeout": 0,
            "uncovered": 0,
        },
        "sites": [],
    }


class GateCheckCoverageReuseTests(unittest.TestCase):
    def _run_main_with_crapper(self, crapper_result: dict, extra_args: list[str] | None = None) -> tuple[dict, list[str]]:
        captured_cmds: list[list[str]] = []

        def fake_run_tool(cmd: list[str], cwd: pathlib.Path) -> tuple[int, dict | None, str]:
            captured_cmds.append(list(cmd))
            return 0, _ok_mutator_payload(), ""

        argv = ["--mutate-changed"] + (extra_args or [])
        stdout_buf = io.StringIO()
        with (
            mock.patch.object(gate_check, "check_bouncer", return_value={"status": "PASS"}),
            mock.patch.object(gate_check, "check_crapper", return_value=crapper_result),
            mock.patch.object(gate_check, "check_dryer", return_value={"status": "PASS"}),
            mock.patch.object(gate_check.shutil, "which", return_value="mutator"),
            mock.patch.object(gate_check, "run_tool", side_effect=fake_run_tool),
            redirect_stdout(stdout_buf),
        ):
            rc = gate_check.main(argv)
        payload = json.loads(stdout_buf.getvalue())
        self.assertEqual(len(captured_cmds), 1)
        payload["_rc"] = rc
        return payload, captured_cmds[0]

    def test_reuses_coverage_when_crapper_fresh_pass(self) -> None:
        payload, cmd = self._run_main_with_crapper({"status": "PASS", "stale_coverage": False})
        self.assertIn("--use-existing-coverage", cmd)
        self.assertTrue(payload["checks"]["mutator"]["reused_coverage"])
        self.assertEqual(payload["_rc"], 0)

    def test_reuses_coverage_when_crapper_fresh_fail(self) -> None:
        payload, cmd = self._run_main_with_crapper({"status": "FAIL", "stale_coverage": False})
        self.assertIn("--use-existing-coverage", cmd)
        self.assertTrue(payload["checks"]["mutator"]["reused_coverage"])

    def test_skips_reuse_when_crapper_stale_or_incomplete(self) -> None:
        payload, cmd = self._run_main_with_crapper({"status": "INCOMPLETE", "stale_coverage": True})
        self.assertNotIn("--use-existing-coverage", cmd)
        self.assertFalse(payload["checks"]["mutator"]["reused_coverage"])

        payload_flag, cmd_flag = self._run_main_with_crapper({"status": "PASS", "stale_coverage": True})
        self.assertNotIn("--use-existing-coverage", cmd_flag)
        self.assertFalse(payload_flag["checks"]["mutator"]["reused_coverage"])

    def test_skips_reuse_when_crapper_not_run_unless_requested(self) -> None:
        payload, cmd = self._run_main_with_crapper({"status": "NOT_RUN"})
        self.assertNotIn("--use-existing-coverage", cmd)
        self.assertFalse(payload["checks"]["mutator"]["reused_coverage"])

        payload_req, cmd_req = self._run_main_with_crapper({"status": "NOT_RUN"}, ["--reuse-coverage"])
        self.assertIn("--use-existing-coverage", cmd_req)
        self.assertTrue(payload_req["checks"]["mutator"]["reused_coverage"])

    def test_mutator_lines_path_base_no_cache_and_failure_branches(self) -> None:
        args = gate_check.parse_args(["--mutate-lines", "12,15", "--mutate-path", "src/a.py", "--no-cache"])
        cmd = gate_check._build_mutator_cmd(args, reused_coverage=False)
        self.assertEqual(cmd, ["mutator", "--json", "--no-metrics", "--lines", "12,15", "src/a.py", "--no-cache"])

        base_args = gate_check.parse_args(["--mutate-changed", "--base", "HEAD~1"])
        self.assertIn("--base", gate_check._build_mutator_cmd(base_args, reused_coverage=True))
        self.assertIn("--use-existing-coverage", gate_check._build_mutator_cmd(base_args, reused_coverage=True))

        fail_payload = {
            "version": 1,
            "tool": "mutator",
            "summary": {"baseline_failed": False, "executed_killed": 1, "executed_survived": 1, "executed_timeout": 0, "uncovered": 0},
            "sites": [{"file": "src/a.py", "line": 12, "form_id": "f", "description": "+ -> -", "outcome": "survived"}],
        }
        res = gate_check._format_mutator_result(3, fail_payload, "boom", reused_coverage=True)
        self.assertEqual(res["status"], "FAIL")
        self.assertEqual(len(res["failing_sites"]), 1)
        self.assertEqual(res["stderr"], "boom")
        self.assertFalse(gate_check._mutator_run_passed(0, None, {}))

        idle_args = gate_check.parse_args([])
        self.assertEqual(gate_check.check_mutator(pathlib.Path("."), idle_args)["status"], "NOT_RUN")
        with mock.patch.object(gate_check.shutil, "which", return_value=None):
            self.assertEqual(gate_check.check_mutator(pathlib.Path("."), base_args)["status"], "NOT_RUN")


if __name__ == "__main__":
    unittest.main()
