#!/usr/bin/env python3
"""Stream a unit shard and report its progress before CI cancels a hung job."""

import argparse
import math
import os
from pathlib import Path
import re
import selectors
import signal
import subprocess
import sys
import time


HANG_STATUS = 124
TERM_GRACE_SECONDS = 10
ANSI_ESCAPE = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def ps(*args):
    return subprocess.run(
        ["ps", *args], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        text=True, errors="replace", env={**os.environ, "LC_ALL": "C"}, timeout=5,
    )


def process_start_time(pid):
    try:
        return ps("-p", str(pid), "-o", "lstart=").stdout.strip() or None
    except (OSError, subprocess.SubprocessError):
        return None


def is_same_child(pid, started):
    return started is not None and process_start_time(pid) == started


def signal_child(process, started, signum):
    # Descendants are diagnostic only. This also runs on developers' machines,
    # so never signal a group or a PID from the process-tree snapshot. The
    # direct child remains unreaped between the identity check and the signal.
    if process.poll() is not None or not is_same_child(process.pid, started):
        return False
    try:
        os.kill(process.pid, signum)
    except ProcessLookupError:
        return False
    return True


def terminate(process, started):
    if not signal_child(process, started, signal.SIGTERM):
        return
    try:
        process.wait(timeout=TERM_GRACE_SECONDS)
    except subprocess.TimeoutExpired:
        if signal_child(process, started, signal.SIGKILL):
            process.wait(timeout=5)


def process_tree(pid):
    try:
        result = ps("-axww", "-o", "pid=,ppid=,etime=,command=")
    except (OSError, subprocess.SubprocessError):
        return ["  (process table unavailable)"]
    if result.returncode:
        return ["  (process table unavailable)"]
    rows = {}
    children = {}
    for line in result.stdout.splitlines():
        fields = line.split(maxsplit=3)
        if len(fields) == 4 and fields[0].isdigit() and fields[1].isdigit():
            child, parent = map(int, fields[:2])
            rows[child] = fields
            children.setdefault(parent, []).append(child)
    if pid not in rows:
        return ["  (child no longer in the process table)"]
    tree = []
    pending = [pid]
    while pending:
        child = pending.pop()
        tree.append("  " + "  ".join(rows[child]))
        pending.extend(reversed(children.get(child, [])))
    return tree


class ShardProgress:
    def __init__(self, files):
        self.files = files
        self.by_header = {os.fsencode(file.removeprefix("./")) + b":": file for file in files}
        self.seen = set()
        self.last = None

    def observe_line(self, line):
        # Bun's normal text output still prints `path/to/file.test.ts:` with
        # the JUnit reporter enabled. Match only headers from this shard.
        file = self.by_header.get(ANSI_ESCAPE.sub(b"", line).rstrip(b"\r"))
        if file is not None:
            self.seen.add(file)
            self.last = file

    def hang_report(self, elapsed, pid):
        unseen = [file for file in self.files if file not in self.seen]
        return "\n".join([
            f"Unit shard timed out after {elapsed:.1f} seconds.",
            f"Last test file seen: {self.last or '(none)'}",
            f"Shard files never seen ({len(unseen)}):",
            *[f"  {file}" for file in unseen],
            "Child process tree (PID  PPID  ELAPSED  COMMAND):",
            *process_tree(pid),
            "",
        ])


class OutputStream:
    def __init__(self, source, destination, progress):
        self.source = source
        self.destination = destination
        self.progress = progress
        self.pending = bytearray()

    def forward(self, size):
        chunk = os.read(self.source.fileno(), size)
        if chunk:
            self.destination.write(chunk)
            self.destination.flush()
            # Keep a copy of incomplete lines to recognize a split header;
            # the full output is already in the runner's log.
            self.pending.extend(chunk)
            if b"\n" in chunk:
                *lines, self.pending = self.pending.split(b"\n")
                for line in lines:
                    self.progress.observe_line(line)
        return len(chunk)

    def drain(self):
        # A descendant can inherit the pipe and keep it open after the direct
        # child exits. Forward what's buffered now without waiting for EOF.
        from array import array
        from fcntl import ioctl
        from termios import FIONREAD

        pending = array("i", [0])
        ioctl(self.source.fileno(), FIONREAD, pending)
        remaining = pending[0]
        while remaining:
            forwarded = self.forward(min(remaining, 65536))
            if not forwarded:
                break
            remaining -= forwarded
        if self.pending:
            self.progress.observe_line(self.pending)


def stream_until_exit(process, progress, deadline):
    with selectors.DefaultSelector() as selector:
        for source, destination in [(process.stdout, sys.stdout.buffer), (process.stderr, sys.stderr.buffer)]:
            selector.register(source, selectors.EVENT_READ, OutputStream(source, destination, progress))

        while process.poll() is None:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            if not selector.get_map():
                try:
                    process.wait(timeout=remaining)
                except subprocess.TimeoutExpired:
                    pass
                break
            # Check the child even when an inherited pipe is idle but open.
            for key, _ in selector.select(min(remaining, 0.1)):
                if not key.data.forward(65536):
                    key.data.drain()
                    selector.unregister(key.fileobj)

        for key in selector.get_map().values():
            key.data.drain()
    return process.returncode


def cancel(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="Set UNIT_SHARD_TIMEOUT_SECONDS (default: 1200) and UNIT_HANG_REPORT_FILE to override defaults.",
    )
    parser.add_argument("--files", required=True, type=Path, help="newline-separated shard file list")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    timeout = os.environ.get("UNIT_SHARD_TIMEOUT_SECONDS", "1200")
    try:
        seconds = float(timeout)
    except ValueError:
        seconds = 0
    if not command or not math.isfinite(seconds) or seconds <= 0:
        parser.error("a command and a positive finite UNIT_SHARD_TIMEOUT_SECONDS are required")
    if os.name != "posix":
        parser.error("unit shard monitoring requires Linux or macOS")
    workspace = Path(os.environ.get("GITHUB_WORKSPACE", Path.cwd()))
    report_file = Path(os.environ.get("UNIT_HANG_REPORT_FILE", workspace / "unit-hang-report.txt"))
    progress = ShardProgress(args.files.read_text(encoding="utf-8").splitlines())

    signal.signal(signal.SIGTERM, cancel)
    start = time.monotonic()
    try:
        process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except OSError as error:
        print(f"unit shard: could not start command: {error}", file=sys.stderr)
        return 1
    assert process.stdout is not None and process.stderr is not None
    started = None
    try:
        started = process_start_time(process.pid)
        status = stream_until_exit(process, progress, start + seconds)
        if status is not None:
            return 128 - status if status < 0 else status

        # If GitHub cancels a hung job first, its log may not be available.
        # Fail the step ourselves so both the log and report can be retained.
        report = progress.hang_report(time.monotonic() - start, process.pid)
        sys.stderr.write(report)
        sys.stderr.flush()
        try:
            report_file.write_text(report, encoding="utf-8")
        except OSError as error:
            print(f"unit shard: could not write {report_file}: {error}", file=sys.stderr)
        return HANG_STATUS
    finally:
        try:
            terminate(process, started)
            if process.poll() is None:
                print("unit shard: could not safely stop the original child", file=sys.stderr)
        except (OSError, subprocess.SubprocessError) as error:
            print(f"unit shard: could not stop the original child: {error}", file=sys.stderr)
        finally:
            process.stdout.close()
            process.stderr.close()


if __name__ == "__main__":
    sys.exit(main())
