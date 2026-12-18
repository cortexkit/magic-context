#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
fixture=$(mktemp -d "${TMPDIR:-/tmp}/mc-base-image.XXXXXX")
finished=0
# Remove the fixture on every exit, and never let an early exit that skipped
# the cases read as success.
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -rf -- "$fixture" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT
mkdir -p "$fixture/bin"
export PATH="$fixture/bin:$PATH" DOCKER_LOG="$fixture/docker.log"

cat > "$fixture/bin/docker" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$DOCKER_LOG"
case "$1" in
  pull)
    if [[ "$2" == mirror.gcr.io/* ]]; then
      [[ "$SCENARIO" == mirror ]]
    else
      [[ "$SCENARIO" == hub ]]
    fi ;;
  tag) exit 0 ;;
  image)
    if [[ "$4" == '{{.Id}}' ]]; then echo sha256:config; else echo '["example@sha256:manifest"]'; fi ;;
  *) exit 2 ;;
esac
EOF
printf '#!/usr/bin/env bash\nexit 0\n' > "$fixture/bin/sleep"
chmod +x "$fixture/bin/docker" "$fixture/bin/sleep"

run_case() {
  local scenario=$1 image=$2 expected_mirror=$3 status=0 output
  : > "$DOCKER_LOG"
  export SCENARIO=$scenario
  output=$(bash "$root/scripts/ci/pull-base-image.sh" "$image" 2>&1) || status=$?
  case "$scenario" in
    hub)
      [[ $status -eq 0 && "$output" == *"served by $image"* && "$output" == *'sha256:config'* && "$output" == *'sha256:manifest'* ]]
      [[ $(grep -c '^pull ' "$DOCKER_LOG") -eq 1 ]]
      ! grep -q '^tag ' "$DOCKER_LOG" ;;
    mirror)
      [[ $status -eq 0 && "$output" == *"served by $expected_mirror"* && "$output" == *'sha256:config'* ]]
      [[ $(grep -c "^pull $image$" "$DOCKER_LOG") -eq 3 ]]
      grep -qx "pull $expected_mirror" "$DOCKER_LOG"
      grep -qx "tag $expected_mirror $image" "$DOCKER_LOG" ;;
    failure)
      [[ $status -ne 0 && "$output" == *"unable to pull $image from Docker Hub or $expected_mirror"* ]]
      [[ $(grep -c "^pull $image$" "$DOCKER_LOG") -eq 3 ]]
      grep -qx "pull $expected_mirror" "$DOCKER_LOG"
      ! grep -q '^tag ' "$DOCKER_LOG" ;;
  esac
  echo "PASS: $scenario $image"
}

case "${1:-all}" in
  all)
    run_case hub debian:bookworm-slim mirror.gcr.io/library/debian:bookworm-slim
    run_case mirror debian:bookworm-slim mirror.gcr.io/library/debian:bookworm-slim
    run_case failure debian:bookworm-slim mirror.gcr.io/library/debian:bookworm-slim
    run_case mirror oven/bun:1.4.2-debian mirror.gcr.io/oven/bun:1.4.2-debian ;;
  mirror) run_case mirror debian:bookworm-slim mirror.gcr.io/library/debian:bookworm-slim ;;
  *) echo "Unknown test: $1" >&2; exit 2 ;;
esac
finished=1
