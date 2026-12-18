#!/usr/bin/env python3
"""Exercise the Docker installer with a stub npm on PATH and no registry."""

import os
from pathlib import Path
import re
import select
import signal
import subprocess
import tempfile
import unittest


HELPER = Path(__file__).with_name("npm-install-retry.sh").resolve()
ATTEMPT_TIMEOUT = int(os.environ.get("TEST_NPM_INSTALL_ATTEMPT_SECONDS", "2"))
KILL_GRACE = max(1, ATTEMPT_TIMEOUT // 2)
RUN_TIMEOUT = 8 * ATTEMPT_TIMEOUT

STUB = r'''#!/usr/bin/env python3
import os
from pathlib import Path
import signal
import sys


def count_calls(name):
    current = Path(name)
    count = int(current.read_text()) + 1
    # A timeout can interrupt a write. Publish only a complete counter.
    pending = current.with_suffix('.next')
    pending.write_text(str(count))
    pending.replace(current)
    return count


def stall_ignoring_term(pid_file):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    Path('pending-pid').write_text(str(os.getpid()))
    Path('pending-pid').replace(pid_file)
    while True:
        signal.pause()


command = Path(sys.argv[0]).name
args = sys.argv[1:]
mode = os.environ['INSTALL_MODE']
if command == 'sleep':
    with Path('pauses').open('a') as log:
        print(args[0], file=log)
    sys.exit(0)
if command == 'check-installed':
    assert args == ['version check'], args
    count = count_calls('checks')
    if mode == 'check-stall' and count == 1:
        stall_ignoring_term('check-pid')
    sys.exit(17 if mode == 'bad-check' else 0)
if args == ['root', '--global']:
    print(Path('global prefix/node_modules').resolve())
    sys.exit(0)

options = ['install', '--fetch-timeout=60000', '--fetch-retries=2', '--fetch-retry-mintimeout=2000',
           '--fetch-retry-maxtimeout=10000', '--color=false']
assert args[:len(options)] == options, args
args = args[len(options):]
if mode == 'dirty-global':
    assert args == ['--global', '@scope/package@latest'], args
    partial = Path('global prefix/node_modules/@scope/package')
else:
    assert args == ['--prefix', 'local prefix', './local package.tgz'], args
    partial = Path('local prefix/node_modules')
count = count_calls('installs')

if mode == 'stall' and count == 1:
    if os.fork() == 0:
        stall_ignoring_term('child-pid')
    os.wait()
if mode in ('dirty-local', 'dirty-global'):
    if count == 1:
        partial.mkdir(parents=True)
        (partial / 'half-written').touch()
    else:
        assert not partial.exists(), 'install tree was not cleaned before retry'
# A tarball URL is the publish-propagation 404. A package or version
# document, or a tarball on some other host, is a real miss.
tarball_urls = {
    'tarball-404': 'https://registry.npmjs.org/ws/-/ws-8.23.4.tgz',
    'tarball-404-scoped': 'https://registry.npmjs.org/@earendil-works/pi-coding-agent/-/pi-coding-agent-1.2.3.tgz',
    'tarball-404-encoded': 'https://registry.npmjs.org/@earendil-works%2fpi-coding-agent/-/pi-coding-agent-1.2.3.tgz',
}
missing_urls = {
    'missing-package-404': 'https://registry.npmjs.org/not-a-real-package',
    'missing-version-404': 'https://registry.npmjs.org/ws/8.23.4',
    'foreign-tarball-404': 'https://example.com/ws/-/ws-8.23.4.tgz',
}
if (mode in tarball_urls and count < 3) or mode in missing_urls:
    url = tarball_urls.get(mode) or missing_urls[mode]
    print('npm error code E404', file=sys.stderr)
    print(f'npm error 404 Not Found - GET {url}', file=sys.stderr)
    sys.exit(42)
if mode.startswith('permanent-'):
    code = mode.removeprefix('permanent-')
    if code != 'unknown':
        print(f'npm error code {code}', file=sys.stderr)
    print('npm resolver: cannot install that package', file=sys.stderr)
    sys.exit(42)
if mode == 'reset' or (mode == 'reset-twice' and count < 3) or (mode.startswith('dirty-') and count == 1):
    prefix = 'npm ERR!' if count == 1 else 'npm error'
    print(f'{prefix} code ECONNRESET', file=sys.stderr)
    print(f'{prefix} network read ECONNRESET', file=sys.stderr)
    sys.exit(19)
'''


class NpmInstallRetryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        helper_bin = self.root / "bin"
        helper_bin.mkdir()
        stub = helper_bin / "npm"
        stub.write_text(STUB)
        stub.chmod(0o755)
        for name in ("check-installed", "sleep"):
            (helper_bin / name).symlink_to(stub.name)
        self.env = dict(os.environ, HOME=temp.name, PATH=f"{helper_bin}:{os.environ['PATH']}",
                        NPM_INSTALL_ATTEMPT_SECONDS=str(ATTEMPT_TIMEOUT),
                        NPM_INSTALL_KILL_GRACE_SECONDS=str(KILL_GRACE))

    def run_stub(self, mode, check=False):
        for name in ("installs", "checks"):
            (self.root / name).write_text("0")
        (self.root / "pauses").write_text("")
        reset = ["local prefix/node_modules"]
        install = ["--prefix", "local prefix", "./local package.tgz"]
        if mode == "dirty-global":
            reset = ["--global-package", "@scope/package"]
            install = ["--global", "@scope/package@latest"]
        check_args = ["check-installed", "version check"] if check else []
        command = [str(HELPER), "stub step", *reset, *check_args, "--", *install]
        with subprocess.Popen(command, cwd=self.root, env=dict(self.env, INSTALL_MODE=mode),
                              text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              start_new_session=True) as process:
            try:
                stdout, stderr = process.communicate(timeout=RUN_TIMEOUT)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                stdout, stderr = process.communicate()
                self.fail(f"helper did not exit within {RUN_TIMEOUT}s:\n{stdout}{stderr}")
        return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)

    def assert_attempts(self, result, installs, checks=0, pauses=None):
        self.assertEqual((self.root / "installs").read_text(), str(installs), result.stderr)
        self.assertEqual((self.root / "checks").read_text(), str(checks), result.stderr)
        if pauses is None:
            pauses = ["2", "4"][:installs - 1]
        self.assertEqual((self.root / "pauses").read_text().splitlines(), pauses)

    def assert_retry_reason(self, result, attempt, reason):
        prefix = re.escape(f"stub step: attempt {attempt}/3 failed ({reason})")
        self.assertRegex(result.stderr, prefix + r" in \d+s; retrying\n")

    def assert_final_reason(self, result, attempts, reason):
        noun = "attempt" if attempts == 1 else "attempts"
        prefix = re.escape(f"stub step failed after {attempts} {noun} ({reason})")
        self.assertRegex(result.stderr.splitlines()[-1], "^" + prefix + r"; last attempt took \d+s$")

    def test_success_runs_once(self):
        result = self.run_stub("success", check=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_attempts(result, 1, checks=1)

    def test_stall_then_success_stops_a_child_that_ignores_term(self):
        try:
            result = self.run_stub("stall")
        finally:
            # The child publishes its PID only after installing SIG_IGN. A pidfd
            # becomes readable on exit even if the CI runner has not reaped it.
            pid_path = self.root / "child-pid"
            if pid_path.exists():
                self.assert_child_stopped(int(pid_path.read_text()))
        self.assertTrue(pid_path.exists(), result.stderr)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_attempts(result, 2)
        self.assert_retry_reason(result, 1, f"timeout after {ATTEMPT_TIMEOUT}s")

    def assert_child_stopped(self, pid):
        try:
            fd = os.pidfd_open(pid)  # pyright: ignore[reportAttributeAccessIssue] - Linux CI
        except ProcessLookupError:
            return
        try:
            poll = select.poll()
            poll.register(fd, select.POLLIN)
            if not poll.poll(1000 * ATTEMPT_TIMEOUT):
                signal.pidfd_send_signal(fd, signal.SIGKILL)  # pyright: ignore[reportAttributeAccessIssue] - Linux CI
                self.fail(f"timed-out attempt left child {pid} running")
        finally:
            os.close(fd)

    def test_timeout_escalates_when_check_ignores_term(self):
        pid_path = self.root / "check-pid"
        try:
            result = self.run_stub("check-stall", check=True)
        finally:
            if pid_path.exists():
                self.assert_child_stopped(int(pid_path.read_text()))
        self.assertTrue(pid_path.exists(), result.stderr)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_attempts(result, 2, checks=2)
        self.assert_retry_reason(result, 1, f"timeout after {ATTEMPT_TIMEOUT}s")

    def test_two_resets_then_success(self):
        result = self.run_stub("reset-twice", check=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_attempts(result, 3, checks=1)
        for attempt in (1, 2):
            self.assert_retry_reason(result, attempt, "ECONNRESET")

    def test_three_resets_report_the_last_reason_and_status(self):
        result = self.run_stub("reset")
        self.assertEqual(result.returncode, 19, result.stderr)
        self.assert_attempts(result, 3)
        self.assert_final_reason(result, 3, "ECONNRESET")

    def test_permanent_errors_are_not_retried_and_keep_npm_diagnostics(self):
        for code in ("ETARGET", "E404", "EUNSUPPORTEDPROTOCOL", "ERESOLVE", "unknown"):
            with self.subTest(code=code):
                result = self.run_stub(f"permanent-{code}")
                self.assertEqual(result.returncode, 42, result.stderr)
                self.assert_attempts(result, 1)
                self.assertIn("npm resolver: cannot install that package", result.stderr)
                reason = "npm exited 42" if code == "unknown" else code
                self.assert_final_reason(result, 1, reason)

    def test_tarball_404_retries_with_the_long_backoff(self):
        # sleep on PATH is the stub, so the recorded pause is the backoff the
        # helper asked for, not a real 60s or 120s wait.
        for mode in ("tarball-404", "tarball-404-scoped", "tarball-404-encoded"):
            with self.subTest(mode=mode):
                result = self.run_stub(mode)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assert_attempts(result, 3, pauses=["60", "120"])
                self.assert_retry_reason(result, 1, "E404")
                self.assert_retry_reason(result, 2, "E404")

    def test_missing_package_404_fails_at_once(self):
        for mode in ("missing-package-404", "missing-version-404", "foreign-tarball-404"):
            with self.subTest(mode=mode):
                result = self.run_stub(mode)
                self.assertEqual(result.returncode, 42, result.stderr)
                self.assert_attempts(result, 1, pauses=[])
                self.assertNotIn("retrying", result.stderr)
                self.assert_final_reason(result, 1, "E404")

    def test_network_errors_keep_the_short_backoff(self):
        result = self.run_stub("reset")
        self.assertEqual(result.returncode, 19, result.stderr)
        self.assert_attempts(result, 3, pauses=["2", "4"])
        self.assert_final_reason(result, 3, "ECONNRESET")

    def test_a_failing_check_is_an_install_failure(self):
        result = self.run_stub("bad-check", check=True)
        self.assertEqual(result.returncode, 17, result.stderr)
        self.assert_attempts(result, 3, checks=3)
        self.assert_final_reason(result, 3, "post-install check exited 17")

    def test_local_retry_removes_the_half_installed_tree(self):
        result = self.run_stub("dirty-local")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_attempts(result, 2)

    def test_global_retry_removes_only_the_half_installed_package(self):
        sibling = self.root / "global prefix/node_modules/@scope/another-package"
        sibling.mkdir(parents=True)
        cache = self.root / ".npm/_cacache"
        cache.mkdir(parents=True)
        result = self.run_stub("dirty-global")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_attempts(result, 2)
        self.assertTrue(sibling.is_dir())
        self.assertTrue(cache.is_dir())


if __name__ == "__main__":
    unittest.main()
