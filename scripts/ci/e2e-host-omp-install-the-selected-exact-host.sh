#!/usr/bin/env bash
# Installs the requested Oh My Pi version into its own folder, so the versions
# that the workspace's package.json pins for the other tests stay as they are.
set -euo pipefail
version="${1:?missing exact Oh My Pi version}"
shift
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Expected an exact Oh My Pi version, got: $version" >&2
  exit 1
fi
host="${RUNNER_TEMP:?missing runner temp directory}/omp-host"
mkdir -p "$host"
cp "scripts/ci/host-locks/omp-$version.lock" "$host/bun.lock"
printf '{"private":true,"dependencies":{"@oh-my-pi/pi-coding-agent":"%s"}}\n' "$version" > "$host/package.json"
python3 scripts/ci/retry-install.py --label "Oh My Pi ($version)" --timeout 90 \
  --reset "$host/node_modules" "$@" \
  -- bun install --cwd "$host" --frozen-lockfile --linker=hoisted
manifest="$host/node_modules/@oh-my-pi/pi-coding-agent/package.json"
bun -e 'const [manifest, version] = process.argv.slice(1);
const installed = await Bun.file(manifest).json();
if (installed.version !== version) throw new Error(`Expected Oh My Pi ${version}, got ${installed.version}`);
console.log(`Installed Oh My Pi ${installed.version}`);' "$manifest" "$version"
printf 'MC_E2E_OMP_MATRIX_PACKAGE_JSON=%s\n' "$manifest" >> "${GITHUB_ENV:?missing environment file}"
