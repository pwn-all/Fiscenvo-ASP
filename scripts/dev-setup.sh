#!/usr/bin/env bash
# Development only: a throw-away test PKI (a CA standing in for the Peppol AP and SMP CAs, and the access point,
# SMP and fake corner-5 certificates it issues), random keys, a static Peppol directory, and the environments for
# docker compose (secrets/.env.dev for the "dev" profile, secrets/.env.cluster for "cluster"). Nothing here is valid
# on the Peppol network; production reads real secrets only (docs/DEPLOYMENT.md, profile "prod").
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p secrets
cd secrets
ext() { printf '%s\n' "basicConstraints=critical,CA:FALSE" "keyUsage=critical,digitalSignature,keyEncipherment,dataEncipherment" \
  "subjectKeyIdentifier=hash" "authorityKeyIdentifier=keyid"; }
[ -f ca.pem ] || openssl req -x509 -newkey rsa:2048 -nodes -days 825 -subj "/CN=Fiscenvo ASP development CA/O=Fiscenvo ASP development/C=AE" \
  -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" -keyout ca.key -out ca.pem 2>/dev/null
issue() { # name CN: a v3 end-entity certificate from the development CA
  [ -f "$1.pem" ] && return 0
  openssl req -newkey rsa:2048 -nodes -subj "/CN=$2/O=Fiscenvo ASP development/C=AE" -keyout "$1.key" -out "$1.csr" 2>/dev/null
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -days 365 -sha256 -extfile <(ext) -out "$1.pem" 2>/dev/null
  rm -f "$1.csr"
}
issue ap POP000001
issue smp POP000001
issue c5 POP000773
pass() { openssl rand -base64 32 | tr -d '\n'; }
[ -f .env.dev ] || {
  MINIO_USER="asp-$(openssl rand -hex 4)"; MINIO_PASS="$(openssl rand -hex 24)"
  cat <<ENV
POSTGRES_PASSWORD=$(openssl rand -hex 16)
PEPPOL_STAGE=test
ARCHIVE_KEYS=k1:$(pass)
API_KEY_PEPPER=$(pass)
PEPPOL_AP_CERT_PATH=/run/secrets/asp/ap.pem
PEPPOL_AP_KEY_PATH=/run/secrets/asp/ap.key
PEPPOL_AP_TRUST_ROOTS_PATH=/run/secrets/asp/ca.pem
PEPPOL_SMP_TRUST_ROOTS_PATH=/run/secrets/asp/ca.pem
AP_PUBLIC_URL=http://asp:8081/as4
PEPPOL_DIRECTORY=static:/run/secrets/asp/directory.json
PEPPOL_REVOCATION_CHECK=off
SMP_PUBLIC_URL=http://localhost:8082
SMP_CERT_PATH=/run/secrets/asp/smp.pem
SMP_KEY_PATH=/run/secrets/asp/smp.key
FTA_C5_PARTICIPANT=0242:000773
ALLOW_PRIVATE_NETWORK=true
MINIO_ROOT_USER=$MINIO_USER
MINIO_ROOT_PASSWORD=$MINIO_PASS
BLOB_STORE=s3
S3_ENDPOINT=http://minio:9000
S3_BUCKET=asp-archive
S3_REGION=me-central-1
S3_ACCESS_KEY_ID=$MINIO_USER
S3_SECRET_ACCESS_KEY=$MINIO_PASS
ENV
} > .env.dev
# The "cluster" profile: the scaled services (2 API, 2 AP, 1 SMP, 3 workers) on the same database and MinIO.
[ -f .env.cluster ] || {
  sed -e 's#^AP_PUBLIC_URL=.*#AP_PUBLIC_URL=http://ap:8081/as4#' \
      -e 's#^PEPPOL_DIRECTORY=.*#PEPPOL_DIRECTORY=static:/run/secrets/asp/directory-cluster.json#' .env.dev
  cat <<ENV
DATABASE_MAX_CONNECTIONS=8
WORKER_CONCURRENCY=32
FAKE_C5_CONFIRM_URL=http://ap:8081/as4
# One test client and one access point (ours) receive everything here, and corner 5 gets every report.
CLIENT_MAX_CONCURRENT=128
PEER_MAX_CONCURRENT=128
PEER_SEND_MAX_CONCURRENT=64
# The load test submits from one key far faster than a client would.
RATE_LIMIT_PER_MINUTE=1000000
ENV
} > .env.cluster
# Every receiver is this access point (so two clients can exchange invoices), C5 is the fake peer.
python3 - <<'PY'
import json
ap=open("ap.pem").read(); c5=open("c5.pem").read()
for name, host in (("directory.json", "asp"), ("directory-cluster.json", "ap")):
    json.dump({"*": {"url": f"http://{host}:8081/as4", "cert_pem": ap},
               "0242:000773": {"url": "http://fake-c5:8090/as4", "cert_pem": c5}}, open(name, "w"), indent=1)
PY
# PgBouncer's password file for the "pgbouncer" profile (the PostgreSQL password of .env.dev); PgBouncer runs as
# its image's own user, so the file is readable by it (development only).
[ -f pgbouncer-userlist.txt ] || printf '"asp" "%s"\n' "$(sed -n 's/^POSTGRES_PASSWORD=//p' .env.dev)" > pgbouncer-userlist.txt
chmod 644 pgbouncer-userlist.txt
chmod 600 .env.dev .env.cluster ca.key
# The container runs as uid 65532: it must traverse the directory and read the files. Development keys only;
# production keys belong in a secrets manager (docs/OPERATIONS.md).
chmod 711 .
chmod 644 ap.key smp.key c5.key ./*.pem directory.json directory-cluster.json
echo "secrets/ ready; next: docker compose --env-file secrets/.env.dev --profile dev up --build   (or scripts/quickstart.sh)"
echo "  or the scaled stack: ASP_ENV_FILE=secrets/.env.cluster docker compose --env-file secrets/.env.cluster --profile cluster up --build"
