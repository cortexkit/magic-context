#!/usr/bin/env bash
set -euo pipefail

logs=target/windows-rust-logs
source scripts/ci/rust-windows-record.sh
source scripts/ci/rust-windows-lib-common.sh
mode=default
workspace=$(windows_lib_path)

windows_lib_remove_compilers
record verify-archive verify_windows_lib_archive
if (( status != 0 )); then cat "$logs/verify-archive.log"; exit "$status"; fi
start_windows_home "$MC_WINDOWS_TARGET"
extract_to=$(windows_lib_extract_path)

extract_executable() {
    bounded 3m "$nextest" nextest list --archive-file "$archive/archive.tar.zst" \
        --workspace-remap "$workspace" --extract-to "$extract_to" \
        --run-ignored all --message-format json > "$logs/probe-inventory.json"
}
record extract-archive extract_executable
if (( status != 0 )); then finish_windows_home "$status"; fi
binary_path() {
    "$python" - "$logs/probe-inventory.json" "$1" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as inventory:
    suites = json.load(inventory)["rust-suites"]
if set(suites) != {"mc-base", "mc-db", "mc-ports", "mc-search", "mc-module"}:
    sys.exit("Expected mc-base, mc-db, mc-ports, mc-search and mc-module library test executables")
print(suites[sys.argv[2]]["binary-path"])
PY
}
module_exe=$(binary_path mc-module)
db_exe=$(binary_path mc-db)
module_exe=${module_exe//$'\r'/}
db_exe=${db_exe//$'\r'/}
runner="$PWD/scripts/ci/rust-windows-home.sh"

run_probe() (
    local limit=$1
    shift
    local package=mc-module test_exe=$module_exe
    case "$1" in context_db::*) package=mc-db; test_exe=$db_exe ;; esac
    export MC_WINDOWS_TEST_CWD="$workspace/crates/$package"
    cd "crates/$package" || return
    bounded "$limit" bash "$runner" run-test "$test_exe" "$@"
)

probe() {
    local label=$1 limit=$2 test=$3
    shift 3
    record "probe-$label" run_probe "$limit" "$test" --exact --nocapture "$@"
}

# Run only ignored timing measurements and quick regression checks here.
# Leave slow non-ignored tests to the parallel nextest library jobs.
probe sqlite-create 5m context_db::creation_probe::fresh_store_creation_timing --ignored
probe sqlite-commit 3m store::commit_probe::production_store_commit_timing --ignored
probe child-workdir 3m child_scopes::tests::a_relative_folder_or_no_daemon_is_refused_by_name
probe lab-frozen-path 3m dreamer::lab::tests::spec_refuses_live_path_hardlink_and_checkout_escape
probe legacy-dir-key 3m legacy_projects::key::tests::a_folder_outside_any_checkout_keeps_the_plugins_directory_key
probe app-read-pin 3m app_read::tests::samples_v5_remain_pinned
probe catalog-pin 3m catalog::tests::text_revision_is_the_one_config_json_records
probe lease-pin 3m dreamer::lease::tests::the_copied_samples_match_their_published_digests
probe git-export 3m dreamer::branches::tests::a_copy_holds_one_commit_reads_its_history_up_to_there_and_is_deleted_when_dropped
probe lab-git 3m dreamer::lab::git::review_tests::lab_git_allows_five_commands_without_running_textconv
probe project-publication 3m context_db::tests::a_publish_records_the_sessions_project_only_when_it_has_one
probe primer-publication 3m context_db::tests::a_runs_events_and_primer_candidate_land_with_its_summaries

finish_windows_home "$status"
