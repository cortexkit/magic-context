#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
bash scripts/ci/install-opencode1.sh 1.18.32
echo "$HOME/.opencode/bin" >> "$GITHUB_PATH"
