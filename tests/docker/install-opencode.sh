#!/usr/bin/env bash
# Install OpenCode 1 for E2E tests. `latest` means the highest stable 1.x
# version, not GitHub's repository-wide latest release (which may be 2.x).
# Search GitHub's release list first, then use the opencode-ai npm registry
# metadata when shared runner egress exhausts GitHub's API quota.
#
# The official one-liner (`curl -fsSL https://opencode.ai/install | bash`) fails in
# two silent or recurring ways from CI:
#   - a transient reset on the installer fetch leaves bash reading an empty script,
#     the pipeline exits 0, the Docker layer is marked DONE, and every test in the
#     image later fails with `opencode: not found` (release gate, 2026-09-18);
#   - with no version pinned the installer resolves "latest" through
#     api.github.com, which is rate-limited per source IP and routinely exhausted
#     on shared runner egress ("Failed to fetch version information", release
#     gates on 2026-09-13, 09-15 and again locally on 09-18).
# So: download the installer to a file (its fetch has its own exit status),
# install the tested OpenCode 1.x host (or an explicit OPENCODE_VERSION), retry each
# network step with backoff, and assert the binary runs before the layer ends.
# This script installs OpenCode 1.x through its release installer. OpenCode 2 is not
# installed this way: its images install `@opencode/cli` from npm (see
# tests/docker/opencode2/Dockerfile), and this installer cannot unpack a 2.x release.
set -euo pipefail
finished=0

retry() {
    # A deadline of zero disables the elapsed time limit. The caller caps each request.
    local label="$1" limit="$2" delay_step="$3" deadline="$4"
    shift 4
    local attempt=0 delay remaining
    while (( attempt < limit && (deadline == 0 || SECONDS < deadline) )); do
        attempt=$((attempt + 1))
        if "$@"; then return 0; fi
        if (( attempt == limit )); then break; fi
        delay=$((attempt * delay_step))
        if (( deadline != 0 )); then
            remaining=$((deadline - SECONDS))
            if (( remaining <= 0 )); then break; fi
            if (( delay >= remaining )); then delay=$((remaining - 1)); fi
        fi
        echo "install-opencode: $label failed (attempt $attempt); retrying" >&2
        sleep "$delay"
    done
    echo "install-opencode: $label failed after $attempt attempts" >&2
    return 1
}

version="${OPENCODE_VERSION:-1.18.31}"
version_source="the default pin"
if [ -n "${OPENCODE_VERSION:-}" ]; then version_source="OPENCODE_VERSION"; fi
if [ "$version" = latest ]; then
    fetch_release_metadata() {
        local remaining=$((lookup_deadline - SECONDS))
        if (( remaining <= 0 )); then return 1; fi
        if (( remaining > 30 )); then remaining=30; fi
        curl -fsS --connect-timeout 15 --max-time "$remaining" "$@"
    }

    select_stable_version() {
        node -e '
            const [source, previous] = process.argv.slice(1);
            const data = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
            const versions = source === "github"
                ? data.filter(r => !r.draft && !r.prerelease && /^v1\.[0-9]+\.[0-9]+$/.test(r.tag_name))
                    .map(r => r.tag_name.slice(1))
                : Object.keys(data.versions).filter(v => /^1\.[0-9]+\.[0-9]+$/.test(v));
            let best = previous;
            for (const version of versions) {
                const [, minor, patch] = version.split(".").map(Number);
                const [, bestMinor, bestPatch] = best.split(".").map(Number);
                if (!best || minor > bestMinor || (minor === bestMinor && patch > bestPatch)) best = version;
            }
            console.log(source === "github" ? `${data.length} ${best}` : best);
        ' "$@" 2>/dev/null
    }

    resolve_latest_api() {
        local page selection page_size best="" token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
        local headers=(-H "Accept: application/vnd.github+json")
        if [ -n "$token" ]; then headers+=(-H "Authorization: Bearer $token"); fi
        # Other release streams can fill a page; compare candidates across pages.
        for ((page=1; page<=5; page++)); do
            selection="$(fetch_release_metadata "${headers[@]}" \
                "https://api.github.com/repos/anomalyco/opencode/releases?per_page=100&page=$page" \
                | select_stable_version github "$best")" || return 1
            read -r page_size best <<< "$selection"
            if (( page_size < 100 )); then break; fi
        done
        [ -n "$best" ] || return 1
        version="$best"
    }

    resolve_latest_npm() {
        local best
        best="$(fetch_release_metadata -H 'Accept: application/vnd.npm.install-v1+json' \
            https://registry.npmjs.org/opencode-ai | select_stable_version npm "")" || return 1
        [ -n "$best" ] || return 1
        version="$best"
    }

    latest_retry_step="${OPENCODE_LATEST_RETRY_STEP_SECONDS:-5}"
    if [[ ! "$latest_retry_step" =~ ^(0|[1-9][0-9]{0,2})$ ]]; then
        echo "install-opencode: OPENCODE_LATEST_RETRY_STEP_SECONDS must be an integer from 0 to 999" >&2
        exit 1
    fi
    # Give each source its own budget so one outage cannot consume the fallback's
    # time or the whole CI wrapper's 120-second install attempt.
    lookup_deadline=$((SECONDS + 40))
    if retry "GitHub releases API lookup" 3 "$latest_retry_step" "$lookup_deadline" resolve_latest_api; then
        version_source="GitHub releases API"
    else
        lookup_deadline=$((SECONDS + 40))
        if retry "npm registry lookup" 11 "$latest_retry_step" "$lookup_deadline" resolve_latest_npm; then
            version_source="npm registry (opencode-ai)"
        else
            echo "install-opencode: could not resolve latest stable OpenCode 1 release via GitHub releases API or npm registry" >&2
            exit 1
        fi
    fi
fi

if [[ "${version#v}" != 1.* ]]; then
    echo "install-opencode: resolved $version from $version_source: not an OpenCode 1 release" >&2
    # A different major version needs a different installer, not another attempt.
    exit 64
fi
if [ "${OPENCODE_VERSION:-}" = latest ]; then
    echo "install-opencode: resolved latest version via $version_source"
fi

installer="$(mktemp)"
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -f "$installer" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT

fetch_installer() {
    curl -fsSL --connect-timeout 15 --max-time 120 https://opencode.ai/install -o "$installer" \
        && [ -s "$installer" ]
}
retry "installer fetch" 5 5 0 fetch_installer
echo "install-opencode: installing opencode v${version}"

run_installer() { bash "$installer" --version "$version"; }
retry "installer run" 5 5 0 run_installer

# The installer writes to $HOME/.opencode/bin (/root inside the images, the runner's
# home on a CI host).
export PATH="$HOME/.opencode/bin:$PATH"
if ! command -v opencode >/dev/null 2>&1; then
    echo "install-opencode: installer completed but no opencode binary on PATH" >&2
    exit 1
fi
opencode --version
finished=1
