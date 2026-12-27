#!/usr/bin/env bash
# Prepares a throw-away phoss AP (phase4, Docker, with its PostgreSQL) in the Peppol test stage for the AS4 interop test,
# and prints the environment for it. Test-only: phoss AP is never part of a deployment.
#   tests/interop/phoss-env.sh up     -> starts the peer, writes $DIR/env
#   tests/interop/phoss-env.sh down   -> removes the containers, their network and the directory
set -euo pipefail
IMAGE="${PHOSS_IMAGE:-phelger/phoss-ap:0.15.1}"
DB_IMAGE="${PHOSS_DB_IMAGE:-postgres:18-alpine}"
DIR="${PHOSS_DIR:-/tmp/fiscenvo-asp-phoss}"
NAME="${PHOSS_CONTAINER:-fiscenvo-asp-phoss}"
PORT="${PHOSS_PORT:-18580}"
# Where the test serves our access point and SMP, and answers DNS.
OUR_PORT=18582 DNS_PORT=18583

docker rm -fv "$NAME" "$NAME-db" >/dev/null 2>&1 || true
docker network rm "$NAME" >/dev/null 2>&1 || true
rm -rf "$DIR"
[ "${1:-up}" = down ] && exit 0

mkdir -p "$DIR/ext/truststore/2025" "$DIR/conf" "$DIR/crl"
cd "$DIR"
# One test CA in the place of the Peppol test CAs, an access point certificate for each side and one for our SMP. phoss AP
# insists on their revocation status, so there is an (empty) CRL, which its container serves to itself.
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=Fiscenvo ASP interop CA/C=AE" -keyout ca.key -out ca.pem \
  -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
for cn in POP000001 POP000002 SMP000001; do
  openssl req -newkey rsa:2048 -nodes -subj "/CN=$cn/O=Fiscenvo ASP interop/C=AE" -keyout "$cn.key" -out "$cn.csr" 2>/dev/null
  openssl x509 -req -in "$cn.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -out "$cn.pem" \
    -extfile <(printf 'basicConstraints=critical,CA:false\nkeyUsage=critical,digitalSignature,keyEncipherment,dataEncipherment\nextendedKeyUsage=clientAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\ncrlDistributionPoints=URI:http://127.0.0.1:8081/ca.crl\n') 2>/dev/null
done
touch index.txt
openssl ca -gencrl -config <(printf '[ca]\ndefault_ca=d\n[d]\ndatabase=index.txt\ndefault_md=sha256\ndefault_crl_days=30\n') \
  -keyfile ca.key -cert ca.pem 2>/dev/null | openssl crl -outform DER -out crl/ca.crl
openssl pkcs12 -export -in POP000002.pem -inkey POP000002.key -name ap -passout pass:changeit -out conf/ap.p12
# phoss AP reads the Peppol trust stores from its class path, and /ext comes first there.
docker run --rm --user "$(id -u):$(id -g)" -v "$DIR:/d" -w /d --entrypoint sh "$IMAGE" -c '
  for alias in "root test ca - g3" "access point test ca - g3 (peppol root test ca - g3)" "service metadata publisher test ca - g3 (peppol root test ca - g3)"; do
    keytool -importcert -noprompt -alias "peppol $alias" -file ca.pem -keystore ext/truststore/2025/ap-test-truststore.p12 -storetype PKCS12 -storepass peppol
  done' >/dev/null 2>&1
cp ext/truststore/2025/ap-test-truststore.p12 ext/truststore/2025/smp-test-truststore.p12
chmod -R a+rX ext conf crl && chmod a+r conf/ap.p12

docker network create "$NAME" >/dev/null
docker run -d --name "$NAME-db" --network "$NAME" -e POSTGRES_USER=peppol -e POSTGRES_PASSWORD=peppol -e POSTGRES_DB=phoss-ap "$DB_IMAGE" >/dev/null
gateway=$(docker network inspect -f '{{(index .IPAM.Config 0).Gateway}}' "$NAME")
key=org.apache.wss4j.crypto.merlin.keystore
options=(
  "phossap.jdbc.url=jdbc:postgresql://$NAME-db:5432/phoss-ap"
  peppol.owner.seatid=POP000002 peppol.owner.countrycode=AE
  "$key.file=/conf/ap.p12" "$key.password=changeit" "$key.alias=ap" "$key.private.password=changeit"
  "phase4.endpoint.address=http://127.0.0.1:$PORT/as4" "phase4.api.requiredtoken=interop-test-token"
  "dns.server=$gateway:$DNS_PORT" peppol.smp.cache.enabled=false mls.type=ALWAYS_SEND
  forwarding.mode=filesystem forwarding.filesystem.directory=/var/phoss-ap/data/forwarded
  retry.sending.initial-backoff=2s retry.scheduler.interval=2s
)
docker run -d --name "$NAME" --network "$NAME" --memory=2g -p "127.0.0.1:$PORT:8080" --add-host=host.docker.internal:host-gateway \
  -e JAVA_TOOL_OPTIONS="$(printf -- '-D%s ' "${options[@]}")" \
  -v "$DIR/ext:/ext:ro" -v "$DIR/conf:/conf:ro" -v "$DIR/crl:/crl:ro" --entrypoint sh "$IMAGE" \
  -c 'JAVA_TOOL_OPTIONS= jwebserver -p 8081 -d /crl & exec java -XX:MaxRAMPercentage=80 -jar /app.jar' >/dev/null
for _ in $(seq 1 60); do
  curl -fsS "http://127.0.0.1:$PORT/actuator/health" -o /dev/null 2>/dev/null && ready=1 && break
  docker logs "$NAME" 2>&1 | grep -q "Application run failed" && break
  sleep 2
done
[ "${ready:-}" ] || { docker logs "$NAME" 2>&1 | tail -40; exit 1; }
cat >env <<ENV
PHOSS_URL=http://127.0.0.1:$PORT
PHOSS_CONTAINER=$NAME
PHOSS_CERT=$DIR/POP000002.pem
CA_CERT=$DIR/ca.pem
OUR_CERT=$DIR/POP000001.pem
OUR_KEY=$DIR/POP000001.key
SMP_CERT=$DIR/SMP000001.pem
SMP_KEY=$DIR/SMP000001.key
OUR_PORT=$OUR_PORT
DNS_PORT=$DNS_PORT
ENV
cat env
