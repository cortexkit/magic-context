#!/usr/bin/env bash
set -euo pipefail

mode=${1:?expected default or live feature set}
phase=${2:-archive}
logs=target/windows-rust-logs
case "$phase" in
    archive) ;;
    cargo-lib) logs+=/cargo-lib ;;
    *) printf 'Expected archive or cargo-lib phase, got %s.\n' "$phase" >&2; exit 2 ;;
esac
source scripts/ci/rust-windows-record.sh
source scripts/ci/rust-windows-lib-common.sh
windows_features "$mode"
libraries=(-p mc-base -p mc-db -p mc-ports -p mc-search -p mc-share -p mc-view -p mc-summary -p mc-dreamer -p mc-module --lib)
workspace=$(windows_lib_path)
export MC_WINDOWS_TEST_CRATES="$workspace/crates"

if [[ $phase == cargo-lib ]]; then
    # Reuse the producer's archive so even a changed Cargo fingerprint cannot
    # link the library again. The test still sees the producer's Cargo on PATH.
    start_windows_home "$MC_WINDOWS_TARGET"
    filter=$(windows_lib_inventory --only-cargo-tests)
    extract_to=$(windows_lib_extract_path)
    report=target/nextest/ci-windows/junit.xml
    rm -f -- "$report"
    record cargo-tests bounded 90s "$nextest" nextest run --archive-file "$archive/archive.tar.zst" \
        --workspace-remap "$workspace" --extract-to "$extract_to" \
        --profile ci-windows --no-fail-fast --color never --show-progress none -E "$filter"
    if [[ -f $report ]]; then cp -- "$report" "$logs/junit.xml"; fi
    record verify-cargo-tests bounded 15s "$python" scripts/ci/rust-windows-lib-inventory.py --cargo-junit "$logs/junit.xml"
    cat "$logs/verify-cargo-tests.log"
    if (( status != 0 )); then cat "$logs/cargo-tests.log"; fi
    finish_windows_home "$status"
fi

parts=${MC_WINDOWS_LIB_PARTS:?missing library part count}
exclude_cargo=$(windows_lib_inventory --without-cargo-tests)
record toolchain toolchain
if (( status != 0 )); then exit "$status"; fi
start_windows_home "$MC_WINDOWS_TARGET"
mkdir -p "$archive"

# Build with the same executable every consumer will run. The aarch64 build
# took 14 to 28 minutes on 27 Dec 2026, with debug info. The bound leaves
# room above that.
if ! installed_nextest=$(command -v cargo-nextest.exe); then
    printf 'The installed cargo-nextest.exe is not on PATH.\n' >&2
    exit 1
fi
cp -- "$installed_nextest" "$nextest"
record lib-build bounded 45m "$nextest" nextest archive --locked "${libraries[@]}" \
    "${features[@]}" --archive-file "$archive/archive.tar.zst"
if (( status != 0 )); then finish_windows_home "$status"; fi
printf 'Archive size: %s bytes\n' "$(wc -c < "$archive/archive.tar.zst")"

# The listing uses the same Cargo inputs as nextest archive, so Cargo reuses
# the already linked executable. Libtest's independent inventory is the oracle.
record cargo-list bounded 3m cargo test --locked "${libraries[@]}" "${features[@]}" -- --list
record cargo-ignored bounded 3m cargo test --locked "${libraries[@]}" "${features[@]}" -- --list --ignored
cp "$logs/cargo-list.log" "$archive/cargo-list.txt"
cp "$logs/cargo-ignored.log" "$archive/cargo-ignored.txt"

archive_list() {
    local name=$1
    shift
    bounded 3m "$nextest" nextest list --archive-file "$archive/archive.tar.zst" \
        --workspace-remap "$workspace" --run-ignored all --message-format json "$@" > "$archive/$name.json"
}
record discover-all archive_list all
for ((part = 1; part <= parts; part++)); do
    record "discover-lib-$part" archive_list "lib-$part" -E "$exclude_cargo" --partition "hash:$part/$parts"
done
record verify-inventory bounded 2m "$python" scripts/ci/rust-windows-lib-inventory.py "$archive" "$parts"
cat "$logs/verify-inventory.log"
if (( status != 0 )); then finish_windows_home "$status"; fi

# Keep the full discovery evidence with the producer's logs.
mv "$archive"/*.json "$archive/cargo-list.txt" "$logs/"
windows_lib_identity > "$archive/identity.txt"
bounded 2m rustc -vV > "$archive/rustc.txt"
(cd "$archive" && sha256sum archive.tar.zst > archive.sha256 && sha256sum cargo-nextest.exe > cargo-nextest.sha256)
finish_windows_home "$status"
