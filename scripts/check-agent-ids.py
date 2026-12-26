#!/usr/bin/env python3
"""Reject non-example agent IDs in tracked files."""

from pathlib import Path
import re
import subprocess
import sys

PATTERN = re.compile(rb"agent_([0-9a-f]{8,16})(?![0-9a-f])")
EXAMPLE = b"0123456789abcdef"


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    try:
        listing = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True)
        count = 0
        violations = []
        for raw_path in listing.stdout.split(b"\0"):
            if not raw_path:
                continue
            path = raw_path.decode("utf-8", errors="surrogateescape")
            data = (root / path).read_bytes()
            count += 1
            for match in PATTERN.finditer(data):
                value = match.group(1)
                if value == EXAMPLE or value.startswith(b"00000000"):
                    continue
                line = data.count(b"\n", 0, match.start()) + 1
                violations.append((path, line))
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"BLIND: agent ID check could not run: {error}", file=sys.stderr)
        return 2
    for path, line in violations:
        print(f"{path}:{line}: non-example agent ID", file=sys.stderr)
    if violations:
        return 1
    print(f"Agent ID check passed: {count} tracked files checked.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
