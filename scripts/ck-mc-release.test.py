#!/usr/bin/env python3
"""Exercise the module release checks without signing, publishing or using GitHub."""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile, ZipInfo

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("ck_mc_release", Path(__file__).with_name("ck-mc-release.py"))
assert spec and spec.loader
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)

SHA = "0123456789abcdef0123456789abcdef01234567"
VERSION = "1.0.0-alpha3"
TAG = "ck-mc-v1.0.0-alpha3"
REPORT = f"ck-mc 1.0.0-alpha3 ({SHA})"
FENCES = "mc.db=401 sessions.db=23"
NEEDS = "mc.db=399 sessions.db=22"
DOC_NAMES = ("module-magic-context.md", "module-magic-context.md.sha256")
CAUSE_NAMES = ("causes-magic-context.json", "causes-magic-context.json.sha256")
CAUSES = '{\n  "owner": "magic-context",\n  "codes": [],\n  "about": "Can’t read."\n}\n'
NAMES = {
    "ck-mc-darwin-arm64.zip", "ck-mc-darwin-arm64.zip.sha256",
    "ck-mc-darwin-x64.zip", "ck-mc-darwin-x64.zip.sha256",
    "ck-mc-linux-x64.zip", "ck-mc-linux-x64.zip.sha256",
    "ck-mc-linux-arm64.zip", "ck-mc-linux-arm64.zip.sha256",
    "ck-mc-windows-x64.zip", "ck-mc-windows-x64.zip.sha256",
    "ck-mc-windows-arm64.zip", "ck-mc-windows-arm64.zip.sha256",
    "release-manifest.json",
    *DOC_NAMES,
    *CAUSE_NAMES,
}
NORMAL = ("  Image has the following dependencies:\n\n"
          "    KERNEL32.dll\n    msvcrt.dll\n    ucrtbase.dll\n    api-ms-win-crt-runtime-l1-1-0.dll\n")
DELAY = "  Image has the following delay load dependencies:\n\n    msvcp_win.dll\n"
IMAGE = "Dump of file ck-mc.exe\n\nFile Type: EXECUTABLE IMAGE\n\n"
SUMMARY = "\n  Summary\n\n        1000 .text\n"


def pe_fixture(arch):
    # Only the DOS and COFF prefixes are needed; the dumpbin subprocess is simulated.
    machine = {"x64": 0x8664, "arm64": 0xAA64}[arch]
    return b"MZ" + bytes(58) + (64).to_bytes(4, "little") + b"PE\0\0" + machine.to_bytes(2, "little")


def macho_fixture(arch):
    # 64-bit little-endian Mach-O executable header, without load commands.
    cpu = {"arm64": b"\x0c\x00\x00\x01", "x64": b"\x07\x00\x00\x01"}[arch]
    return b"\xcf\xfa\xed\xfe" + cpu + bytes(4) + b"\x02\x00\x00\x00" + bytes(16)


def otool_fixture(program, *libraries):
    return f"{program}:\n" + "".join(
        f"\t{library} (compatibility version 1.0.0, current version 1.0.0)\n"
        for library in libraries
    )


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def test_version_bump_keeps_cargo_and_lock_in_sync(self):
        manifest = self.root / "crates/mc-module/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text('[package]\nname = "mc-module"\nversion = "1.0.0-alpha2"\n', encoding="utf-8")
        lock = self.root / "Cargo.lock"
        other = '[[package]]\nname = "other"\nversion = "1.0.0-alpha2"\n'
        lock.write_text(f'[[package]]\nname = "mc-module"\nversion = "1.0.0-alpha2"\n\n{other}', encoding="utf-8")
        release.set_version(self.root, VERSION)
        self.assertIn('version = "1.0.0-alpha3"', manifest.read_text(encoding="utf-8"))
        self.assertEqual(lock.read_text(encoding="utf-8"),
                         f'[[package]]\nname = "mc-module"\nversion = "1.0.0-alpha3"\n\n{other}')
        self.assertEqual(release.cargo_versions(self.root)[2], VERSION)

    def test_tag_equals_cargo_version_not_version_prefix(self):
        release.check_tag(VERSION, TAG)
        release.check_tag(VERSION, f"ck-mc-rehearsal-{VERSION}")
        with self.assertRaisesRegex(ValueError, "does not match Cargo version"):
            release.check_tag(VERSION, "ck-mc-rehearsal-1.0.0-alpha2")
        self.assertEqual(release.release_tag("1.0.0-beta.10"), "ck-mc-v1.0.0-beta.10")
        # SemVer puts the first two before alpha9, so nobody who has alpha9 would be offered them.
        for version in ("1.0.0-alpha10", "1.0.0-alpha.10", "1.0.0-beta1", "1.0.0-beta.01"):
            with self.subTest(version=version), self.assertRaises(ValueError):
                release.release_tag(version)
        with self.assertRaisesRegex(ValueError, "does not match Cargo version"):
            release.check_tag(VERSION, f"{TAG}0")
        with self.assertRaisesRegex(ValueError, "expected Cargo version"):
            release.check_tag("0.1.0", "ck-mc-v0.1.0")

    def test_cut_and_tag_workflow_require_the_same_branch(self):
        script = release.ROOT / "scripts/cut-ck-mc-release.sh"
        workflow = release.ROOT / ".github/workflows/ck-mc-release.yml"
        cut_branch = re.search(r"(?m)^release_branch=([^\s]+)$", script.read_text(encoding="utf-8"))
        publish = release.ROOT / "scripts/publish-ck-mc-release.sh"
        self.assertIn(f"\nrelease_branch={cut_branch[1]}\n", publish.read_text(encoding="utf-8"))
        tag_branch = re.search(r"RELEASE_BRANCH: \$\{\{ inputs\.release_branch \|\| '([^']+)' \}\}",
                               workflow.read_text(encoding="utf-8"))
        assert cut_branch, "missing cut script release branch"
        assert tag_branch, "missing tag workflow release branch"
        self.assertEqual(cut_branch[1], tag_branch[1])
        result = subprocess.run(["bash", str(script), VERSION, "rehearsal-only"], cwd=self.root,
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"tag pushes require the release branch {tag_branch[1]}", result.stderr)

    def test_release_build_cross_compiles_only_intel_macos_on_apple_silicon(self):
        scripts = self.root / "scripts"
        scripts.mkdir()
        wrapper = scripts / "ck-mc-build.sh"
        shutil.copyfile(release.ROOT / "scripts" / wrapper.name, wrapper)
        tools = self.root / "bin"
        tools.mkdir()
        for name, body in {
            "uname": "echo Darwin",
            "rustc": 'printf "%s\\n" "$TEST_RUST_HOST"',
            "git": f"echo {SHA}",
            "cargo": '''printf '%s\n' "$CARGO_PROFILE_RELEASE_STRIP" "$MC_BUILD_SHA" "$@"
mkdir -p target/x86_64-apple-darwin/release
printf 'pretend executable' > target/x86_64-apple-darwin/release/ck-mc''',
        }.items():
            tool = tools / name
            tool.write_text(f"#!/bin/sh\nset -eu\n{body}\n", encoding="utf-8")
            tool.chmod(0o755)
        env = {
            "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}", "HOME": str(self.root),
            "TEST_RUST_HOST": "aarch64-apple-darwin",
        }
        result = subprocess.run(["bash", str(wrapper), "build", "x86_64-apple-darwin"], env=env,
                                check=True, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.stdout.splitlines(), [
            "debuginfo", SHA, "build", "--locked", "-p", "mc-module", "--features",
            "agent-data,managed-settings,memory-replica", "--release", "--bin", "ck-mc", "--target", "x86_64-apple-darwin",
        ])
        for host, target in (("aarch64-apple-darwin", "aarch64-apple-darwin"),
                             ("x86_64-apple-darwin", "x86_64-apple-darwin")):
            with self.subTest(host=host, target=target):
                result = subprocess.run(["bash", str(wrapper), "build", target],
                                        env=dict(env, TEST_RUST_HOST=host), capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 1)
                self.assertIn("Intel macOS target on Apple silicon", result.stderr)
                self.assertFalse(result.stdout)

    def test_native_tests_require_the_target_processor_and_rust_host(self):
        scripts = self.root / "scripts"
        scripts.mkdir()
        (scripts / "ck-mc-build.sh").write_text('printf "build helper: %s\\n" "$1"\n', encoding="utf-8")
        rustc = self.root / "rustc"
        rustc.write_text('#!/bin/sh\nprintf "%s\\n" "$TEST_RUST_HOST"\n', encoding="utf-8")
        rustc.chmod(0o755)
        helper = release.ROOT / "scripts/ci/rust-mc-module-native-test.sh"
        arm_mac, arm_linux, intel_mac = "aarch64-apple-darwin", "aarch64-unknown-linux-gnu", "x86_64-apple-darwin"
        for expected, runner_arch, rust_host, error in (
            (arm_mac, "ARM64", arm_mac, None),
            (arm_linux, "ARM64", arm_linux, None),
            (intel_mac, "X64", intel_mac, None),
            (arm_mac, "X64", arm_mac, "Expected native ARM64"),
            (intel_mac, "ARM64", intel_mac, "Expected native X64"),
            (intel_mac, "X64", arm_mac, f"with Rust host {intel_mac}"),
            ("i686-apple-darwin", "X64", "i686-apple-darwin", "Unsupported native Rust host"),
        ):
            with self.subTest(expected=expected, runner_arch=runner_arch, rust_host=rust_host):
                env = {"PATH": f"{self.root}{os.pathsep}{os.environ['PATH']}", "RUNNER_ARCH": runner_arch,
                       "TEST_RUST_HOST": rust_host}
                result = subprocess.run(["bash", str(helper), expected], env=env, cwd=self.root,
                                        capture_output=True, text=True, timeout=10)
                if error:
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(error, result.stderr)
                    self.assertFalse(result.stdout)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout, "build helper: test\n")

    def test_zip_probe_runs_all_flags_and_refuses_wrong_full_version(self):
        source = self.root / "ck-mc"
        source.write_text(f'''#!/bin/sh
case "$1" in
  --version) printf '%s\\n' '{REPORT}' ;;
  --print-fences) printf '%s\\n' '{FENCES}' ;;
  --print-store-needs) printf '%s\\n' '{NEEDS}' ;;
  --causes) printf '%s' '{CAUSES}' ;;
  *) exit 99 ;;
esac
''', encoding="utf-8")
        source.chmod(0o755)
        (self.root / release.NOTICES).write_text("notices\n", encoding="utf-8")
        built = self.root / "built"
        release.pack(self.root, built, "linux-x64")
        archive = built / "ck-mc-linux-x64.zip"
        with ZipFile(archive) as packed:
            self.assertEqual(sorted(packed.namelist()), ["THIRD-PARTY-NOTICES.md", "ck-mc"])
            self.assertEqual(packed.read("THIRD-PARTY-NOTICES.md"), b"notices\n")
        sidecar = archive.with_suffix(".zip.sha256")
        source.unlink()  # The probe can only succeed using the extracted member.
        with self.assertRaisesRegex(ValueError, "--version reported"):
            release.verify_target(built, "linux-x64", "1.0.0-beta.30", SHA)
        self.assertFalse(sidecar.exists())
        release.verify_target(built, "linux-x64", VERSION, SHA)
        probe = json.loads((built / "ck-mc-linux-x64.probe.json").read_text(encoding="utf-8"))
        self.assertEqual(probe["reports"], REPORT)
        self.assertEqual(probe["fences"], FENCES)
        self.assertEqual(probe["needs"], NEEDS)
        self.assertEqual(probe["causes"], CAUSES)
        self.assertTrue(sidecar.is_file())

    def test_pack_and_probe_refuse_an_archive_without_its_notices(self):
        (self.root / "ck-mc").write_bytes(b"program")
        with self.assertRaises(FileNotFoundError):
            release.pack(self.root, self.root / "built", "linux-x64")
        for notices in (None, b""):
            with self.subTest(notices=notices):
                assets = self.root / f"assets-{notices is None}"
                assets.mkdir()
                with ZipFile(assets / "ck-mc-linux-x64.zip", "w") as archive:
                    archive.writestr("ck-mc", b"program")
                    if notices is not None:
                        archive.writestr(release.NOTICES, notices)
                with self.assertRaisesRegex(ValueError, "expected only nonempty ck-mc and THIRD-PARTY-NOTICES.md"):
                    release.verify_target(assets, "linux-x64", VERSION, SHA)

    def probe_records(self):
        built = self.root / "built"
        built.mkdir()
        for name in sorted(name for name in NAMES if name.endswith(".zip")):
            path = built / name
            path.write_bytes(name.encode("ascii"))
            sha = release.digest(path)
            path.with_suffix(".zip.sha256").write_bytes(f"{sha}  {name}\n".encode("ascii"))
            path.with_suffix(".probe.json").write_text(json.dumps({
                "sha256": sha, "reports": REPORT, "fences": FENCES, "needs": NEEDS, "causes": CAUSES,
            }), encoding="utf-8")
        return built

    def test_manifest_uses_full_probe_and_store_formats(self):
        built = self.probe_records()
        output = self.root / "final"
        release.assemble(built, output, VERSION, SHA)
        self.assertEqual({path.name for path in output.iterdir()}, NAMES)
        self.assertEqual(json.loads((output / "release-manifest.json").read_text(encoding="utf-8")), {
            "requires_core": "0.25.68",
            "binaries": {"ck-mc": {"reports": REPORT}},
            "stores": {"mc.db": 399, "sessions.db": 22},
            "formats": {"shared-memories": 1},
            "restore": {"how": "copy", "after": ["entorhinal"], "replaces": "entries", "aside": ["agent-data"]},
        })

    def test_assembly_refuses_missing_intel_zip(self):
        built = self.probe_records()
        (built / "ck-mc-darwin-x64.zip").unlink()
        output = self.root / "final"
        with self.assertRaisesRegex(ValueError, r"missing \['ck-mc-darwin-x64\.zip'\]"):
            release.assemble(built, output, VERSION, SHA)
        self.assertFalse(output.exists())

    def test_assembly_attaches_the_module_page_and_its_checksum(self):
        built = self.probe_records()
        output = self.root / "final"
        release.assemble(built, output, VERSION, SHA)
        page, checksum = DOC_NAMES
        self.assertTrue((output / page).is_file(), f"missing {page}")
        self.assertTrue((output / checksum).is_file(), f"missing {checksum}")
        source = (release.ROOT / "docs/module/magic-context.md").read_bytes()
        self.assertEqual((output / page).read_bytes(), source)
        expected = f"{hashlib.sha256(source).hexdigest()}  {page}\n".encode("ascii")
        self.assertEqual((output / checksum).read_bytes(), expected)

    def test_manifest_refuses_disagreeing_fences_or_wrong_probe_digest(self):
        built = self.probe_records()
        output = self.root / "final"
        path = built / "ck-mc-windows-arm64.probe.json"
        probe = json.loads(path.read_text(encoding="utf-8"))
        for field, value, message in (("fences", "mc.db=401 sessions.db=24", "store fences disagree"),
                                      ("needs", "mc.db=399 sessions.db=23", "store needs disagree"),
                                      ("needs", "mc.db=402 sessions.db=22", "exceeds supported schema"),
                                      ("sha256", "a" * 64, "does not match"),
                                      ("reports", REPORT.replace(SHA, "b" * 40), "probe version does not match")):
            with self.subTest(field=field):
                path.write_text(json.dumps(dict(probe, **{field: value})), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, message):
                    release.assemble(built, output, VERSION, SHA)
                self.assertFalse(output.exists())

    def test_assembly_carries_exact_cause_bytes_and_refuses_missing_or_disagreeing_probes(self):
        built = self.probe_records()
        output = self.root / "final"
        path = built / "ck-mc-windows-arm64.probe.json"
        probe = json.loads(path.read_text(encoding="utf-8"))
        for value, error in ((None, "--causes must print"), (CAUSES.strip(), "published causes disagree")):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, error):
                path.write_text(json.dumps(dict(probe, causes=value)), encoding="utf-8")
                release.assemble(built, output, VERSION, SHA)
        path.write_text(json.dumps(probe), encoding="utf-8")
        release.assemble(built, output, VERSION, SHA)
        asset, checksum = CAUSE_NAMES
        data = CAUSES.encode("utf-8")
        self.assertEqual((output / asset).read_bytes(), data)
        self.assertEqual((output / checksum).read_bytes(), f"{hashlib.sha256(data).hexdigest()}  {asset}\n".encode("ascii"))

    def test_draft_requires_exact_asset_names_not_just_a_count(self):
        assets = [{"name": name} for name in sorted(NAMES)]
        draft = {"isDraft": True, "isPrerelease": True, "tagName": TAG, "assets": assets}
        release.verify_draft(draft, TAG)
        for bad in (assets + [{"name": "unrelated.zip"}], assets[:-1] + [{"name": "unrelated.zip"}],
                    assets[:-1] + assets[:1], assets[:-1]):
            with self.assertRaisesRegex(ValueError, "wrong asset inventory"):
                release.verify_draft(dict(draft, assets=bad), TAG)
        for name in (*DOC_NAMES, *CAUSE_NAMES):
            without = [asset for asset in assets if asset["name"] != name]
            for bad in (without, assets + [{"name": f"{name}.other"}]):
                with self.subTest(name=name), self.assertRaisesRegex(ValueError, "wrong asset inventory"):
                    release.verify_draft(dict(draft, assets=bad), TAG)
        with self.assertRaisesRegex(ValueError, "draft prerelease"):
            release.verify_draft(dict(draft, isPrerelease=False), TAG)

    def test_verify_assets_detects_byte_changes_with_same_length(self):
        built = self.root / "built"
        built.mkdir()
        for name in NAMES:
            (built / name).write_bytes(b"abc")
        downloaded = self.root / "downloaded"
        shutil.copytree(built, downloaded)
        release.verify_assets(built, downloaded)
        for name in ("ck-mc-linux-x64.zip", *DOC_NAMES, *CAUSE_NAMES):
            path = downloaded / name
            path.write_bytes(b"xyz")
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, rf"downloaded {re.escape(name)} differs"):
                release.verify_assets(built, downloaded)
            path.write_bytes(b"abc")

    def test_remote_tag_peels_annotated_tag_and_refuses_changed_commit(self):
        ref = json.dumps({"object": {"type": "tag", "sha": "b" * 40}})
        for revision in (SHA, "c" * 40):
            commit = json.dumps({"object": {"type": "commit", "sha": revision}})
            with patch.object(release.subprocess, "check_output", side_effect=[ref, commit]) as api:
                if revision == SHA:
                    release.verify_remote_tag("cortexkit/magic-context", TAG, SHA)
                else:
                    with self.assertRaisesRegex(ValueError, "no longer points"):
                        release.verify_remote_tag("cortexkit/magic-context", TAG, SHA)
                self.assertEqual(api.call_args_list[0].args[0][-1], f"repos/cortexkit/magic-context/git/ref/tags/{TAG}")
                self.assertEqual(api.call_args_list[1].args[0][-1], f"repos/cortexkit/magic-context/git/tags/{'b' * 40}")

    def candidate_files(self):
        files = self.root / "candidate"
        files.mkdir()
        for name in NAMES:
            (files / name).write_text(f"{name}\n", encoding="utf-8")
        return files

    def answers(self, files, *, tag=None, annotated=None, run=None, message=None):
        """What GitHub says about a tag that publishes `files`, with some of it changed."""
        return [json.dumps(answer) for answer in (
            {"object": dict({"type": "tag", "sha": "b" * 40}, **(tag or {}))},
            {"object": dict({"type": "commit", "sha": SHA}, **(annotated or {})),
             "message": message if message is not None else release.tag_message(VERSION, "42", files)},
            dict({"head_sha": SHA, "path": ".github/workflows/ck-mc-release.yml", "event": "workflow_dispatch",
                  "conclusion": "success"}, **(run or {})),
        )]

    def test_a_tag_publishes_only_the_files_it_names(self):
        files = self.candidate_files()
        repo = "cortexkit/magic-context"
        with patch.object(release.subprocess, "check_output", side_effect=self.answers(files)) as api:
            self.assertEqual(release.candidate(repo, TAG, SHA)[0], "42")
        self.assertEqual([call.args[0][-1] for call in api.call_args_list], [
            f"repos/{repo}/git/ref/tags/{TAG}", f"repos/{repo}/git/tags/{'b' * 40}", f"repos/{repo}/actions/runs/42"])
        answers = self.answers(files)
        with patch.object(release.subprocess, "check_output", side_effect=answers * 3):
            release.verify_candidate(repo, TAG, SHA, files)
            changed = files / "ck-mc-windows-arm64.zip"
            changed.write_text("built a second time\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "are not those of the tag"):
                release.verify_candidate(repo, TAG, SHA, files)
            changed.unlink()
            with self.assertRaisesRegex(ValueError, "wrong asset inventory"):
                release.verify_candidate(repo, TAG, SHA, files)

    def test_a_tag_needs_a_successful_candidate_run_of_its_own_commit(self):
        files = self.candidate_files()
        message = release.tag_message(VERSION, "42", files)
        for change, reason in (
            ({"run": {"head_sha": "c" * 40}}, "no successful candidate build"),
            ({"run": {"path": ".github/workflows/ci.yml"}}, "no successful candidate build"),
            ({"run": {"event": "push"}}, "no successful candidate build"),
            ({"run": {"conclusion": "failure"}}, "no successful candidate build"),
            ({"run": {"conclusion": None}}, "no successful candidate build"),
            ({"annotated": {"sha": "c" * 40}}, "doesn't point at"),
            ({"annotated": {"type": "tree"}}, "doesn't point at"),
            ({"tag": {"type": "commit"}}, "no annotated tag"),
            ({"message": f"ck-mc {VERSION}\n"}, "doesn't name its candidate"),
            ({"message": message + "Candidate-Run: 43\n"}, "doesn't name its candidate"),
            ({"message": message.replace("ck-mc-linux-x64.zip\n", "ck-mc-linux-x86.zip\n")}, "wrong asset inventory"),
        ):
            with self.subTest(change=change), \
                 patch.object(release.subprocess, "check_output", side_effect=self.answers(files, **change)), \
                 self.assertRaisesRegex(ValueError, reason):
                release.candidate("cortexkit/magic-context", TAG, SHA)
        # GitHub adds the workflow's ref to the path of some runs.
        with patch.object(release.subprocess, "check_output", side_effect=self.answers(
                files, run={"path": ".github/workflows/ck-mc-release.yml@refs/heads/train/check-next"})):
            self.assertEqual(release.candidate("cortexkit/magic-context", TAG, SHA)[0], "42")

    def test_the_tag_message_refuses_a_folder_or_run_that_is_not_a_candidate(self):
        files = self.candidate_files()
        with self.assertRaisesRegex(ValueError, "number of a workflow run"):
            release.tag_message(VERSION, "latest", files)
        (files / "notes.txt").write_text("mine\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "wrong asset inventory"):
            release.tag_message(VERSION, "42", files)

    def test_glibc_floor_checks_requirements_not_definitions(self):
        defined = "  0x0010: Rev: 1  Flags: none  Index: 3  Cnt: 1  Name: GLIBC_2.38\n"
        needs = "  0x0020:   Name: GLIBC_2.28  Flags: none  Version: 2\n"
        self.assertEqual(release.glibc_requirements(defined + needs), ["GLIBC_2.28"])
        for version in ("2.28.1", "2.29", "2.38", "ABI_DT_RELR"):
            with self.assertRaisesRegex(ValueError, "exceeds the GLIBC_2.28 floor"):
                release.glibc_requirements(defined + needs.replace("2.28", version))


class LastReleaseTests(unittest.TestCase):
    """The `source` step in a repository of its own, whose branch is ready to become beta.11."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        package = 'name = "mc-module"\nversion = "1.0.0-beta.11"\n'
        manifest = self.root / "crates/mc-module/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text(f"[package]\n{package}", encoding="utf-8")
        (self.root / "Cargo.lock").write_text(f"[[package]]\n{package}", encoding="utf-8")
        self.git("init", "--quiet", "--initial-branch", "main")
        self.git("add", ".")
        self.commit("start")

    def git(self, *args):
        settings = ("user.name=Release test", "user.email=release@example.invalid",
                    "commit.gpgSign=false", "tag.gpgSign=false")
        return subprocess.check_output(
            ["git", "-C", str(self.root), *(part for setting in settings for part in ("-c", setting)), *args],
            text=True, stderr=subprocess.STDOUT, timeout=30)

    def commit(self, subject):
        self.git("commit", "--quiet", "--allow-empty", "-m", subject)

    def tag(self, name):
        # A release's tag is annotated, so it is no commit itself.
        self.git("tag", "-a", "-m", name, name)

    def beside(self, *tags):
        """Tag the second of two commits that main doesn't have."""
        self.git("switch", "--quiet", "--create", f"beside-{tags[0]}", "main")
        self.commit("first repair")
        self.commit("second repair")
        for name in tags:
            self.tag(name)
        self.git("switch", "--quiet", "main")

    def source(self, *args):
        """The exit status of `source` with what it wrote to its two streams."""
        out, err = io.StringIO(), io.StringIO()
        status = 0
        with patch.object(release, "ROOT", self.root), patch.object(sys, "argv", ["release", "source", *args]), \
             contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                release.main()
            except SystemExit as exit:
                status = exit.code
        return status, out.getvalue(), err.getvalue()

    def test_source_passes_and_says_so_before_the_first_release(self):
        # The tag being made, one of a rehearsal, and one of the time before these versions.
        self.beside("ck-mc-v1.0.0-beta.11", "ck-mc-rehearsal-1.0.0-beta.10", "ck-mc-alpha.22464bf2")
        for args in ((), ("--tag", "ck-mc-v1.0.0-beta.11"), ("--tag", "ck-mc-rehearsal-1.0.0-beta.11")):
            with self.subTest(args=args):
                status, out, err = self.source(*args)
                self.assertEqual((status, out), (0, "1.0.0-beta.11\n"))
                self.assertIn("No earlier ck-mc release is tagged", err)

    def test_source_refuses_a_candidate_without_the_last_releases_commits(self):
        self.beside("ck-mc-v1.0.0-beta.10")
        self.commit("work on main")
        status, out, err = self.source()
        self.assertEqual((status, out), (1, ""))
        self.assertIn("lacks 2 commit(s) of the last release, ck-mc-v1.0.0-beta.10", err)
        command = re.search(r"List them with: git (log .+)", err)
        assert command, "the refusal names no command"
        listed = self.git(*command[1].split())
        self.assertEqual([line.split(" ", 1)[1] for line in listed.splitlines()], ["second repair", "first repair"])
        self.git("merge", "--quiet", "--no-edit", "ck-mc-v1.0.0-beta.10")
        status, out, err = self.source()
        self.assertEqual((status, out), (0, "1.0.0-beta.11\n"))
        self.assertIn("contains the last release, ck-mc-v1.0.0-beta.10", err)

    def test_a_beta_is_later_than_every_alpha(self):
        self.beside("ck-mc-v1.0.0-beta.1")
        self.tag("ck-mc-v1.0.0-alpha9")
        status, _, err = self.source()
        self.assertEqual(status, 1)
        self.assertIn("the last release, ck-mc-v1.0.0-beta.1", err)

    def test_source_takes_the_release_with_the_highest_number_for_the_last(self):
        self.beside("ck-mc-v1.0.0-beta.9")
        self.tag("ck-mc-v1.0.0-beta.10")
        self.assertEqual(self.source()[0], 0)
        self.git("tag", "--delete", "ck-mc-v1.0.0-beta.10")
        status, _, err = self.source()
        self.assertEqual(status, 1)
        self.assertIn("ck-mc-v1.0.0-beta.9", err)


class MacOSReleaseTests(unittest.TestCase):
    arch = "arm64"
    app = "CortexKit.app"
    program = "CortexKit.app/Contents/MacOS/ck-mc"
    notices = "CortexKit.app/Contents/Resources/THIRD-PARTY-NOTICES.md"
    resources = {
        notices: b"notices\n",
        "CortexKit.app/Contents/Info.plist": b"info plist",
        "CortexKit.app/Contents/Resources/CortexKit.icns": b"icon",
        "CortexKit.app/Contents/_CodeSignature/CodeResources": b"signature",
    }

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.target = f"darwin-{self.arch}"
        self.archive = self.root / f"ck-mc-{self.target}.zip"
        self.files = {self.program: macho_fixture(self.arch), **self.resources}

    def pack_fixture(self, files, *, link=None):
        with ZipFile(self.archive, "w") as archive:
            for name, data in files.items():
                entry = ZipInfo(name)
                entry.create_system = 3  # Unix file modes
                if name == link:
                    mode = stat.S_IFLNK | 0o777
                elif name.endswith("/"):
                    mode = stat.S_IFDIR | 0o755
                else:
                    mode = stat.S_IFREG | (0o755 if name.rsplit("/", 1)[-1] == "ck-mc" else 0o644)
                entry.external_attr = mode << 16
                archive.writestr(entry, data)

    def verify(self, version=VERSION, revision=SHA):
        release.verify_target(self.root, self.target, version, revision)

    def healthy_output(self, command, *, libraries=("/usr/lib/libSystem.B.dylib",), **_kwargs):
        if command[:2] == ["otool", "-L"]:
            return otool_fixture(command[2], *libraries)
        return {"--version": REPORT + "\n", "--print-fences": FENCES + "\n",
                "--print-store-needs": NEEDS + "\n", "--causes": CAUSES.encode("utf-8")}[command[1]]

    def test_macos_requires_signed_app_packaging(self):
        (self.root / "ck-mc").write_bytes(self.files[self.program])
        (self.root / "THIRD-PARTY-NOTICES.md").write_bytes(b"notices\n")
        with self.assertRaisesRegex(ValueError, "use macos-module-app"):
            release.pack(self.root, self.root / "assets", self.target)
        self.assertFalse((self.root / "assets").exists())

    def test_macos_probes_the_program_inside_the_unpacked_app(self):
        for ticket in (False, True):
            with self.subTest(ticket=ticket):
                files = dict(self.files)
                if ticket:
                    files["CortexKit.app/"] = b""
                    files["CortexKit.app/Contents/CodeResources"] = b"notarization ticket"
                self.pack_fixture(files)
                calls = []

                def signcheck(command, *, check):
                    app = Path(command[-1])
                    self.assertEqual(command[:-1], ["codesign", "--verify", "--strict"])
                    self.assertTrue(check)
                    self.assertEqual(app.name, self.app)
                    calls.append(("codesign", app))

                def probe(command, **_kwargs):
                    is_otool = command[:2] == ["otool", "-L"]
                    program = Path(command[2] if is_otool else command[0])
                    self.assertEqual(program.parts[-4:], (self.app, "Contents", "MacOS", "ck-mc"))
                    app = program.parents[2]
                    for name, data in files.items():
                        if not name.endswith("/"):
                            self.assertEqual((app.parent / name).read_bytes(), data)
                    self.assertEqual(stat.S_IMODE(program.stat().st_mode), 0o755)
                    if is_otool:
                        calls.append(("otool", app))
                        return otool_fixture(program, "/usr/lib/libSystem.B.dylib",
                                             "/System/Library/Frameworks/Security.framework/Versions/A/Security")
                    calls.append((command[1], app))
                    return {"--version": REPORT + "\n", "--print-fences": FENCES + "\n",
                            "--print-store-needs": NEEDS + "\n",
                            "--causes": CAUSES.encode("utf-8")}[command[1]]

                with patch.object(release.subprocess, "run", side_effect=signcheck), patch.object(
                    release.subprocess, "check_output", side_effect=probe
                ):
                    self.verify()
                self.assertEqual([command for command, _ in calls],
                                 ["codesign", "otool", "--version", "--print-fences", "--print-store-needs", "--causes"])
                self.assertEqual(len({app for _, app in calls}), 1)
                self.assertTrue(self.archive.with_suffix(".zip.sha256").is_file())
                record = json.loads(self.archive.with_suffix(".probe.json").read_text(encoding="utf-8"))
                self.assertEqual(record["reports"], REPORT)
                self.assertEqual(record["fences"], FENCES)
                self.assertEqual(record["needs"], NEEDS)
                self.assertEqual(record["causes"], CAUSES)

    def assert_zip_rejected(self, reason):
        with patch.object(release.subprocess, "run") as signature, patch.object(
            release.subprocess, "check_output", side_effect=[REPORT + "\n", FENCES + "\n"]
        ) as probe:
            with self.assertRaisesRegex(ValueError, reason):
                self.verify()
            signature.assert_not_called()
            probe.assert_not_called()
        self.assert_no_probe_records()

    def assert_no_probe_records(self):
        self.assertFalse(self.archive.with_suffix(".zip.sha256").exists())
        self.assertFalse(self.archive.with_suffix(".probe.json").exists())

    def test_macos_refuses_the_legacy_bare_program_zip(self):
        self.pack_fixture({"ck-mc": self.files[self.program], "THIRD-PARTY-NOTICES.md": b"notices\n"})
        self.assert_zip_rejected(r"unexpected \['THIRD-PARTY-NOTICES.md', 'ck-mc'\]")

    def test_macos_refuses_missing_notices(self):
        self.pack_fixture({name: data for name, data in self.files.items() if name != self.notices})
        self.assert_zip_rejected(r"missing .*Contents/Resources/THIRD-PARTY-NOTICES\.md")

    def test_macos_refuses_extra_files(self):
        for name in ("README", "CortexKit.app/Contents/Resources/extra"):
            with self.subTest(name=name):
                self.pack_fixture({**self.files, name: b"extra file"})
                self.assert_zip_rejected(rf"unexpected \['{re.escape(name)}'\]")

    def test_macos_refuses_links_in_place_of_bundle_files(self):
        self.pack_fixture({**self.files, self.notices: b"../Info.plist"}, link=self.notices)
        self.assert_zip_rejected("not a link or special file")

    def test_macos_refuses_wrong_version_or_revision(self):
        self.pack_fixture(self.files)
        for version, revision in (("1.0.0-beta.30", SHA), (VERSION, "b" * 40)):
            with self.subTest(version=version, revision=revision), patch.object(
                release.subprocess, "run"
            ), patch.object(release.subprocess, "check_output", side_effect=self.healthy_output) as probe:
                with self.assertRaisesRegex(ValueError, "--version reported"):
                    self.verify(version, revision)
                self.assertEqual([call.args[0][1] for call in probe.call_args_list], ["-L", "--version"])
                self.assert_no_probe_records()

    def test_macos_refuses_a_zip_named_for_the_other_cpu(self):
        other = "x64" if self.arch == "arm64" else "arm64"
        self.pack_fixture({**self.files, self.program: macho_fixture(other)})
        with patch.object(release.subprocess, "run"), patch.object(
            release.subprocess, "check_output", side_effect=self.healthy_output
        ) as probe:
            with self.assertRaisesRegex(ValueError, f"Mach-O CPU does not match {self.arch}"):
                self.verify()
            probe.assert_not_called()
        self.assert_no_probe_records()

    def test_macos_refuses_universal_or_truncated_headers(self):
        fat = b"\xca\xfe\xba\xbe\x00\x00\x00\x02" + bytes(40)
        for image in (fat, macho_fixture(self.arch)[:8]):
            with self.subTest(image=image):
                self.pack_fixture({**self.files, self.program: image})
                with patch.object(release.subprocess, "run"), patch.object(release.subprocess, "check_output") as probe:
                    with self.assertRaisesRegex(ValueError, "single-architecture 64-bit Mach-O header"):
                        self.verify()
                    probe.assert_not_called()
                self.assert_no_probe_records()

    def test_macos_refuses_non_system_libraries_before_launch(self):
        self.pack_fixture(self.files)
        for library in ("/opt/homebrew/opt/openssl/lib/libssl.dylib",
                        "/usr/local/lib/libssl.dylib", "@rpath/libssl.dylib",
                        "/usr/lib/../../opt/libssl.dylib"):
            with self.subTest(library=library), patch.object(release.subprocess, "run"), patch.object(
                release.subprocess, "check_output", side_effect=lambda command, **kwargs: self.healthy_output(
                    command, libraries=("/usr/lib/libSystem.B.dylib", library), **kwargs
                )
            ) as probe:
                with self.assertRaisesRegex(ValueError, f"non-system macOS library: {re.escape(library)}"):
                    self.verify()
                probe.assert_called_once()
                self.assertEqual(probe.call_args.args[0][:2], ["otool", "-L"])
            self.assert_no_probe_records()

    def test_macos_refuses_a_program_that_cannot_start(self):
        self.pack_fixture(self.files)

        def output(command, **_kwargs):
            if command[:2] == ["otool", "-L"]:
                return otool_fixture(command[2], "/usr/lib/libSystem.B.dylib")
            raise OSError("Bad CPU type in executable")

        with patch.object(release.subprocess, "run"), patch.object(release.subprocess, "check_output", side_effect=output):
            with self.assertRaisesRegex(OSError, "Bad CPU type in executable"):
                self.verify()
        self.assert_no_probe_records()


class IntelMacOSReleaseTests(MacOSReleaseTests):
    arch = "x64"


class WindowsReleaseTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.assets = self.root / "assets"
        self.tools = self.root / "MSVC tools"

    def packaged(self, arch, image_arch=None):
        source = self.root / "ck-mc.exe"
        image = pe_fixture(image_arch or arch)
        source.write_bytes(image)
        (self.root / release.NOTICES).write_text("notices\n", encoding="utf-8")
        release.pack(self.root, self.assets, f"windows-{arch}")
        source.write_bytes(b"not the bytes that were packaged")
        return image

    def msvc_environment(self, arch):
        dumpbin = self.tools / "bin" / f"Host{arch}" / arch / "dumpbin.exe"
        dumpbin.parent.mkdir(parents=True, exist_ok=True)
        dumpbin.touch()
        return dumpbin, {
            "VSCMD_VER": "18.0",
            "VSCMD_ARG_HOST_ARCH": arch,
            "VSCMD_ARG_TGT_ARCH": arch,
            "VCToolsInstallDir": str(self.tools),
        }

    def verify(self, arch):
        release.verify_target(self.assets, f"windows-{arch}", VERSION, SHA)

    def assert_no_probe_records(self, arch):
        self.assertFalse((self.assets / f"ck-mc-windows-{arch}.zip.sha256").exists())
        self.assertFalse((self.assets / f"ck-mc-windows-{arch}.probe.json").exists())

    def test_windows_scans_the_final_zip_member_before_probing_both_native_targets(self):
        for arch in ("x64", "arm64"):
            with self.subTest(arch=arch):
                image = self.packaged(arch)
                dumpbin, env = self.msvc_environment(arch)
                events = []

                def scan(command, **kwargs):
                    self.assertEqual(command[:3], [str(dumpbin), "/NOLOGO", "/DEPENDENTS"])
                    self.assertEqual(Path(command[3]).name, "ck-mc.exe")
                    self.assertEqual(Path(command[3]).read_bytes(), image)
                    self.assertFalse(kwargs.get("shell", False))
                    events.append(("imports", Path(command[3])))
                    return subprocess.CompletedProcess(command, 0, IMAGE + NORMAL + DELAY + SUMMARY, "")

                def probe(program, flag):
                    events.append((flag, program))
                    return {"--version": REPORT, "--print-fences": FENCES, "--print-store-needs": NEEDS}[flag]

                def causes(command, **_kwargs):
                    self.assertEqual(command[1:], ["--causes"])
                    events.append(("--causes", Path(command[0])))
                    return CAUSES.encode("utf-8")

                with patch.dict("os.environ", env, clear=True), patch.object(
                    release.subprocess, "run", side_effect=scan
                ), patch.object(release, "probe_line", side_effect=probe), patch.object(
                    release.subprocess, "check_output", side_effect=causes
                ):
                    self.verify(arch)
                self.assertEqual([flag for flag, _ in events], ["imports", "--version", "--print-fences", "--print-store-needs", "--causes"])
                self.assertEqual(len({program for _, program in events}), 1)
                self.assertTrue((self.assets / f"ck-mc-windows-{arch}.zip.sha256").is_file())
                self.assertTrue((self.assets / f"ck-mc-windows-{arch}.probe.json").is_file())

    def test_windows_zip_rejects_normal_and_delay_runtime_imports(self):
        arch = "x64"
        self.packaged(arch)
        _, env = self.msvc_environment(arch)
        for section, allowed, forbidden in ((NORMAL, "KERNEL32.dll", "VCRUNTIME140_1.dll"),
                                            (DELAY, "msvcp_win.dll", "MsVcP140_ATOMIC_WAIT.DLL"),
                                            (DELAY, "msvcp_win.dll", "ucrtbased.dll")):
            with self.subTest(forbidden=forbidden):
                output = (IMAGE + NORMAL + DELAY + SUMMARY).replace(section, section.replace(allowed, forbidden))
                result = subprocess.CompletedProcess([], 0, output, "")
                with patch.dict("os.environ", env, clear=True), patch.object(
                    release.subprocess, "run", return_value=result
                ), patch.object(release, "probe_line", side_effect=[REPORT, FENCES]) as probe:
                    with self.assertRaisesRegex(ValueError, rf"non-inbox VC runtime imports: {re.escape(forbidden)}"):
                        self.verify(arch)
                    probe.assert_not_called()
                self.assert_no_probe_records(arch)

    def test_windows_refuses_unreadable_dumpbin_results(self):
        arch = "arm64"
        self.packaged(arch)
        _, env = self.msvc_environment(arch)
        complete = IMAGE + NORMAL + SUMMARY
        for stdout, stderr, message in (
            ("File Type: COFF OBJECT\n" + NORMAL + SUMMARY, "", "did not identify a PE image"),
            (IMAGE + NORMAL, "", "did not list a complete set"),
            (IMAGE + NORMAL + "  Image has the following delay load dependencies:\n" + SUMMARY,
             "", "empty dependency section"),
            (IMAGE + NORMAL + DELAY.replace("msvcp_win.dll", "unreadable") + SUMMARY,
             "", "unexpected dumpbin dependency line"),
            (complete, "could not read input", "reported a diagnostic"),
            (complete + "LINK : warning LNK9999: unreadable imports\n", "", "reported a diagnostic"),
        ):
            with self.subTest(message=message):
                result = subprocess.CompletedProcess([], 0, stdout, stderr)
                with patch.dict("os.environ", env, clear=True), patch.object(
                    release.subprocess, "run", return_value=result
                ), patch.object(release, "probe_line") as probe:
                    with self.assertRaisesRegex(ValueError, message):
                        self.verify(arch)
                    probe.assert_not_called()
                self.assert_no_probe_records(arch)

    def test_windows_refuses_missing_or_failed_msvc_tools(self):
        arch = "arm64"
        self.packaged(arch)
        dumpbin, env = self.msvc_environment(arch)
        with patch.dict("os.environ", dict(env, VSCMD_ARG_HOST_ARCH="x64"), clear=True):
            with self.assertRaisesRegex(ValueError, "expected the native arm64 MSVC developer environment"):
                self.verify(arch)
        with patch.dict("os.environ", env, clear=True), patch.object(
            release.subprocess, "run", side_effect=subprocess.CalledProcessError(1, [], stderr="tool failed")
        ):
            with self.assertRaisesRegex(ValueError, r"dumpbin failed \(exit 1\): tool failed"):
                self.verify(arch)
        dumpbin.unlink()
        with patch.dict("os.environ", env, clear=True):
            with self.assertRaisesRegex(ValueError, "MSVC dumpbin not found"):
                self.verify(arch)
        self.assert_no_probe_records(arch)

    def test_windows_refuses_wrong_architecture_even_if_it_might_run(self):
        self.packaged("arm64", image_arch="x64")
        with self.assertRaisesRegex(ValueError, "PE machine does not match arm64"):
            self.verify("arm64")
        self.assert_no_probe_records("arm64")

    def test_windows_refuses_extra_members_and_a_malformed_executable(self):
        self.assets.mkdir()
        archive = self.assets / "ck-mc-windows-x64.zip"
        with ZipFile(archive, "w") as output:
            output.writestr("ck-mc.exe", pe_fixture("x64"))
            output.writestr(release.NOTICES, "notices")
            output.writestr("../helper&echo.node", pe_fixture("x64"))
        with self.assertRaisesRegex(ValueError, "expected only nonempty ck-mc.exe and THIRD-PARTY-NOTICES.md"):
            self.verify("x64")
        with ZipFile(archive, "w") as output:
            output.writestr("ck-mc.exe", b"MZ invalid")
            output.writestr(release.NOTICES, "notices")
        with self.assertRaisesRegex(ValueError, "missing PE header"):
            self.verify("x64")
        self.assert_no_probe_records("x64")


if __name__ == "__main__":
    unittest.main()
