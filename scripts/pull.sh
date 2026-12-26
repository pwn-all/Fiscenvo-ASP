#!/usr/bin/env bash
# Pulls an image with retries and prints the name to run it by. An official image that its ECR mirror refuses
# (anonymous pulls have a data limit per address, and CI runners share addresses) comes from Docker Hub: the same
# image, the same digest.
#   scripts/pull.sh IMAGE
set -euo pipefail
names=("$1"); [[ $1 == public.ecr.aws/docker/library/* ]] && names+=("docker.io/${1#public.ecr.aws/docker/}")
limit=$(command -v timeout >/dev/null && echo "timeout 300" || true) # macOS has none
for i in 1 2 3 4; do
  for name in "${names[@]}"; do
    $limit docker pull -q "$name" >/dev/null && { echo "$name"; exit; }
  done
  sleep $((i * 5))
done
echo "could not pull $1" >&2; exit 1
