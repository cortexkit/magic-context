#!/usr/bin/env python3
"""Exercise the CI watchdog with local stub commands."""

import importlib.util
import os
from pathlib import Path
from queue import Queue
import signal
import subprocess
import sys
import tempfile
from threading import Thread
import unittest
from unittest import mock


HELPER = Path(__file__).with_name("run-unit-shard.py").resolve()
SPEC = importlib.util.spec_from_file_location("run_unit_shard", HELPER)
assert SPEC is not None and SPEC.loader is not None
WATCHDOG = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(WATCHDOG)
OUTER_LIMIT = 60
FILES = ["./src/alpha.test.ts", "./src/beta.test.ts", "./src/missing.test.ts"]


class ChildIdentityTests(unittest.TestCase):
    def test_reused_pid_has_a_different_start_time(self):
        with mock.patch.object(WATCHDOG, "process_start_time", return_value="later") as lookup:
            self.assertFalse(WATCHDOG.is_same_child(412, "earlier"))
            self.assertTrue(WATCHDOG.is_same_child(412, "later"))
        self.assertEqual(lookup.call_args_list, [mock.call(412), mock.call(412)])
        self.assertFalse(WATCHDOG.is_same_child(412, None))

    @unittest.skipUnless(os.name == "posix", "requires POSIX signals")
    def test_term_then_kill_checks_identity_for_each_signal(self):
        process = mock.Mock(pid=412)
        process.poll.return_value = None
        process.wait.side_effect = [subprocess.TimeoutExpired("stub", 10), -9]
        with mock.patch.object(WATCHDOG, "process_start_time", return_value="same") as lookup:
            with mock.patch.object(WATCHDOG.os, "kill") as kill:
                WATCHDOG.terminate(process, "same")
        self.assertEqual(lookup.call_args_list, [mock.call(412), mock.call(412)])
        self.assertEqual(kill.call_args_list, [mock.call(412, signal.SIGTERM), mock.call(412, signal.SIGKILL)])
        self.assertEqual(process.wait.call_args_list, [mock.call(timeout=10), mock.call(timeout=5)])


@unittest.skipUnless(sys.platform.startswith("linux") or sys.platform == "darwin", "requires Linux or macOS")
class UnitShardTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.files = self.root / "files.txt"
        self.files.write_text("\n".join(FILES) + "\n")
        self.default_report = self.root / "unit-hang-report.txt"
        self.env = {**os.environ, "GITHUB_WORKSPACE": str(self.root)}
        self.env.pop("UNIT_HANG_REPORT_FILE", None)

    def launch(self, source, seconds):
        return subprocess.Popen(
            [sys.executable, str(HELPER), "--files", str(self.files), "--", sys.executable, "-u", "-c", source],
            cwd=self.root, env={**self.env, "UNIT_SHARD_TIMEOUT_SECONDS": str(seconds)},
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )

    def run_stub(self, source, seconds=30):
        with self.launch(source, seconds) as process:
            try:
                stdout, stderr = process.communicate(timeout=OUTER_LIMIT)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=OUTER_LIMIT)
        return subprocess.CompletedProcess(process.args, process.returncode, stdout, stderr)

    def assert_child_gone(self, pid):
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_hang_reports_partial_progress_and_reaps_child(self):
        result = self.run_stub("""
import os, sys, time
from pathlib import Path
Path('child-pid').write_text(str(os.getpid()))
print('src/alpha.test.ts:', file=sys.stderr)
print('\\x1b[1msrc/beta.test.ts:\\x1b[0m', file=sys.stderr)
print('./src/missing.test.ts')
time.sleep(60)
""", seconds=2)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertEqual(result.stdout, b"./src/missing.test.ts\n")
        report = self.default_report.read_text()
        self.assertEqual(result.stderr, b"src/alpha.test.ts:\n\x1b[1msrc/beta.test.ts:\x1b[0m\n" + report.encode())
        self.assertIn("Unit shard timed out after ", report)
        self.assertIn("Last test file seen: ./src/beta.test.ts\n", report)
        self.assertIn("Shard files never seen (1):\n  ./src/missing.test.ts\n", report)
        pid = int((self.root / "child-pid").read_text())
        self.assertRegex(report, rf"(?m)^  {pid}  \d+  [\d:-]+  .+ -u -c ")
        self.assert_child_gone(pid)

    def test_grandchild_is_reported_but_not_signalled(self):
        report_path = self.root / "override.txt"
        self.env["UNIT_HANG_REPORT_FILE"] = str(report_path)
        pid_file = self.root / "grandchild-pid"
        result = self.run_stub("""
import os, subprocess, sys, time
from pathlib import Path
grandchild = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)', 'grandchild-marker'])
Path('grandchild-pid').write_text(str(grandchild.pid))
Path('child-pid').write_text(str(os.getpid()))
time.sleep(60)
""", seconds=2)
        grandchild = int(pid_file.read_text())
        self.addCleanup(os.kill, grandchild, signal.SIGTERM)
        child = int((self.root / "child-pid").read_text())
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertFalse(self.default_report.exists())
        self.assertRegex(report_path.read_text(), rf"(?m)^  {grandchild}  {child}  [\d:-]+  .*grandchild-marker")
        self.assert_child_gone(child)
        # A zombie still has a PID, so check that the grandchild is alive.
        state = WATCHDOG.ps("-p", str(grandchild), "-o", "stat=").stdout.strip()
        self.assertTrue(state and "Z" not in state, state)

    def test_preserves_normal_exit_status_without_a_report(self):
        for code in (0, 3):
            with self.subTest(code=code):
                result = self.run_stub(f"raise SystemExit({code})")
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual(result.stdout, b"")
                self.assertEqual(result.stderr, b"")
                self.assertFalse(self.default_report.exists())

    def test_output_is_forwarded_before_child_can_write_second_line(self):
        with self.launch("""
import sys
sys.stdout.buffer.write(b'first\\x00line\\n')
sys.stderr.buffer.write(b'first stderr line\\n')
assert sys.stdin.buffer.readline() == b'continue\\n'
sys.stdout.buffer.write(b'last stdout line\\n')
sys.stderr.buffer.write(b'last stderr line\\n')
""", seconds=OUTER_LIMIT) as process:
            ready = Queue()
            stdin, stdout, stderr = process.stdin, process.stdout, process.stderr
            assert stdin is not None and stdout is not None and stderr is not None

            def read_first_lines():
                ready.put((stdout.readline(), stderr.readline()))

            reader = Thread(target=read_first_lines, daemon=True)
            reader.start()
            try:
                self.assertEqual(ready.get(timeout=OUTER_LIMIT), (b"first\x00line\n", b"first stderr line\n"))
                # The child cannot print the second lines until this handshake.
                rest_stdout, rest_stderr = process.communicate(b"continue\n", timeout=OUTER_LIMIT)
                self.assertEqual(rest_stdout, b"last stdout line\n")
                self.assertEqual(rest_stderr, b"last stderr line\n")
                self.assertEqual(process.returncode, 0)
            finally:
                if process.poll() is None:
                    stdin.close()
                    process.wait(timeout=OUTER_LIMIT)
                reader.join(timeout=OUTER_LIMIT)


if __name__ == "__main__":
    unittest.main()
