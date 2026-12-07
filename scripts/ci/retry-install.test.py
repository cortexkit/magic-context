#!/usr/bin/env python3
"""Exercise bounded installs with local stub commands, not a package registry."""

import csv
from contextlib import redirect_stderr
import errno
import io
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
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


class RetryCleanupTests(unittest.TestCase):
    command = ["stub-installer"]

    def setUp(self):
        self.trace = mock.Mock()

    def timeout(self, seconds):
        return subprocess.TimeoutExpired(self.command, seconds)

    def run_attempts(self, waits, *options, platform="posix", taskkill_errors=()):
        helper = load_helper(HELPER)
        children = []
        for pid, outcomes in enumerate(waits, 1):
            wait = getattr(self.trace, f"wait{pid}")
            wait.side_effect = outcomes
            children.append(SimpleNamespace(pid=pid, wait=wait))
        self.trace.launch.side_effect = children
        self.trace.taskkill.side_effect = taskkill_errors
        argv = [str(HELPER), "--label", "stub install", "--timeout", "120", *options, "--", *self.command]
        stderr = io.StringIO()
        with (
            mock.patch.object(helper, "os", SimpleNamespace(name=platform, killpg=self.trace.killpg)),
            mock.patch.multiple(subprocess, Popen=self.trace.launch, run=self.trace.taskkill),
            mock.patch.object(helper, "time", SimpleNamespace(sleep=self.trace.sleep)),
            mock.patch.object(signal, "signal"),
            mock.patch.object(sys, "argv", argv),
            redirect_stderr(stderr),
        ):
            status = helper.main()
        return status, stderr.getvalue().splitlines()

    def test_unreaped_second_attempt_still_runs_third(self):
        status, _ = self.run_attempts([[self.timeout(120), -9], [self.timeout(120), self.timeout(30)], [0]])
        self.assertEqual(self.trace.mock_calls, [
            mock.call.launch(self.command, start_new_session=True),
            mock.call.wait1(timeout=120),
            mock.call.killpg(1, signal.SIGKILL),
            mock.call.wait1(timeout=30),
            mock.call.sleep(2),
            mock.call.launch(self.command, start_new_session=True),
            mock.call.wait2(timeout=120),
            mock.call.killpg(2, signal.SIGKILL),
            mock.call.wait2(timeout=30),
            mock.call.sleep(2),
            mock.call.launch(self.command, start_new_session=True),
            mock.call.wait3(timeout=120),
        ])
        self.assertEqual(status, 0)

    def test_third_failure_after_unreaped_second_preserves_final_status_and_reason(self):
        status, lines = self.run_attempts([[9], [self.timeout(120), self.timeout(30)], [17]])
        self.assertEqual(status, 17)
        self.assertEqual(lines, [
            "retry-install: stub install: attempt 1/3 failed (exit code 9); retrying",
            "retry-install: stub install: attempt 2/3: installer child not reaped after 30s",
            "retry-install: stub install: attempt 2/3 failed (timeout after 120s); retrying",
            "retry-install: stub install failed after 3 attempts (exit code 17)",
        ])

    def test_reset_removal_error_is_reported_and_retried(self):
        self.trace.unlink.side_effect = [PermissionError(errno.EACCES, "scratch is held"), None]
        with mock.patch.object(Path, "is_dir", return_value=False), mock.patch.object(
            Path, "unlink", autospec=True, side_effect=self.trace.unlink,
        ):
            status, lines = self.run_attempts(
                [[self.timeout(120), self.timeout(30)], [9], [0]], "--reset", "partial",
            )
        self.assertEqual(status, 0)
        self.assertIn("retry-install: stub install: attempt 1/3: could not reset partial: scratch is held", lines)
        self.assertEqual(self.trace.unlink.call_args_list, [mock.call(Path("partial"), missing_ok=True)] * 2)
        self.assertEqual([call[0] for call in self.trace.mock_calls], [
            "launch", "wait1", "killpg", "wait1", "unlink", "sleep",
            "launch", "wait2", "unlink", "sleep", "launch", "wait3",
        ])

    def test_failed_or_slow_taskkill_is_reported_and_retried(self):
        status, lines = self.run_attempts(
            [[self.timeout(120)], [self.timeout(120)], [0]], platform="nt",
            taskkill_errors=[
                subprocess.CalledProcessError(1, "taskkill"), subprocess.TimeoutExpired("taskkill", 5),
            ],
        )
        self.assertEqual(status, 0)
        self.assertEqual(self.trace.launch.call_args_list, [mock.call(self.command, start_new_session=False)] * 3)
        self.assertEqual(self.trace.taskkill.call_args_list, [
            mock.call(["taskkill", "/F", "/T", "/PID", str(pid)], check=True, timeout=5, stdout=subprocess.DEVNULL)
            for pid in (1, 2)
        ])
        self.assertEqual([call[0] for call in self.trace.mock_calls], [
            "launch", "wait1", "taskkill", "sleep", "launch", "wait2", "taskkill", "sleep", "launch", "wait3",
        ])
        self.assertIn("attempt 1/3: taskkill failed", lines[0])
        self.assertIn("attempt 2/3: taskkill failed", lines[2])

    def test_wrapper_cancellation_is_not_masked_by_reap_timeout(self):
        cancellation_status = 128 + signal.SIGTERM
        with self.assertRaises(SystemExit) as canceled:
            self.run_attempts([[SystemExit(cancellation_status), self.timeout(30)]])
        self.assertEqual(canceled.exception.code, cancellation_status)
        self.assertEqual(self.trace.mock_calls, [
            mock.call.launch(self.command, start_new_session=True),
            mock.call.wait1(timeout=120),
            mock.call.killpg(1, signal.SIGKILL),
            mock.call.wait1(timeout=30),
        ])

    def test_pause_marks_timeout_and_ordinary_exit_for_retry(self):
        for waits, expected_status, expected_reason in (
            ([self.timeout(120), -9], 124, "timeout after 120s"),
            ([17], 17, "exit code 17"),
        ):
            with self.subTest(reason=expected_reason), tempfile.TemporaryDirectory() as temp:
                self.trace.reset_mock()
                reason = Path(temp) / "reason"
                status, lines = self.run_attempts([waits], "--pause-after-first", str(reason))
                self.assertEqual(status, expected_status)
                self.assertEqual(reason.read_text(), expected_reason + "\n")
                self.assertEqual(lines, [])
                self.trace.launch.assert_called_once()
                self.trace.sleep.assert_called_once_with(2)

    def test_resume_retries_ordinary_exit_and_reports_third_attempt_status(self):
        status, lines = self.run_attempts([[17], [42]], "--resume-after-first")
        self.assertEqual(status, 42)
        self.assertEqual(lines, [
            "retry-install: stub install: attempt 2/3 failed (exit code 17); retrying",
            "retry-install: stub install failed after 3 attempts (exit code 42)",
        ])
        self.assertEqual(self.trace.mock_calls, [
            mock.call.launch(self.command, start_new_session=True),
            mock.call.wait1(timeout=120),
            mock.call.sleep(2),
            mock.call.launch(self.command, start_new_session=True),
            mock.call.wait2(timeout=120),
        ])

    def test_pause_does_not_authorize_retries_on_permanent_exit_or_cancellation(self):
        with tempfile.TemporaryDirectory() as temp:
            reason = Path(temp) / "reason"
            status, lines = self.run_attempts([[64]], "--pause-after-first", str(reason), "--no-retry-exit", "64")
            self.assertEqual((status, lines), (64, []))
            self.assertFalse(reason.exists())
            self.trace.sleep.assert_not_called()

            canceled_status = 128 + signal.SIGTERM
            with self.assertRaises(SystemExit) as canceled:
                self.run_attempts([[SystemExit(canceled_status), -9]], "--pause-after-first", str(reason))
            self.assertEqual(canceled.exception.code, canceled_status)
            self.assertFalse(reason.exists())
            self.trace.sleep.assert_not_called()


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
