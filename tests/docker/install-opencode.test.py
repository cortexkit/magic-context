#!/usr/bin/env python3
"""Exercise the installer with a local curl stub and no network."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path


INSTALL_OPENCODE = Path(__file__).with_name("install-opencode.sh").resolve()
REPO = INSTALL_OPENCODE.parents[2]
CI_WRAPPER = REPO / "scripts/ci/install-opencode1.sh"
API = "https://api.github.com/repos/anomalyco/opencode/releases?per_page=100&page="
NPM = "https://registry.npmjs.org/opencode-ai"
INSTALLER = "https://opencode.ai/install"

CURL_STUB = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

args = sys.argv[1:]
urls = [arg for arg in args if arg.startswith("https://")]
assert len(urls) == 1, args
url = urls[0]
log = Path(os.environ["CURL_LOG"])
calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
with log.open("a") as out:
    print(json.dumps({"url": url, "args": args}), file=out)

if url == "https://opencode.ai/install":
    Path(args[args.index("-o") + 1]).write_text("""set -eu
[[ $# == 2 && $1 == --version ]]
echo "$2" >> "$INSTALLER_LOG"
mkdir -p "$HOME/.opencode/bin"
printf '#!/bin/sh\\necho %s\\n' "$2" > "$HOME/.opencode/bin/opencode"
chmod +x "$HOME/.opencode/bin/opencode"
""")
elif url.startswith("https://api.github.com/repos/anomalyco/opencode/releases?per_page=100&page="):
    if os.environ["API_STATUS"]:
        print(f'curl: (22) HTTP {os.environ["API_STATUS"]}', file=sys.stderr)
        sys.exit(22)
    page = int(url.split("&page=")[1])
    print(json.dumps(json.loads(os.environ["API_PAGES"])[page - 1]))
elif url == "https://registry.npmjs.org/opencode-ai":
    if sum(call["url"] == url for call in calls) < int(os.environ["NPM_FAILURES"]):
        print("curl: (22) HTTP 504", file=sys.stderr)
        sys.exit(22)
    print(json.dumps({"versions": {v: {} for v in os.environ["NPM_VERSIONS"].split()}}))
else:
    sys.exit(f"Unexpected curl URL: {url}")
'''


class InstallOpenCodeTests(unittest.TestCase):
    def run_install(self, *, api_pages=None, api_status="", npm_failures=0,
                    npm_versions="2.4.4 1.21.0-rc.1 1.19.6 1.9.0", version="latest",
                    parser_output=None, wrapped=False, **tokens):
        with tempfile.TemporaryDirectory() as temp:
            test_dir = Path(temp)
            curl = test_dir / "curl"
            curl.write_text(CURL_STUB)
            curl.chmod(0o755)
            if parser_output is not None:
                # Exercise the final guard with a bad resolver result, independently of tag filtering.
                node = test_dir / "node"
                node.write_text('#!/bin/sh\nwhile IFS= read -r line; do :; done\nprintf "%s\\n" "$PARSER_OUTPUT"\n')
                node.chmod(0o755)
            log = test_dir / "curl.log"
            log.touch()
            installs = test_dir / "install.log"
            installs.touch()
            env = {key: value for key, value in os.environ.items()
                   if key not in {"GH_TOKEN", "GITHUB_TOKEN", "OPENCODE_VERSION"}}
            env.update(PATH=f"{test_dir}{os.pathsep}{os.environ['PATH']}", HOME=temp, CURL_LOG=str(log),
                       INSTALLER_LOG=str(installs), OPENCODE_LATEST_RETRY_STEP_SECONDS="0",
                       API_PAGES=json.dumps([[{"tag_name": "v1.19.6"}]] if api_pages is None else api_pages),
                       API_STATUS=api_status, NPM_FAILURES=str(npm_failures), NPM_VERSIONS=npm_versions,
                       PARSER_OUTPUT=parser_output or "", **tokens)
            if version is not None:
                env["OPENCODE_VERSION"] = version
            command = ["bash", str(CI_WRAPPER), version] if wrapped else ["bash", str(INSTALL_OPENCODE)]
            result = subprocess.run(command, cwd=REPO, env=env, capture_output=True, text=True, timeout=10)
            return result, [json.loads(line) for line in log.read_text().splitlines()], installs.read_text().splitlines()

    def test_api_selects_highest_stable_opencode_1_numerically(self):
        tags = ["v2.4.4", "v1.19.6", "process-daemon-v4.0.0", "v1.99.0-rc.1",
                "v1.9.0", "v1.19.4", "v1.19.5", "1.99.0", "v1.99.0+build"]
        releases = [
            *({"tag_name": tag} for tag in tags),
            {"tag_name": "v1.99.0", "draft": True},
            {"tag_name": "v1.98.0", "prerelease": True},
        ]
        result, calls, installs = self.run_install(api_pages=[releases])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("resolved latest version via GitHub releases API", result.stdout)
        self.assertEqual(result.stdout.splitlines()[-1], "1.19.6")
        self.assertEqual([call["url"] for call in calls], [API + "1", INSTALLER])
        self.assertEqual(installs, ["1.19.6"])

    def test_full_api_pages_are_compared_until_a_short_page(self):
        releases = [{"tag_name": "v2.4.4"}] * 99
        result, calls, installs = self.run_install(api_pages=[
            [*releases, {"tag_name": "v1.19.5"}], [*releases, {"tag_name": "v1.19.6"}],
            [{"tag_name": "v1.9.0"}],
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + str(p) for p in (1, 2, 3)] + [INSTALLER])
        self.assertEqual(installs, ["1.19.6"])

    def test_api_pagination_is_bounded_even_when_all_pages_are_full(self):
        full_page = [{"tag_name": "v2.4.4"}] * 99 + [{"tag_name": "v1.19.6"}]
        result, calls, installs = self.run_install(api_pages=[full_page] * 6)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + str(p) for p in range(1, 6)] + [INSTALLER])
        self.assertEqual(installs, ["1.19.6"])

    def test_rate_limited_api_uses_optional_auth_but_registry_does_not(self):
        for tokens, expected in [({"GH_TOKEN": "gh", "GITHUB_TOKEN": "github"}, ["Authorization: Bearer gh"]),
                                 ({"GITHUB_TOKEN": "github"}, ["Authorization: Bearer github"]), ({}, [])]:
            with self.subTest(token_sources=sorted(tokens)):
                result, calls, installs = self.run_install(api_status="403", **tokens)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("resolved latest version via npm registry (opencode-ai)", result.stdout)
                self.assertEqual(result.stdout.splitlines()[-1], "1.19.6")
                self.assertEqual([call["url"] for call in calls], [API + "1"] * 3 + [NPM, INSTALLER])
                for call in calls:
                    self.assertEqual([arg for arg in call["args"] if arg.startswith("Authorization:")],
                                     expected if call["url"].startswith(API) else [])
                self.assertEqual(installs, ["1.19.6"])

    def test_registry_recovers_when_its_early_attempts_fail(self):
        result, calls, installs = self.run_install(api_status="503", npm_failures=6)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + "1"] * 3 + [NPM] * 7 + [INSTALLER])
        self.assertEqual(installs, ["1.19.6"])

    def test_both_latest_paths_fail_with_a_clear_error(self):
        result, calls, installs = self.run_install(api_status="503", npm_failures=999)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not resolve latest stable OpenCode 1 release via GitHub releases API or npm registry",
                      result.stderr)
        self.assertNotIn("installing opencode", result.stdout)
        self.assertEqual([call["url"] for call in calls], [API + "1"] * 3 + [NPM] * 11)
        self.assertEqual(installs, [])

    def test_sources_with_no_stable_1_x_do_not_install_anything(self):
        result, calls, installs = self.run_install(api_pages=[[{"tag_name": "v2.4.4"}]],
                                                  npm_versions="2.4.4 1.21.0-rc.1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not resolve latest stable OpenCode 1 release", result.stderr)
        self.assertNotIn(INSTALLER, [call["url"] for call in calls])
        self.assertEqual(installs, [])

    def test_explicit_2_x_is_refused_before_fetching_the_installer(self):
        for version in ("2.4.4", "v2.4.4"):
            with self.subTest(version=version):
                result, calls, installs = self.run_install(version=version)
                self.assertEqual(result.returncode, 64, result.stderr)
                self.assertEqual(result.stderr.splitlines(), [
                    f"install-opencode: resolved {version} from OPENCODE_VERSION: not an OpenCode 1 release",
                ])
                self.assertEqual(calls, [])
                self.assertEqual(installs, [])

    def test_bad_resolver_result_is_refused_before_fetching_the_installer(self):
        result, calls, installs = self.run_install(parser_output="1 2.4.4")
        self.assertEqual(result.returncode, 64, result.stderr)
        self.assertEqual(result.stderr.splitlines(), [
            "install-opencode: resolved 2.4.4 from GitHub releases API: not an OpenCode 1 release",
        ])
        self.assertEqual([call["url"] for call in calls], [API + "1"])
        self.assertEqual(installs, [])

    def test_ci_wrapper_does_not_retry_a_bad_resolver_result(self):
        result, calls, installs = self.run_install(parser_output="1 2.4.4", wrapped=True)
        self.assertEqual(result.returncode, 64, result.stderr)
        self.assertEqual(result.stderr.count("not an OpenCode 1 release"), 1, result.stderr)
        self.assertNotIn("retrying", result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + "1"])
        self.assertEqual(installs, [])

    def test_pinned_version_does_not_use_either_lookup(self):
        for version, expected in [(None, "1.18.31"), ("1.18.32", "1.18.32"), ("1.20.3-rc.1", "1.20.3-rc.1")]:
            with self.subTest(version=version):
                result, calls, installs = self.run_install(version=version)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines()[-1], expected)
                self.assertEqual([call["url"] for call in calls], [INSTALLER])
                self.assertEqual(installs, [expected])


if __name__ == "__main__":
    unittest.main(verbosity=2)
