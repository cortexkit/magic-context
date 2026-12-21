"""Reject non-inbox Visual C++ runtimes in Windows release PE imports."""

import os
from pathlib import Path
import re
import subprocess
import sys


IMAGE_HEADERS = {"File Type: EXECUTABLE IMAGE", "File Type: DLL"}
DEPENDENCY_HEADERS = {
    "Image has the following dependencies:",
    "Image has the following delay load dependencies:",
}
IMPORT_NAME = re.compile(r"[\w.-]+\.(?:dll|exe)", re.IGNORECASE | re.ASCII)
VC_RUNTIME = re.compile(r"(?:vcruntime|msvcp|msvcr|concrt|vccorlib|vcomp).*\.dll")
INBOX_VC_NAMES = {"msvcrt.dll", "msvcp_win.dll"}
DUMPBIN_DIAGNOSTIC = re.compile(r"^[ \t]*(?:LINK|DUMPBIN)[ \t]*:", re.IGNORECASE | re.MULTILINE)


def imported_modules(output):
    """Read both dependency lists from MSVC dumpbin /DEPENDENTS."""
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    image_header = next((index for index, line in enumerate(lines) if line in IMAGE_HEADERS), None)
    if image_header is None:
        raise ValueError("dumpbin did not identify a PE image")

    modules = []
    section_start = None
    for line in lines[image_header + 1 :]:
        if line == "Summary" or line in DEPENDENCY_HEADERS:
            if section_start == len(modules):
                raise ValueError("dumpbin listed an empty dependency section")
        if line == "Summary":
            if modules:
                return modules
            break
        if line in DEPENDENCY_HEADERS:
            section_start = len(modules)
        elif section_start is not None and IMPORT_NAME.fullmatch(line):
            modules.append(line)
        else:
            raise ValueError(f"unexpected dumpbin dependency line: {line!r}")
    raise ValueError("dumpbin did not list a complete set of PE imports")


def is_non_inbox_runtime(module):
    name = module.lower()
    # The retail UCRT and its API sets ship with Windows; the debug UCRT does not.
    return name == "ucrtbased.dll" or (
        name not in INBOX_VC_NAMES and VC_RUNTIME.fullmatch(name) is not None
    )


def msvc_dumpbin(arch):
    """Find dumpbin in the native toolset selected by VsDevCmd, not on PATH."""
    if not os.environ.get("VSCMD_VER") or any(
        os.environ.get(f"VSCMD_ARG_{role}_ARCH", "").lower() != arch for role in ("HOST", "TGT")
    ):
        raise ValueError(f"expected the native {arch} MSVC developer environment")
    tools = Path(os.environ.get("VCToolsInstallDir", ""))
    if not tools.is_absolute():
        raise ValueError("MSVC developer environment did not set an absolute VCToolsInstallDir")
    dumpbin = tools / "bin" / f"Host{arch}" / arch / "dumpbin.exe"
    if not dumpbin.is_file():
        raise ValueError(f"MSVC dumpbin not found: {dumpbin}")
    return dumpbin


def check_imports(path, dumpbin="dumpbin.exe"):
    try:
        result = subprocess.run(
            [str(dumpbin), "/NOLOGO", "/DEPENDENTS", str(path)],
            capture_output=True, text=True, check=True, timeout=30,
        )
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or "").strip()
        raise ValueError(f"{path}: dumpbin failed (exit {error.returncode}): {detail}") from error
    if result.stderr.strip() or DUMPBIN_DIAGNOSTIC.search(result.stdout):
        detail = (result.stderr.strip() or result.stdout.strip())
        raise ValueError(f"{path}: dumpbin reported a diagnostic: {detail}")
    try:
        modules = imported_modules(result.stdout)
    except ValueError as error:
        raise ValueError(f"{path}: could not inspect PE imports: {error}") from error
    forbidden = [module for module in modules if is_non_inbox_runtime(module)]
    if forbidden:
        raise ValueError(f"{path}: non-inbox VC runtime imports: {', '.join(forbidden)}")
    print(f"{path}: PE imports: {', '.join(modules)}")


def main(paths):
    if not paths:
        print("usage: check_windows_imports.py PATH [PATH ...]", file=sys.stderr)
        return 2

    failed = False
    for path in paths:
        try:
            check_imports(path)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            print(error, file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
