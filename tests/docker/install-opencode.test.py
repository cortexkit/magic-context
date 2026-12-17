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
REGISTRY = "https://registry.npmjs.org"


def binary_urls(version, target="linux-arm64"):
    package = f"opencode-{target}"
    return [f"{NPM}/{version}", f"{REGISTRY}/{package}/{version}",
            f"{REGISTRY}/{package}/-/{package}-{version}.tgz"]

CURL_STUB = r'''#!/usr/bin/env python3
import base64
import gzip
import hashlib
import io
import json
import os
import sys
import tarfile
from pathlib import Path

args = sys.argv[1:]
urls = [arg for arg in args if arg.startswith("https://")]
assert len(urls) == 1, args
url = urls[0]
log = Path(os.environ["CURL_LOG"])
calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
with log.open("a") as out:
    print(json.dumps({"url": url, "args": args}), file=out)

if url.startswith("https://api.github.com/repos/anomalyco/opencode/releases?per_page=100&page="):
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
elif url.startswith("https://registry.npmjs.org/"):
    assert "-L" not in args and "--location" not in args, args
    assert args[args.index("-w") + 1] == "%{http_code}", args
    package, leaf = url.split("/", 3)[-1].split("/", 1)
    version = leaf.removeprefix(f"-/{package}-").removesuffix(".tgz")
    target_package = "opencode-" + os.environ["TARGET"]
    tarball = f"https://registry.npmjs.org/{target_package}/-/{target_package}-{version}.tgz"
    out = Path(args[args.index("-o") + 1])
    kind = "release" if package == "opencode-ai" else "tarball" if url == tarball else "platform"
    assert package in ("opencode-ai", target_package), url
    if os.environ["MISSING"] == kind:
        print("404", end="")
        sys.exit(0)
    if kind == "tarball" and sum(call["url"] == url for call in calls) < int(os.environ["DOWNLOAD_FAILURES"]):
        print("503", end="")
        sys.exit(0)

    if kind == "release":
        deps = {} if os.environ["MISSING"] == "dependency" else {target_package: version}
        out.write_text(json.dumps({"optionalDependencies": deps}))
    else:
        binary = (f'#!/bin/sh\n[ "$1" = --version ] || exit 1\n'
                  f'echo {version} >> "$INSTALLER_LOG"\necho {version}\n').encode()
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w") as archive:
            member = tarfile.TarInfo("package/bin/opencode")
            member.size = len(binary)
            archive.addfile(member, io.BytesIO(binary))
        archive = gzip.compress(buf.getvalue(), mtime=0)
        if kind == "tarball":
            out.write_bytes(archive + (b"corrupt" if os.environ["BAD_TARBALL"] == "yes" else b""))
        else:
            integrity = "sha512-" + base64.b64encode(hashlib.sha512(archive).digest()).decode()
            out.write_text(json.dumps({"dist": {"tarball": os.environ["BAD_URL"] or tarball, "integrity": integrity}}))
    print("200", end="")
else:
    sys.exit(f"Unexpected curl URL: {url}")
'''


class InstallOpenCodeTests(unittest.TestCase):
    def run_install(self, *, api_pages=None, api_status="", npm_failures=0,
                    npm_versions="2.4.4 1.21.0-rc.1 1.19.6 1.9.0", version="latest",
                    parser_output=None, wrapped=False, missing="", download_failures=0,
                    bad_tarball=False, bad_url="", target="linux-arm64", machine="aarch64",
                    libc="glibc", avx2=True, **tokens):
        with tempfile.TemporaryDirectory() as temp:
            test_dir = Path(temp)
            curl = test_dir / "curl"
            curl.write_text(CURL_STUB)
            curl.chmod(0o755)
            for name, body in {
                "uname": 'case "$1" in -s) echo Linux ;; -m) echo "$TEST_MACHINE" ;; *) exit 1 ;; esac',
                "ldd": 'echo "$TEST_LIBC"',
                "grep": '[ "$TEST_AVX2" = yes ]',
                "sleep": 'exit 0',
            }.items():
                stub = test_dir / name
                stub.write_text(f"#!/bin/sh\n{body}\n")
                stub.chmod(0o755)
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
                   if key not in {"GH_TOKEN", "GITHUB_TOKEN", "OPENCODE_VERSION", "CI_OPENCODE1_HOST_HOME"}}
            env.update(PATH=f"{test_dir}{os.pathsep}{os.environ['PATH']}", HOME=temp, CURL_LOG=str(log),
                       INSTALLER_LOG=str(installs), OPENCODE_LATEST_RETRY_STEP_SECONDS="0",
                       API_PAGES=json.dumps([[{"tag_name": "v1.19.6"}]] if api_pages is None else api_pages),
                       API_STATUS=api_status, NPM_FAILURES=str(npm_failures), NPM_VERSIONS=npm_versions,
                       TARGET=target, TEST_MACHINE=machine, TEST_LIBC=libc, TEST_AVX2="yes" if avx2 else "no",
                       MISSING=missing, DOWNLOAD_FAILURES=str(download_failures), BAD_URL=bad_url,
                       BAD_TARBALL="yes" if bad_tarball else "no",
                       PARSER_OUTPUT=parser_output or "", **tokens)
            if version is not None:
                env["OPENCODE_VERSION"] = version
            command = ["bash", str(CI_WRAPPER), version] if wrapped else ["bash", str(INSTALL_OPENCODE)]
            result = subprocess.run(command, cwd=REPO, env=env, capture_output=True, text=True, timeout=10)
            if result.returncode == 0:
                self.assertTrue(os.access(test_dir / ".opencode/bin/opencode", os.X_OK))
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
        self.assertEqual([call["url"] for call in calls], [API + "1", *binary_urls("1.19.6")])
        self.assertEqual(installs, ["1.19.6"])

    def test_full_api_pages_are_compared_until_a_short_page(self):
        releases = [{"tag_name": "v2.4.4"}] * 99
        result, calls, installs = self.run_install(api_pages=[
            [*releases, {"tag_name": "v1.19.5"}], [*releases, {"tag_name": "v1.19.6"}],
            [{"tag_name": "v1.9.0"}],
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + str(p) for p in (1, 2, 3)] + binary_urls("1.19.6"))
        self.assertEqual(installs, ["1.19.6"])

    def test_api_pagination_is_bounded_even_when_all_pages_are_full(self):
        full_page = [{"tag_name": "v2.4.4"}] * 99 + [{"tag_name": "v1.19.6"}]
        result, calls, installs = self.run_install(api_pages=[full_page] * 6)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + str(p) for p in range(1, 6)] + binary_urls("1.19.6"))
        self.assertEqual(installs, ["1.19.6"])

    def test_rate_limited_api_uses_optional_auth_but_registry_does_not(self):
        for tokens, expected in [({"GH_TOKEN": "gh", "GITHUB_TOKEN": "github"}, ["Authorization: Bearer gh"]),
                                 ({"GITHUB_TOKEN": "github"}, ["Authorization: Bearer github"]), ({}, [])]:
            with self.subTest(token_sources=sorted(tokens)):
                result, calls, installs = self.run_install(api_status="403", **tokens)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("resolved latest version via npm registry (opencode-ai)", result.stdout)
                self.assertEqual(result.stdout.splitlines()[-1], "1.19.6")
                self.assertEqual([call["url"] for call in calls], [API + "1"] * 3 + [NPM, *binary_urls("1.19.6")])
                for call in calls:
                    self.assertEqual([arg for arg in call["args"] if arg.startswith("Authorization:")],
                                     expected if call["url"].startswith(API) else [])
                self.assertEqual(installs, ["1.19.6"])

    def test_registry_recovers_when_its_early_attempts_fail(self):
        result, calls, installs = self.run_install(api_status="503", npm_failures=6)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], [API + "1"] * 3 + [NPM] * 7 + binary_urls("1.19.6"))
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
        self.assertEqual([call["url"] for call in calls], [API + "1"] * 3 + [NPM] * 11)
        self.assertEqual(installs, [])

    def test_explicit_2_x_is_refused_before_fetching_a_binary(self):
        for version in ("2.4.4", "v2.4.4"):
            with self.subTest(version=version):
                result, calls, installs = self.run_install(version=version)
                self.assertEqual(result.returncode, 64, result.stderr)
                self.assertEqual(result.stderr.splitlines(), [
                    f"install-opencode: resolved {version} from OPENCODE_VERSION: not an OpenCode 1 release",
                ])
                self.assertEqual(calls, [])
                self.assertEqual(installs, [])

    def test_bad_resolver_result_is_refused_before_fetching_a_binary(self):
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
        for version, expected in [(None, "1.18.31"), ("v1.18.32", "1.18.32"), ("1.20.3-rc.1", "1.20.3-rc.1")]:
            with self.subTest(version=version):
                result, calls, installs = self.run_install(version=version)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines()[-1], expected)
                self.assertEqual([call["url"] for call in calls], binary_urls(expected))
                self.assertEqual(installs, [expected])

    def test_install_never_requests_a_moving_installer(self):
        result, calls, _ = self.run_install()
        urls = [call["url"] for call in calls]
        self.assertNotIn("https://opencode.ai/install", urls)
        self.assertFalse(any("/refs/heads/" in url for url in urls), urls)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_registry_metadata_cannot_redirect_the_binary_to_a_branch(self):
        moved = "https://raw.githubusercontent.com/anomalyco/opencode/refs/heads/dev/install"
        result, calls, installs = self.run_install(bad_url=moved, version="1.18.31")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("expected npm tarball and SHA-512 integrity", result.stderr)
        self.assertEqual([call["url"] for call in calls], binary_urls("1.18.31")[:2])
        self.assertEqual(installs, [])

    def test_unpublished_latest_binary_fails_without_retry_or_older_version(self):
        for missing, fetch_count in [("release", 1), ("dependency", 1), ("platform", 2), ("tarball", 3)]:
            with self.subTest(missing=missing):
                result, calls, installs = self.run_install(missing=missing, wrapped=True)
                self.assertEqual(result.returncode, 64, result.stderr)
                self.assertIn("not yet published" if missing != "dependency" else "no published binary", result.stderr)
                self.assertIn("1.19.6", result.stderr)
                self.assertNotIn("retrying", result.stderr)
                self.assertEqual([call["url"] for call in calls], [API + "1", *binary_urls("1.19.6")[:fetch_count]])
                self.assertEqual(installs, [])

    def test_binary_download_retries_transient_http_errors(self):
        result, calls, installs = self.run_install(download_failures=2, version="1.18.31")
        urls = binary_urls("1.18.31")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], urls + [urls[-1]] * 2)
        self.assertEqual(installs, ["1.18.31"])

    def test_corrupt_tarball_is_not_executed(self):
        result, calls, installs = self.run_install(bad_tarball=True, version="1.18.31")
        self.assertEqual(result.returncode, 64, result.stderr)
        self.assertIn("tarball failed npm integrity verification", result.stderr)
        self.assertEqual([call["url"] for call in calls], binary_urls("1.18.31"))
        self.assertEqual(installs, [])

    def test_linux_x64_without_avx2_on_musl_uses_the_baseline_musl_package(self):
        target = "linux-x64-baseline-musl"
        result, calls, installs = self.run_install(version="1.18.31", target=target, machine="x86_64",
                                                   libc="musl libc (x86_64)", avx2=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["url"] for call in calls], binary_urls("1.18.31", target))
        self.assertEqual(installs, ["1.18.31"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
