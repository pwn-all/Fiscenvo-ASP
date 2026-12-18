#!/usr/bin/env bash
# End-to-end benchmark on the compose "cluster" profile (docs/BENCHMARK.md): 2x asp-api, 2x asp-ap, 1x asp-smp,
# N x asp-worker, PostgreSQL, MinIO, the fake corner 5. Creates two clients (seller, buyer) with registered
# participants, then for each worker count runs asp-load: invoices submitted through the API replicas, measured
# until delivered (buyer acknowledged, MLS back) and FTA-accepted; then inbound AS4 throughput on the AP replicas.
# Results (JSON lines) go to $OUT. Cleans up its containers and volumes at the end unless KEEP=1.
#   scripts/bench-cluster.sh                       # COUNT=1000 CONCURRENCY=32 WORKERS="1 2 3" INBOUND=1000
#   WORKER_CPUS=0.5 scripts/bench-cluster.sh       # each worker limited to half a CPU: the worker tier is the bottleneck
set -euo pipefail
cd "$(dirname "$0")/.."
COUNT="${COUNT:-1000}"; CONCURRENCY="${CONCURRENCY:-32}"; WORKERS="${WORKERS:-1 2 3}"; INBOUND="${INBOUND:-1000}"
OUT="${OUT:-bench-results.jsonl}"
PROJECT="${PROJECT:-asp-bench}"
# These go into Python code below: numbers only.
for v in COUNT CONCURRENCY INBOUND; do [[ ${!v} =~ ^[0-9]+$ ]] || { echo "$v must be a number" >&2; exit 2; }; done
[[ $WORKERS =~ ^[0-9]+( [0-9]+)*$ && ${WORKER_CPUS:-1} =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "WORKERS, WORKER_CPUS: numbers" >&2; exit 2; }
VMSTAT=$(mktemp)
scripts/dev-setup.sh >/dev/null
export ASP_ENV_FILE=secrets/.env.cluster
dc() { docker compose -p "$PROJECT" --env-file secrets/.env.cluster --profile cluster "$@"; }
cleanup() { rm -f "$VMSTAT"; [ "${KEEP:-0}" = 1 ] || dc down -v --remove-orphans >/dev/null 2>&1 || true; }
trap cleanup EXIT
[ "${BUILD:-1}" = 1 ] && dc build >/dev/null
cargo build --release -j 3 -p asp-load >/dev/null
dc up -d --scale worker=1 >/dev/null
for p in 18080 18081 18181 18182; do until curl -s -o /dev/null "http://127.0.0.1:$p/"; do sleep 1; done; done   # any HTTP answer: listening
cli() { dc run --rm -T migrate "$@" 2>/dev/null | tail -1; }
A=$(cli client-create "Falcon Trading"); B=$(cli client-create "Oasis Retail")
KA=$(cli key-create "$A"); KB=$(cli key-create "$B")
participant() { # key tin name -> participant id
  curl -sS --retry 10 --retry-connrefused -H "Authorization: Bearer $1" -H 'Content-Type: application/json' \
    -d "{\"identifier\":\"0235:$2\",\"name\":\"$3\"}" http://127.0.0.1:18080/v1/participants | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])'
}
PA=$(participant "$KA" 1001234567 "Falcon Trading"); PB=$(participant "$KB" 1007654321 "Oasis Retail")
cli participant-verify "$PA" >/dev/null; cli participant-verify "$PB" >/dev/null
for p in "$KA $PA" "$KB $PB"; do set -- $p
  until curl -fsS -H "Authorization: Bearer $1" "http://127.0.0.1:18080/v1/participants/$2" | grep -q '"registered"'; do sleep 1; done
done
GW=$(docker network inspect "${PROJECT}_default" --format '{{(index .IPAM.Config 0).Gateway}}')
METRICS="http://127.0.0.1:19080,http://127.0.0.1:19081,http://127.0.0.1:19181,http://127.0.0.1:19182"
for p in $(seq 19281 19290); do METRICS="$METRICS,http://127.0.0.1:$p"; done
cpu_busy() { # mean CPU busy % of the machine while the run went on (vmstat samples every 2 s)
  kill "$VM" 2>/dev/null || true; wait "$VM" 2>/dev/null || true
  awk 'NR>2 && $15 ~ /^[0-9]+$/ {s+=100-$15; n++} END {printf "%.0f", n ? s/n : 0}' "$VMSTAT"
}
idle() { # wait until no job can run (the previous run's reports and MLS are done)
  while :; do
    n=$(for p in $(seq 19281 19290); do { curl -fsS "http://127.0.0.1:$p/metrics" 2>/dev/null || true; } | awk '/^asp_jobs_ready /{print $2}'; done | sort -n | tail -1)
    [ "${n:-0}" = 0 ] && break; sleep 2
  done
}
: > "$OUT"
for w in $WORKERS; do
  dc up -d --scale worker="$w" --no-recreate >/dev/null
  sleep 5; idle
  echo "== $w worker(s): $COUNT invoices, $CONCURRENCY at a time" >&2
  stdbuf -oL vmstat 2 > "$VMSTAT" & VM=$!
  R=$(target/release/asp-load --api http://127.0.0.1:18080,http://127.0.0.1:18081 --seller-key "$KA" --buyer-key "$KB" \
    --template crates/asp/tests/fixtures/invoice.xml --count "$COUNT" --concurrency "$CONCURRENCY" \
    --listen 0.0.0.0:18999 --hook-base "http://$GW:18999" --metrics "$METRICS" --timeout 1800)
  BUSY=$(cpu_busy)
  echo "$R" | python3 -c 'import json,sys; d=json.load(sys.stdin); d["workers"]=int(sys.argv[1]); d["worker_cpus"]=sys.argv[2]; d["cpu_busy_percent"]=int(sys.argv[3]); print(json.dumps(d))' "$w" "${WORKER_CPUS:-unlimited}" "$BUSY" | tee -a "$OUT"
done
idle
echo "== inbound AS4: $INBOUND messages to 2 AP replicas" >&2
target/release/asp-load --mode inbound --as4 http://127.0.0.1:18181/as4,http://127.0.0.1:18182/as4 --ap-cert secrets/ap.pem \
  --peer-cert secrets/c5.pem --peer-key secrets/c5.key \
  --template crates/asp/tests/fixtures/invoice.xml --count "$INBOUND" --concurrency "$CONCURRENCY" --metrics "$METRICS" | tee -a "$OUT"
docker stats --no-stream --format '{"container":"{{.Name}}","mem":"{{.MemUsage}}","cpu":"{{.CPUPerc}}"}' \
  $(dc ps -q) | tee -a "$OUT"
