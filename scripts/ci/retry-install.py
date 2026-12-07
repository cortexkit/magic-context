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


# SIGKILL cannot be ignored, but a child in a kernel call is reaped only after the call returns.
REAP_TIMEOUT = 30


def terminate(process):
    # Installers can spawn postinstall scripts and downloaders. Stop the tree
    # before the next attempt touches the same files.
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/F", "/T", "/PID", str(process.pid)],
                check=True,
                timeout=5,
                stdout=subprocess.DEVNULL,
            )
        except (OSError, subprocess.SubprocessError) as error:
            return f"taskkill failed: {error}"
    else:
        # SIGKILL goes to the attempt's process group; wait below reaps only
        # the direct child. Descendants can still be in kernel teardown when
        # scratch is reset. Image builds may have no reaper for orphaned
        # zombies, so waiting for the group to disappear could hang the build.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except OSError as error:
            return f"could not kill installer process group: {error}"
    try:
        process.wait(timeout=REAP_TIMEOUT)
    except subprocess.TimeoutExpired:
        return f"installer child not reaped after {REAP_TIMEOUT}s"
    except OSError as error:
        return f"could not reap installer child: {error}"
    return None


def attempt(command, seconds):
    try:
        process = subprocess.Popen(command, start_new_session=os.name != "nt")
    except OSError as error:
        return 1, f"could not start command: {error.strerror}", None
    try:
        status = process.wait(timeout=seconds)
    except subprocess.TimeoutExpired:
        return 124, f"timeout after {seconds:g}s", terminate(process)
    except OSError as error:
        return 1, f"could not wait for command: {error}", terminate(process)
    except BaseException:
        terminate(process)
        raise
    if status < 0:
        return 128 - status, f"signal {-status}", None
    return status, f"exit code {status}", None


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
    phase = parser.add_mutually_exclusive_group()
    phase.add_argument("--pause-after-first", type=Path, metavar="REASON_FILE",
                       help="run attempt 1 only; write the failure reason if retries should resume")
    phase.add_argument("--resume-after-first", action="store_true", help="run only attempts 2 and 3")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("a command and a positive finite --timeout are required")
    if not math.isfinite(args.delay) or args.delay < 0:
        parser.error("--delay must be finite and nonnegative")

    signal.signal(signal.SIGTERM, cancel)
    for number in range(2 if args.resume_after_first else 1, 4):
        status, reason, cleanup_error = attempt(command, args.timeout)
        if status == 0:
            return 0
        prefix = f"retry-install: {args.label}: attempt {number}/3"
        if cleanup_error:
            print(f"{prefix}: {cleanup_error}", file=sys.stderr)
        for path in args.reset:
            try:
                reset(path)
            except OSError as error:
                print(f"{prefix}: could not reset {path}: {error.strerror}", file=sys.stderr)
        if status == args.no_retry_exit:
            return status
        if number == 3:
            print(f"retry-install: {args.label} failed after 3 attempts ({reason})", file=sys.stderr)
            return status
        if number == 1 and args.pause_after_first is not None:
            time.sleep(args.delay)
            args.pause_after_first.write_text(f"{reason}\n", encoding="utf-8")
            return status
        print(f"{prefix} failed ({reason}); retrying", file=sys.stderr, flush=True)
        time.sleep(args.delay)


if __name__ == "__main__":
    sys.exit(main())
