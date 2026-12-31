#!/usr/bin/env python3
"""Check release source, probe the shipped ZIPs, and verify a tag's candidate and draft."""

import argparse
from collections import Counter
import filecmp
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from zipfile import ZIP_DEFLATED, BadZipFile, ZipFile

from check_windows_imports import check_imports, msvc_dumpbin


MACOS_TARGETS = ("darwin-arm64", "darwin-x64")
TARGETS = (*MACOS_TARGETS, "linux-x64", "linux-arm64", "windows-x64", "windows-arm64")
MACOS_CPUS = {"arm64": 0x0100000C, "x64": 0x01000007}
WINDOWS_MACHINES = {"x64": 0x8664, "arm64": 0xAA64}
BIN = "ck-mc"
NOTICES = "THIRD-PARTY-NOTICES.md"
MACOS_APP = "CortexKit.app"
MACOS_PROGRAM = f"{MACOS_APP}/Contents/MacOS/{BIN}"
# Match the bundle written by the macos-module-app action. Its workflow check
# requires Apple's ticket attached to the app; the probe also runs on ad-hoc builds.
MACOS_FILES = {
    MACOS_PROGRAM,
    f"{MACOS_APP}/Contents/Info.plist",
    f"{MACOS_APP}/Contents/Resources/CortexKit.icns",
    f"{MACOS_APP}/Contents/Resources/{NOTICES}",
    f"{MACOS_APP}/Contents/_CodeSignature/CodeResources",
}
MACOS_TICKET = f"{MACOS_APP}/Contents/CodeResources"
MACOS_DIRECTORIES = {f"{parent}/" for name in MACOS_FILES for parent in PurePosixPath(name).parents
                     if parent != PurePosixPath(".")}
MANIFEST = "release-manifest.json"
MODULE_PAGE = "module-magic-context.md"
CAUSE_LIST = "causes-magic-context.json"
CAUSE_LIST_CHECKSUM = f"{CAUSE_LIST}.sha256"
MODULE_PAGE_CHECKSUM = f"{MODULE_PAGE}.sha256"
# The first public core that reads `x-ck-guards` in a settings schema; an older one
# refuses the whole declaration for that word. The manifest has one value for all
# systems.
REQUIRES_CORE = "0.25.68"
GLIBC_FLOOR = (2, 28)
ROOT = Path(__file__).resolve().parents[1]
RELEASE_WORKFLOW = ".github/workflows/ck-mc-release.yml"
# After alpha9 comes beta.1. Versions are compared as SemVer does it, and there "alpha10" is older than
# "alpha9": without a dot, the number is part of the word. An update to it would never be offered.
VERSION = re.compile(r"1\.0\.0-(alpha|beta\.)(0|[1-9][0-9]*)")


def order(version):
    """Where a version stands among the releases, or None for a name that no release can have."""
    match = VERSION.fullmatch(version)
    if not match or (match[1] == "alpha" and len(match[2]) > 1):
        return None
    return match[1], int(match[2])


def release_tag(version):
    if not order(version):
        raise ValueError(f"expected Cargo version 1.0.0-beta.N, or 1.0.0-alphaN up to 9, got {version!r}")
    return f"ck-mc-v{version}"


def check_tag(version, tag):
    expected = release_tag(version)
    # A rehearsal's tag goes through every step of a release but the last.
    if tag not in (expected, f"ck-mc-rehearsal-{version}"):
        raise ValueError(f"tag {tag!r} does not match Cargo version {version} (expected {expected})")


def git(root, *args):
    return subprocess.check_output(["git", "-C", str(root), *args], text=True, timeout=60)


def last_released(root, version):
    """The tag of the newest release other than `version`, or None before the first one.

    A rehearsal's tag has another prefix and published nothing. The numbers are compared because as text
    beta.10 comes before beta.9.
    """
    prefix = "ck-mc-v"
    released = {}
    for tag in git(root, "tag", "--list", f"{prefix}*").splitlines():
        place = order(tag.removeprefix(prefix))
        if place and tag != release_tag(version):
            released[place] = tag
    return released[max(released)] if released else None


def check_released(root, version):
    """Refuse a candidate without the last release's commits: its users would lose the repairs in them.

    A branch's own diff can't show them, because it starts where the branch left the release.
    """
    released = last_released(root, version)
    # The release workflow takes the whole standard output of `source` as the version.
    if released is None:
        print("No earlier ck-mc release is tagged, so there is none whose commits could be missing", file=sys.stderr)
        return
    revision = git(root, "rev-parse", "--verify", "HEAD").strip()
    missing = f"{revision}..refs/tags/{released}"
    count = int(git(root, "rev-list", "--count", missing))
    if count:
        raise ValueError(f"{revision} lacks {count} commit(s) of the last release, {released}; "
                         f"merge that tag. List them with: git log --oneline {missing}")
    print(f"{revision} contains the last release, {released}", file=sys.stderr)


def cargo_versions(root):
    import tomllib

    manifest = root / "crates/mc-module/Cargo.toml"
    lock = root / "Cargo.lock"
    with manifest.open("rb") as source:
        package = tomllib.load(source)["package"]
    with lock.open("rb") as source:
        packages = tomllib.load(source)["package"]
    locked = [entry["version"] for entry in packages if entry["name"] == "mc-module"]
    if package["name"] != "mc-module" or locked != [package["version"]]:
        raise ValueError("mc-module Cargo.toml and Cargo.lock do not agree")
    return manifest, lock, package["version"]


def set_version(root, version):
    release_tag(version)
    manifest, lock, previous = cargo_versions(root)
    if previous == version:
        return
    old = re.escape(previous)
    edits = []
    for path, section in ((manifest, r"\[package\]\n(?:(?!\[)[^\n]*\n)*?"),
                          (lock, r'\[\[package\]\]\nname = "mc-module"\n')):
        text, changes = re.subn(rf'(?m)^({section}version = "){old}("$)',
                                rf'\g<1>{version}\2', path.read_text(encoding="utf-8"))
        if changes != 1:
            raise ValueError(f"expected exactly one mc-module version to update in {path}")
        edits.append((path, text))
    for path, text in edits:
        path.write_text(text, encoding="utf-8")


def version_line(version, revision):
    release_tag(version)
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("expected a full 40-character Git commit SHA")
    return f"{BIN} {version} ({revision})"


def filename(target):
    return f"{BIN}-{target}.zip"


def executable_name(target):
    return f"{BIN}.exe" if target.startswith("windows-") else BIN


def probe_name(target):
    return f"{BIN}-{target}.probe.json"


def archive_names():
    archives = {filename(target) for target in TARGETS}
    return archives | {f"{name}.sha256" for name in archives}


def release_asset_names():
    return archive_names() | {MANIFEST, MODULE_PAGE, MODULE_PAGE_CHECKSUM, CAUSE_LIST, CAUSE_LIST_CHECKSUM}


def require_names(actual, expected):
    counts = Counter(actual)
    missing = expected - counts.keys()
    extra = counts.keys() - expected
    duplicates = sorted(name for name, count in counts.items() if count > 1)
    if missing or extra or duplicates:
        raise ValueError(f"wrong asset inventory: missing {sorted(missing)}; unexpected {sorted(extra)}; "
                         f"duplicates {duplicates}")


def pack(source, directory, target):
    if target in MACOS_TARGETS:
        raise ValueError("use macos-module-app to package the signed macOS app")
    directory.mkdir(parents=True, exist_ok=True)
    with ZipFile(directory / filename(target), "x", ZIP_DEFLATED) as archive:
        for member in (executable_name(target), NOTICES):
            archive.write(source / member, arcname=member)


def digest(path):
    with path.open("rb") as source:
        sha = hashlib.sha256()
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            sha.update(chunk)
    return sha.hexdigest()


def sidecar(path, sha):
    return f"{sha}  {path.name}\n".encode("ascii")


# Rosetta translates the whole Intel program before its first start, which
# takes a busy Apple silicon runner longer than an ordinary start may take.
START_LIMIT = 180


def probe_line(program, flag):
    text = subprocess.check_output([str(program), flag], text=True, timeout=START_LIMIT)
    if text.count("\n") != 1 or not text.endswith("\n"):
        raise ValueError(f"{flag} must print exactly one line, got {text!r}")
    return text[:-1]


def cause_list(text):
    if not isinstance(text, str) or not isinstance(json.loads(text), dict):
        raise ValueError("--causes must print a JSON object")
    return text.encode("utf-8")


def parse_fences(fences, flag="--print-fences"):
    match = re.fullmatch(r"mc\.db=([1-9][0-9]*) sessions\.db=([1-9][0-9]*)", fences)
    if not match:
        raise ValueError(f"unexpected {flag}: {fences!r}")
    return {"mc.db": int(match[1]), "sessions.db": int(match[2])}


def check_store_versions(fences, needs):
    supported = parse_fences(fences)
    required = parse_fences(needs, "--print-store-needs")
    for store, version in required.items():
        if version > supported[store]:
            raise ValueError(f"{store}: needed schema {version} exceeds supported schema {supported[store]}")
    return supported, required


def check_windows_program(program, arch):
    # Windows on ARM can run x64 executables, so a successful probe alone does not prove the ZIP's architecture.
    with program.open("rb") as source:
        dos_header = source.read(64)
        pe_offset = int.from_bytes(dos_header[60:64], "little")
        if dos_header[:2] != b"MZ" or pe_offset < 64:
            raise ValueError(f"{program}: missing PE header")
        source.seek(pe_offset)
        header = source.read(6)
    if header[:4] != b"PE\0\0" or len(header) != 6:
        raise ValueError(f"{program}: missing PE header")
    if int.from_bytes(header[4:], "little") != WINDOWS_MACHINES[arch]:
        raise ValueError(f"{program}: PE machine does not match {arch}")
    check_imports(program, msvc_dumpbin(arch))


def check_macos_program(program, arch):
    # Rosetta can start an Intel program on Apple silicon, so launching it
    # does not prove that the ZIP carries the single architecture it advertises.
    with program.open("rb") as source:
        header = source.read(32)
    if len(header) != 32 or header[:4] != b"\xcf\xfa\xed\xfe":
        raise ValueError(f"{program}: expected a single-architecture 64-bit Mach-O header")
    if int.from_bytes(header[4:8], "little") != MACOS_CPUS[arch]:
        raise ValueError(f"{program}: Mach-O CPU does not match {arch}")

    # A runner can have Homebrew libraries that a customer's Mac does not have.
    listing = subprocess.check_output(["otool", "-L", str(program)], text=True, timeout=15).splitlines()
    if len(listing) < 2 or listing[0] != f"{program}:":
        raise ValueError(f"{program}: otool did not list the Mach-O dependencies")
    for line in listing[1:]:
        library, marker, versions = line.strip().rpartition(" (compatibility version ")
        if not library or not marker or not versions.endswith(")"):
            raise ValueError(f"{program}: unexpected otool dependency line: {line!r}")
        if (not library.startswith(("/usr/lib/", "/System/Library/"))
                or ".." in PurePosixPath(library).parts):
            raise ValueError(f"{program}: non-system macOS library: {library}")


def unpack_macos_app(archive, scratch):
    entries = archive.infolist()
    # ZIP writers may omit explicit directory entries for the allowed files.
    names = [entry.orig_filename for entry in entries]
    require_names(names, MACOS_FILES | (set(names) & (MACOS_DIRECTORIES | {MACOS_TICKET})))
    for entry in entries:
        name = entry.filename
        mode = entry.external_attr >> 16
        kind = stat.S_IFDIR if entry.is_dir() else stat.S_IFREG
        if stat.S_IFMT(mode) not in (0, kind):
            raise ValueError(f"{name}: expected an ordinary ZIP entry, not a link or special file")
        if entry.is_dir():
            continue
        if not entry.file_size:
            raise ValueError(f"{name}: expected a nonempty file")
        if name == MACOS_PROGRAM and mode & 0o111 != 0o111:
            raise ValueError(f"{name}: expected a regular executable for all users")
        target = scratch / name
        target.parent.mkdir(parents=True, exist_ok=True)
        with archive.open(entry) as source, target.open("xb") as destination:
            shutil.copyfileobj(source, destination)
        target.chmod(0o755 if name == MACOS_PROGRAM else 0o644)
    app = scratch / MACOS_APP
    subprocess.run(["codesign", "--verify", "--strict", str(app)], check=True)
    # macOS rejects a copy of the binary outside the app because its signature
    # refers to the bundle's Info.plist.
    return scratch / MACOS_PROGRAM


def unpack_program(archive, path, scratch, target):
    name = executable_name(target)
    entries = {entry.filename: entry for entry in archive.infolist()}
    if (sorted(archive.namelist()) != sorted((name, NOTICES))
            or not all(entry.file_size for entry in entries.values())):
        raise ValueError(f"{path}: expected only nonempty {name} and {NOTICES} at the ZIP root")
    mode = entries[name].external_attr >> 16
    if not target.startswith("windows-") and (not stat.S_ISREG(mode) or not mode & stat.S_IXUSR):
        raise ValueError(f"{path}: expected a regular executable")
    program = scratch / name
    with archive.open(entries[name]) as source, program.open("xb") as destination:
        shutil.copyfileobj(source, destination)
    program.chmod(0o755)
    return program


def verify_target(directory, target, version, revision):
    expected = version_line(version, revision)
    path = directory / filename(target)
    # macOS can delay the first launch of a program in its default TMPDIR.
    macos = target in MACOS_TARGETS
    tmp = "/tmp" if macos and sys.platform == "darwin" else None
    with ZipFile(path) as archive, tempfile.TemporaryDirectory(prefix="ck-mc-probe-", dir=tmp) as scratch:
        if macos:
            program = unpack_macos_app(archive, Path(scratch))
            check_macos_program(program, target.removeprefix("darwin-"))
        else:
            program = unpack_program(archive, path, Path(scratch), target)
        if target.startswith("windows-"):
            check_windows_program(program, target.removeprefix("windows-"))
        reports = probe_line(program, "--version")
        if reports != expected:
            raise ValueError(f"{path}: --version reported {reports!r}, expected {expected!r}")
        fences = probe_line(program, "--print-fences")
        needs = probe_line(program, "--print-store-needs")
        check_store_versions(fences, needs)
        causes = subprocess.check_output([str(program), "--causes"], timeout=START_LIMIT).decode("utf-8")
        cause_list(causes)
    sha = digest(path)
    path.with_suffix(".zip.sha256").write_bytes(sidecar(path, sha))
    (directory / probe_name(target)).write_text(json.dumps({
        "sha256": sha, "reports": reports, "fences": fences, "needs": needs, "causes": causes,
    }) + "\n", encoding="utf-8")
    print(f"{path.name}: {reports}; {fences}")


def assemble(directory, output, version, revision):
    expected = version_line(version, revision)
    require_names((path.name for path in directory.iterdir()),
                  archive_names() | {probe_name(target) for target in TARGETS})
    reports = stores = fences = causes = None
    for target in TARGETS:
        path = directory / filename(target)
        sha = digest(path)
        with (directory / probe_name(target)).open(encoding="utf-8") as source:
            probe = json.load(source)
        if path.with_suffix(".zip.sha256").read_bytes() != sidecar(path, sha) or probe["sha256"] != sha:
            raise ValueError(f"{path}: ZIP does not match its checksum and probe record")
        if probe["reports"] != expected:
            raise ValueError(f"{path}: probe version does not match {expected!r}")
        supported, required = check_store_versions(probe["fences"], probe["needs"])
        if fences is not None and supported != fences:
            raise ValueError(f"{path}: store fences disagree across targets")
        if stores is not None and required != stores:
            raise ValueError(f"{path}: store needs disagree across targets")
        reports, fences, stores = probe["reports"], supported, required
        probed_causes = cause_list(probe.get("causes"))
        if causes is not None and causes != probed_causes:
            raise ValueError(f"{path}: published causes disagree across targets")
        causes = probed_causes
    # The assembly job checks out the same commit that produced the binaries.
    page_source = ROOT / "docs/module/magic-context.md"
    page_bytes = page_source.read_bytes()
    if not page_bytes.strip():
        raise ValueError(f"{page_source}: the module page is empty")
    output.mkdir(parents=True)
    for name in sorted(archive_names()):
        shutil.copyfile(directory / name, output / name)
    page = output / MODULE_PAGE
    page.write_bytes(page_bytes)
    (output / MODULE_PAGE_CHECKSUM).write_bytes(sidecar(page, digest(page)))
    cause_file = output / CAUSE_LIST
    cause_file.write_bytes(causes)
    (output / CAUSE_LIST_CHECKSUM).write_bytes(sidecar(cause_file, digest(cause_file)))
    manifest = {
        "requires_core": REQUIRES_CORE,
        "binaries": {BIN: {"reports": reports}},
        "stores": stores,
        "formats": {"shared-memories": 1},
        "restore": {"how": "copy", "after": ["entorhinal"], "replaces": "entries", "aside": ["agent-data"]},
    }
    (output / MANIFEST).write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"Assembled {len(TARGETS)} probed ZIPs, the module page and causes with checksums, plus the release manifest")


def verify_assets(built, downloaded):
    expected = release_asset_names()
    for directory in (built, downloaded):
        require_names((path.name for path in directory.iterdir() if path.is_file()), expected)
        require_names((path.name for path in directory.iterdir()), expected)
    for name in sorted(expected):
        if not filecmp.cmp(built / name, downloaded / name, shallow=False):
            raise ValueError(f"downloaded {name} differs from built bytes")
    print(f"Verified all {len(expected)} downloaded release files by name and content")


def verify_draft(release, tag):
    if release["tagName"] != tag or release["isDraft"] is not True or release["isPrerelease"] is not True:
        raise ValueError(f"expected a draft prerelease for {tag}")
    require_names((asset["name"] for asset in release["assets"]), release_asset_names())


def github(repo, route):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{repo}/{route}"], timeout=30))


def verify_remote_tag(repo, tag, revision):
    target = github(repo, f"git/ref/tags/{tag}")["object"]
    # The publish script creates annotated tags, but GitHub also permits lightweight and nested tags.
    seen = set()
    while target["type"] == "tag" and target["sha"] not in seen:
        seen.add(target["sha"])
        target = github(repo, f"git/tags/{target['sha']}")["object"]
    if target["type"] != "commit" or target["sha"] != revision:
        raise ValueError(f"tag {tag} no longer points at {revision}; leaving the release as a draft")
    print(f"Verified {tag} still points at {revision}")


def checksum_lines(directory):
    require_names((path.name for path in directory.iterdir()), release_asset_names())
    return [f"{digest(directory / name)}  {name}" for name in sorted(release_asset_names())]


def tag_message(version, run, directory):
    """The text of the tag that publishes a candidate: the run that built it, and what its files are."""
    release_tag(version)
    if not re.fullmatch(r"[1-9][0-9]*", run):
        raise ValueError(f"expected the number of a workflow run, got {run!r}")
    return "\n".join([f"ck-mc {version}", "", f"Candidate-Run: {run}", "", *checksum_lines(directory)]) + "\n"


def read_tag_message(message):
    runs = re.findall(r"(?m)^Candidate-Run: ([1-9][0-9]*)$", message)
    if len(runs) != 1:
        raise ValueError("the tag doesn't name its candidate; create it with scripts/publish-ck-mc-release.sh")
    lines = re.findall(r"(?m)^[0-9a-f]{64}  \S+$", message)
    require_names((line.split("  ")[1] for line in lines), release_asset_names())
    return runs[0], lines


def candidate(repo, tag, revision):
    """The run and the checksums that an annotated tag names, once GitHub confirms where the run's files come from."""
    target = github(repo, f"git/ref/tags/{tag}")["object"]
    if target["type"] != "tag":
        raise ValueError(f"{tag} is no annotated tag, so it names no candidate")
    annotated = github(repo, f"git/tags/{target['sha']}")
    if annotated["object"]["type"] != "commit" or annotated["object"]["sha"] != revision:
        raise ValueError(f"tag {tag} doesn't point at {revision}")
    number, lines = read_tag_message(annotated["message"])
    run = github(repo, f"actions/runs/{number}")
    found = (run["head_sha"], run["path"].split("@")[0], run["event"], run["conclusion"])
    if found != (revision, RELEASE_WORKFLOW, "workflow_dispatch", "success"):
        raise ValueError(f"run {number} is no successful candidate build of {revision}: {found}")
    return number, lines


def verify_candidate(repo, tag, revision, directory):
    _, lines = candidate(repo, tag, revision)
    different = sorted(set(checksum_lines(directory)) ^ set(lines))
    if different:
        raise ValueError(f"the candidate's files are not those of the tag: {different}")
    print(f"Verified that all {len(lines)} files are the ones {tag} names")


def glibc_requirements(output):
    # readelf prints Name before Flags for requirements; definitions (exports)
    # have a different layout and do not determine the runnable glibc floor.
    names = re.findall(r"^\s*0x[0-9a-f]+:\s+Name: (GLIBC_\S+)\s+Flags:", output, re.M)
    for name in names:
        version = re.fullmatch(r"GLIBC_([0-9]+(?:\.[0-9]+)+)", name)
        if not version or tuple(map(int, version[1].split("."))) > GLIBC_FLOOR:
            raise ValueError(f"{name} exceeds the GLIBC_{'.'.join(map(str, GLIBC_FLOOR))} floor")
    return names


def check_glibc(binary):
    output = subprocess.check_output(["readelf", "--wide", "--version-info", "--", str(binary)],
                                     env=dict(os.environ, LC_ALL="C"), text=True, timeout=30)
    print(f"{binary}: checked glibc requirements: {', '.join(sorted(set(glibc_requirements(output)))) or 'none'}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    source = commands.add_parser("source")
    source.add_argument("--tag")
    bump = commands.add_parser("set-version")
    bump.add_argument("version")
    pack_args = commands.add_parser("pack")
    pack_args.add_argument("source", type=Path)
    pack_args.add_argument("directory", type=Path)
    pack_args.add_argument("target", choices=TARGETS)
    probe_args = commands.add_parser("verify-target")
    probe_args.add_argument("directory", type=Path)
    probe_args.add_argument("target", choices=TARGETS)
    assembly = commands.add_parser("assemble")
    assembly.add_argument("directory", type=Path)
    assembly.add_argument("output", type=Path)
    for command in (probe_args, assembly):
        command.add_argument("version")
        command.add_argument("revision")
    compare = commands.add_parser("verify-assets")
    compare.add_argument("built", type=Path)
    compare.add_argument("downloaded", type=Path)
    draft = commands.add_parser("verify-draft")
    draft.add_argument("release", type=Path)
    draft.add_argument("tag")
    tag = commands.add_parser("verify-remote-tag")
    tag.add_argument("repo")
    tag.add_argument("tag")
    tag.add_argument("revision")
    message = commands.add_parser("tag-message")
    message.add_argument("version")
    message.add_argument("run")
    message.add_argument("directory", type=Path)
    find = commands.add_parser("candidate-run")
    check = commands.add_parser("verify-candidate")
    for command in (find, check):
        command.add_argument("repo")
        command.add_argument("tag")
        command.add_argument("revision")
    check.add_argument("directory", type=Path)
    glibc = commands.add_parser("check-glibc")
    glibc.add_argument("binary", type=Path)

    args = parser.parse_args()
    try:
        if args.command == "source":
            _, _, version = cargo_versions(ROOT)
            release_tag(version)
            if args.tag is not None:
                check_tag(version, args.tag)
            check_released(ROOT, version)
            print(version)
        elif args.command == "set-version":
            set_version(ROOT, args.version)
        elif args.command == "pack":
            pack(args.source, args.directory, args.target)
        elif args.command == "verify-target":
            verify_target(args.directory, args.target, args.version, args.revision)
        elif args.command == "assemble":
            assemble(args.directory, args.output, args.version, args.revision)
        elif args.command == "verify-assets":
            verify_assets(args.built, args.downloaded)
        elif args.command == "verify-draft":
            verify_draft(json.loads(args.release.read_text(encoding="utf-8")), args.tag)
        elif args.command == "verify-remote-tag":
            verify_remote_tag(args.repo, args.tag, args.revision)
        elif args.command == "tag-message":
            print(tag_message(args.version, args.run, args.directory), end="")
        elif args.command == "candidate-run":
            print(candidate(args.repo, args.tag, args.revision)[0])
        elif args.command == "verify-candidate":
            verify_candidate(args.repo, args.tag, args.revision, args.directory)
        elif args.command == "check-glibc":
            check_glibc(args.binary)
    except (BadZipFile, KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"ck-mc release: {error}\n")


if __name__ == "__main__":
    main()
