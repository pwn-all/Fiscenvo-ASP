#!/usr/bin/env bash
# Prepares a throw-away Domibus (the European Commission's eDelivery access point, Docker, embedded database) under its
# own sample PMode and keys for the AS4 interop test, and prints the environment for it. Test-only: Domibus is never
# part of a deployment. Domibus is `domibus-blue`; we are the sample's other party, `domibus-red`.
#   tests/interop/domibus-env.sh up     -> starts the peer, writes $DIR/env
#   tests/interop/domibus-env.sh down   -> removes the container and the directory
# KEY_REFERENCE: how Domibus names keys (IssuerSerial, its default; SKIKeyIdentifier; DirectReference).
# ENCRYPTION=false: Domibus signs only.
set -euo pipefail
VERSION="${DOMIBUS_VERSION:-5.2.2.1-JEE10}"
IMAGE="${DOMIBUS_IMAGE:-code.europa.eu:4567/edelivery/docker/domibus-tomcat10:$VERSION}"
DIR="${DOMIBUS_DIR:-/tmp/fiscenvo-asp-domibus}"
NAME="${DOMIBUS_CONTAINER:-fiscenvo-asp-domibus}"
PORT="${DOMIBUS_PORT:-18480}"
KEY_REFERENCE="${KEY_REFERENCE:-IssuerSerial}"
ENCRYPTION="${ENCRYPTION:-true}"

docker rm -fv "$NAME" >/dev/null 2>&1 || true
rm -rf "$DIR"
[ "${1:-up}" = down ] && exit 0

mkdir -p "$DIR"
cd "$DIR"
# The image insists on both secrets; the embedded database and broker are its own.
printf unused >secret-database
openssl rand -hex 16 >secret-activemq
properties=
for p in signature encryption; do properties+="domibus.security.$p.keyIdentifier=$KEY_REFERENCE||"; done
properties+="domibus.security.encryption.enabled=$ENCRYPTION"
# The image ships the REST plugin without its tables in the embedded database, and that plugin takes every message first:
# without its archive the image starts without it.
docker run -d --name "$NAME" --entrypoint sh --memory=3g -p "127.0.0.1:$PORT:8080" --add-host=host.docker.internal:host-gateway \
  -e DB_TYPE=H2 -e DB_USER=sa -e DOMIBUS_INIT_PROPERTIES="$properties" \
  -v "$DIR/secret-database:/run/secrets/secret-database:ro" -v "$DIR/secret-activemq:/run/secrets/secret-activemq:ro" "$IMAGE" \
  -c 'rm /data/domInstall/domibus/domibus-rest-plugin-distribution-*.zip; exec entrypoint.sh' >/dev/null
for _ in $(seq 1 90); do
  [ "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/domibus/services/msh")" = 200 ] && break
  docker ps -q --filter "name=$NAME" | grep -q . || { docker logs "$NAME" 2>&1 | tail -40; exit 1; }
  sleep 2
done

# The sample's keys: Domibus's certificate for us to pin, and the other party's key as ours.
docker exec "$NAME" sh -c '
  cd /tmp && unzip -qoj /data/domInstall/domibus/domibus-msh-distribution-*-sample-configuration-and-testing.zip "*/domibus-gw-sample-pmode-blue.xml" &&
  keytool -importkeystore -noprompt -srckeystore /data/tomcat/conf/domibus/keystores/gateway_keystore.p12 -srcstorepass test123 \
    -srcalias red_gw -destkeystore red.p12 -deststoretype PKCS12 -deststorepass test123 >/dev/null 2>&1 &&
  keytool -exportcert -rfc -alias blue_gw -keystore /data/tomcat/conf/domibus/keystores/gateway_truststore.p12 -storepass test123 >blue.pem 2>/dev/null'
for f in red.p12 blue.pem domibus-gw-sample-pmode-blue.xml; do docker exec "$NAME" cat "/tmp/$f" >"$f"; done
openssl pkcs12 -in red.p12 -passin pass:test123 -nokeys -clcerts -out red.pem
(umask 077 && openssl pkcs12 -in red.p12 -passin pass:test123 -nocerts -nodes -out red.key)

# The sample PMode, but for the two host names and its process naming the agreement the sample defines and leaves unused.
sed -e 's#http://red_hostname:8080/domibus/services/msh#http://host.docker.internal:18482/edelivery/as4#' \
  -e 's#http://blue_hostname:8080#http://localhost:8080#' \
  -e 's#<process name="tc1Process"#& agreement="agreement1"#' domibus-gw-sample-pmode-blue.xml >pmode.xml
curl -fsS -u admin:123456 -F "file=@pmode.xml;type=text/xml" --form-string description=interop "http://127.0.0.1:$PORT/domibus/ext/pmode"
echo
cat >env <<ENV
DOMIBUS_URL=http://127.0.0.1:$PORT/domibus
DOMIBUS_CERT=$DIR/blue.pem
OUR_CERT=$DIR/red.pem
OUR_KEY=$DIR/red.key
KEY_REFERENCE=$KEY_REFERENCE
ENCRYPTION=$ENCRYPTION
ENV
cat env
