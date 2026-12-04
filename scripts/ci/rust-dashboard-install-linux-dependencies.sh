#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
cache_helper=scripts/ci/dashboard-apt-cache.py
prepare_cache=false
case ${1:-} in
  --prepare-cache) prepare_cache=true; shift ;;
  --save-cache-key) exec python3 "$cache_helper" save-key ;;
esac
packages=(libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf "$@")
if [[ $prepare_cache == true ]]; then
  exec python3 "$cache_helper" prepare "${packages[@]}"
fi

archives=${DASHBOARD_APT_ARCHIVES:-}
archive_options=()
source_options=()
if [[ -n "$archives" ]]; then
  mkdir -p -- "$archives"
  archive_options=(-o "Dir::Cache::Archives=$archives" -o APT::Keep-Downloaded-Packages=true)
  if [[ -n ${DASHBOARD_APT_CACHE_PREFIX:-} ]]; then
    # A missing snapshot only disables uploads; it must not block installation.
    python3 "$cache_helper" snapshot "$archives" || echo 'Could not inventory restored APT archives' >&2
  fi
fi

scratch=
finished=0
make_scratch() {
  if [[ -z "$scratch" ]]; then
    scratch=$(mktemp -d /tmp/dashboard-apt.XXXXXXXX)
    # APT can leave root-owned indexes in the fallback lists directory.
    trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
sudo rm -rf -- "$scratch" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT
    chmod 755 "$scratch"
  fi
}

# Only bound network access; interrupting dpkg could leave the runner's
# package database half-configured. APT reuses its index and archive caches.
update() {
  sudo python3 scripts/ci/retry-install.py --label 'APT index update' --timeout 90 -- \
    apt-get "${archive_options[@]}" "${source_options[@]}" -o APT::Update::Error-Mode=any update
}

verify_archives() {
  if [[ -z "$archives" ]] || ! compgen -G "$archives/*.deb" >/dev/null; then
    return
  fi
  make_scratch
  # APT checks that a completed cached .deb has the expected size, but does
  # not hash it. Ask for the complete download plan using an empty cache so
  # each restored file is checked against the current signed index instead.
  mkdir -p -- "$scratch/empty"
  # Keep the plan writable by the runner so a failed command can discard it.
  # shellcheck disable=SC2024
  if ! sudo apt-get "${source_options[@]}" -o "Dir::Cache::Archives=$scratch/empty" \
    -o Acquire::ForceHash=sha256 install -y --download-only --print-uris \
    "${packages[@]}" > "$scratch/plan"; then
    : > "$scratch/plan"
  fi
  python3 "$cache_helper" verify "$archives" "$scratch/plan"
}

download() {
  # Bound both stalls and slow transfers. Completed packages stay in the
  # archives directory between attempts and when switching sources.
  sudo python3 scripts/ci/retry-install.py --label 'APT dashboard packages' --timeout 420 -- \
    apt-get "${archive_options[@]}" "${source_options[@]}" \
    -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 -o Acquire::Retries=5 \
    install -y --download-only "${packages[@]}"
}

fallback_sources() {
  make_scratch
  local codename archive_uri security_uri release_file=/etc/os-release
  if [[ ! -r $release_file ]]; then
    release_file=/usr/lib/os-release
  fi
  # shellcheck source=/dev/null
  codename=$(. "$release_file"; printf '%s' "${VERSION_CODENAME:?}")
  archive_uri=https://archive.ubuntu.com/ubuntu/
  security_uri=https://security.ubuntu.com/ubuntu/
  # The release workflow also runs on ARM64, which uses Ubuntu Ports.
  if [[ $(dpkg --print-architecture) == arm64 ]]; then
    archive_uri=https://ports.ubuntu.com/ubuntu-ports/
    security_uri=$archive_uri
  fi
  cat > "$scratch/ubuntu.sources" <<EOF
Types: deb
URIs: $archive_uri
Suites: $codename $codename-updates $codename-backports
Components: main universe restricted multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg

Types: deb
URIs: $security_uri
Suites: $codename-security
Components: main universe restricted multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
EOF
  source_options=(-o "Dir::Etc::sourcelist=$scratch/ubuntu.sources" -o Dir::Etc::sourceparts=-
    -o "Dir::State::lists=$scratch/lists")
  mkdir -p -- "$scratch/lists"
}

update
verify_archives
if download; then
  :
else
  status=$?
  if [[ ${GITHUB_ACTIONS:-} != true ]]; then
    exit "$status"
  fi
  # Prefer the runner's configured mirror, but a slow mirror can exhaust
  # all retries without finishing a large package. Bypass its mirror list.
  echo 'Dashboard APT download failed; trying the direct Ubuntu archives' >&2
  fallback_sources
  update
  verify_archives
  download
fi
sudo apt-get "${archive_options[@]}" "${source_options[@]}" install -y --no-download "${packages[@]}"
finished=1
