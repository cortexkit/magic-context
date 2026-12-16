#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 || ! "$1" =~ ^([a-z0-9._-]+/)?[a-z0-9._-]+:[a-zA-Z0-9._-]+$ ]]; then
  echo "Usage: $0 <docker-hub-image:tag>" >&2
  exit 2
fi

image=$1
if [[ "$image" == */* ]]; then
  mirror="mirror.gcr.io/$image"
else
  mirror="mirror.gcr.io/library/$image"
fi

source_image=$image
for attempt in 1 2 3; do
  if docker pull "$image"; then
    break
  fi
  if [[ $attempt -eq 3 ]]; then
    echo "Docker Hub failed after $attempt attempts; trying $mirror" >&2
    if ! docker pull "$mirror"; then
      echo "Error: unable to pull $image from Docker Hub or $mirror" >&2
      exit 1
    fi
    docker tag "$mirror" "$image"
    source_image=$mirror
    break
  fi
  echo "Docker Hub pull of $image failed (attempt $attempt/3); retrying" >&2
  sleep "$attempt"
done

digest=$(docker image inspect --format '{{.Id}}' "$image")
repo_digests=$(docker image inspect --format '{{json .RepoDigests}}' "$image")
echo "Base image $image served by $source_image; image digest $digest; repository digests $repo_digests"
