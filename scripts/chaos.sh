#!/usr/bin/env bash
# Faults with real infrastructure (Docker), on top of the in-process chaos suites that `make test` runs:
# PostgreSQL killed (SIGKILL) and restarted, frozen (docker pause), and with its disk full, under load; MinIO on a
# 96 MiB tmpfs filling up and freed; a line that really loses, delays, doubles and reorders packets, and one that is unplugged
# (tc netem on the interface of a container of its own; the host needs the kernel module sch_netem);
# plus every in-process chaos suite against this PostgreSQL and MinIO, and the node
# chaos test (real processes, SIGKILL, a full log disk, a clock two hours ahead with libfaketime when
# CHAOS_FAKETIME_LIB names it). Containers are limited (CPU, memory) and removed afterwards.
#   scripts/chaos.sh            everything
#   scripts/chaos.sh docker     only the faults with real containers
set -euo pipefail
cd "$(dirname "$0")/.."
PG=asp-chaos-pg; S3=asp-chaos-minio-full; VOL=asp-chaos-s3-data; LINE=asp-chaos-line; RELAY=asp-chaos-relay
SMALL=asp-chaos-pg-small; DISK=asp-chaos-pg-disk
cleanup() { docker rm -fv "$PG" "$SMALL" "$S3" "$LINE" "$RELAY" >/dev/null 2>&1 || true; docker volume rm "$VOL" "$DISK" >/dev/null 2>&1 || true; }
trap cleanup EXIT
cleanup
PW=$(openssl rand -hex 16); S3PW=$(openssl rand -hex 16)
# Fixed host ports: a container started again after a kill keeps them (a random one would change).
free_port() { python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
PGPORT=$(free_port); S3PORT=$(free_port); SMALLPORT=$(free_port)
docker run -d --name "$PG" --cpus 2 --memory 1g --shm-size 512m -e POSTGRES_USER=asp -e POSTGRES_PASSWORD="$PW" \
  -e POSTGRES_DB=asp_test_chaos_docker -p "127.0.0.1:$PGPORT:5432" public.ecr.aws/docker/library/postgres:18-alpine -c max_connections=300 >/dev/null
# Another one with a disk of 256 MiB (user 70 is the image's postgres). The line's container below holds it too: it fills
# the disk, and keeps a tmpfs from being lost when PostgreSQL stops for want of room.
docker volume create --driver local --opt type=tmpfs --opt device=tmpfs --opt o=size=256m,uid=70,gid=70 "$DISK" >/dev/null
docker run -d --name "$SMALL" --cpus 2 --memory 1g -v "$DISK:/var/lib/postgresql" -e POSTGRES_USER=asp -e POSTGRES_PASSWORD="$PW" \
  -e POSTGRES_DB=asp_test_chaos_small -p "127.0.0.1:$SMALLPORT:5432" public.ecr.aws/docker/library/postgres:18-alpine \
  -c max_connections=100 -c min_wal_size=32MB -c max_wal_size=48MB >/dev/null
# MinIO's drive is a 96 MiB tmpfs volume, so a test can fill the disk underneath it (and free it) from another
# container, as a full disk happens in reality.
docker volume create --driver local --opt type=tmpfs --opt device=tmpfs --opt o=size=96m,uid=65532,gid=65532 "$VOL" >/dev/null
docker run -d --name "$S3" --cpus 1 --memory 512m -v "$VOL:/data" \
  -e MINIO_ROOT_USER=asptest -e MINIO_ROOT_PASSWORD="$S3PW" -p "127.0.0.1:$S3PORT:9000" \
  cgr.dev/chainguard/minio:latest server /data >/dev/null
# The bad line: a forwarder whose own interface loses packets. The services of the tests listen on the host's loopback,
# where a second one, in the host's network, fetches them to the bridge. (tests: `Line`)
docker run -d --name "$LINE" -v "$DISK:/disk" --cap-add NET_ADMIN --add-host=host.docker.internal:host-gateway alpine:3 sleep infinity >/dev/null
docker run -d --name "$RELAY" --network host alpine:3 sleep infinity >/dev/null
docker exec "$LINE" apk add -q --no-cache iproute2-tc socat && docker exec "$RELAY" apk add -q --no-cache socat
until docker exec "$PG" pg_isready -h 127.0.0.1 -U asp -d asp_test_chaos_docker >/dev/null 2>&1; do sleep 1; done
until docker exec "$SMALL" pg_isready -h 127.0.0.1 -U asp -d asp_test_chaos_small >/dev/null 2>&1; do sleep 1; done
until curl -fsS "http://127.0.0.1:$S3PORT/minio/health/live" >/dev/null 2>&1; do sleep 1; done
export DATABASE_URL_TEST="postgres://asp:$PW@127.0.0.1:$PGPORT/asp_test_chaos_docker"
export S3_TEST_ENDPOINT="http://127.0.0.1:$S3PORT" S3_TEST_ACCESS_KEY=asptest S3_TEST_SECRET="$S3PW"
export CHAOS_PG_CONTAINER="$PG" CHAOS_MINIO_CONTAINER="$S3" CHAOS_S3_VOLUME="$VOL" CHAOS_LINE_CONTAINER="$LINE" CHAOS_RELAY_CONTAINER="$RELAY"
[ "${1:-}" = docker ] || cargo test -p fiscenvo-asp -j 3 --test chaos --test chaos_nodes --test user_cases_faults --test discovery \
  --test revocation --test real_world -- --test-threads=3
# The real faults restart the shared PostgreSQL: one at a time.
cargo test -p fiscenvo-asp -j 3 --test chaos_docker -- --ignored --test-threads=1 --skip a_database_whose_disk
DATABASE_URL_TEST="postgres://asp:$PW@127.0.0.1:$SMALLPORT/asp_test_chaos_small" CHAOS_PG_CONTAINER="$SMALL" \
  cargo test -p fiscenvo-asp -j 3 --test chaos_docker -- --ignored a_database_whose_disk
