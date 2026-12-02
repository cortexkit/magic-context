#!/usr/bin/env bash
set -euo pipefail

logs=target/windows-rust-logs
source scripts/ci/rust-windows-record.sh
source scripts/ci/rust-windows-lib-common.sh
mode=${1:?expected default or live feature set}
parts=${MC_WINDOWS_LIB_PARTS:?missing library part count}
exclude_cargo=$(windows_lib_inventory --without-cargo-tests)
windows_features "$mode"
workspace=$(windows_lib_path)
export MC_WINDOWS_TEST_CWD="$workspace/crates/mc-module"

record toolchain toolchain
if (( status != 0 )); then exit "$status"; fi
start_windows_home "$MC_WINDOWS_TARGET"
mkdir -p "$archive"

# Build with the same executable every consumer will run.
if ! installed_nextest=$(command -v cargo-nextest.exe); then
    printf 'The installed cargo-nextest.exe is not on PATH.\n' >&2
    exit 1
fi
cp -- "$installed_nextest" "$nextest"
record lib-build bounded 20m "$nextest" nextest archive --locked -p mc-module --lib \
    "${features[@]}" --archive-file "$archive/archive.tar.zst"
if (( status != 0 )); then finish_windows_home "$status"; fi
printf 'Archive size: %s bytes\n' "$(wc -c < "$archive/archive.tar.zst")"

# The listing uses the same Cargo inputs as nextest archive, so Cargo reuses
# the already linked executable. Libtest's independent inventory is the oracle.
record cargo-list bounded 3m cargo test --locked -p mc-module --lib "${features[@]}" -- --list
record cargo-ignored bounded 3m cargo test --locked -p mc-module --lib "${features[@]}" -- --list --ignored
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
