#!/usr/bin/env python3
"""Exercise exact host cache selection and validation without the network."""

import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[2]
DISPATCH = ["bash", "scripts/ci/run-ci-install.sh"]
LOCK = REPO / "scripts/ci/host-locks/oc2-2.0.22.lock"
BUN = r"""#!/usr/bin/env bash
set -eu
case "$1" in
  --version) echo 1.4.5 ;;
  install)
    [[ "$2" == --cwd && "$4" == --frozen-lockfile ]]
    cmp "$LOCK" "$3/bun.lock"
    [[ ! -e "$3/node_modules" ]]
    mkdir "$3/node_modules"
    if [[ ! -f "$BUN_INSTALL_CACHE_DIR/package" ]]; then exit 17; fi
    printf 'installed from %s\n' "$BUN_INSTALL_CACHE_DIR"
    ;;
  -e)
    [[ "$MC_E2E_OPENCODE2_CLI" == "$RUNNER_TEMP/oc2-host/node_modules/@opencode/cli/bin/opencode.exe" ]]
    [[ "$MC_E2E_OPENCODE2_VERSION" == 2.0.22 ]]
    if [[ "$INVALID_HOST" == yes ]]; then echo 'unrun postinstall' >&2; exit 19; fi
    ;;
  *) exit 20 ;;
esac
"""


class HostInstallTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.cache = self.root / "restored"
        self.cache.mkdir()
        self.env_file = self.root / "github-env"
        self.env_file.touch()
        bun = self.root / "bun"
        bun.write_text(BUN)
        bun.chmod(0o755)
        self.env = {
            **os.environ,
            "RUNNER_TEMP": scratch.name,
            "GITHUB_ENV": str(self.env_file),
            "HOME": scratch.name,
            "BUN_INSTALL_CACHE_DIR": str(self.cache),
            "LOCK": str(LOCK),
            "INVALID_HOST": "no",
            "RUNNER_OS": "Linux",
            "RUNNER_ARCH": "X64",
            "PATH": f"{scratch.name}:{os.environ['PATH']}",
        }

    def run_ci(self, *args, **env):
        return subprocess.run(
            [*DISPATCH, *args], cwd=REPO, env={**self.env, **env},
            capture_output=True, text=True, timeout=30,
        )

    def test_oc2_cache_identity_includes_version_and_exact_lock_bytes(self):
        result = self.run_ci("oc2", "2.0.22", "--cache-identity")
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = hashlib.sha256(LOCK.read_bytes()).hexdigest()
        self.assertEqual(result.stdout.strip(), f"1.4.5-2.0.22-{expected}")
        unpinned = self.run_ci("oc2", "2.0.21", "--cache-identity")
        self.assertNotEqual(unpinned.returncode, 0)
        self.assertEqual(unpinned.stdout, "")

    def test_oc2_resumes_after_partial_registry_failure_with_frozen_restored_cache(self):
        reason = self.root / "reason"
        registry = self.root / "registry"
        first = self.run_ci("oc2", "2.0.22", "--pause-after-first", str(reason), "--delay", "0",
                            BUN_INSTALL_CACHE_DIR=str(registry))
        self.assertEqual(first.returncode, 17, first.stderr)
        self.assertEqual(reason.read_text(), "exit code 17\n")
        self.assertFalse((self.root / "oc2-host/node_modules").exists())
        self.assertEqual(self.env_file.read_text(), "")

        (self.cache / "package").touch()
        resumed = self.run_ci("oc2", "2.0.22", "--resume-after-first", "--delay", "0")
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        self.assertIn(f"installed from {self.cache}", resumed.stdout)
        self.assertIn("MC_E2E_OPENCODE2_CLI=", self.env_file.read_text())

    def test_oc2_rejects_restored_host_that_did_not_pass_verification(self):
        (self.cache / "package").touch()
        resumed = self.run_ci("oc2", "2.0.22", "--resume-after-first", INVALID_HOST="yes")
        self.assertEqual(resumed.returncode, 19, resumed.stderr)
        self.assertIn("unrun postinstall", resumed.stderr)
        self.assertEqual(self.env_file.read_text(), "")

    def test_oc1_corrupt_cache_retries_without_executing_cached_binary(self):
        binary = self.cache / "opencode"
        binary.write_text('#!/bin/bash\ntouch "$HOME/executed-cache"\n')
        binary.chmod(0o755)
        python = self.root / "python3"
        python.write_text('#!/bin/bash\n[[ " $* " == *" --resume-after-first "* ]]\n')
        python.chmod(0o755)
        result = self.run_ci("oc1", "1.18.30", "--resume-after-first", CI_INSTALL_EXACT_CACHE_HIT="true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("failed integrity check; retrying the upstream installer", result.stderr)
        self.assertFalse((self.root / "executed-cache").exists())


if __name__ == "__main__":
    unittest.main()
