#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
bash scripts/ci/install-opencode1.sh latest
echo "$HOME/.opencode/bin" >> "$GITHUB_PATH"
