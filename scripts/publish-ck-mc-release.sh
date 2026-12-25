#!/usr/bin/env bash
# Publishes a ck-mc candidate that has been tried: pushes the tag that names its run and its files.
# The tag's workflow publishes exactly these files and builds nothing.
#   publish-ck-mc-release.sh [--rehearse] <version> <candidate run> <folder with the files that were tried>
# --rehearse pushes a tag whose workflow makes the complete draft and deletes it again. Delete that tag afterwards.
# Requires Python 3.11+ and the GitHub CLI (gh). Run it from any checkout of the repository.
set -euo pipefail

release_branch=mode3-clean
prefix=ck-mc-v
if [[ "${1:-}" == --rehearse ]]; then
    prefix=ck-mc-rehearsal-
    shift
fi
if (($# != 3)); then
    echo "usage: $0 [--rehearse] 1.0.0-alphaN <candidate run> <folder>" >&2
    exit 2
fi
version=$1
run=$2
files=$(cd "$3" && pwd)
tag="$prefix$version"
die() { echo "publish-ck-mc-release: $*" >&2; exit 1; }
cd "$(git rev-parse --show-toplevel)"
scratch=$(mktemp -d)
finished=0
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -rf "$scratch" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT

# Refuses a folder with anything missing or added, so this comes first.
python3 scripts/ck-mc-release.py tag-message "$version" "$run" "$files" > "$scratch/message"
revision=$(gh api "repos/{owner}/{repo}/actions/runs/$run" -q .head_sha)
[[ "$revision" =~ ^[0-9a-f]{40}$ ]] || die "run $run has no commit"
grep -qF "\"ck-mc $version ($revision)\"" "$files/release-manifest.json" ||
    die "the files report another version than $version of $revision, the commit of run $run"
gh run download "$run" -n ck-mc-release-assets -D "$scratch/run"
python3 scripts/ck-mc-release.py verify-assets "$scratch/run" "$files"

git fetch --quiet origin "$release_branch"
git merge-base --is-ancestor "$revision" FETCH_HEAD || die "$revision has not landed on $release_branch"
status=0
git ls-remote --exit-code origin "refs/tags/$tag" > /dev/null || status=$?
case "$status" in
    2) ;;
    0) die "tag $tag already exists on origin" ;;
    *) die "cannot check origin for $tag (git exit $status)" ;;
esac
git tag -a --cleanup=verbatim -F "$scratch/message" "$tag" "$revision"
git push --no-follow-tags origin "refs/tags/$tag:refs/tags/$tag" || { git tag -d "$tag"; die "the tag was not pushed"; }
echo "Pushed $tag. Its workflow works on the files of run $run."
finished=1
