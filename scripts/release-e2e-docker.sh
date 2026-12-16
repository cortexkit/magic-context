#!/usr/bin/env bash
# Run the release gate's non-Rust e2e suites in a hermetic native-architecture
# container. The outer invocation builds the cached image and mounts the
# checkout read-only; the inner invocation stages that checkout in tmpfs before
# running Bun so dependency links and test artifacts cannot touch the host.
set -Eeuo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REPO_ROOT=${MC_E2E_REPO_ROOT:-$(cd -- "$SCRIPT_DIR/.." && pwd -P)}
IMAGE=${MC_E2E_DOCKER_IMAGE:-mc-e2e-host}
INNER=${MC_E2E_DOCKER_INNER:-0}

# One host group per container; see the outer branch below for why.
run_group_container() {
    docker run --rm --init --read-only \
        --mount "type=bind,src=$REPO_ROOT,dst=/repo,readonly" \
        --tmpfs /workspace:rw,exec,size=8g \
        --tmpfs /tmp:rw,exec,size=8g \
        --tmpfs /run:rw,exec,size=64m \
        --env MC_E2E_DOCKER_INNER=1 \
        --env MC_E2E_REPO_ROOT=/workspace \
        --env E2E_OC_FILES="${E2E_OC_FILES:-}" \
        --env E2E_PI_FILES="${E2E_PI_FILES:-}" \
        --env E2E_OC2_FILES="${E2E_OC2_FILES:-}" \
        --env E2E_OMP_FILES="${E2E_OMP_FILES:-}" \
        --env MC_E2E_GROUPS="$1" \
        --env HOME=/tmp/mc-home \
        --env XDG_CONFIG_HOME=/tmp/mc-config \
        --env XDG_DATA_HOME=/tmp/mc-data \
        --env XDG_CACHE_HOME=/tmp/mc-cache \
        --env NODE_ENV= \
        "$IMAGE" \
        bash /repo/scripts/release-e2e-docker.sh --inside
}
if [[ "$INNER" != 1 ]]; then
    if ! command -v docker >/dev/null 2>&1; then
        echo "Error: docker is required for the containerized host e2e gate" >&2
        exit 1
    fi

    echo "  [e2e:docker] building $IMAGE (cached layers reused; native architecture)..."
    bash "$REPO_ROOT/scripts/ci/pull-base-image.sh" oven/bun:1.4.2-debian
    docker build \
        --progress=plain \
        -f "$REPO_ROOT/tests/docker/Dockerfile.e2e-host" \
        -t "$IMAGE" \
        "$REPO_ROOT/tests/docker"

    # The checkout stays read-only. /workspace is a tmpfs copy used for Bun's
    # workspace linker and for optional local dist builds; /tmp holds every
    # runtime cache and test sandbox. No host HOME or ~/.local/share is mounted.
    #
    # Each host group runs in its own container so one group's test sandboxes
    # cannot fill /tmp for the next (the OpenCode 2 group failed with "database
    # or disk is full" after the OpenCode 1 and Pi groups had run in the same
    # 8 GB tmpfs). This matches CI, which runs each lane as its own job.
    outer_exit=0
    for outer_group in ${MC_E2E_GROUPS:-opencode pi opencode2 omp}; do
        echo "  [e2e:docker] group $outer_group in a fresh container..."
        run_group_container "$outer_group" || outer_exit=1
    done
    if [[ "$outer_exit" -eq 0 ]]; then
        echo "  ✓ Containerized host e2e checks passed"
    else
        echo "Error: one or more containerized host e2e groups failed"
    fi
    exit "$outer_exit"
fi


if [[ "${1:-}" != "--inside" ]]; then
    echo "Error: internal e2e runner invocation is missing --inside" >&2
    exit 2
fi

# The outer runner sets this to /workspace. Keep the check explicit so a future
# change cannot accidentally run tests against the read-only bind mount.
if [[ "$REPO_ROOT" != /workspace ]]; then
    echo "Error: container e2e runner must use the tmpfs workspace (/workspace)" >&2
    exit 2
fi

mkdir -p "$REPO_ROOT" "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME"

# Copy source and already-built release artifacts out of the read-only checkout.
# Exclude host dependency trees and runtime state; Bun installs a fresh,
# container-local hoisted tree below.
echo "  [e2e:docker] staging read-only checkout in tmpfs..."
tar \
    --exclude=.git \
    --exclude=node_modules \
    --exclude=.cortexkit \
    --exclude=target \
    -C /repo -cf - . | tar -C "$REPO_ROOT" -xf -

cd "$REPO_ROOT"
E2E_MANIFEST_VALIDATOR="$REPO_ROOT/packages/e2e-tests/scripts/validate-mode-manifest.ts"

BUN_CACHE_DIR="$XDG_CACHE_HOME/bun-install"
# Install only the workspaces the e2e legs exercise. The docs and dashboard
# workspaces pull large native optional binaries (workerd, esbuild) that are
# never used here; their tarball downloads were the source of two release
# gate failures ("Fail extracting tarball") and add nothing to the tests.
# A truncated download is retried a bounded number of times from a fresh
# cache directory so one bad transfer cannot fail the whole gate.
echo "  [e2e:docker] bun install (container-local cache, e2e workspaces only)..."
install_attempt=0
until bun install \
    --frozen-lockfile \
    --linker=hoisted \
    --cache-dir "$BUN_CACHE_DIR" \
    --no-progress \
    --filter '@cortexkit/opencode-magic-context' \
    --filter '@cortexkit/pi-magic-context' \
    --filter '@cortexkit/magic-context' \
    --filter '@cortexkit/retina-local-fs' \
    --filter '@cortexkit/opencode-magic-context-e2e'; do
    install_attempt=$((install_attempt + 1))
    if [[ "$install_attempt" -ge 3 ]]; then
        echo "Error: container bun install failed after $install_attempt attempts" >&2
        exit 1
    fi
    echo "  [e2e:docker] bun install failed (attempt $install_attempt); retrying with a fresh cache..." >&2
    rm -rf "$BUN_CACHE_DIR"
    sleep 5
done

# release.sh builds these artifacts before reaching the gate. Building only when
# they are absent keeps the standalone runner useful without duplicating release
# work, while still ensuring the tests exercise bundled plugin code.
if [[ ! -f packages/plugin/dist/index.js ]]; then
    echo "  [e2e:docker] plugin dist missing; building in tmpfs..."
    bun run --cwd packages/plugin build
fi
if [[ ! -f packages/pi-plugin/dist/index.js ]]; then
    echo "  [e2e:docker] Pi dist missing; building in tmpfs..."
    bun run --cwd packages/pi-plugin build
fi

# The hoisted install resolves @earendil-works/pi-coding-agent to the Pi plugin's
# older devDependency, while CI's isolated install falls through to the newest Pi
# in the store. Point the Pi lane at the newest supported Pi explicitly, the
# alias the Pi plugin installs for its host lane, so both gates test the same host.
if [[ -z "${MC_E2E_PI_PACKAGE_JSON:-}" && -f "$REPO_ROOT/node_modules/pi-coding-agent-087/package.json" ]]; then
    export MC_E2E_PI_PACKAGE_JSON="$REPO_ROOT/node_modules/pi-coding-agent-087/package.json"
    echo "  [e2e:docker] Pi host: $(bun -e "console.log(require('$MC_E2E_PI_PACKAGE_JSON').version)")"
fi

run_e2e_group() {
    local mode="$1" label="$2" files="$3" output status
    echo "  [e2e:$mode:$label:start] bun test..."
    status=0
    # Scenarios are written once and select their host from MC_E2E_HOST; without it a
    # Pi-selected file that also declares OpenCode would silently run as OpenCode.
    output=$(cd "$REPO_ROOT/packages/e2e-tests" && MC_E2E_MODE="$mode" MC_E2E_HOST="$label" NODE_ENV="" bun test --timeout 600000 $files 2>&1) || status=$?
    echo "$output"

    # Keep this gate identical to release.sh: a positive pass summary is
    # required, a non-zero fail count blocks the release, and Bun's known
    # post-completion panic is tolerated only after a green summary exists.
    if echo "$output" | grep -qE "[1-9][0-9]* fail"; then
        echo "Error: e2e ($mode/$label) failed (fail count > 0)"
        echo "  [e2e:$mode:$label:end] status=fail"
        return 1
    fi
    if ! echo "$output" | grep -qE "[1-9][0-9]* pass"; then
        echo "Error: e2e ($mode/$label) produced no passing-test summary (crash, timeout, or zero tests collected)"
        echo "  [e2e:$mode:$label:end] status=fail"
        return 1
    fi
    if [ "$status" -ne 0 ]; then
        echo "  [e2e:$mode:$label] note: tests passed but Bun exited $status (known post-completion panic) — tolerated"
    fi
    echo "  [e2e:$mode:$label:end] status=pass"
}

# Both lists must be revalidated inside the staged checkout. The outer release
# path passes its validated values in, and this check catches any drift while
# also making the standalone Docker runner deterministic.
MANIFEST_OC_FILES=$(bun "$E2E_MANIFEST_VALIDATOR" --mode ts --harness opencode | tr '\n' ' ')
MANIFEST_PI_FILES=$(bun "$E2E_MANIFEST_VALIDATOR" --mode ts --harness pi | tr '\n' ' ')
MANIFEST_OC2_FILES=$(bun "$E2E_MANIFEST_VALIDATOR" --mode ts --harness opencode2 | tr '\n' ' ')
MANIFEST_OMP_FILES=$(bun "$E2E_MANIFEST_VALIDATOR" --mode ts --harness omp | tr '\n' ' ')
if [[ -n "${E2E_OC_FILES:-}" && "$E2E_OC_FILES" != "$MANIFEST_OC_FILES" ]]; then
    echo "Error: manifest-derived OpenCode list changed across the Docker boundary" >&2
    exit 1
fi
if [[ -n "${E2E_PI_FILES:-}" && "$E2E_PI_FILES" != "$MANIFEST_PI_FILES" ]]; then
    echo "Error: manifest-derived Pi list changed across the Docker boundary" >&2
    exit 1
fi
if [[ -n "${E2E_OC2_FILES:-}" && "$E2E_OC2_FILES" != "$MANIFEST_OC2_FILES" ]]; then
    echo "Error: manifest-derived OpenCode 2 list changed across the Docker boundary" >&2
    exit 1
fi
if [[ -n "${E2E_OMP_FILES:-}" && "$E2E_OMP_FILES" != "$MANIFEST_OMP_FILES" ]]; then
    echo "Error: manifest-derived OMP list changed across the Docker boundary" >&2
    exit 1
fi
E2E_OC_FILES="$MANIFEST_OC_FILES"
E2E_PI_FILES="$MANIFEST_PI_FILES"
E2E_OC2_FILES="$MANIFEST_OC2_FILES"
E2E_OMP_FILES="$MANIFEST_OMP_FILES"

# MC_E2E_GROUPS narrows the gate to named groups (space-separated) for local
# reproduction of one host lane; the release gate runs all four.
GROUPS_TO_RUN="${MC_E2E_GROUPS:-opencode pi opencode2 omp}"
EXIT=0
for group in $GROUPS_TO_RUN; do
    case "$group" in
        opencode) run_e2e_group "ts" "opencode" "$E2E_OC_FILES" || EXIT=1 ;;
        pi) run_e2e_group "ts" "pi" "$E2E_PI_FILES" || EXIT=1 ;;
        opencode2) run_e2e_group "ts" "opencode2" "$E2E_OC2_FILES" || EXIT=1 ;;
        omp) run_e2e_group "ts" "omp" "$E2E_OMP_FILES" || EXIT=1 ;;
        *) echo "Error: unknown e2e group '$group'" >&2; exit 2 ;;
    esac
done

if [[ "$EXIT" -eq 0 ]]; then
    echo "  ✓ Containerized host e2e checks passed"
else
    echo "Error: one or more containerized host e2e groups failed"
fi
exit "$EXIT"
