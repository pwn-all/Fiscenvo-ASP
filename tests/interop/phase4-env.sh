#!/usr/bin/env bash
# Prepares a throw-away phase4 access point under its CEF profile (the EC's eDelivery AS4 1.x) for the AS4 interop test,
# and prints the environment for it: phase4/Peer.java on the phase4 libraries of the phoss AP image, plus the two of the
# profile from Maven Central. Test-only.
#   tests/interop/phase4-env.sh up     -> starts the peer, writes $DIR/env
#   tests/interop/phase4-env.sh down   -> removes the container and the directory
set -euo pipefail
IMAGE="${PHOSS_IMAGE:-phelger/phoss-ap:0.15.1}"
DIR="${PHASE4_DIR:-/tmp/fiscenvo-asp-phase4}"
NAME="${PHASE4_CONTAINER:-fiscenvo-asp-phase4}"
PORT="${PHASE4_PORT:-18680}"
# The version of phase4 in the image.
VERSION=4.9.3
SOURCE="$(cd "$(dirname "$0")" && pwd)/phase4"

docker rm -fv "$NAME" >/dev/null 2>&1 || true
rm -rf "$DIR"
[ "${1:-up}" = down ] && exit 0

mkdir -p "$DIR"
cd "$DIR"
while read -r sum name; do
  curl -fsS -o "$name.jar" "https://repo1.maven.org/maven2/com/helger/phase4/$name/$VERSION/$name-$VERSION.jar"
  echo "$sum  $name.jar" | sha256sum -c --quiet
done <<'JARS'
0e3417b2059f485152ce2f524cdf8a812e3eddf669814df7ef3202dab1729be5 phase4-profile-cef
6d1bb5de44687b53b68e52f8e16bdd0fea7a29af8448791eaa1425bc42d13b9a phase4-cef-client
JARS
for cn in phase4 fiscenvo; do
  openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=$cn/O=Fiscenvo ASP interop/C=AE" \
    -addext "keyUsage=critical,digitalSignature,keyEncipherment,dataEncipherment" -keyout "$cn.key" -out "$cn.pem" 2>/dev/null
done
openssl pkcs12 -export -in phase4.pem -inkey phase4.key -name peer -passout pass:changeit -out keys.p12
chmod a+r keys.p12
docker run -d --name "$NAME" --memory=1g -p "127.0.0.1:$PORT:8080" --add-host=host.docker.internal:host-gateway \
  -v "$DIR:/d:ro" -v "$SOURCE:/source:ro" --entrypoint sh "$IMAGE" -ec '
    mkdir /tmp/peer && cd /tmp/peer && cp /d/keys.p12 . && unzip -qj /app.jar "BOOT-INF/lib/*" -d lib && cp /d/*.jar lib/
    keytool -importcert -noprompt -alias other -file /d/fiscenvo.pem -keystore keys.p12 -storepass changeit
    exec java -Dphase4.manager.inmemory=true -cp "lib/*" /source/Peer.java keys.p12' >/dev/null
for _ in $(seq 1 45); do
  curl -fsS "http://127.0.0.1:$PORT/received" -o /dev/null 2>/dev/null && ready=1 && break
  docker ps -q --filter "name=^$NAME\$" | grep -q . || break
  sleep 1
done
[ "${ready:-}" ] || { docker logs "$NAME" 2>&1 | tail -40; exit 1; }
cat >env <<ENV
PHASE4_URL=http://127.0.0.1:$PORT
PHASE4_CERT=$DIR/phase4.pem
OUR_CERT=$DIR/fiscenvo.pem
OUR_KEY=$DIR/fiscenvo.key
ENV
cat env
