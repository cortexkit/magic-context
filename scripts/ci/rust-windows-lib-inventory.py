#!/usr/bin/env python3
"""Check Windows Nextest discovery against Cargo libtest."""

from collections import defaultdict
from importlib import import_module
import json
import os
from pathlib import Path
import re
import runpy
import sys
import xml.etree.ElementTree as ET


def windows_profile():
    # The Windows runner image supplies Python with a TOML parser.
    return import_module("tomllib").loads(Path(".config/nextest.toml").read_text(encoding="utf-8"))["profile"]["ci-windows"]


def windows_cargo_tests():
    manifest = Path(__file__).with_name("rust-windows-lib-requires-cargo.txt")
    names = [name for line in manifest.read_text(encoding="utf-8").splitlines()
             if (name := line.strip()) and not name.startswith("#")]
    for name in names:
        if not re.fullmatch(r"\w+(?:::\w+)*", name) or names.count(name) != 1:
            raise ValueError(f"Invalid or duplicate Cargo-dependent library test: {name}")
    if not names:
        raise ValueError("Missing Cargo-dependent library test names")
    return names


def only_cargo_tests(names):
    return " | ".join(f"test(={name})" for name in names)


def check_cargo_junit(path, names):
    cases = list(ET.parse(path).iter("testcase"))
    executed = sorted(case.attrib["name"] for case in cases)
    if executed != sorted(names):
        raise ValueError(f"Expected exactly the Cargo-dependent library tests {names!r}; ran {executed!r}")
    for case in cases:
        if any(case.find(tag) is not None for tag in ("failure", "error", "skipped")):
            raise ValueError(f"Cargo-dependent library test did not pass: {case.attrib['name']}")
        print(f"PASS: Cargo-dependent library test ran exactly once: {case.attrib['name']}")


def windows_limits(profile, expected=None):
    def minutes(setting):
        if setting["period"] != "60s" or setting["terminate-after"] < 1:
            raise ValueError("Windows test limits must use a positive number of one-minute periods")
        return setting["terminate-after"]

    default = minutes(profile["slow-timeout"])
    limits: defaultdict[str, int] = defaultdict(lambda: default)
    if expected is not None:
        limits.update(dict.fromkeys(expected, default))
    for override in profile["overrides"]:
        for expression in override["filter"].split(" | "):
            match = re.fullmatch(r"test\(=([\w:]+)\)", expression)
            if not match or (expected is not None and match[1] not in expected):
                raise ValueError(f"Windows Nextest override does not name a listed test: {expression}")
            if "slow-timeout" in override:
                limits[match[1]] = minutes(override["slow-timeout"])
    return limits


def check_part_budget(label, names, limits, step_minutes):
    longest = max(limits[name] for name in names)
    # Reserve six minutes for the measured remainder of a part and one for
    # timeout reporting and cleanup before Actions ends the step.
    if step_minutes - 1 <= longest + 6:
        raise ValueError(f"{label}: {step_minutes}m step cap cannot fit its {longest}m test cap plus the remainder")
    print(f"{label}: {longest}m individual cap, {step_minutes}m Actions step cap")


def check(directory, parts, profile=None, step_caps=None, cargo_tests=()):
    shared = runpy.run_path(str(Path(__file__).resolve().parents[1] / "check-nextest-inventory.py"))
    libtest_names, nextest_names = shared["libtest_names"], shared["nextest_names"]
    expected = libtest_names((directory / "cargo-list.txt").read_text(encoding="utf-8"))
    ignored = libtest_names((directory / "cargo-ignored.txt").read_text(encoding="utf-8"))
    complete = json.loads((directory / "all.json").read_text(encoding="utf-8"))
    if nextest_names(complete) != expected or nextest_names(complete, ignored_only=True) != ignored:
        raise ValueError("archive discovery or ignored-test policy differs from cargo libtest")
    for name in cargo_tests:
        if name not in expected or name in ignored:
            raise ValueError(f"Cargo-dependent library test is missing or ignored: {name}")

    limits = None
    if profile is not None:
        if not step_caps or len(step_caps) != parts + 1:
            raise ValueError("Expected one Windows step cap per part after the reserved zero index")
        limits = windows_limits(profile, expected)

    partitions = []
    for part in range(1, parts + 1):
        label = f"lib-{part}"
        document = json.loads((directory / (label + ".json")).read_text(encoding="utf-8"))
        names = nextest_names(document, selected_only=True)
        if not names:
            raise ValueError("empty lib partition: " + label)
        if limits is not None and step_caps is not None:
            check_part_budget(label, names, limits, step_caps[part])
        partitions.append(names)
        (directory / (label + "-names.txt")).write_text("".join(name + "\n" for name in names), encoding="utf-8")
        print(f"{label}: {len(names)} discovered ({len(set(names) & set(ignored))} ignored)")

    # The producer runs the exact Cargo-dependent names excluded from the
    # parts after publishing the archive.
    shared["assert_union"](expected, [*partitions, cargo_tests])
    print(f"PASS: exact disjoint union of {len(expected)} names; {len(ignored)} remain ignored; "
          f"{len(cargo_tests)} run on the producer with Cargo")


if __name__ == "__main__":
    cargo_tests = windows_cargo_tests()
    if sys.argv[1:] == ["--only-cargo-tests"]:
        print(only_cargo_tests(cargo_tests))
    elif sys.argv[1:] == ["--without-cargo-tests"]:
        print(f"not ({only_cargo_tests(cargo_tests)})")
    elif len(sys.argv) == 3 and sys.argv[1] == "--cargo-junit":
        check_cargo_junit(Path(sys.argv[2]), cargo_tests)
    else:
        check(Path(sys.argv[1]), int(sys.argv[2]), windows_profile(),
              json.loads(os.environ["MC_WINDOWS_LIB_STEP_CAPS"]), cargo_tests)
