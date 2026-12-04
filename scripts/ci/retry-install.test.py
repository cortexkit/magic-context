#!/usr/bin/env python3
"""Exercise bounded installs with local stub commands, not a package registry."""

from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest


HELPER = Path(__file__).with_name("retry-install.py")
# Allow about a second of slow interpreter startup, with margin for the stub
# to do its work. A runner that stalls longer can still hit the real timeout.
ATTEMPT_TIMEOUT = 2
ORPHAN_DELAY = 2 * ATTEMPT_TIMEOUT
ORPHAN_CHECK_WAIT = ORPHAN_DELAY + ATTEMPT_TIMEOUT
MAX_RETRY_DURATION = 10 * ATTEMPT_TIMEOUT
RUN_TIMEOUT = MAX_RETRY_DURATION + 2 * ATTEMPT_TIMEOUT
STALL_DELAY = 2 * RUN_TIMEOUT

STUB = """
from pathlib import Path
import subprocess
import sys
import time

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
mode, orphan_delay, stall_delay = sys.argv[1:]
if mode == 'stall' or (mode == 'stall-once' and count == 1):
    time.sleep(float(stall_delay))
if mode == 'fail-twice' and count < 3:
    sys.exit(9)
if mode == 'permanent-error':
    sys.exit(64)
if mode == 'dirty':
    partial = Path('partial')
    if count == 1:
        partial.mkdir()
        subprocess.Popen([
            sys.executable, '-c',
            "import sys, time; time.sleep(float(sys.argv[1])); open('orphan', 'w').close()",
            orphan_delay,
        ])
        Path('child-spawned').touch()
        time.sleep(float(stall_delay))
    assert not partial.exists(), 'the previous attempt left a partial tree'
"""


class RetryInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "count").write_text("0")

    def run_stub(self, mode, *options):
        return subprocess.run(
            [sys.executable, str(HELPER.resolve()), "--label", "stub install", "--timeout", str(ATTEMPT_TIMEOUT),
             "--delay", "0.02", *options, "--", sys.executable, "-c", STUB, mode,
             str(ORPHAN_DELAY), str(STALL_DELAY)],
            cwd=self.root, capture_output=True, text=True, timeout=RUN_TIMEOUT,
        )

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
        start = time.monotonic()
        result = self.run_stub("stall")
        self.assertLess(time.monotonic() - start, MAX_RETRY_DURATION)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.check_attempts(result, 3)
        self.assertIn(f"stub install failed after 3 attempts (timeout after {ATTEMPT_TIMEOUT:g}s)", result.stderr)

    def test_success_runs_once(self):
        result = self.run_stub("success")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 1)

    def test_timeout_stops_children_and_cleans_scratch(self):
        result = self.run_stub("dirty", "--reset", "partial")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 2)
        self.assertIn(f"attempt 1/3 failed (timeout after {ATTEMPT_TIMEOUT:g}s); retrying", result.stderr)
        self.assertTrue((self.root / "child-spawned").exists(), result.stderr)
        # A surviving child writes after the attempt times out. Give it time to
        # start and write even if the helper has already returned.
        time.sleep(ORPHAN_CHECK_WAIT)
        self.assertFalse((self.root / "orphan").exists())


if __name__ == "__main__":
    unittest.main()
