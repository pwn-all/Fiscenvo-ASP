#!/usr/bin/env bash
# Prepares a throw-away Oxalis-NG peer (Docker, LOCAL mode: self-signed certificates only) for the AS4 interop
# tests, and prints the environment for them. Test-only: Oxalis-NG is never part of a deployment.
#   tests/interop/oxalis-env.sh up     -> starts the peer, writes $DIR/env
#   tests/interop/oxalis-env.sh down   -> removes the container and the directory
set -euo pipefail
IMAGE="${OXALIS_IMAGE:-norstella/oxalis-ng:1.5.1}"
DIR="${INTEROP_DIR:-/tmp/fiscenvo-asp-interop}"
NAME="${OXALIS_CONTAINER:-fiscenvo-asp-oxalis}"
PORT="${OXALIS_PORT:-18080}"

case "${1:-up}" in
down)
  docker rm -fv "$NAME" >/dev/null 2>&1 || true
  docker run --rm -v "$DIR:/d" alpine:3 rm -rf /d/oxalis 2>/dev/null || true
  rm -rf "$DIR"
  exit 0 ;;
esac

mkdir -p "$DIR/oxalis/conf" "$DIR/oxalis/inbound" "$DIR/oxalis/ext"
cd "$DIR"
# Two self-signed RSA-2048 access point certificates; the CN is the AS4 PartyId.
for cn in POP000001 POP000002; do
  [ -f "$cn.pem" ] || openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=$cn/O=Fiscenvo ASP interop/C=AE" \
    -addext "keyUsage=critical,digitalSignature,keyEncipherment,dataEncipherment" -keyout "$cn.key" -out "$cn.pem" 2>/dev/null
done
openssl pkcs12 -export -in POP000002.pem -inkey POP000002.key -name ap -passout pass:changeit -out oxalis/conf/oxalis-keystore.p12
# LOCAL mode still wants a truststore, read once from the classpath (mode settings come from a
# reference.conf there too: the only file Oxalis merges into mode settings) and once from the file system: a jar in ext/ plus the same file at /local.
cat > oxalis/reference.conf <<APP
mode.LOCAL.security.truststore.ap = /local/truststore.jks
mode.LOCAL.security.truststore.smp = /local/truststore.jks
mode.LOCAL.security.truststore.password = changeit
# Never queried: the peer only receives, and sends with -u/--cert.
mode.LOCAL.lookup.locator.hostname = participant.sml.test.tech.peppol.org
APP
docker run --rm -v "$DIR:/d" -w /d --entrypoint sh "$IMAGE" -c '
  rm -rf /tmp/ts && mkdir -p /tmp/ts/local && cp oxalis/reference.conf /tmp/ts/ &&
  for cn in POP000001 POP000002; do keytool -importcert -noprompt -alias $cn -file $cn.pem -keystore /tmp/ts/local/truststore.jks -storetype JKS -storepass changeit >/dev/null; done &&
  jar cf oxalis/ext/local-truststore.jar -C /tmp/ts local -C /tmp/ts reference.conf && mkdir -p oxalis/local && cp /tmp/ts/local/truststore.jks oxalis/local/'
cat > oxalis/conf/oxalis.conf <<CONF
oxalis.keystore {
  path = oxalis-keystore.p12
  password = changeit
  key.alias = ap
  key.password = changeit
}
oxalis.path.inbound = /oxalis-ng/inbound
access.point.isReceiverCheckEnabled = false
CONF
chmod -R a+rwX "$DIR/oxalis"
docker rm -fv "$NAME" >/dev/null 2>&1 || true
docker run -d --name "$NAME" -p "127.0.0.1:$PORT:8080" -e MODE=server \
  -v "$DIR/oxalis/conf:/oxalis-ng/conf" -v "$DIR/oxalis/inbound:/oxalis-ng/inbound" -v "$DIR/oxalis/ext:/oxalis-ng/ext" -v "$DIR/oxalis/local:/local" "$IMAGE" >/dev/null
for _ in $(seq 1 45); do
  curl -sS "http://127.0.0.1:$PORT/as4" -o /dev/null 2>/dev/null && break
  docker ps -q --filter "name=$NAME" | grep -q . || { docker logs "$NAME" 2>&1 | tail -40; exit 1; }
  sleep 2
done
cat > env <<ENV
INTEROP_DIR=$DIR
OXALIS_URL=http://127.0.0.1:$PORT/as4
OXALIS_CERT=$DIR/POP000002.pem
OUR_CERT=$DIR/POP000001.pem
OUR_KEY=$DIR/POP000001.key
OXALIS_INBOUND=$DIR/oxalis/inbound
ENV
cat env
