#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
cargo test --locked --workspace --exclude mc-base --exclude mc-db --exclude mc-module --no-fail-fast
