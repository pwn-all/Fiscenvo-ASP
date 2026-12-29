#!/usr/bin/env bash
# End-to-end throughput on 1, 2, 3 ... hosts (docs/BENCHMARK.md, "Simulated multi-host scaling").
#
# Simulated (the default, one machine): every "host" is one container running everything (`fiscenvo-asp serve`:
# client API, AS4 endpoint, SMP, worker, leader election) with its own CPU and memory limit, on a network of its
# own and on a shared "WAN" network to the database host, corner 5 and the other hosts; tc netem adds LATENCY_MS
# to every packet each of them sends (round trip host <-> database = 2 x LATENCY_MS). The receiving access point
# is the network alias "ap", which every host holds (Docker's DNS spreads AS4 traffic over the hosts).
#
# Real servers: the same steps through remote Docker daemons, one per server, with host networking and no
# injected latency:
#   DOCKER_HOSTS="ssh://root@10.0.0.11 ssh://root@10.0.0.12 ssh://root@10.0.0.13" HOST_ADDRS="10.0.0.11 10.0.0.12 10.0.0.13" \
#   DB_DOCKER=ssh://root@10.0.0.10 DB_ADDR=10.0.0.10 LOAD_ADDR=10.0.0.9 scripts/bench-hosts.sh
# (the image IMAGE must be on every server; ports 8080-8082, 5432 and 8090 reachable between them, $HOOK_PORT (18997) on the
# load machine for webhooks).
#
#   scripts/bench-hosts.sh       # HOSTS="1 2 3" COUNT=1000 CONCURRENCY=32 HOST_CPUS=1 DB_CPUS=2 LATENCY_MS=1
# Results: JSON lines in $OUT (asp-load's report plus hosts, cpus and latency). Removes everything it started.
set -euo pipefail
cd "$(dirname "$0")/.."
HOSTS="${HOSTS:-1 2 3}"; COUNT="${COUNT:-1000}"; CONCURRENCY="${CONCURRENCY:-32}"
HOST_CPUS="${HOST_CPUS:-1}"; DB_CPUS="${DB_CPUS:-2}"; LATENCY_MS="${LATENCY_MS:-1}"
IMAGE="${IMAGE:-fiscenvo-asp:dev}"; OUT="${OUT:-bench-hosts.jsonl}"; P="asp-hosts"; HOOK_PORT="${HOOK_PORT:-18997}"
read -r -a DH <<< "${DOCKER_HOSTS:-}"; read -r -a ADDRS <<< "${HOST_ADDRS:-}"
# These go into shell and Python code below (a container with NET_ADMIN among them): numbers only.
for v in COUNT CONCURRENCY HOST_CPUS DB_CPUS LATENCY_MS HOOK_PORT; do
  [[ ${!v} =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "$v must be a number, not ${!v}" >&2; exit 2; }
done
[[ $HOSTS =~ ^[0-9]+( [0-9]+)*$ ]] || { echo "HOSTS must be numbers (\"1 2 3\"), not $HOSTS" >&2; exit 2; }
REAL=0; [ ${#DH[@]} -gt 0 ] && REAL=1
MAXH=$(echo "$HOSTS" | tr ' ' '\n' | sort -n | tail -1)
dk() { local i=$1; shift; if [ "$REAL" = 1 ]; then docker -H "${DH[$((i - 1))]}" "$@"; else docker "$@"; fi; }
dkdb() { if [ "$REAL" = 1 ]; then docker -H "${DB_DOCKER:?DB_DOCKER}" "$@"; else docker "$@"; fi; }
cleanup() {
  for i in $(seq 1 "$MAXH"); do dk "$i" rm -f "$P-host$i" >/dev/null 2>&1 || true; done
  dkdb rm -fv "$P-db" "$P-c5" >/dev/null 2>&1 || true
  if [ "$REAL" = 0 ]; then
    for n in $(docker network ls --format '{{.Name}}' | grep "^$P-"); do docker network rm "$n" >/dev/null 2>&1 || true; done
  fi
  rm -f "${ENVF:-}"
}
trap cleanup EXIT
cleanup
scripts/dev-setup.sh >/dev/null
cargo build --release -j 3 -p asp-load >/dev/null 2>&1

PW=$(openssl rand -hex 16)
if [ "$REAL" = 1 ]; then
  NET=(--network host); DBH="${DB_ADDR:?DB_ADDR}"; C5H="$DBH"; AP_URL="http://${ADDRS[0]}:8081/as4"; HOOK_HOST="${LOAD_ADDR:?LOAD_ADDR}"
else
  docker network create "$P-wan" >/dev/null
  NET=(--network "$P-wan"); DBH="$P-db"; C5H="$P-c5"; AP_URL="http://ap:8081/as4"
  HOOK_HOST=$(docker network inspect "$P-wan" --format '{{(index .IPAM.Config 0).Gateway}}')
fi
# Delay every packet a container sends (simulated hosts only): a throw-away sidecar in its network namespace.
netem() {
  [ "$REAL" = 1 ] || [ "$LATENCY_MS" = 0 ] && return 0
  docker run --rm --net "container:$1" --cap-add NET_ADMIN public.ecr.aws/docker/library/alpine:3 sh -c \
    "apk add -q --no-progress iproute2-tc >/dev/null && for d in \$(ls /sys/class/net | grep -v lo); do tc qdisc replace dev \$d root netem delay ${LATENCY_MS}ms; done"
}

echo "== database host ($DB_CPUS CPUs) and corner 5" >&2
dkdb run -d --name "$P-db" "${NET[@]}" --cpus "$DB_CPUS" -m 2g -e POSTGRES_USER=asp -e POSTGRES_PASSWORD="$PW" \
  -e POSTGRES_DB=asp public.ecr.aws/docker/library/postgres:18-alpine -c max_connections=400 >/dev/null
until dkdb exec "$P-db" pg_isready -h 127.0.0.1 -U asp -d asp >/dev/null 2>&1; do sleep 1; done
netem "$P-db"
# The cluster environment of scripts/dev-setup.sh, with this topology's addresses; documents in the database.
# Owner-only from the start, under an unpredictable name: it holds the database password and the keys.
ENVF=$(mktemp)
grep -v -e '^BLOB_STORE=' -e '^S3_' -e '^AP_PUBLIC_URL=' -e '^PEPPOL_DIRECTORY=' -e '^FAKE_C5' secrets/.env.cluster >> "$ENVF"
cat >> "$ENVF" <<ENV
DATABASE_URL=postgres://asp:$PW@$DBH:5432/asp
DATABASE_MAX_CONNECTIONS=40
BLOB_STORE=db
AP_PUBLIC_URL=$AP_URL
PEPPOL_DIRECTORY=static:/run/secrets/asp/directory-hosts.json
API_ADDR=0.0.0.0:8080
AP_ADDR=0.0.0.0:8081
SMP_ADDR=0.0.0.0:8082
OPS_ADDR=0.0.0.0:9090
ENV
python3 - "$AP_URL" "$C5H" <<'PY'
import json, sys
ap = open("secrets/ap.pem").read(); c5 = open("secrets/c5.pem").read()
json.dump({"*": {"url": sys.argv[1], "cert_pem": ap},
           "0242:000773": {"url": f"http://{sys.argv[2]}:8090/as4", "cert_pem": c5}}, open("secrets/directory-hosts.json", "w"))
PY
chmod 644 secrets/directory-hosts.json
dkdb run -d --name "$P-c5" "${NET[@]}" --cpus 1 -m 256m --read-only -v "$PWD/secrets:/run/secrets/asp:ro" \
  -e FAKE_PEER_ADDR=0.0.0.0:8090 -e FAKE_PEER_CERT_PATH=/run/secrets/asp/c5.pem -e FAKE_PEER_KEY_PATH=/run/secrets/asp/c5.key \
  -e FAKE_PEER_CONFIRM_URL="$AP_URL" -e FAKE_PEER_CONFIRM_CERT_PATH=/run/secrets/asp/ap.pem "$IMAGE" fake-peer >/dev/null
netem "$P-c5"

start_host() { # i
  local i=$1 extra=()
  if [ "$REAL" = 0 ]; then
    # On the WAN from the start (the database must resolve), then its own network too.
    extra=(--network "$P-wan" --network-alias ap -p "127.0.0.1:$((18480 + i)):8080")
  else
    extra=(--network host)
  fi
  dk "$i" run -d --name "$P-host$i" "${extra[@]}" --cpus "$HOST_CPUS" -m 1g --read-only --cap-drop ALL \
    --restart on-failure --env-file "$ENVF" -e HOSTNAME="host$i" -v "$PWD/secrets:/run/secrets/asp:ro" \
    "$IMAGE" serve >/dev/null
  if [ "$REAL" = 0 ]; then
    docker network create "$P-host$i" >/dev/null 2>&1 || true
    docker network connect "$P-host$i" "$P-host$i"
    netem "$P-host$i"
  fi
}
api_of() { if [ "$REAL" = 1 ]; then echo "http://${ADDRS[$(($1 - 1))]}:8080"; else echo "http://127.0.0.1:$((18480 + $1))"; fi; }
start_host 1
until curl -s -o /dev/null "$(api_of 1)/healthz"; do sleep 1; done
cli() { dk 1 exec "$P-host1" /usr/local/bin/fiscenvo-asp "$@" 2>/dev/null | tail -1; }
A=$(cli client-create "Falcon Trading"); B=$(cli client-create "Oasis Retail")
KA=$(cli key-create "$A"); KB=$(cli key-create "$B")
participant() {
  curl -sS -H "Authorization: Bearer $1" -H 'Content-Type: application/json' -d "{\"identifier\":\"0235:$2\",\"name\":\"$3\"}" \
    "$(api_of 1)/v1/participants" | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])'
}
PA=$(participant "$KA" 1001234567 "Falcon Trading"); PB=$(participant "$KB" 1007654321 "Oasis Retail")
cli participant-verify "$PA" >/dev/null; cli participant-verify "$PB" >/dev/null
for p in "$KA $PA" "$KB $PB"; do set -- $p
  until curl -fsS -H "Authorization: Bearer $1" "$(api_of 1)/v1/participants/$2" | grep -q '"registered"'; do sleep 1; done
done
idle() { # until nothing can run (the previous run's reports and MLS are done)
  until [ "$(dkdb exec "$P-db" psql -U asp -d asp -Atc "SELECT count(*) FROM jobs WHERE done_at IS NULL AND run_at <= now()")" = 0 ]; do sleep 2; done
}
: > "$OUT"
for n in $HOSTS; do
  for i in $(seq 1 "$MAXH"); do
    running=$(dk "$i" ps -q --filter "name=^$P-host$i\$")
    if [ "$i" -le "$n" ] && [ -z "$running" ]; then start_host "$i"; fi
    if [ "$i" -gt "$n" ] && [ -n "$running" ]; then dk "$i" stop -t 70 "$P-host$i" >/dev/null; dk "$i" rm "$P-host$i" >/dev/null; fi
  done
  APIS=""; for i in $(seq 1 "$n"); do
    until curl -s -o /dev/null "$(api_of "$i")/healthz"; do sleep 1; done
    APIS="$APIS${APIS:+,}$(api_of "$i")"
  done
  sleep 3; idle
  echo "== $n host(s), $HOST_CPUS CPU each, $LATENCY_MS ms per packet: $COUNT invoices" >&2
  R=$(target/release/asp-load --api "$APIS" --seller-key "$KA" --buyer-key "$KB" --template crates/asp/tests/fixtures/invoice.xml \
    --count "$COUNT" --concurrency "$CONCURRENCY" --listen "0.0.0.0:$HOOK_PORT" --hook-base "http://$HOOK_HOST:$HOOK_PORT" --timeout 1800)
  echo "$R" | python3 -c 'import json,sys; d=json.load(sys.stdin); d.update(hosts=int(sys.argv[1]), host_cpus=sys.argv[2], db_cpus=sys.argv[3], latency_ms=float(sys.argv[4]), real_servers=bool(int(sys.argv[5]))); print(json.dumps(d))' "$n" "$HOST_CPUS" "$DB_CPUS" "$LATENCY_MS" "$REAL" | tee -a "$OUT"
done
