#!/usr/bin/env bash
# Every test suite with throw-away PostgreSQL and MinIO containers (removed afterwards), on a shared machine's
# budget (3 compile jobs, 3 test threads). Extra arguments go to `cargo test`.
#   scripts/test.sh                      (make test)
#   TEST_PGBOUNCER=1 scripts/test.sh     (make test-pgbouncer): every suite through PgBouncer in transaction-pooling
#     mode (deploy/pgbouncer/pgbouncer.ini, prepared statements off); each test gets a database of its own (a
#     search_path does not survive transaction pooling) created and migrated directly.
#   TEST_POSTGRES=16 scripts/test.sh     on another PostgreSQL: 16 is the oldest that docs/INSTALL.md promises
set -euo pipefail
cd "$(dirname "$0")/.."
T="asp-make-test-$$"; NET="$T-net"; PG="$T-pg"; S3="$T-minio"; PGB="$T-pgbouncer"; TMP="$(mktemp -d)"
cleanup() { docker rm -f -v "$PG" "$S3" "$PGB" >/dev/null 2>&1 || true; docker network rm "$NET" >/dev/null 2>&1 || true; rm -rf "$TMP"; }
trap cleanup EXIT
export TMPDIR="$TMP" # what the tests leave behind goes with it
PW=$(openssl rand -hex 16); S3PW=$(openssl rand -hex 16)
docker network create "$NET" >/dev/null
PG_IMAGE=$(scripts/pull.sh "public.ecr.aws/docker/library/postgres:${TEST_POSTGRES:-18}-alpine")
S3_IMAGE=$(scripts/pull.sh cgr.dev/chainguard/minio:latest)
# (Docker's 64 MB of shared memory are too little for PostgreSQL's parallel queries and the statistics of hundreds of schemas:
# it refuses connections then.)
docker run -d --name "$PG" --network "$NET" --network-alias db --cpus 2 -m 2g --shm-size 1g -e POSTGRES_USER=asp \
  -e POSTGRES_PASSWORD="$PW" -e POSTGRES_DB=asp_test_make -p 127.0.0.1::5432 "$PG_IMAGE" -c max_connections=600 >/dev/null
docker run -d --name "$S3" --cpus 1 -m 512m -e MINIO_ROOT_USER=asptest -e MINIO_ROOT_PASSWORD="$S3PW" -p 127.0.0.1::9000 \
  "$S3_IMAGE" server /tmp/data >/dev/null
PGPORT=$(docker port "$PG" 5432/tcp | head -1 | cut -d: -f2); S3PORT=$(docker port "$S3" 9000/tcp | head -1 | cut -d: -f2)
# (Over TCP: while it is being set up it answers on its socket only, and goes down once more.)
until docker exec "$PG" pg_isready -h 127.0.0.1 -U asp -d asp_test_make >/dev/null 2>&1; do sleep 1; done
until curl -fsS "http://127.0.0.1:$S3PORT/minio/health/live" >/dev/null 2>&1; do sleep 1; done
export DATABASE_URL_TEST="postgres://asp:$PW@127.0.0.1:$PGPORT/asp_test_make"
if [ "${TEST_PGBOUNCER:-}" = 1 ]; then
  # Tests create a database each: close idle server connections soon, so finished tests' pools do not pile up.
  sed 's/^server_idle_timeout = .*/server_idle_timeout = 5/' deploy/pgbouncer/pgbouncer.ini > "$TMP/pgbouncer.ini"
  printf '"asp" "%s"\n' "$PW" > "$TMP/userlist.txt"
  chmod 755 "$TMP"; chmod 644 "$TMP/pgbouncer.ini" "$TMP/userlist.txt"
  # The PgBouncer image docker-compose.yml pins (tag and digest), so both run the same release.
  PGB_IMAGE=$(sed -n 's/^ *image: \(edoburu\/pgbouncer[^ ]*\).*/\1/p' docker-compose.yml)
  PGB_IMAGE=$(scripts/pull.sh "${PGB_IMAGE:?no PgBouncer image in docker-compose.yml}")
  docker run -d --name "$PGB" --network "$NET" --cpus 1 -m 256m --read-only --cap-drop ALL -p 127.0.0.1::6432 \
    -v "$TMP/pgbouncer.ini:/etc/pgbouncer/pgbouncer.ini:ro" -v "$TMP/userlist.txt:/etc/pgbouncer/userlist.txt:ro" \
    "$PGB_IMAGE" >/dev/null
  PGBPORT=$(docker port "$PGB" 6432/tcp | head -1 | cut -d: -f2)
  until psql "postgres://asp:$PW@127.0.0.1:$PGBPORT/asp_test_make" -Atc 'SELECT 1' >/dev/null 2>&1; do
    docker ps -q --filter "name=$PGB" | grep -q . || { docker logs "$PGB"; exit 1; }; sleep 1
  done
  export DATABASE_URL_TEST_DIRECT="$DATABASE_URL_TEST"
  export DATABASE_URL_TEST="postgres://asp:$PW@127.0.0.1:$PGBPORT/asp_test_make"
fi
export S3_TEST_ENDPOINT="http://127.0.0.1:$S3PORT" S3_TEST_ACCESS_KEY=asptest S3_TEST_SECRET="$S3PW"
cargo test --workspace -j 3 "$@" -- --test-threads=3
