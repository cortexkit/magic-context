#!/usr/bin/env python3
"""Exercise the dashboard installer without network or privileged commands."""

import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import unittest


INSTALLER = "scripts/ci/rust-dashboard-install-linux-dependencies.sh"
CACHE = "scripts/ci/dashboard-apt-cache.py"
PACKAGES = ["libwebkit2gtk-4.1-dev", "libappindicator3-dev", "librsvg2-dev", "patchelf", "xdg-utils"]

STUB = r'''
import json
import os
from pathlib import Path
import sys

command = Path(sys.argv[0]).name
args = sys.argv[1:]
if command == "sudo":
    os.environ["STUB_SUDO"] = "1"
    os.execvp(args[0], args)
if command == "python3":
    if args[0] == "scripts/ci/retry-install.py":
        split = args.index("--")
        os.environ["STUB_RETRY_TIMEOUT"] = args[args.index("--timeout") + 1]
        os.execvp(args[split + 1], args[split + 1:])
    os.execv(os.environ["STUB_REAL_PYTHON"], ["python3", *args])
if command == "dpkg":
    assert args == ["--print-architecture"]
    print(os.environ["STUB_ARCH"])
    sys.exit(0)
assert command == "apt-get" and os.environ.get("STUB_SUDO") == "1"
options = dict(args[i + 1].split("=", 1) for i, value in enumerate(args) if value == "-o")
action = next(name for flag, name in [("update", "update"), ("--print-uris", "plan"),
                                     ("--download-only", "download"), ("--no-download", "install")]
              if flag in args)
source = options.get("Dir::Etc::sourcelist")
archives = options.get("Dir::Cache::Archives")
files = sorted(p.name for p in Path(archives).glob("*.deb")) if archives else []
with open(os.environ["STUB_LOG"], "a") as log:
    print(json.dumps({"action": action, "options": options, "args": args,
                      "timeout": os.environ.get("STUB_RETRY_TIMEOUT"), "files": files,
                      "sources": Path(source).read_text() if source else None}), file=log)
if action == "plan":
    print(os.environ["STUB_PLAN"])
    sys.exit(int(os.environ["STUB_PLAN_STATUS"]))
if action == "download":
    if not source and os.environ["STUB_FAIL_DEFAULT"] == "1":
        if archives:
            (Path(archives) / "arrived.deb").write_bytes(b"arrived")
        sys.exit(17)
    if source and os.environ["STUB_FAIL_FALLBACK"] == "1":
        sys.exit(23)
    for name in json.loads(os.environ["STUB_DOWNLOADS"]):
        path = Path(archives) / name
        if not path.exists():
            path.write_bytes(b"fetched")
'''


def plan_record(name, content):
    return (f"'https://example.invalid/{name}' {name} {len(content)} "
            f"SHA256:{hashlib.sha256(content).hexdigest()}")


class DashboardInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.archives = self.root / "apt archives"
        self.archives.mkdir()
        self.log = self.root / "apt.jsonl"
        stub = self.root / "stub"
        stub.write_text(f"#!{sys.executable}\n" + STUB)
        stub.chmod(0o755)
        for command in ["sudo", "apt-get", "python3", "dpkg"]:
            (self.root / command).symlink_to(stub)
        self.env = dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}", GITHUB_ACTIONS="true",
                        DASHBOARD_APT_ARCHIVES=str(self.archives), DASHBOARD_APT_CACHE_PREFIX="",
                        STUB_REAL_PYTHON=sys.executable, STUB_LOG=str(self.log), STUB_ARCH="amd64",
                        STUB_FAIL_DEFAULT="0", STUB_FAIL_FALLBACK="0", STUB_PLAN="", STUB_PLAN_STATUS="0",
                        STUB_DOWNLOADS="[]")

    def run_install(self, expected_status=0, **env):
        result = subprocess.run(["bash", INSTALLER, "xdg-utils"], env=self.env | env,
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, expected_status, result.stderr)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        for call in calls:
            if call["action"] != "update":
                self.assertEqual(call["args"][-len(PACKAGES):], PACKAGES)
            if call["action"] == "download":
                self.assertEqual(call["timeout"], "420")
                self.assertEqual(call["options"]["Acquire::http::Timeout"], "20")
                self.assertEqual(call["options"]["Acquire::Retries"], "5")
        return calls

    def test_default_download_succeeds_without_fallback(self):
        calls = self.run_install()
        self.assertEqual([call["action"] for call in calls], ["update", "download", "install"])
        for call in calls:
            self.assertIsNone(call["sources"])
            self.assertEqual(call["options"]["Dir::Cache::Archives"], str(self.archives))

    def test_github_fallback_updates_then_downloads_from_job_local_sources(self):
        calls = self.run_install(STUB_FAIL_DEFAULT="1", STUB_PLAN=plan_record("arrived.deb", b"arrived"))
        self.assertEqual([call["action"] for call in calls],
                         ["update", "download", "update", "plan", "download", "install"])
        source = calls[2]["options"]["Dir::Etc::sourcelist"]
        codename = platform.freedesktop_os_release()["VERSION_CODENAME"]
        self.assertIn("URIs: https://archive.ubuntu.com/ubuntu/", calls[2]["sources"])
        self.assertIn("URIs: https://security.ubuntu.com/ubuntu/", calls[2]["sources"])
        self.assertIn(f"Suites: {codename} {codename}-updates {codename}-backports", calls[2]["sources"])
        self.assertIn(f"Suites: {codename}-security", calls[2]["sources"])
        for call in calls[2:]:
            self.assertEqual(call["options"]["Dir::Etc::sourcelist"], source)
            self.assertEqual(call["options"]["Dir::Etc::sourceparts"], "-")
            self.assertEqual(Path(call["options"]["Dir::State::lists"]).parent, Path(source).parent)
        for call in [*calls[:3], *calls[4:]]:
            self.assertEqual(call["options"]["Dir::Cache::Archives"], str(self.archives))
        self.assertEqual(calls[3]["files"], [])
        self.assertEqual(calls[4]["files"], ["arrived.deb"])
        self.assertFalse(Path(source).exists())

    def test_second_failure_keeps_downloaded_archives_without_installing(self):
        calls = self.run_install(23, STUB_FAIL_DEFAULT="1", STUB_FAIL_FALLBACK="1", STUB_ARCH="arm64",
                                 STUB_PLAN=plan_record("arrived.deb", b"arrived"))
        self.assertEqual([call["action"] for call in calls], ["update", "download", "update", "plan", "download"])
        self.assertEqual(calls[2]["sources"].count("URIs: https://ports.ubuntu.com/ubuntu-ports/"), 2)
        self.assertEqual((self.archives / "arrived.deb").read_bytes(), b"arrived")

    def test_non_github_default_failure_does_not_fall_back(self):
        calls = self.run_install(17, GITHUB_ACTIONS="", DASHBOARD_APT_ARCHIVES="", STUB_FAIL_DEFAULT="1")
        self.assertEqual([call["action"] for call in calls], ["update", "download"])
        for call in calls:
            self.assertIsNone(call["sources"])
            self.assertNotIn("Dir::Cache::Archives", call["options"])

    def test_verification_refetches_same_size_wrong_hash_and_packages_without_sha256(self):
        for name in ["valid.deb", "bad-hash.deb", "missing-hash.deb", "not-in-plan.deb"]:
            (self.archives / name).write_bytes(b"old")
        plan = "\n".join([
            "APT summary",
            plan_record("valid.deb", b"old"),
            plan_record("bad-hash.deb", b"new"),
            "'https://example.invalid/missing-hash.deb' missing-hash.deb 3 MD5Sum:12345",
        ])
        calls = self.run_install(STUB_PLAN=plan, STUB_DOWNLOADS='["bad-hash.deb", "missing-hash.deb"]')
        self.assertEqual([call["action"] for call in calls], ["update", "plan", "download", "install"])
        self.assertEqual(calls[1]["options"]["Acquire::ForceHash"], "sha256")
        self.assertNotEqual(calls[1]["options"]["Dir::Cache::Archives"], str(self.archives))
        self.assertEqual(calls[2]["files"], ["valid.deb"])
        self.assertEqual((self.archives / "valid.deb").read_bytes(), b"old")
        self.assertEqual((self.archives / "bad-hash.deb").read_bytes(), b"fetched")
        self.assertEqual((self.archives / "missing-hash.deb").read_bytes(), b"fetched")
        self.assertFalse((self.archives / "not-in-plan.deb").exists())

    def test_failed_plan_discards_even_apparently_matching_archives(self):
        (self.archives / "old.deb").write_bytes(b"old")
        calls = self.run_install(STUB_PLAN=plan_record("old.deb", b"old"), STUB_PLAN_STATUS="100")
        self.assertEqual([call["action"] for call in calls], ["update", "plan", "download", "install"])
        self.assertEqual(calls[2]["files"], [])
        self.assertFalse((self.archives / "old.deb").exists())

    def test_cache_key_requires_new_contents_and_reflects_same_size_replacements(self):
        env = self.env | {"DASHBOARD_APT_CACHE_PREFIX": "test-prefix-", "RUNNER_TEMP": str(self.root),
                          "GITHUB_OUTPUT": str(self.root / "output")}
        old = self.archives / "old.deb"
        old.write_bytes(b"old")
        (self.archives / "removed.deb").touch()
        subprocess.run([sys.executable, CACHE, "snapshot", str(self.archives)], env=env, check=True)
        (self.archives / "removed.deb").unlink()
        subprocess.run(["bash", INSTALLER, "--save-cache-key"], env=env, check=True)
        output = Path(env["GITHUB_OUTPUT"])
        self.assertFalse(output.exists())
        old.write_bytes(b"new")
        subprocess.run(["bash", INSTALLER, "--save-cache-key"], env=env, check=True)
        first_key = output.read_text()
        self.assertRegex(first_key, r"^key=test-prefix-[a-f0-9]{64}\n$")
        output.unlink()
        old.write_bytes(b"NEW")
        subprocess.run(["bash", INSTALLER, "--save-cache-key"], env=env, check=True)
        self.assertNotEqual(output.read_text(), first_key)


if __name__ == "__main__":
    unittest.main()
