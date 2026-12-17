#!/usr/bin/env bash
# Install OpenCode 1 for E2E tests. `latest` means the highest stable 1.x
# version, not GitHub's repository-wide latest release (which may be 2.x).
# Search GitHub's release list first, then use the opencode-ai npm registry
# metadata when shared runner egress exhausts GitHub's API quota.
#
# Install the standalone binary from the exact npm platform package. The moving
# upstream installer no longer looks for the package names OpenCode 1 publishes.
set -euo pipefail
finished=0

retry() {
    # A deadline of zero disables the elapsed time limit. The caller caps each request.
    local label="$1" limit="$2" delay_step="$3" deadline="$4"
    shift 4
    local attempt=0 delay remaining
    while (( attempt < limit && (deadline == 0 || SECONDS < deadline) )); do
        attempt=$((attempt + 1))
        if "$@"; then return 0; elif [[ $? == 64 ]]; then return 64; fi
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
        curl -q -fsS --connect-timeout 15 --max-time "$remaining" "$@"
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

version="${version#v}"
if [[ ! "$version" =~ ^1\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    echo "install-opencode: expected an exact OpenCode 1 version, got $version" >&2
    exit 64
fi

case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=darwin ;;
    *) echo "install-opencode: unsupported operating system: $(uname -s)" >&2; exit 64 ;;
esac
case "$(uname -m)" in
    x86_64) arch=x64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) echo "install-opencode: unsupported architecture: $(uname -m)" >&2; exit 64 ;;
esac
target="$os-$arch"
if [[ "$arch" == x64 ]]; then
    if [[ "$os" == linux ]] && ! grep -qw avx2 /proc/cpuinfo; then
        target+=-baseline
    elif [[ "$os" == darwin && "$(sysctl -n hw.optional.avx2_0 2>/dev/null || true)" != 1 ]]; then
        target+=-baseline
    fi
fi
if [[ "$os" == linux && "$(ldd --version 2>&1 || true)" == *musl* ]]; then
    target+=-musl
fi

package="opencode-$target"
registry=https://registry.npmjs.org
bin="$HOME/.opencode/bin"
mkdir -p "$bin"
scratch="$(mktemp -d "${TMPDIR:-$HOME/.opencode}/opencode1.XXXXXXXX")"
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -rf -- "$scratch" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT

fetch_package() {
    local url="$1" file="$2" description="$3" status
    # Do not follow redirects: all artifact requests must stay on the registry.
    status="$(curl -q -sS --connect-timeout 15 --max-time 120 -w '%{http_code}' -o "$file" "$url")" || return 1
    case "$status" in
        200) [ -s "$file" ] ;;
        404)
            echo "install-opencode: OpenCode $version binary for $target is not yet published on npm ($description: HTTP 404)" >&2
            return 64
            ;;
        *) echo "install-opencode: $description: HTTP $status" >&2; return 1 ;;
    esac
}

retry "OpenCode release metadata fetch" 5 5 0 fetch_package \
    "$registry/opencode-ai/$version" "$scratch/release.json" "opencode-ai@$version"
platform_version="$(node -e '
    const [file, name] = process.argv.slice(1);
    console.log(require(file).optionalDependencies?.[name] ?? "");
' "$scratch/release.json" "$package")"
if [[ "$platform_version" != "$version" ]]; then
    echo "install-opencode: opencode-ai@$version does not list $package@$version; no published binary for $target" >&2
    exit 64
fi

retry "OpenCode platform metadata fetch" 5 5 0 fetch_package \
    "$registry/$package/$platform_version" "$scratch/platform.json" "$package@$platform_version"
tarball="$registry/$package/-/$package-$platform_version.tgz"
integrity="$(node -e '
    const [file, url] = process.argv.slice(1);
    const { dist } = require(file);
    if (dist?.tarball !== url || !/^sha512-[A-Za-z0-9+/]{86}==$/.test(dist?.integrity ?? "")) {
        console.error("install-opencode: platform metadata did not contain the expected npm tarball and SHA-512 integrity");
        process.exit(1);
    }
    console.log(dist.integrity);
' "$scratch/platform.json" "$tarball")"
retry "OpenCode tarball fetch" 5 5 0 fetch_package "$tarball" "$scratch/package.tgz" "$package tarball"
node -e '
    const [file, expected] = process.argv.slice(1);
    const hash = require("node:crypto").createHash("sha512");
    require("node:fs").createReadStream(file).on("data", chunk => hash.update(chunk)).on("end", () => {
        if (`sha512-${hash.digest("base64")}` !== expected) {
            console.error("install-opencode: OpenCode tarball failed npm integrity verification");
            process.exitCode = 64;
        }
    });
' "$scratch/package.tgz" "$integrity"

echo "install-opencode: installing opencode v$version"
tar -xOzf "$scratch/package.tgz" package/bin/opencode > "$scratch/opencode"
chmod 755 "$scratch/opencode"
actual="$("$scratch/opencode" --version)"
if [[ "$actual" != "$version" ]]; then
    echo "install-opencode: expected binary version $version, got $actual" >&2
    exit 64
fi
mv -f "$scratch/opencode" "$bin/opencode"
printf '%s\n' "$actual"
finished=1
