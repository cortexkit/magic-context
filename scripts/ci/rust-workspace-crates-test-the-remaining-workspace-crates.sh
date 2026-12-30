#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
cargo test --locked --workspace --exclude mc-base --exclude mc-db --exclude mc-ports --exclude mc-search --exclude mc-share --exclude mc-view --exclude mc-summary --exclude mc-dreamer --exclude mc-module --features mc-share-nats/test-support --no-fail-fast
