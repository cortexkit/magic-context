#!/usr/bin/env python3
"""Check CI's shell launch sites and the OpenCode Docker lane's failure path."""

import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
LANE = ROOT / "tests/docker/test-opencode-e2e.sh"
BOOT_SUBCOMMANDS = {"debug", "run", "serve", "web"}


def unwrapped_boots(source):
    # Shell launch sites use literal commands; join Bash continuations while keeping line numbers.
    for match in re.finditer(r"(?:[^\n]*?\\\n)*[^\n]+", source):
        text = match[0].replace("\\\n", " ")
        if "opencode" not in text or not any(word in text for word in BOOT_SUBCOMMANDS):
            continue
        lexer = shlex.shlex(text, posix=True, punctuation_chars=";&|()")
        lexer.whitespace_split = True
        tokens = list(lexer)
        segment = 0
        for i, token in enumerate(tokens[:-1]):
            if re.fullmatch(r"[;&|()]+", token):
                segment = i + 1
            if token.rsplit("/", 1)[-1] != "opencode" or tokens[i + 1] not in BOOT_SUBCOMMANDS:
                continue
            commands = [part for part in tokens[segment:i] if not re.match(r"^[A-Za-z_]\w*=", part)]
            if not commands or commands[0] != "opencode1_offline":
                yield 1 + source.count("\n", 0, match.start()), tokens[i + 1]


class OpenCodeLaneTests(unittest.TestCase):
    def test_ci_shell_boots_use_offline_helper(self):
        paths = sorted(path for directory in ("tests/docker", "scripts/ci")
                       for path in (ROOT / directory).rglob("*.sh"))
        failures = [f"{path.relative_to(ROOT)}:{line}: opencode {verb} must use opencode1_offline"
                    for path in paths for line, verb in unwrapped_boots(path.read_text())]
        self.assertEqual(failures, [])

    def test_phase_three_failure_exits_with_host_output_without_starting_instance_b(self):
        with tempfile.TemporaryDirectory(prefix="mc-opencode-lane-test-") as temp:
            root = Path(temp)
            for path in ("home", "tmp", "bin", "test/mc-opencode", "test/project"):
                (root / path).mkdir(parents=True)
            fixture = root / "bin/fixture"
            fixture.write_text(COMMANDS)
            fixture.chmod(0o755)
            for command in ("npm", "magic-context", "node", "curl", "opencode", "sqlite3", "sleep"):
                (root / "bin" / command).symlink_to(fixture.name)
            (root / "bin/npm-install-retry").symlink_to(LANE.with_name("npm-install-retry.sh"))
            env = dict(os.environ, HOME=str(root / "home"), TMPDIR=str(root / "tmp"),
                       PATH=f"{root}/bin:{os.environ['PATH']}", MC_E2E_TEST_ROOT=str(root / "test"), CI="true")
            for var in ("CONFIG", "DATA", "CACHE", "STATE", "RUNTIME"):
                env[f"XDG_{var}_HOME" if var != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(root / var.lower())
            with subprocess.Popen(["bash", str(LANE)], env=env, cwd=root / "test/project", text=True,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True) as child:
                try:
                    output, _ = child.communicate(timeout=10)
                except subprocess.TimeoutExpired as error:
                    os.killpg(child.pid, signal.SIGKILL)
                    output, _ = child.communicate()
                    self.fail(f"failed phase did not exit within {error.timeout}s:\n{output}")
                self.assertEqual(child.returncode, 1, output)
            output = re.sub(r"\x1b\[\d+(?:;\d+)*m", "", output)
            self.assertIn("FAIL [instance A loaded Magic Context for the project]", output)
            self.assertIn("Failed: Phase 3: DUAL_INSTANCE_BOOT", output)
            self.assertIn("fixture: last output from instance A", output)
            self.assertFalse((root / "tmp/instance-b-started").exists(), output)


COMMANDS = r'''#!/usr/bin/env bash
set -euo pipefail
case "${0##*/}" in
    npm)
        if [[ "$1" == pack ]]; then
            echo fixture.tgz
        else
            while [[ "$1" != --prefix ]]; do shift; done
            plugin="$2/node_modules/@cortexkit/opencode-magic-context/dist"
            mkdir -p "$plugin"
            touch "$plugin/index.js"
        fi
        ;;
    magic-context)
        printf '%s\n' 'Magic Context is not installed there (run setup to add it)' \
            'OpenCode session database not yet created' 'Everything looks good!'
        ;;
    node) if [[ "$1" == -p ]]; then echo '"file:///fixture"'; fi ;;
    curl) ;;
    sleep) if [[ "$1" != 0.1 ]]; then exec /bin/sleep "$@"; fi ;;
    sqlite3) if [[ "$*" == *group_concat* ]]; then echo opencode; else echo 1; fi ;;
    opencode)
        case "$1" in
            run)
                mkdir -p "$HOME/.local/share/cortexkit/magic-context" "$TMPDIR/opencode/magic-context"
                touch "$HOME/.local/share/cortexkit/magic-context/context.db"
                echo '[magic-context] boot: entering pid=fixture' > "$TMPDIR/opencode/magic-context/magic-context.log"
                echo 'fixture: session completed'
                ;;
            serve)
                echo 'fixture: last output from instance A'
                trap '' TERM
                exec tail -f /dev/null
                ;;
            debug) touch "$TMPDIR/instance-b-started" ;;
        esac
        ;;
esac
'''


if __name__ == "__main__":
    unittest.main()
