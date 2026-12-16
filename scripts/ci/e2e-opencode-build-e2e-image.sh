#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
DOCKER_DEFAULT_PLATFORM=linux/amd64 bash scripts/ci/pull-base-image.sh debian:bookworm-slim
docker build \
  --progress=plain \
  --platform linux/amd64 \
  -f tests/docker/Dockerfile.opencode \
  -t mc-e2e-opencode \
  .
