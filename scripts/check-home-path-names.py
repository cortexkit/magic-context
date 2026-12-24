#!/usr/bin/env python3
"""Refuse tracked text files whose home directory paths name real user accounts.

Tests and docs may only use made-up home names so recorded captures cannot leak a
person's login or local folder layout. Angle-bracket placeholders such as
`/Users/<USER>/` and non-user segments such as `/home/.local/` are skipped.
"""

from pathlib import Path
import re
import subprocess
import sys

# Made-up personas and placeholder tokens that appear in fixtures and tests.
MADE_UP_NAMES = frozenset(
    {
        "a",
        "agent",
        "alice",
        "anna",
        "avery",
        "bob",
        "charlie",
        "de",
        "dev",
        "exampl~1",
        "example",
        "example-dev",
        "fixture",
        "foo",
        "fox",
        "josé",
        "me",
        "name",
        "o'neil",
        "operator",
        "private",
        "private-canary",
        "private-person",
        "private_alias_canary",
        "private_home_canary",
        "private_pi_home",
        "reporter",
        "runner",
        "someone",
        "test",
        "u",
        "user",
        "x",
        "ü",
    }
)

# Home segment characters stop at path separators, quotes, brackets and spaces so
# a path segment is what gets checked, never the rest of a line. Leading `<` and `.`
# are excluded so placeholders (`<USER>`) and dot-directories (`.local`) do not match.
NAME = r"[^\W_](?:[^\W_]|[_.~'-])*"
PATTERNS = (
    # Skip ":" before "/Users/" so Windows C:/Users/ paths are reported once, by the rule below.
    re.compile(r"(?<!:)/(?:Users|home)/(" + NAME + r")"),
    re.compile(r"[Cc]:(?:\\\\|[/\\])[Uu][Ss][Ee][Rr][Ss](?:\\\\|[/\\])(" + NAME + r")"),
)


def find_violations(root: Path) -> tuple[list[tuple[str, int, str, str]], int, int]:
    listed = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        check=False,
        capture_output=True,
    )
    if listed.returncode != 0:
        detail = listed.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git ls-files failed: {detail or listed.returncode}")

    violations: list[tuple[str, int, str, str]] = []
    text_count = 0
    binary_count = 0
    for raw_path in sorted(p for p in listed.stdout.split(b"\0") if p):
        rel = raw_path.decode("utf-8", errors="surrogateescape")
        data = (root / rel).read_bytes()
        if b"\0" in data:
            binary_count += 1
            continue
        text_count += 1
        text = data.decode("utf-8", errors="replace")
        for line_no, line in enumerate(text.split("\n"), 1):
            for pattern in PATTERNS:
                for match in pattern.finditer(line):
                    raw_name = match.group(1)
                    name = raw_name.rstrip("'.")
                    if name.lower() in MADE_UP_NAMES:
                        continue
                    prefix = match.group(0)[: len(match.group(0)) - len(raw_name)]
                    violations.append((rel, line_no, prefix + name, prefix + "example"))
    return violations, text_count, binary_count


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    try:
        violations, text_count, binary_count = find_violations(root)
    except (OSError, RuntimeError) as error:
        print(f"BLIND: home path check could not run: {error}", file=sys.stderr)
        return 2

    if violations:
        print("Tracked text files contain non-made-up home directory names:", file=sys.stderr)
        for rel, line_no, found, replacement in violations:
            print(
                f"  {rel}:{line_no}: found '{found}'; write '{replacement}' instead",
                file=sys.stderr,
            )
        allowed = ", ".join(sorted(MADE_UP_NAMES))
        print(f"Allowed made-up names (case-insensitive): {allowed}", file=sys.stderr)
        return 1

    print(
        f"Home path name check passed: {text_count} tracked text files checked, "
        f"{binary_count} binary files skipped."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
