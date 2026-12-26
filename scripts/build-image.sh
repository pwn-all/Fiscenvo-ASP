#!/usr/bin/env bash
# Builds the image of ./Dockerfile. When the ECR mirror refuses the build stage's base image (scripts/pull.sh),
# builds again with the same digest from Docker Hub. Arguments go to `docker buildx build`.
#   scripts/build-image.sh -t fiscenvo-asp:ci
set -euo pipefail
cd "$(dirname "$0")/.."
docker buildx build "$@" . && exit
base=$(sed -n 's/^FROM \(public\.ecr\.aws[^ ]*\).*/\1/p' Dockerfile)
echo "retrying with ${base%@*} from Docker Hub" >&2
docker buildx build --build-context "$base=docker-image://docker.io/${base#public.ecr.aws/docker/}" "$@" .
