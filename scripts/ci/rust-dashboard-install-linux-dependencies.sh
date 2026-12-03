#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
packages=(libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf "$@")
# Only bound network access; interrupting dpkg could leave the runner's
# package database half-configured. APT reuses its index and archive caches.
sudo python3 scripts/ci/retry-install.py --label 'APT index update' --timeout 90 -- \
  apt-get -o APT::Update::Error-Mode=any update
# A mirror connection that stalls is dropped by APT itself after 20 seconds
# and the file fetched again, instead of sitting until the attempt's limit:
# three attempts once ended with 6 MB of 84 MB still missing because each
# waited out its two minutes on one stalled file.
#
# The attempt's own limit is seven minutes because a slow mirror is not a
# stalled one: the runner's mirror has delivered about 160 kB/s, at which the
# 84 MB take nine minutes and one 26 MB package alone takes more than two.
# APT keeps partial files, so a second attempt continues where the first
# stopped. A dead mirror still ends early, through APT's 20-second timeout.
sudo python3 scripts/ci/retry-install.py --label 'APT dashboard packages' --timeout 420 -- \
  apt-get -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 -o Acquire::Retries=5 \
  install -y --download-only "${packages[@]}"
sudo apt-get install -y --no-download "${packages[@]}"
