#!/usr/bin/env bash
# Sets the version and waits for green tests of that commit on the release branch.
# Publishes nothing: build a candidate from it, try it, then run publish-ck-mc-release.sh.
# Run from a clean scratch checkout of the release branch. Requires Python 3.11+ and the GitHub CLI (gh).
set -euo pipefail

release_branch=mode3-clean
if (($# < 1 || $# > 3)); then
    echo "usage: $0 1.0.0-beta.N [release-branch ($release_branch)] [gate-timeout-seconds (7200)]" >&2
    exit 2
fi
version=$1
branch=${2:-$release_branch}
timeout=${3:-7200}
tag="ck-mc-v$version"
die() { echo "cut-ck-mc-release: $*" >&2; exit 1; }
[[ "$branch" == "$release_branch" ]] || die "tag pushes require the release branch $release_branch, not $branch"
[[ "$version" =~ ^1\.0\.0-(alpha[0-9]|beta\.(0|[1-9][0-9]*))$ ]] || die "expected a version of the form 1.0.0-beta.N"
[[ "$timeout" =~ ^[1-9][0-9]*$ ]] || die "expected a positive gate timeout in seconds"
git check-ref-format "refs/heads/$branch" || die "invalid release branch"
root=$(git rev-parse --show-toplevel)
cd "$root"
[[ $(git symbolic-ref --quiet HEAD) == "refs/heads/$branch" ]] || die "check out $branch in a scratch checkout"
changes=$(git status --porcelain)
[[ -z "$changes" ]] || die "start with a clean scratch checkout"
gh auth status

if git show-ref --verify --quiet "refs/tags/$tag"; then
    die "tag $tag already exists locally"
fi
status=0
git ls-remote --exit-code origin "refs/tags/$tag" || status=$?
case "$status" in
    2) ;;
    0) die "tag $tag already exists on origin; cut the next version instead" ;;
    *) die "cannot check origin for $tag (git exit $status)" ;;
esac

python3 scripts/ck-mc-release.py set-version "$version"
python3 scripts/ck-mc-release.py source --tag "$tag"
if ! git diff --quiet -- crates/mc-module/Cargo.toml Cargo.lock; then
    git add -- crates/mc-module/Cargo.toml Cargo.lock
    git commit -m "ck-mc: cut $version"
fi
# If the requested version is already committed, reuse that commit rather than
# creating an empty version bump.
revision=$(git rev-parse --verify HEAD)
git push --no-follow-tags origin "$revision:refs/heads/$branch"
python3 scripts/ci-gate.py --branch "$branch" --timeout "$timeout" --interval 120 wait "$revision"
python3 scripts/ci-gate.py --branch "$branch" --timeout "$timeout" --interval 120 wait-smoke "$revision"
python3 scripts/ci-gate.py --branch "$branch" verify-ck-mc "$revision"

echo "Green: $revision. Now build the candidate with a run of ck-mc-release.yml on $branch, try its files,"
echo "and publish them with: scripts/publish-ck-mc-release.sh $version <run> <folder with its files>"
