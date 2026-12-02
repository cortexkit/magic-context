#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
packages=(libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf "$@")
# Only bound network access; interrupting dpkg could leave the runner's
# package database half-configured. APT reuses its index and archive caches.
sudo python3 scripts/ci/retry-install.py --label 'APT index update' --timeout 90 -- \
  apt-get -o APT::Update::Error-Mode=any update
sudo python3 scripts/ci/retry-install.py --label 'APT dashboard packages' --timeout 120 -- \
  apt-get install -y --download-only "${packages[@]}"
sudo apt-get install -y --no-download "${packages[@]}"
