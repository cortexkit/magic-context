#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
profile=ci-harness-switch-zero-window
junit="target/nextest/$profile/junit.xml"
rm -f "$junit"
MC_TEST_HARNESS_SWITCH_ZERO_WAIT=1 cargo nextest run \
  --archive-file ci-rust-lib/archive.tar.zst --workspace-remap "$GITHUB_WORKSPACE" \
  --profile "$profile" --no-tests=fail --no-fail-fast --failure-output immediate-final \
  -E 'test(/^harness_switch::/)'

python3 - "$junit" <<'PY'
import sys
import xml.etree.ElementTree as ET

cases = ET.parse(sys.argv[1]).iter("testcase")
count = sum(case.attrib["name"].startswith("harness_switch::") and case.find("skipped") is None
            for case in cases)
print(f"Executed {count} harness-switch tests with a zero reply window (minimum 135)")
if count < 135:
    sys.exit(1)
PY
