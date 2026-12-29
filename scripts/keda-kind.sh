#!/usr/bin/env bash
# Autoscaling check on a local kind cluster (test only): KEDA scales asp-worker out under a queue backlog and back
# in once it drains. Deploys deploy/k8s-kind-test (the KEDA overlay of the real manifests, test stage) with
# PostgreSQL and the fake corner 5 beside it, submits invoices with asp-load through the API, samples the worker
# replicas and the queue every 5 s into $OUT (CSV), and fails unless the workers scaled out above one and came
# back to one. Deletes the cluster at the end unless KEEP=1.
#   scripts/keda-kind.sh          # COUNT=600 IMAGE=fiscenvo-asp:dev KIND_CPUS=4 OUT=keda-kind.csv
# Needs docker, kind, kubectl (KIND=, KUBECTL= to point at them), network access for the KEDA and
# metrics-server manifests (pinned releases, applied only when their SHA-256 matches).
set -euo pipefail
cd "$(dirname "$0")/.."
KIND="${KIND:-kind}"; KUBECTL="${KUBECTL:-kubectl}"
CLUSTER="${CLUSTER:-asp-keda}"; IMAGE="${IMAGE:-fiscenvo-asp:dev}"; COUNT="${COUNT:-600}"; OUT="${OUT:-keda-kind.csv}"
# Pinned releases: a manifest is applied only when it is the very file reviewed (a release asset can be replaced).
KEDA_VERSION=2.21.2; KEDA_SHA256=92f869dfbc7f028cdde5f976dc6d3851d746783c47c2f8f68d8ff689f97c89e0
METRICS_SERVER_VERSION=v0.9.1; METRICS_SERVER_SHA256=3c7f57cdbee0f57fb0259a150e8f6d6cb4f29d72d1aa5dce8803151dd6d4c2a1
CTX="kind-$CLUSTER"; k() { "$KUBECTL" --context "$CTX" "$@"; }
PF=""; TMP="$(mktemp -d)"
cleanup() {
  [ -n "$PF" ] && kill "$PF" 2>/dev/null || true
  [ -n "${SAMPLER:-}" ] && kill "$SAMPLER" 2>/dev/null || true
  [ "${KEEP:-0}" = 1 ] || "$KIND" delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT
fetch() {  # file url sha256
  curl -fsSL --proto '=https' --retry 3 -o "$TMP/$1" "$2"
  echo "$3  $TMP/$1" | sha256sum -c --quiet - || { echo "$2: not the pinned file (SHA-256 differs)" >&2; exit 1; }
}
scripts/dev-setup.sh >/dev/null
"$KIND" create cluster --name "$CLUSTER" --wait 180s >/dev/null
# A shared machine: the whole cluster gets a fixed share of it.
docker update --cpus "${KIND_CPUS:-4}" --memory 6g --memory-swap 6g "$CLUSTER-control-plane" >/dev/null
docker tag "$IMAGE" fiscenvo-asp:kind
"$KIND" load docker-image fiscenvo-asp:kind --name "$CLUSTER" >/dev/null

echo "== KEDA $KEDA_VERSION and metrics-server $METRICS_SERVER_VERSION" >&2
fetch keda.yaml "https://github.com/kedacore/keda/releases/download/v$KEDA_VERSION/keda-$KEDA_VERSION.yaml" "$KEDA_SHA256"
fetch metrics-server.yaml \
  "https://github.com/kubernetes-sigs/metrics-server/releases/download/$METRICS_SERVER_VERSION/components.yaml" \
  "$METRICS_SERVER_SHA256"
k apply --server-side -f "$TMP/keda.yaml" >/dev/null
k apply -f "$TMP/metrics-server.yaml" >/dev/null
k -n kube-system patch deployment metrics-server --type=json \
  -p '[{"op":"add","path":"/spec/template/spec/containers/0/args/-","value":"--kubelet-insecure-tls"}]' >/dev/null
k -n keda rollout status deploy/keda-operator --timeout=300s >/dev/null
k -n keda rollout status deploy/keda-metrics-apiserver --timeout=300s >/dev/null
k -n keda rollout status deploy/keda-admission --timeout=300s >/dev/null

echo "== PostgreSQL and the fake corner 5 (namespace asp-kind-infra)" >&2
PW=$(openssl rand -hex 16)
k create namespace asp-kind-infra >/dev/null
k -n asp-kind-infra create secret generic pg --from-literal=password="$PW" >/dev/null
k -n asp-kind-infra create secret generic c5 --from-file=c5.pem=secrets/c5.pem --from-file=c5.key=secrets/c5.key \
  --from-file=ap.pem=secrets/ap.pem >/dev/null
k -n asp-kind-infra apply -f - >/dev/null <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: { name: postgres }
spec:
  selector: { matchLabels: { app: postgres } }
  template:
    metadata: { labels: { app: postgres } }
    spec:
      containers:
        - name: postgres
          image: public.ecr.aws/docker/library/postgres:18-alpine
          args: ["-c", "max_connections=300"]
          env:
            - { name: POSTGRES_USER, value: asp }
            - { name: POSTGRES_DB, value: asp }
            - { name: POSTGRES_PASSWORD, valueFrom: { secretKeyRef: { name: pg, key: password } } }
          readinessProbe: { exec: { command: ["pg_isready", "-h", "127.0.0.1", "-U", "asp", "-d", "asp"] }, periodSeconds: 2 }
---
apiVersion: v1
kind: Service
metadata: { name: postgres }
spec: { selector: { app: postgres }, ports: [{ port: 5432 }] }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: fake-c5 }
spec:
  selector: { matchLabels: { app: fake-c5 } }
  template:
    metadata: { labels: { app: fake-c5 } }
    spec:
      containers:
        - name: fake-c5
          image: fiscenvo-asp:kind
          args: ["fake-peer"]
          env:
            - { name: FAKE_PEER_ADDR, value: "0.0.0.0:8090" }
            - { name: FAKE_PEER_CERT_PATH, value: /c5/c5.pem }
            - { name: FAKE_PEER_KEY_PATH, value: /c5/c5.key }
            - { name: FAKE_PEER_CONFIRM_URL, value: "http://asp-ap.fiscenvo-asp.svc:8081/as4" }
            - { name: FAKE_PEER_CONFIRM_CERT_PATH, value: /c5/ap.pem }
          volumeMounts: [{ name: c5, mountPath: /c5, readOnly: true }]
      volumes: [{ name: c5, secret: { secretName: c5 } }]
---
apiVersion: v1
kind: Service
metadata: { name: fake-c5 }
spec: { selector: { app: fake-c5 }, ports: [{ port: 8090 }] }
YAML
k -n asp-kind-infra rollout status deploy/postgres --timeout=300s >/dev/null

echo "== Fiscenvo-ASP (deploy/k8s-kind-test)" >&2
k create namespace fiscenvo-asp >/dev/null
DB="postgres://asp:$PW@postgres.asp-kind-infra.svc:5432/asp"
k -n fiscenvo-asp create secret generic asp-db --from-literal=url="$DB" --from-literal=direct-url="$DB" \
  --from-literal=keda-url="$DB?sslmode=disable" >/dev/null
env_of() { sed -n "s/^$1=//p" secrets/.env.dev; }
k -n fiscenvo-asp create secret generic asp-keys --from-literal=archive-keys="$(env_of ARCHIVE_KEYS)" \
  --from-literal=api-key-pepper="$(env_of API_KEY_PEPPER)" >/dev/null
k -n fiscenvo-asp create secret generic asp-s3 --from-literal=access-key-id=unused --from-literal=secret-access-key=unused >/dev/null
# No SML in a test cluster: an empty SML_SMP_ID keeps participant registration local.
k -n fiscenvo-asp create secret generic asp-peppol --from-literal=spid=000001 --from-literal=sml-smp-id= \
  --from-literal=fta-c5-participant=0242:000773 >/dev/null
k -n fiscenvo-asp create secret tls asp-peppol-ap --cert=secrets/ap.pem --key=secrets/ap.key >/dev/null
k -n fiscenvo-asp create secret tls asp-peppol-smp --cert=secrets/smp.pem --key=secrets/smp.key >/dev/null
python3 - > "$TMP/directory.json" <<'PY'
import json
ap=open("secrets/ap.pem").read(); c5=open("secrets/c5.pem").read()
print(json.dumps({"*": {"url": "http://asp-ap.fiscenvo-asp.svc:8081/as4", "cert_pem": ap},
                  "0242:000773": {"url": "http://fake-c5.asp-kind-infra.svc:8090/as4", "cert_pem": c5}}))
PY
k -n fiscenvo-asp create secret generic asp-peppol-trust --from-file=peppol-ap-ca.pem=secrets/ca.pem \
  --from-file=peppol-smp-ca.pem=secrets/ca.pem --from-file=directory.json="$TMP/directory.json" >/dev/null
k apply -k deploy/k8s-kind-test >/dev/null
k -n fiscenvo-asp wait --for=condition=complete job/asp-migrate --timeout=300s >/dev/null
for d in asp-api asp-ap asp-smp asp-worker; do k -n fiscenvo-asp rollout status "deploy/$d" --timeout=300s >/dev/null; done

k -n fiscenvo-asp port-forward svc/asp-api 18480:8080 >/dev/null 2>&1 & PF=$!
until curl -s -o /dev/null http://127.0.0.1:18480/healthz; do sleep 1; done
cli() { k -n fiscenvo-asp exec deploy/asp-api -- /usr/local/bin/fiscenvo-asp "$@" 2>/dev/null | tail -1; }
A=$(cli client-create "Falcon Trading"); B=$(cli client-create "Oasis Retail")
KA=$(cli key-create "$A"); KB=$(cli key-create "$B")
participant() {
  curl -sS -H "Authorization: Bearer $1" -H 'Content-Type: application/json' -d "{\"identifier\":\"0235:$2\",\"name\":\"$3\"}" \
    http://127.0.0.1:18480/v1/participants | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])'
}
PA=$(participant "$KA" 1001234567 "Falcon Trading"); PB=$(participant "$KB" 1007654321 "Oasis Retail")
cli participant-verify "$PA" >/dev/null; cli participant-verify "$PB" >/dev/null
for p in "$KA $PA" "$KB $PB"; do set -- $p
  until curl -fsS -H "Authorization: Bearer $1" "http://127.0.0.1:18480/v1/participants/$2" | grep -q '"registered"'; do sleep 1; done
done

echo "== sampling to $OUT; $COUNT invoices" >&2
PGPOD=$(k -n asp-kind-infra get pod -l app=postgres -o jsonpath='{.items[0].metadata.name}')
echo "seconds,worker_replicas,ready_replicas,jobs_due,jobs_running,documents_done" > "$OUT"
T0=$(date +%s)
sample() {
  local r rr q
  r=$(k -n fiscenvo-asp get deploy asp-worker -o jsonpath='{.status.replicas}')
  rr=$(k -n fiscenvo-asp get deploy asp-worker -o jsonpath='{.status.readyReplicas}')
  q=$(k -n asp-kind-infra exec "$PGPOD" -- psql -U asp -d asp -Atc "SELECT (SELECT count(*) FROM jobs WHERE done_at IS NULL AND run_at <= now() AND attempts < max_attempts), (SELECT count(*) FROM jobs WHERE locked_until >= now() AND done_at IS NULL), (SELECT count(*) FROM documents WHERE direction = 'outbound' AND fta_state = 'accepted')" | tr '|' ',')
  echo "$(( $(date +%s) - T0 )),${r:-0},${rr:-0},$q" >> "$OUT"
}
( while :; do sample; sleep 5; done ) & SAMPLER=$!
cargo build --release -j 3 -p asp-load >/dev/null 2>&1
GW=$(docker network inspect kind --format '{{range .IPAM.Config}}{{if .Gateway}}{{.Gateway}} {{end}}{{end}}' | tr ' ' '\n' | grep -m1 '\.')
target/release/asp-load --api http://127.0.0.1:18480 --seller-key "$KA" --buyer-key "$KB" \
  --template crates/asp/tests/fixtures/invoice.xml --count "$COUNT" --concurrency 16 \
  --listen 0.0.0.0:18998 --hook-base "http://$GW:18998" --timeout 1200 > "$TMP/load.txt" || true
cat "$TMP/load.txt"
# Back in: wait (at most ten minutes) until KEDA is down to one worker again.
for _ in $(seq 1 120); do
  [ "$(k -n fiscenvo-asp get deploy asp-worker -o jsonpath='{.spec.replicas}')" = 1 ] && break; sleep 5
done
sleep 10; kill "$SAMPLER" 2>/dev/null || true; SAMPLER=""
MAX=$(awk -F, 'NR>1 && $2>m {m=$2} END {print m+0}' "$OUT"); LAST=$(tail -1 "$OUT" | cut -d, -f2)
k -n fiscenvo-asp get hpa,scaledobject >&2 || true
echo "max worker replicas: $MAX, at the end: $LAST" >&2
[ "$MAX" -gt 1 ] && [ "$LAST" = 1 ]
