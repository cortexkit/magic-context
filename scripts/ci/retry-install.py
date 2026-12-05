#!/usr/bin/env python3
"""Run a package install or download with a fresh time limit on each attempt."""

import argparse
import math
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time


def terminate(process):
    # Installers can spawn postinstall scripts and downloaders. Stop the tree
    # before the next attempt touches the same files.
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(process.pid)],
            check=True,
            timeout=5,
            stdout=subprocess.DEVNULL,
        )
    else:
        # SIGKILL goes to the attempt's process group; wait below reaps only
        # the direct child. Descendants can still be in kernel teardown when
        # scratch is reset. Image builds may have no reaper for orphaned
        # zombies, so waiting for the group to disappear could hang the build.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    process.wait(timeout=5)


def attempt(command, seconds):
    try:
        process = subprocess.Popen(command, start_new_session=os.name != "nt")
    except OSError as error:
        return 1, f"could not start command: {error.strerror}"
    try:
        status = process.wait(timeout=seconds)
    except subprocess.TimeoutExpired:
        terminate(process)
        return 124, f"timeout after {seconds:g}s"
    except BaseException:
        terminate(process)
        raise
    if status < 0:
        return 128 - status, f"signal {-status}"
    return status, f"exit code {status}"


def reset(path):
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
    else:
        path.unlink(missing_ok=True)


def cancel(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--label", required=True, help="name to print without logging command arguments")
    parser.add_argument("--timeout", required=True, type=float, help="seconds per attempt")
    parser.add_argument("--delay", type=float, default=2, help="seconds between attempts")
    parser.add_argument("--reset", type=Path, action="append", default=[], help="scratch path to remove after failure")
    parser.add_argument("--no-retry-exit", type=int, help="exit code that indicates a permanent failure")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("a command and a positive finite --timeout are required")
    if not math.isfinite(args.delay) or args.delay < 0:
        parser.error("--delay must be finite and nonnegative")

    signal.signal(signal.SIGTERM, cancel)
    for number in range(1, 4):
        try:
            status, reason = attempt(command, args.timeout)
            if status == 0:
                return 0
            for path in args.reset:
                reset(path)
        except (OSError, subprocess.SubprocessError) as error:
            print(f"retry-install: {args.label}: attempt {number}/3 could not be cleaned up: {error}", file=sys.stderr)
            return 1
        if status == args.no_retry_exit:
            return status
        if number == 3:
            print(f"retry-install: {args.label} failed after 3 attempts ({reason})", file=sys.stderr)
            return status
        print(f"retry-install: {args.label}: attempt {number}/3 failed ({reason}); retrying", file=sys.stderr, flush=True)
        time.sleep(args.delay)


if __name__ == "__main__":
    sys.exit(main())
