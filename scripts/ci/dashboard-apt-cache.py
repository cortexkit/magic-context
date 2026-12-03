#!/usr/bin/env python3
"""Manage completed dashboard APT archives, not APT's locks or partial downloads."""

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sys
import time


PLAN_RECORD = re.compile(r"'.*' (\S+\.deb) ([0-9]+) SHA256:([a-fA-F0-9]{64})")


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as archive:
        for block in iter(lambda: archive.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def prune(archives, plan):
    started = time.monotonic()
    expected = {}
    try:
        for line in plan.read_text().splitlines():
            match = PLAN_RECORD.fullmatch(line)
            if match:
                name, size, digest = match.groups()
                expected[name] = (int(size), digest.lower())
    except (OSError, UnicodeError):
        expected.clear()

    paths = list(archives.glob("*.deb"))
    kept = 0
    for path in paths:
        entry = expected.get(path.name)
        if not path.is_symlink() and path.is_file() and entry:
            try:
                if path.stat().st_size == entry[0] and sha256(path) == entry[1]:
                    kept += 1
                    continue
            except OSError:
                pass
        if not path.is_symlink() and path.is_dir():
            shutil.rmtree(path)
        else:
            path.unlink()
    print(f"Verified {kept}/{len(paths)} cached APT archives in {time.monotonic() - started:.3f}s", flush=True)


def append_env(file, **entries):
    with open(os.environ[file], "a") as output:
        for name, value in entries.items():
            print(f"{name}={value}", file=output)


def prepare(packages):
    if os.environ.get("GITHUB_ACTIONS") != "true" or not os.environ.get("ImageVersion"):
        return
    archives = Path("/tmp/dashboard-apt-archives")
    # RUNNER_TEMP is below a runner home that _apt cannot traverse. Hosted
    # jobs have separate VMs; a fixed path here keeps the Actions cache version stable.
    archives.mkdir(exist_ok=True, mode=0o755)
    archives.chmod(0o755)
    runner = f"{os.environ['RUNNER_OS']}-{os.environ['RUNNER_ARCH']}-dashboard-apt-"
    image = f"{runner}{os.environ['ImageOS']}-{os.environ['ImageVersion']}-"
    package_hash = hashlib.sha256("\0".join(packages).encode()).hexdigest()
    prefix = f"{image}{package_hash}-"
    append_env("GITHUB_OUTPUT", path=archives / "*.deb", runner=runner, image=image, prefix=prefix)
    append_env("GITHUB_ENV", DASHBOARD_APT_ARCHIVES=archives, DASHBOARD_APT_CACHE_PREFIX=prefix)


def manifest(archives):
    return {
        path.name: sha256(path)
        for path in archives.glob("*.deb")
        if not path.is_symlink() and path.is_file()
    }


def inventory_path():
    return Path(os.environ["RUNNER_TEMP"]) / "dashboard-apt-before.json"


def save_key():
    prefix = os.environ.get("DASHBOARD_APT_CACHE_PREFIX")
    if not prefix or not inventory_path().is_file():
        return
    before = json.loads(inventory_path().read_text())
    after = manifest(Path(os.environ["DASHBOARD_APT_ARCHIVES"]))
    # Pruning stale archives alone doesn't make a new cache worth uploading.
    if not any(before.get(name) != digest for name, digest in after.items()):
        return
    contents = hashlib.sha256(json.dumps(after, sort_keys=True).encode()).hexdigest()
    append_env("GITHUB_OUTPUT", key=f"{prefix}{contents}")


if __name__ == "__main__":
    command, *args = sys.argv[1:]
    if command == "prepare":
        prepare(args)
    elif command == "verify":
        prune(*map(Path, args))
    elif command == "snapshot":
        inventory_path().write_text(json.dumps(manifest(Path(args[0]))))
    elif command == "save-key":
        save_key()
    else:
        sys.exit(f"Unknown APT cache command: {command}")
