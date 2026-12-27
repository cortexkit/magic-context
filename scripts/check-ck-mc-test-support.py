#!/usr/bin/env python3
"""Reject test-only features in ck-mc's release dependency graph."""

import subprocess
import sys


def main():
    tree = subprocess.check_output(
        [
            "cargo", "tree", "--locked", "-p", "mc-module", "-e", "no-dev,features",
            "--features", "agent-data,managed-settings,memory-replica", "--target", "all",
        ],
        text=True,
    )
    leaked = [line for line in tree.splitlines() if 'feature "test-support"' in line]
    if leaked:
        print("ck-mc release dependencies enable test-support:", file=sys.stderr)
        print(*leaked, sep="\n", file=sys.stderr)
        return 1
    print("ck-mc release dependencies do not enable test-support")
    return 0


if __name__ == "__main__":
    sys.exit(main())
