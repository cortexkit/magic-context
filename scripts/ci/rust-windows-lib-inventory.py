#!/usr/bin/env python3
"""Check Windows Nextest discovery against Cargo libtest."""

import json
from pathlib import Path
import runpy
import sys


def check(directory, parts):
    shared = runpy.run_path(str(Path(__file__).resolve().parents[1] / "check-nextest-inventory.py"))
    libtest_names, nextest_names = shared["libtest_names"], shared["nextest_names"]
    expected = libtest_names((directory / "cargo-list.txt").read_text(encoding="utf-8"))
    ignored = libtest_names((directory / "cargo-ignored.txt").read_text(encoding="utf-8"))
    complete = json.loads((directory / "all.json").read_text(encoding="utf-8"))
    if nextest_names(complete) != expected or nextest_names(complete, ignored_only=True) != ignored:
        raise ValueError("archive discovery or ignored-test policy differs from cargo libtest")

    partitions = []
    for part in range(1, parts + 1):
        label = f"lib-{part}"
        document = json.loads((directory / (label + ".json")).read_text(encoding="utf-8"))
        names = nextest_names(document, selected_only=True)
        if not names:
            raise ValueError("empty lib partition: " + label)
        partitions.append(names)
        (directory / (label + "-names.txt")).write_text("".join(name + "\n" for name in names), encoding="utf-8")
        print(f"{label}: {len(names)} discovered ({len(set(names) & set(ignored))} ignored)")

    shared["assert_union"](expected, partitions)
    print(f"PASS: exact disjoint union of {len(expected)} names; {len(ignored)} remain ignored")


if __name__ == "__main__":
    check(Path(sys.argv[1]), int(sys.argv[2]))
