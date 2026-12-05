#!/usr/bin/env python3
"""Exercise bounded installs with local stub commands, not a package registry."""

import csv
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

from subprocess_test_support import WATCHDOG_SECONDS, helper_args, load_helper, start_ready_child


HELPER = Path(__file__).with_name("retry-install.py")
ATTEMPT_TIMEOUT = 0.1
RUN_TIMEOUT = 120

STUB = """
from pathlib import Path
import subprocess
import sys
from threading import Event

attempts = Path('count')
try:
    count = int(attempts.read_text()) + 1
except (OSError, ValueError) as error:
    sys.exit(f'stub install: could not read attempt count: {error}')
# The timeout can kill this process mid-write. Replacing from the same directory
# leaves either the previous count or the complete new count, never a partial one.
pending = attempts.with_suffix('.next')
pending.write_text(str(count))
pending.replace(attempts)
mode = sys.argv[1]
stall = mode == 'stall' or (mode in ('stall-once', 'dirty') and count == 1)
if mode == 'dirty':
    partial = Path('partial')
    if stall:
        partial.mkdir()
        child = subprocess.Popen([
            sys.executable, '-c', 'from threading import Event; Event().wait()',
        ], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        Path('descendant-pid').write_text(str(child.pid))
    else:
        assert not partial.exists(), 'the previous attempt left a partial tree'
mark = Path('child-ready.next')
mark.write_text('stall' if stall else 'exit')
mark.replace('child-ready')
if stall:
    Event().wait()
if mode == 'fail-twice' and count < 3:
    sys.exit(9)
if mode == 'permanent-error':
    sys.exit(64)
"""


def run_ready_helper():
    helper = load_helper(HELPER)
    helper_args(HELPER)
    original = subprocess.Popen

    def launch(command, *args, **kwargs):
        if command[0] != sys.executable:  # Windows taskkill is not a stub.
            return original(command, *args, **kwargs)
        child, ready = start_ready_child(command, *args, popen=original, **kwargs)
        # Only hung attempts need a real deadline. Successful and failing
        # stubs exit normally without racing this test's short timeout.
        if ready == "exit":
            try:
                child.wait(timeout=WATCHDOG_SECONDS)
            except subprocess.TimeoutExpired as error:
                child.kill()
                child.wait(timeout=WATCHDOG_SECONDS)
                raise AssertionError(f"watchdog waiting for stub {child.pid} to exit") from error
        return child

    with mock.patch.object(subprocess, "Popen", side_effect=launch):
        return helper.main()


class RetryInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "count").write_text("0")

    def run_stub(self, mode, *options):
        try:
            return subprocess.run(
                [sys.executable, "-B", str(Path(__file__).resolve()), "--run-ready-helper",
                 "--label", "stub install", "--timeout", str(ATTEMPT_TIMEOUT),
                 "--delay", "0", *options, "--", sys.executable, "-c", STUB, mode],
                cwd=self.root, capture_output=True, text=True, timeout=RUN_TIMEOUT,
            )
        except subprocess.TimeoutExpired as error:
            self.fail(f"watchdog waiting for retry-install to finish {mode!r}: {error}")

    def check_attempts(self, result, count):
        self.assertEqual((self.root / "count").read_text(), str(count), result.stderr)
        self.assertEqual(result.stderr.count("; retrying"), count - 1, result.stderr)

    def test_timeout_then_success(self):
        result = self.run_stub("stall-once")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 2)
        self.assertIn(f"attempt 1/3 failed (timeout after {ATTEMPT_TIMEOUT:g}s); retrying", result.stderr)

    def test_exit_errors_then_success(self):
        result = self.run_stub("fail-twice")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 3)
        for number in (1, 2):
            self.assertIn(f"attempt {number}/3 failed (exit code 9); retrying", result.stderr)

    def test_permanent_error_is_not_retried(self):
        result = self.run_stub("permanent-error", "--no-retry-exit", "64")
        self.assertEqual(result.returncode, 64, result.stderr)
        self.check_attempts(result, 1)

    def test_always_stalling_fails_after_three_attempts(self):
        result = self.run_stub("stall")
        self.assertEqual(result.returncode, 124, result.stderr)
        self.check_attempts(result, 3)
        for number in (1, 2):
            self.assertIn(f"attempt {number}/3 failed (timeout after {ATTEMPT_TIMEOUT:g}s); retrying", result.stderr)
        self.assertIn(f"stub install failed after 3 attempts (timeout after {ATTEMPT_TIMEOUT:g}s)", result.stderr)

    def test_success_runs_once(self):
        result = self.run_stub("success")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 1)

    def test_timeout_stops_children_and_cleans_scratch(self):
        pid_file = self.root / "descendant-pid"
        try:
            result = self.run_stub("dirty", "--reset", "partial")
            pid = int(pid_file.read_text())
            deadline = time.monotonic() + WATCHDOG_SECONDS
            while process_alive(pid):
                if time.monotonic() >= deadline:
                    self.fail(f"watchdog waiting for signalled install descendant {pid} to exit")
                time.sleep(0.01)
            self.assertFalse((self.root / "partial").exists())
            self.assertEqual(result.returncode, 0, result.stderr)
            self.check_attempts(result, 2)
            self.assertIn(f"attempt 1/3 failed (timeout after {ATTEMPT_TIMEOUT:g}s); retrying", result.stderr)
        finally:
            if pid_file.exists():
                pid = int(pid_file.read_text())
                if process_alive(pid):
                    os.kill(pid, signal.SIGTERM)


def process_alive(pid):
    if os.name == "nt":
        result = subprocess.run(
            ["tasklist", "/NH", "/FO", "CSV", "/FI", f"PID eq {pid}"],
            capture_output=True, text=True, check=True, timeout=WATCHDOG_SECONDS,
        )
        return any(len(row) > 1 and row[1] == str(pid) for row in csv.reader(result.stdout.splitlines()))
    result = subprocess.run(
        ["ps", "-p", str(pid), "-o", "stat="],
        capture_output=True, text=True, timeout=WATCHDOG_SECONDS,
    )
    # A killed orphan can stay in the process table as a zombie in an image build.
    state = result.stdout.strip()
    return bool(state and not state.startswith("Z"))


if __name__ == "__main__":
    if sys.argv[1:2] == ["--run-ready-helper"]:
        sys.exit(run_ready_helper())
    unittest.main()
