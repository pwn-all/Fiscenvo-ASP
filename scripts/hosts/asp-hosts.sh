#!/usr/bin/env bash
# Fiscenvo-ASP on real, separate hosts that also run other people's services: deploy, measure, break things,
# clean up (docs/BENCHMARK.md, "Real hosts"; docs/OPERATIONS.md, "Running on shared hosts").
#
# On every host this keeps to: no package installs, no Docker, no firewall/network/sysctl/system configuration
# changes, nothing of the existing services, users, web servers or PostgreSQL clusters touched. Everything of ours
# lives in $ROOT, owned by the unprivileged user asptest (made by `setup`, removed by `cleanup`), and runs as
# transient systemd units asptest-* (CPU and memory capped, read-only system, private /tmp) listening on
# 127.0.0.1 only, except the tunnel ends of asp-link (ports 18443-18449): mutual TLS 1.3 with a test CA made
# here, and only from the hosts' and the driver's addresses. Our PostgreSQL is a cluster of our own run with the
# host's PostgreSQL 17 binaries (127.0.0.1:18432, data in $ROOT); MinIO is its single binary.
#
#   cp scripts/hosts/hosts.env.example scripts/hosts/hosts.env      # addresses, roles, the owners' health checks
#   scripts/hosts/asp-hosts.sh snapshot before   # services, ports, users, crontabs, disk of every host
#   scripts/hosts/asp-hosts.sh setup             # CA, test PKI, user, $ROOT, binaries, our PostgreSQL cluster
#   scripts/hosts/asp-hosts.sh up && scripts/hosts/asp-hosts.sh init     # start; schema, clients, participants
#   scripts/hosts/asp-hosts.sh bench             # COUNT=600 CONCURRENCY=16: workers on 1, 2, 3 hosts
#   scripts/hosts/asp-hosts.sh drain             # the worker tier alone: a queue of COUNT drained by 1, 2, 3 hosts
#   scripts/hosts/asp-hosts.sh fault kill-host c      # | db-restart | minio-restart | partition A B | slow A B MS PERMILLE
#   scripts/hosts/asp-hosts.sh faults            # all of them in turn (FAULT_COUNT=600 FAULT_AT=20 FAULT_FOR=30)
#   scripts/hosts/asp-hosts.sh check             # counts, duplicates, leases, leader, corner 5
#   scripts/hosts/asp-hosts.sh update            # new binaries and settings (everything of ours restarted)
#   scripts/hosts/asp-hosts.sh reset             # empty database, corner 5 restarted, clients anew
#   scripts/hosts/asp-hosts.sh cleanup && scripts/hosts/asp-hosts.sh snapshot after && scripts/hosts/asp-hosts.sh compare
set -euo pipefail
cd "$(dirname "$0")/../.."
. "${HOSTS_ENV:-scripts/hosts/hosts.env}"
RUN="${RUN_DIR:-scripts/hosts/run}"
mkdir -p "$RUN"
ROOT=/opt/asp-test
PG_BIN="${PG_BIN:-/usr/lib/postgresql/17/bin}"
COUNT="${COUNT:-600}"; CONCURRENCY="${CONCURRENCY:-16}"
FAULT_COUNT="${FAULT_COUNT:-600}"; FAULT_AT="${FAULT_AT:-20}"; FAULT_FOR="${FAULT_FOR:-30}"
LOAD="${LOAD:-target/release/asp-load}"
C5_HOST="${C5_HOST:-$APP_HOST}"

# Host names end up in commands run as root on the hosts: only plain names, and only those configured.
for h in $HOSTS; do [[ $h =~ ^[A-Za-z0-9_]+$ ]] || { echo "HOSTS: $h is not a plain name" >&2; exit 2; }; done
known() { [[ $1 =~ ^[A-Za-z0-9_]+$ && " $HOSTS " == *" $1 "* ]] || { echo "$1 is not one of HOSTS ($HOSTS)" >&2; return 2; }; }
addr() { local v="ADDR_$1"; [ "$1" = driver ] && echo "$DRIVER_ADDR" || echo "${!v}"; }
on() { local h=$1; shift; ssh -i "$SSH_KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 "root@$(addr "$h")" "$@"; }
log() { echo "[$(date -u +%T)] $*" >&2; }
small() { [[ " $SMALL_HOSTS " == *" $1 "* ]]; }
is_worker_host() { [[ " $WORKER_HOSTS " == *" $1 "* ]]; }

# --- what runs where ---------------------------------------------------------------------------------------
# Tunnel ends (public port = local service) by role, and the local ports every host reaches them on.
ends_of() {
  [ "$1" = "$DB_HOST" ] && echo "18443=127.0.0.1:18432 18444=127.0.0.1:18900 18445=127.0.0.1:18081"
  [ "$1" = "$APP_HOST" ] && echo "18445=127.0.0.1:18081 18447=127.0.0.1:18080 18448=127.0.0.1:18082"
  [ "$1" = "$C5_HOST" ] && echo "18446=127.0.0.1:18090"
  [ "$1" = driver ] && echo "18449=127.0.0.1:18799"
  true
}
routes_to() { # local port -> remote public port
  [ "$1" = "$DB_HOST" ] && echo "18501:18443 18502:18444 18503:18445"   # DB, MinIO, receiving AP
  [ "$1" = "$APP_HOST" ] && echo "18504:18445 18506:18447 18507:18448"  # sending AP, API, SMP
  [ "$1" = "$C5_HOST" ] && echo "18505:18446"                           # corner 5
  [ "$1" = driver ] && echo "18508:18449"                                            # webhook sink
  true
}
# Units of a host in start order, with CPU % and memory. Sums: the DB host 190 % / 6 GB (it is the busiest with
# other people's work), the application host 330 % / 5 GB, small hosts 100 % / 1.4 GB (limits: 400 % / 8 GB and
# 100 % / 2 GB). The DB host's tunnel end carries every other host's database traffic: it gets the larger share.
# (DB_HOST, APP_HOST and C5_HOST: C5_HOST is one of the other two; DB_HOST and APP_HOST differ.)
units_of() {
  local h=$1 p
  [ -n "$(ends_of "$h")" ] && if [ "$h" = "$DB_HOST" ]; then echo "link-in 40 256M"; else echo "link-in 30 256M"; fi
  for p in "$DB_HOST" "$APP_HOST" driver; do
    [ "$p" = "$h" ] && continue
    if [ "$h" = "$APP_HOST" ] && [ "$p" = "$DB_HOST" ]; then echo "link-to-$p 30 128M"
    elif [ "$h" = "$DB_HOST" ] && [ "$p" = "$APP_HOST" ]; then echo "link-to-$p 5 128M"; else echo "link-to-$p 10 128M"; fi
  done
  if [ "$h" = "$DB_HOST" ]; then echo "pg 60 3G"; echo "minio 25 1G"; echo "ap 25 512M"; fi
  if [ "$h" = "$C5_HOST" ]; then echo "c5 30 512M"; fi
  if [ "$h" = "$APP_HOST" ]; then echo "api 80 1G"; echo "ap 60 1G"; echo "smp 10 256M"; fi
  if is_worker_host "$h"; then if small "$h"; then echo "worker 70 1G"; elif [ "$h" = "$DB_HOST" ]; then echo "worker 25 1G"; else echo "worker 80 1G"; fi; fi
}
command_of() { # unit host -> command line
  local link="$ROOT/bin/asp-link --ca $ROOT/secrets/link-ca.pem --cert $ROOT/secrets/link.pem --key $ROOT/secrets/link.key"
  case $1 in
    link-in) local a="" e; for e in $(ends_of "$2"); do a="$a --in $(addr "$2"):${e%%=*}=${e#*=}"; done
             echo "$link --allow $(allow_list)$a" ;;
    link-to-*) local p=${1#link-to-} a="" r; for r in $(routes_to "$p"); do a="$a --out 127.0.0.1:${r%%:*}=$(addr "$p"):${r#*:}"; done
             echo "$link --faults $ROOT/run/faults-to-$p$a" ;;
    pg) echo "$PG_BIN/postgres -D $ROOT/pg/data -c port=18432 -c listen_addresses=127.0.0.1 -c unix_socket_directories=$ROOT/pg/run -c max_connections=300 -c shared_buffers=512MB -c dynamic_shared_memory_type=mmap -c huge_pages=off -c logging_collector=off -c log_min_messages=warning" ;;
    minio) echo "$ROOT/bin/minio server $ROOT/minio/data --address 127.0.0.1:18900 --console-address 127.0.0.1:18901 --certs-dir $ROOT/minio/certs --quiet --anonymous" ;;
    c5) echo "$ROOT/bin/fiscenvo-asp fake-peer" ;;
    api|ap|smp|worker) echo "$ROOT/bin/asp-$1" ;;
  esac
}
allow_list() { local h l="$DRIVER_ADDR"; for h in $HOSTS; do l="$l,$(addr "$h")"; done; echo "$l"; }

# (Our services get two runtime threads each, MinIO two Go threads: no bursts of runnable threads beyond the quotas.)
PROPS="-p Environment=TOKIO_WORKER_THREADS=2 -p Environment=GOMAXPROCS=2 -p NoNewPrivileges=yes -p ProtectSystem=strict -p ProtectHome=yes -p PrivateTmp=yes -p PrivateIPC=yes -p ReadWritePaths=$ROOT -p WorkingDirectory=$ROOT -p MemorySwapMax=0 -p TasksMax=1024 -p LimitNOFILE=65536"
start() { # host unit cpu mem
  local h=$1 n=$2 extra=""
  [ -f "$RUN/ALERT" ] && { log "the watchdog stopped everything ($RUN/ALERT): not starting $n on $h"; return 1; }
  [ "$n" = pg ] && extra="-p KillSignal=SIGINT -p TimeoutStopSec=60"   # fast shutdown, not "wait for clients"
  on "$h" "systemctl is-active -q asptest-$n || systemd-run --quiet --collect --uid=asptest --gid=asptest --unit=asptest-$n $PROPS $extra -p CPUQuota=$3% -p MemoryMax=$4 -p EnvironmentFile=-$ROOT/env/$n.env -p StandardOutput=append:$ROOT/log/$n.log -p StandardError=append:$ROOT/log/$n.log $(command_of "$n" "$h")"
}
once() { # host env cmd... : a one-shot command as asptest; its output comes back here
  local h=$1 env=$2; shift 2
  on "$h" "systemd-run --quiet --wait --pipe --collect --uid=asptest --gid=asptest $PROPS -p CPUQuota=100% -p MemoryMax=1G -p EnvironmentFile=-$ROOT/env/$env.env $*"
}
unit_line() { units_of "$1" | awk -v n="$2" '$1 == n'; }
ours() { on "$1" "systemctl list-units 'asptest-*' --all --no-legend --plain | awk '{print \$1}'"; }

# --- the owners' services: read-only probes ------------------------------------------------------------------
health_host() {
  local h=$1 v="HEALTH_$1"
  on "$h" "bash -s" <<EOF
probe() { case \$2 in
  http*) echo "\$1 \$(curl -sk -o /dev/null -m 10 -w '%{http_code} %{time_total}' "\$2")" ;;
  tcp://*) a=\${2#tcp://}; timeout 5 bash -c "exec 3<>/dev/tcp/\${a%:*}/\${a##*:}" 2>/dev/null && echo "\$1 open 0" || echo "\$1 CLOSED 0" ;;
  pg://*) a=\${2#pg://}; pg_isready -q -h \${a%:*} -p \${a##*:} && echo "\$1 ready 0" || echo "\$1 NOT-READY 0" ;;
esac; }
for s in ${!v}; do probe "\${s%%=*}" "\${s#*=}"; done
# CPU pressure (share of the last 10 s some task waited for a CPU): the whole host, and the worst of the other
# services and user sessions (their own cgroups; ours, asptest-*, left out).
worst() { for c in /sys/fs/cgroup/system.slice/*.service /sys/fs/cgroup/user.slice; do case \$c in *asptest-*) continue;; esac
  echo "\$(head -1 \$c/\$1.pressure 2>/dev/null | cut -d' ' -f2 | cut -d= -f2) \$(basename \$c)"; done | sort -rn | head -1; }
echo "load \$(cut -d' ' -f1 /proc/loadavg) \$(nproc) \$(head -1 /proc/pressure/cpu | cut -d' ' -f2 | cut -d= -f2) \$(worst cpu) \$(worst io) \$(worst memory)"
EOF
}
health() { local h; for h in $HOSTS; do health_host "$h" | sed "s/^/$h /"; done; }
codes() { awk '$2 != "load" {print $1, $2, $3}' "$1"; }
# Other people's work is being slowed when another service's (or a user session's) tasks waited for a CPU, for
# I/O or for memory more than 10 % of the last 10 s: pressure stall information of their own cgroups, which is
# what "affected" means for them (the host-wide figures also count our own tasks waiting for their quotas, and
# the load average counts short bursts of runnable threads even with the CPUs mostly idle). A load above 1.5 x
# the CPUs stops everything too.
overloaded() { awk '$2 == "load" && ($3 > 1.5 * $4 || $6 > 10 || $8 > 10 || $10 > 10) {print "busy", $1, "load", $3, "their cpu", $6, $7, "io", $8, $9, "memory", $10, $11, "host cpu", $5; bad=1} END {exit !bad}' "$1"; }
slow_probe() { awk '$2 != "load" && $4 > 5 {print "slow", $1, $2, $4; bad=1} END {exit !bad}' "$1"; }
watchdog() { # every 20 s: any change in the owners' services (twice in a row) or an overloaded host stops all of ours
  rm -f "$RUN/watchdog.stop" "$RUN/ALERT"
  local strikes=0
  while [ ! -f "$RUN/watchdog.stop" ]; do
    health > "$RUN/health-now.txt" 2>&1 || true
    if ! diff <(codes "$RUN/health-baseline.txt") <(codes "$RUN/health-now.txt") > "$RUN/health-diff.txt" \
       || overloaded "$RUN/health-now.txt" >> "$RUN/health-diff.txt" || slow_probe "$RUN/health-now.txt" >> "$RUN/health-diff.txt"; then
      strikes=$((strikes + 1))
      log "watchdog: owners' services differ from the baseline ($strikes): $(tr '\n' ';' < "$RUN/health-diff.txt")"
      if [ $strikes -ge 2 ]; then
        cp "$RUN/health-now.txt" "$RUN/ALERT"; log "ALERT: stopping everything of ours"
        # (set -e: a load generator that already exited must not stop the watchdog before `down`)
        [ -f "$RUN/load.pid" ] && kill "$(cat "$RUN/load.pid")" 2>/dev/null || true
        down; return
      fi
      sleep 5; continue
    fi
    strikes=0
    sleep 20
  done
}
watch_start() { watchdog & echo $! > "$RUN/watchdog.pid"; }
watch_stop() { touch "$RUN/watchdog.stop"; [ -f "$RUN/watchdog.pid" ] && wait "$(cat "$RUN/watchdog.pid")" 2>/dev/null || true; rm -f "$RUN/watchdog.pid"; }

# --- snapshots (before/after) --------------------------------------------------------------------------------
snapshot() {
  local h; mkdir -p "$RUN/snapshots"
  for h in $HOSTS; do on "$h" 'bash -s' < scripts/hosts/snapshot.sh > "$RUN/snapshots/$h-$1.txt"; done
  health > "$RUN/snapshots/health-$1.txt"; log "snapshots in $RUN/snapshots/*-$1.txt"
}
compare() { # every difference between the "before" and "after" snapshots (but the time and load lines) for a
  # human to judge: others' /tmp files and timers move on their own; nothing of ours may be left
  local h
  for h in $HOSTS; do
    echo "== $h"
    diff <(sed '1,4d' "$RUN/snapshots/$h-before.txt") <(sed '1,4d' "$RUN/snapshots/$h-after.txt") || true
  done
  echo "== owners' services (code before -> after)"
  join <(codes "$RUN/snapshots/health-before.txt" | awk '{print $1"/"$2, $3}' | sort) \
       <(codes "$RUN/snapshots/health-after.txt" | awk '{print $1"/"$2, $3}' | sort) | awk '{print $0, ($2 == $3 ? "same" : "CHANGED")}'
}

# --- setup ---------------------------------------------------------------------------------------------------
pki() {
  local s="$RUN/secrets"; mkdir -p "$s"; chmod 700 "$s"
  # Link CA (EC P-256): a certificate per host naming its address, for both tunnel directions.
  [ -f "$s/link-ca.pem" ] || { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$s/link-ca.key" 2>/dev/null
    openssl req -x509 -new -key "$s/link-ca.key" -days 30 -subj "/CN=Fiscenvo ASP multi-host test link CA" \
      -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign -out "$s/link-ca.pem"; }
  local h
  for h in $HOSTS driver; do
    [ -f "$s/link-$h.pem" ] && continue
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$s/link-$h.key" 2>/dev/null
    openssl req -new -key "$s/link-$h.key" -subj "/CN=asp-link $h" | openssl x509 -req -CA "$s/link-ca.pem" -CAkey "$s/link-ca.key" \
      -days 30 -extfile <(printf '%s\n' basicConstraints=critical,CA:FALSE keyUsage=critical,digitalSignature \
      extendedKeyUsage=serverAuth,clientAuth "subjectAltName=IP:$(addr "$h")") -out "$s/link-$h.pem" 2>/dev/null
  done
  # Peppol test PKI (as scripts/dev-setup.sh): a CA standing in for the Peppol AP and SMP CAs; AP, SMP, corner 5.
  [ -f "$s/ca.pem" ] || openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=Fiscenvo ASP multi-host test CA/C=AE" \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" -keyout "$s/ca.key" -out "$s/ca.pem" 2>/dev/null
  local n cn
  for n in ap:POP000001 smp:POP000001 c5:POP000773; do cn=${n#*:}; n=${n%%:*}
    [ -f "$s/$n.pem" ] && continue
    openssl req -newkey rsa:2048 -nodes -subj "/CN=$cn/O=Fiscenvo ASP test/C=AE" -keyout "$s/$n.key" 2>/dev/null \
      | openssl x509 -req -CA "$s/ca.pem" -CAkey "$s/ca.key" -days 30 -sha256 -extfile <(printf '%s\n' basicConstraints=critical,CA:FALSE \
        keyUsage=critical,digitalSignature,keyEncipherment,dataEncipherment subjectKeyIdentifier=hash authorityKeyIdentifier=keyid) -out "$s/$n.pem" 2>/dev/null
  done
  python3 - "$s" <<'PY'
import json, sys
s = sys.argv[1]
ap = open(f"{s}/ap.pem").read(); c5 = open(f"{s}/c5.pem").read()
json.dump({"*": {"url": "http://127.0.0.1:18503/as4", "cert_pem": ap},
           "0242:000773": {"url": "http://127.0.0.1:18505/as4", "cert_pem": c5}}, open(f"{s}/directory.json", "w"), indent=1)
PY
  [ -f "$s/values.env" ] || { k() { openssl rand -base64 32 | tr -d '\n'; }
    printf 'PGPW=%s\nARCHIVE=%s\nPEPPER=%s\nMINIO_USER=asp-%s\nMINIO_PASS=%s\n' "$(openssl rand -hex 16)" "$(k)" "$(k)" \
      "$(openssl rand -hex 4)" "$(openssl rand -hex 24)" > "$s/values.env"; }
}
envs() { # the environment files of the units of host $1 into directory $2
  local h=$1 d=$2; . "$RUN/secrets/values.env"
  # A service reaches one on its own host directly, one elsewhere through the tunnel (local port 185xx).
  local db=18501 s3=18502 apin=18503 apmain=18504 c5=18505
  [ "$h" = "$DB_HOST" ] && { db=18432; s3=18900; apin=18081; }
  [ "$h" = "$APP_HOST" ] && apmain=18081
  [ "$h" = "$C5_HOST" ] && c5=18090
  python3 - "$RUN/secrets" "$d/directory.json" "$apin" "$c5" <<'PY'
import json, sys
s, out, apin, c5 = sys.argv[1:]
json.dump({"*": {"url": f"http://127.0.0.1:{apin}/as4", "cert_pem": open(f"{s}/ap.pem").read()},
           "0242:000773": {"url": f"http://127.0.0.1:{c5}/as4", "cert_pem": open(f"{s}/c5.pem").read()}}, open(out, "w"), indent=1)
PY
  local common="PEPPOL_STAGE=test
DATABASE_URL=postgres://asp:$PGPW@127.0.0.1:$db/asp?sslmode=disable
ARCHIVE_KEYS=k1:$ARCHIVE
API_KEY_PEPPER=$PEPPER
PEPPOL_AP_CERT_PATH=$ROOT/secrets/ap.pem
PEPPOL_AP_KEY_PATH=$ROOT/secrets/ap.key
PEPPOL_AP_TRUST_ROOTS_PATH=$ROOT/secrets/ca.pem
PEPPOL_SMP_TRUST_ROOTS_PATH=$ROOT/secrets/ca.pem
AP_PUBLIC_URL=http://127.0.0.1:18503/as4
PEPPOL_DIRECTORY=static:$ROOT/env/directory.json
PEPPOL_REVOCATION_CHECK=off
SMP_PUBLIC_URL=http://127.0.0.1:18507
SMP_CERT_PATH=$ROOT/secrets/smp.pem
SMP_KEY_PATH=$ROOT/secrets/smp.key
FTA_C5_PARTICIPANT=0242:000773
ALLOW_PRIVATE_NETWORK=true
BLOB_STORE=s3
S3_ENDPOINT=http://127.0.0.1:$s3
S3_BUCKET=asp-archive
S3_REGION=me-central-1
S3_ACCESS_KEY_ID=$MINIO_USER
S3_SECRET_ACCESS_KEY=$MINIO_PASS
CLIENT_MAX_CONCURRENT=128
PEER_MAX_CONCURRENT=128
PEER_SEND_MAX_CONCURRENT=64
RATE_LIMIT_PER_MINUTE=1000000
JOB_LEASE_SECS=30
RUST_LOG=info,sqlx=warn"
  echo "$common" > "$d/common.env"
  printf '%s\nAPI_ADDR=127.0.0.1:18080\nOPS_ADDR=127.0.0.1:18180\nDATABASE_MAX_CONNECTIONS=40\n' "$common" > "$d/api.env"
  printf '%s\nAP_ADDR=127.0.0.1:18081\nOPS_ADDR=127.0.0.1:18181\nDATABASE_MAX_CONNECTIONS=16\n' "$common" > "$d/ap.env"
  printf '%s\nSMP_ADDR=127.0.0.1:18082\nOPS_ADDR=127.0.0.1:18182\nDATABASE_MAX_CONNECTIONS=4\n' "$common" > "$d/smp.env"
  printf '%s\nOPS_ADDR=127.0.0.1:18183\nDATABASE_MAX_CONNECTIONS=40\nWORKER_CONCURRENCY=64\n' "$common" > "$d/worker.env"
  local u; for u in api ap smp worker; do echo "HOSTNAME=$h-$u" >> "$d/$u.env"; done   # instance names say where they run
  printf 'FAKE_PEER_ADDR=127.0.0.1:18090\nFAKE_PEER_CERT_PATH=%s\nFAKE_PEER_KEY_PATH=%s\nFAKE_PEER_CONFIRM_URL=http://127.0.0.1:%s/as4\nFAKE_PEER_CONFIRM_CERT_PATH=%s\nRUST_LOG=warn\n' \
    "$ROOT/secrets/c5.pem" "$ROOT/secrets/c5.key" "$apmain" "$ROOT/secrets/ap.pem" > "$d/c5.env"
  printf 'MINIO_ROOT_USER=%s\nMINIO_ROOT_PASSWORD=%s\nMINIO_BROWSER=off\nMINIO_UPDATE=off\nHOME=%s\n' "$MINIO_USER" "$MINIO_PASS" "$ROOT" > "$d/minio.env"
  : > "$d/pg.env"
}
setup() {
  pki
  local h b
  for b in fiscenvo-asp asp-api asp-ap asp-smp asp-worker asp-link; do [ -x "$BIN_DIR/$b" ] || { echo "missing $BIN_DIR/$b"; exit 1; }; done
  for h in $HOSTS; do
    log "$h: checks"
    on "$h" "! id asptest 2>/dev/null && [ ! -e $ROOT ] && ! ss -Htln | awk '{print \$4}' | grep -qE ':18[0-9]{3}\$'" \
      || { echo "$h: asptest exists, $ROOT exists or a port 18000-18999 is taken: stop"; exit 1; }
    local stage; stage=$(mktemp -d); mkdir -p "$stage"/{bin,secrets,env,log,run,pg/data,pg/run,minio/data,minio/certs}
    cp "$BIN_DIR"/{fiscenvo-asp,asp-api,asp-ap,asp-smp,asp-worker,asp-link} "$stage/bin/"
    [ "$h" = "$DB_HOST" ] && cp "$MINIO_BIN" "$stage/bin/minio"
    cp "$RUN/secrets"/{ap.pem,ap.key,smp.pem,smp.key,c5.pem,c5.key,ca.pem,directory.json,link-ca.pem} "$stage/secrets/"
    cp "$RUN/secrets/link-$h.pem" "$stage/secrets/link.pem"; cp "$RUN/secrets/link-$h.key" "$stage/secrets/link.key"
    envs "$h" "$stage/env"
    log "$h: user asptest, $ROOT"
    on "$h" "useradd --system --user-group --home-dir $ROOT --no-create-home --shell /usr/sbin/nologin asptest && install -d -o asptest -g asptest -m 700 $ROOT"
    tar -C "$stage" -czf - . | on "$h" "tar -C $ROOT -xzf - --no-same-owner && chown -R asptest:asptest $ROOT && chmod -R go-rwx $ROOT && chmod 600 $ROOT/env/*"
    rm -rf "$stage"
  done
  . "$RUN/secrets/values.env"
  log "$DB_HOST: our PostgreSQL cluster in $ROOT/pg/data (the host's binaries, the host's cluster untouched)"
  echo "$PGPW" | on "$DB_HOST" "cat > $ROOT/run/pwfile && chown asptest: $ROOT/run/pwfile && chmod 600 $ROOT/run/pwfile"
  once "$DB_HOST" pg "$PG_BIN/initdb -D $ROOT/pg/data -U asp --pwfile=$ROOT/run/pwfile -E UTF8 --no-locale --auth-local=trust --auth-host=scram-sha-256" > "$RUN/initdb.log"
  on "$DB_HOST" "rm -f $ROOT/run/pwfile"
  health > "$RUN/health-baseline.txt"; cat "$RUN/health-baseline.txt"
}

# --- start / stop --------------------------------------------------------------------------------------------
driver_up() { # the driver's tunnel ends: webhook sink in, API and SMP out (background processes here)
  local s="$RUN/secrets" a="" r
  if [ -f "$RUN/driver-link.pid" ] && kill -0 "$(cat "$RUN/driver-link.pid")" 2>/dev/null; then return; fi
  for r in $(routes_to "$APP_HOST"); do a="$a --out 127.0.0.1:${r%%:*}=$(addr "$APP_HOST"):${r#*:}"; done
  nohup "$BIN_DIR/asp-link" --ca "$s/link-ca.pem" --cert "$s/link-driver.pem" --key "$s/link-driver.key" --allow "$(allow_list)" \
    --in "$DRIVER_ADDR:18449=127.0.0.1:18799" $a > "$RUN/driver-link.log" 2>&1 & echo $! > "$RUN/driver-link.pid"
  for _ in $(seq 30); do (exec 3<>/dev/tcp/127.0.0.1/18506) 2>/dev/null && return; sleep 0.2; done
}
driver_down() { [ -f "$RUN/driver-link.pid" ] && kill "$(cat "$RUN/driver-link.pid")" 2>/dev/null || true; rm -f "$RUN/driver-link.pid"; tunnels_down; }
up_host() { # start the units of host $1 that are not running (all, or only those named in $2...)
  local h=$1; shift; local n cpu mem line lines
  mapfile -t lines < <(units_of "$h")   # (not `while read`: ssh would eat the list from stdin)
  for line in "${lines[@]}"; do
    read -r n cpu mem <<< "$line"
    [ $# -gt 0 ] && [[ " $* " != *" $n "* ]] && continue
    start "$h" "$n" "$cpu" "$mem"
    if [ "$n" = pg ]; then on "$h" "for i in \$(seq 60); do $PG_BIN/pg_isready -q -h $ROOT/pg/run -p 18432 && exit 0; sleep 1; done; exit 1"; fi
  done
}
ready() { # the /readyz of every running service of ours answers 200
  local h
  for h in $HOSTS; do
    on "$h" "for u in api:18180 ap:18181 smp:18182 worker:18183; do systemctl is-active -q asptest-\${u%%:*} || continue
      for i in \$(seq 90); do [ \"\$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:\${u#*:}/readyz)\" = 200 ] && continue 2; sleep 1; done
      echo \"\${u%%:*} not ready\"; exit 1; done" || { log "$h: not ready"; return 1; }
  done
}
up() {
  driver_up
  local h
  up_host "$DB_HOST" link-in link-to-"$DB_HOST" link-to-"$APP_HOST" link-to-driver pg minio
  up_host "$C5_HOST" link-in link-to-"$DB_HOST" link-to-"$APP_HOST" link-to-driver c5
  for h in $HOSTS; do up_host "$h" link-in link-to-"$DB_HOST" link-to-"$APP_HOST" link-to-driver; done
  if [ ! -f "$RUN/migrated" ]; then
    [ "$(echo "SELECT count(*) FROM pg_database WHERE datname = 'asp'" | once "$DB_HOST" pg "$PG_BIN/psql -X -A -t -q -h $ROOT/pg/run -p 18432 -U asp -d postgres")" = 1 ] \
      || once "$DB_HOST" pg "$PG_BIN/createdb -h $ROOT/pg/run -p 18432 -U asp asp"
    once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp migrate"; touch "$RUN/migrated"
  fi
  for h in $HOSTS; do up_host "$h"; done
  ready && log "all services ready"
}
down() { local h; for h in $HOSTS; do on "$h" "systemctl stop 'asptest-*' 2>/dev/null; systemctl reset-failed 'asptest-*' 2>/dev/null; true"; done; driver_down; }
stop_units() { local h=$1; shift; local n; for n in "$@"; do on "$h" "systemctl stop asptest-$n 2>/dev/null; systemctl reset-failed asptest-$n 2>/dev/null; true"; done; }

update() { # new binaries and environment files everywhere (everything of ours restarted)
  local h d; down
  for h in $HOSTS; do
    d=$(mktemp -d); mkdir "$d/bin" "$d/env"; envs "$h" "$d/env"
    cp "$BIN_DIR"/{fiscenvo-asp,asp-api,asp-ap,asp-smp,asp-worker,asp-link} "$d/bin/"
    tar -C "$d" -czf - bin env | on "$h" "tar -C $ROOT -xzf - --no-same-owner && chown -R asptest:asptest $ROOT/bin $ROOT/env && chmod 700 $ROOT/bin/* && chmod 600 $ROOT/env/*"
    rm -rf "$d"
  done
  up
}

reset() { # a clean slate: our database emptied, corner 5 restarted (its counts), clients and participants anew
  down; rm -f "$RUN/ALERT"
  up_host "$DB_HOST" link-in pg
  echo "DROP DATABASE IF EXISTS asp WITH (FORCE)" | once "$DB_HOST" pg "$PG_BIN/psql -X -q -h $ROOT/pg/run -p 18432 -U asp -d postgres"
  rm -f "$RUN/migrated" "$RUN/clients.env"
  up; init
}

# --- clients and participants ----------------------------------------------------------------------------------
API=http://127.0.0.1:18506
init() {
  [ -f "$RUN/clients.env" ] && return
  local a b ka kb pa pb
  a=$(once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp client-create 'Falcon Trading'" 2>/dev/null | tail -1)
  b=$(once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp client-create 'Oasis Retail'" 2>/dev/null | tail -1)
  ka=$(once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp key-create $a" 2>/dev/null | tail -1)
  kb=$(once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp key-create $b" 2>/dev/null | tail -1)
  participant() { curl -sS --retry 10 --retry-connrefused -H "Authorization: Bearer $1" -H 'Content-Type: application/json' \
    -d "{\"identifier\":\"0235:$2\",\"name\":\"$3\"}" "$API/v1/participants" | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])'; }
  pa=$(participant "$ka" 1001234567 "Falcon Trading"); pb=$(participant "$kb" 1007654321 "Oasis Retail")
  once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp participant-verify $pa" >/dev/null; once "$DB_HOST" common "$ROOT/bin/fiscenvo-asp participant-verify $pb" >/dev/null
  for p in "$ka $pa" "$kb $pb"; do set -- $p
    until curl -fsS -H "Authorization: Bearer $1" "$API/v1/participants/$2" | grep -q '"registered"'; do sleep 2; done
  done
  printf 'KA=%s\nKB=%s\n' "$ka" "$kb" > "$RUN/clients.env"; chmod 600 "$RUN/clients.env"
  log "clients and participants registered; SMP answers: $(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18507/iso6523-actorid-upis::0235:1007654321")"
}

# --- measuring ---------------------------------------------------------------------------------------------------
idx() { local i=0 h; for h in $HOSTS; do [ "$h" = "$1" ] && { echo $i; return; }; i=$((i + 1)); done; }
tunnels_up() { # the ops listeners (metrics) of every host, forwarded here over SSH: 18700 + 10 * host index + (port - 18180)
  driver_up
  local h i f
  for h in $HOSTS; do i=$(idx "$h"); f=""
    for p in 18180 18181 18182 18183; do f="$f -L 127.0.0.1:$((18700 + 10 * i + p - 18180)):127.0.0.1:$p"; done
    ssh -i "$SSH_KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ExitOnForwardFailure=yes -N $f "root@$(addr "$h")" & echo $! > "$RUN/tunnel-$h.pid"
  done; sleep 2
}
tunnels_down() { local f; for f in "$RUN"/tunnel-*.pid; do [ -f "$f" ] && kill "$(cat "$f")" 2>/dev/null || true; rm -f "$f"; done; true; }
metrics_urls() { local h i p u=""; for h in $HOSTS; do i=$(idx "$h"); for p in 0 1 2 3; do u="$u,http://127.0.0.1:$((18700 + 10 * i + p))"; done; done; echo "${u#,}"; }
cpu_snap() { # per host: /proc/stat cpu line; per unit of ours: CPU nanoseconds
  local h
  for h in $HOSTS; do on "$h" "echo host $h \$(head -1 /proc/stat | cut -d' ' -f3-); for u in \$(systemctl list-units 'asptest-*' --no-legend --plain | awk '{print \$1}'); do echo unit $h \$u \$(systemctl show -p CPUUsageNSec --value \$u); done"; done
}
cpu_report() { # before after seconds -> JSON: host busy % (everyone) and cores of ours per host and unit
  python3 - "$1" "$2" "$3" <<'PY'
import json, sys
def read(p):
    hosts, units = {}, {}
    for l in open(p):
        f = l.split()
        if f[0] == "host": hosts[f[1]] = [int(x) for x in f[2:]]
        elif f[0] == "unit" and len(f) > 3 and f[3].isdigit(): units[(f[1], f[2])] = int(f[3])
    return hosts, units
(hb, ub), (ha, ua), secs = read(sys.argv[1]), read(sys.argv[2]), float(sys.argv[3])
out = {}
for h in ha:
    d = [a - b for a, b in zip(ha[h], hb.get(h, ha[h]))]
    total = sum(d[:8]) or 1
    ours = {u.replace("asptest-", "").replace(".service", ""): round((v - ub.get((hh, u), 0)) / 1e9 / secs, 2)
            for (hh, u), v in ua.items() if hh == h}
    out[h] = {"host_busy_percent": round(100 * (total - d[3] - d[4]) / total, 1),
              "ours_cores": round(sum(ours.values()), 2), "units_cores": ours}
print(json.dumps(out))
PY
}
SQL_CHECK="SELECT json_build_object(
 'outbound', (SELECT count(*) FROM documents WHERE direction = 'outbound'),
 'outbound_delivered_and_fta_accepted', (SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'delivered' AND fta_state = 'accepted'),
 'inbound', (SELECT count(*) FROM documents WHERE direction = 'inbound'),
 'inbound_distinct', (SELECT count(DISTINCT (peer_ap, sbdh_instance_id)) FROM documents WHERE direction = 'inbound'),
 'inbound_fta_accepted', (SELECT count(*) FROM documents WHERE direction = 'inbound' AND fta_state = 'accepted'),
 'states', (SELECT json_object_agg(k, n) FROM (SELECT direction || '/' || state || '/' || fta_state k, count(*) n FROM documents GROUP BY 1) t),
 'events_recorded_twice', (SELECT count(*) FROM (SELECT document_id, state FROM document_events WHERE state IN ('sent', 'fta_reported', 'fta_accepted', 'validated') GROUP BY 1, 2 HAVING count(*) > 1) t),
 'tx_invoices', (SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice-2%'),
 'tx_tdds', (SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%TaxData%'),
 'tdd_distinct', (SELECT count(DISTINCT tdd_instance_id) FROM documents),
 'tdd_receipts', (SELECT count(*) FROM documents WHERE tdd_receipt IS NOT NULL),
 'doc_receipts', (SELECT count(*) FROM documents WHERE direction = 'outbound' AND receipt IS NOT NULL),
 'peer_acceptances', (SELECT count(*) FROM peer_acceptances),
 'open_jobs', (SELECT coalesce(json_object_agg(kind, n), '{}') FROM (SELECT kind, count(*) n FROM jobs WHERE done_at IS NULL GROUP BY kind) t),
 'jobs_done_with_error', (SELECT count(*) FROM jobs WHERE done_at IS NOT NULL AND last_error IS NOT NULL AND kind <> 'peppol_report'),
 'jobs_dead', (SELECT count(*) FROM jobs WHERE done_at IS NULL AND attempts >= max_attempts),
 'reclaims', (SELECT coalesce(sum(reclaims), 0) FROM jobs),
 'leader', (SELECT json_agg(json_build_object('name', name, 'holder', holder, 'token', token)) FROM leader_leases),
 'runs', (SELECT json_agg(r) FROM (SELECT task, period, holder, token, to_char(at, 'HH24:MI:SS') at FROM singleton_runs ORDER BY singleton_runs.at DESC LIMIT 8) r))"
sql() { echo "$1" | once "$DB_HOST" pg "$PG_BIN/psql -X -A -t -q -h $ROOT/pg/run -p 18432 -U asp -d asp"; }
check() {
  local db c5
  db=$(sql "$SQL_CHECK"); c5=$(on "$C5_HOST" "curl -s http://127.0.0.1:18090/stats")
  python3 - "$db" "$c5" <<'PY'
import json, sys
d, c = json.loads(sys.argv[1]), json.loads(sys.argv[2])
n = d["outbound"]
problems = []
if d["outbound_delivered_and_fta_accepted"] != n: problems.append("outbound not all delivered and FTA-accepted")
if d["inbound"] != n or d["inbound_distinct"] != n: problems.append("inbound copies != outbound")
if d["inbound_fta_accepted"] != n: problems.append("inbound reports not all accepted")
if d["events_recorded_twice"]: problems.append("events recorded twice")
if d["tx_invoices"] != n or d["tx_tdds"] != 2 * n: problems.append("transmissions != documents")
if d["tdd_distinct"] != 2 * n or d["tdd_receipts"] != 2 * n: problems.append("TDDs != 2 x documents")
if c["tdd_unique"] != 2 * n: problems.append("corner 5 unique TDDs != 2 x documents")
if c["tdd_repeats"]: problems.append("corner 5 got a TDD again under a new MessageId")
if d["jobs_dead"]: problems.append("dead jobs")
print(json.dumps({"ok": not problems, "problems": problems, "db": d, "corner5": c}))
PY
}
run_load() { # count -> JSON summary of asp-load (webhooks come back through the driver's tunnel end)
  . "$RUN/clients.env"
  "$LOAD" --api "$API" --seller-key "$KA" --buyer-key "$KB" --template crates/asp/tests/fixtures/invoice.xml \
    --count "$1" --concurrency "$CONCURRENCY" --listen 127.0.0.1:18799 --hook-base http://127.0.0.1:18508 \
    --metrics "$(metrics_urls)" --timeout "${LOAD_TIMEOUT:-2400}" --retry-for 600 &
  echo $! > "$RUN/load.pid"; wait $!
}
idle() { # no job is due (but the monthly Peppol Reporting one; retries scheduled later do not count)
  local n; for _ in $(seq 300); do n=$(sql "SELECT count(*) FROM jobs WHERE done_at IS NULL AND run_at <= now() AND kind <> 'peppol_report'"); [ "$n" = 0 ] && return; sleep 2; done
  log "still $n open jobs"
}
settle() { # until no send, report or MLS job is open (retries after a fault run on their backoff; not the MLS a
  # receiver sends by itself if its client does not acknowledge within 10 minutes), at most 15 min
  local n; for _ in $(seq 180); do n=$(sql "SELECT count(*) FROM jobs WHERE done_at IS NULL AND kind IN ('send', 'report', 'mls') AND NOT (kind = 'mls' AND attempts = 0 AND run_at > now())"); [ "$n" = 0 ] && return; sleep 5; done
  log "still $n send/report/MLS jobs open"
}
measure() { # label count -> one JSON line: load summary, CPU per host, checks
  local label=$1 count=$2 b a t0 t1 r
  b=$(mktemp); a=$(mktemp); cpu_snap > "$b"; t0=$(date +%s.%N)
  r=$(run_load "$count") || true
  t1=$(date +%s.%N); cpu_snap > "$a"
  python3 -c 'import json,sys; print(json.dumps({"label": sys.argv[1], "load": json.loads(sys.argv[2] or "{}"), "cpu": json.loads(sys.argv[3]), "check": json.loads(sys.argv[4])}))' \
    "$label" "$r" "$(cpu_report "$b" "$a" "$(awk "BEGIN {print $t1 - $t0}")")" "$(sleep 5; settle; check)"
  rm -f "$b" "$a"
}
bench() {
  local k=0 h w on_hosts=""
  for h in $WORKER_HOSTS; do
    [ -f "$RUN/ALERT" ] && { log "stopped by the watchdog"; return 1; }
    k=$((k + 1)); on_hosts="$on_hosts $h"
    for w in $WORKER_HOSTS; do if [[ " $on_hosts " == *" $w "* ]]; then up_host "$w" worker; else stop_units "$w" worker; fi; done
    ready; idle
    [ -f "$RUN/ALERT" ] && { log "stopped by the watchdog"; return 1; }
    log "== workers on $k host(s):$on_hosts — $COUNT invoices, $CONCURRENCY at a time"
    measure "workers on$on_hosts" "$COUNT" | tee -a "$RUN/bench.jsonl"
  done
}

drain() { # the worker tier alone: COUNT invoices queued while no worker runs, then workers on 1, 2, 3 hosts drain them
  local k=0 h w on_hosts="" b a t0 tw r err
  for h in $WORKER_HOSTS; do
    [ -f "$RUN/ALERT" ] && { log "stopped by the watchdog"; return 1; }
    k=$((k + 1)); on_hosts="$on_hosts $h"
    for w in $WORKER_HOSTS; do stop_units "$w" worker; done
    err=$(mktemp); b=$(mktemp); a=$(mktemp)
    log "== drain with workers on$on_hosts: $COUNT invoices queued first"
    t0=$(date +%s.%N); run_load "$COUNT" > "$RUN/drain-out.json" 2> "$err" &
    local m=$!
    until grep -q '^submitted' "$err"; do kill -0 "$m" 2>/dev/null || break; sleep 1; done
    cpu_snap > "$b"; tw=$(date +%s.%N)
    for w in $on_hosts; do up_host "$w" worker; done
    wait "$m" || true; cpu_snap > "$a"
    r=$(cat "$RUN/drain-out.json")
    python3 -c '
import json, sys
l = json.loads(sys.argv[2] or "{}"); t0, tw = float(sys.argv[3]), float(sys.argv[4])
drain = t0 + l.get("end_to_end_seconds", 0) - tw
print(json.dumps({"label": sys.argv[1], "load": l, "drain_seconds": round(drain, 1),
  "drained_per_minute": round(l.get("completed_end_to_end", 0) / drain * 60, 1) if drain > 0 else 0,
  "cpu": json.loads(sys.argv[5]), "check": json.loads(sys.argv[6])}))' \
      "drain, workers on$on_hosts" "$r" "$t0" "$tw" "$(cpu_report "$b" "$a" "$(awk "BEGIN {print $(date +%s.%N) - $tw}")")" "$(sleep 5; settle; check)" | tee -a "$RUN/drain.jsonl"
    rm -f "$err" "$b" "$a"
  done
}

# --- faults ------------------------------------------------------------------------------------------------------
faults_file() { # host, peer host, "DELAY_MS DROP_PER_MILLE [JITTER_MS]": checked before they reach a root shell on the host
  [[ $2 =~ ^[A-Za-z0-9._-]+$ && $3 =~ ^[0-9]+\ [0-9]+(\ [0-9]+)?$ ]] || { echo "faults: a host name and 2-3 numbers, not: $2 $3" >&2; return 1; }
  on "$1" "echo '$3' > $ROOT/run/faults-to-$2 && chown asptest: $ROOT/run/faults-to-$2"
}
mem_snap() { # per host, per unit of ours: current RSS/memory in MiB
  local h
  for h in $HOSTS; do on "$h" "for u in \$(systemctl list-units 'asptest-*' --no-legend --plain | awk '{print \$1}'); do m=\$(systemctl show -p MemoryCurrent --value \$u); [[ \$m =~ ^[0-9]+$ ]] && awk -v h=$h -v u=\$u -v m=\$m 'BEGIN {printf \"%s %s %.1f\n\", h, u, m/1048576}'; done"; done
}
fault() {
  local kind=$1; shift
  local h
  case $kind in kill-host) known "${1:-}" ;; partition | slow) known "${1:-}"; known "${2:-}" ;; esac
  for h in $WORKER_HOSTS; do up_host "$h"; done; ready; idle
  local out="$RUN/fault-$kind-$(date -u +%H%M%S).json" t0 tf tr before docs
  before=$(check); docs=$(sql "SELECT count(*) FROM documents")
  t0=$(date +%s); log "fault $kind $*: $FAULT_COUNT invoices; fault at +${FAULT_AT}s for ${FAULT_FOR}s"
  measure "fault $kind $*" "$FAULT_COUNT" > "$out" &
  local m=$!
  # From the first invoice on: earlier the load generator still sets its clients up, and would only end.
  while kill -0 "$m" 2>/dev/null && [ "$(sql "SELECT count(*) FROM documents")" = "$docs" ]; do sleep 1; done
  sleep "$FAULT_AT"; tf=$(date +%s)
  case $kind in
    kill-host) # SIGKILL every process of ours on the host (corner 5 stands for the FTA: not ours), then start again
      local units; units=$(ours "$1" | grep -v asptest-c5 | tr '\n' ' ')
      log "SIGKILL on $1: $units"; on "$1" "systemctl kill --signal=SIGKILL $units"
      sleep "$FAULT_FOR"; on "$1" "systemctl reset-failed 'asptest-*' 2>/dev/null; true"; up_host "$1" ;;
    db-restart) log "stopping our PostgreSQL"; stop_units "$DB_HOST" pg; sleep "$FAULT_FOR"; up_host "$DB_HOST" pg ;;
    minio-restart) log "stopping MinIO"; stop_units "$DB_HOST" minio; sleep "$FAULT_FOR"; up_host "$DB_HOST" minio ;;
    partition) # $1 and $2 cannot reach each other: their tunnels are stopped (open connections break)
      log "partition $1 <-> $2"; stop_units "$1" "link-to-$2"; stop_units "$2" "link-to-$1"
      sleep "$FAULT_FOR"; up_host "$1" "link-to-$2"; up_host "$2" "link-to-$1" ;;
    slow) # $1 <-> $2: +$3 ms (+ random 0..$5 ms jitter) each way per chunk, $4 per mille of chunks break their connection
      local j=${5:-0}
      log "slow link $1 <-> $2: $3 ms (+$j ms jitter), $4 per mille"; faults_file "$1" "$2" "$3 $4 $j"; faults_file "$2" "$1" "$3 $4 $j"
      sleep "$FAULT_FOR"; faults_file "$1" "$2" "0 0 0"; faults_file "$2" "$1" "0 0 0" ;;
    *) echo "unknown fault $kind"; kill "$m"; return 2 ;;
  esac
  tr=$(date +%s); log "recovered; waiting for the run to finish"
  wait "$m" || true
  python3 - "$out" "$t0" "$tf" "$tr" "$before" <<'PY' | tee -a "$RUN/faults.jsonl"
import json, sys
r = json.load(open(sys.argv[1])); t0, tf, tr = map(float, sys.argv[2:5]); b = json.loads(sys.argv[5])["db"]
l = r.get("load", {})
r["during"] = {"reclaims": r["check"]["db"]["reclaims"] - b["reclaims"], "leader_before": b["leader"],
               "leader_after": r["check"]["db"]["leader"]}
r["times"] = {"fault_at": tf - t0, "recovered_at": tr - t0, "last_done_at": l.get("end_to_end_seconds"),
              "catch_up_after_recovery": round(l.get("end_to_end_seconds", 0) - (tr - t0), 1)}
print(json.dumps(r))
if not l or l["completed_end_to_end"] != l["count"] or not r["check"]["ok"]: sys.exit(f"FAILED: {r['label']}")
PY
}

# --- extended soak with faults -----------------------------------------------------------------------------------
soak() {
  local dur="${SOAK_DURATION:-1200}" pace="${SOAK_PACE_MS:-500}" conc="${SOAK_CONCURRENCY:-16}"
  local w h b_cpu a_cpu t0 t1
  w=$(for h in $WORKER_HOSTS; do [ "$h" != "$DB_HOST" ] && [ "$h" != "$APP_HOST" ] && echo "$h"; done | head -1)
  for h in $HOSTS; do up_host "$h"; done; ready; idle
  rm -f "$RUN/soak-faults.jsonl" "$RUN/soak-mem.jsonl" "$RUN/soak-ids.txt" "$RUN/soak-load.json" "$RUN/soak-load.err" "$RUN/soak-summary.json"
  b_cpu=$(mktemp); a_cpu=$(mktemp)
  cpu_snap > "$b_cpu"
  t0=$(date +%s)
  log "=== SOAK START: duration=${dur}s pace=${pace}ms concurrency=${conc} ==="
  . "$RUN/clients.env"
  "$LOAD" --api "$API" --seller-key "$KA" --buyer-key "$KB" --template crates/asp/tests/fixtures/invoice.xml \
    --duration "$dur" --pace-ms "$pace" --concurrency "$conc" --listen 127.0.0.1:18799 --hook-base http://127.0.0.1:18508 \
    --metrics "$(metrics_urls)" --timeout 900 --retry-for 600 --dump-ids "$RUN/soak-ids.txt" \
    > "$RUN/soak-load.json" 2> "$RUN/soak-load.err" &
  local load_pid=$!
  echo "$load_pid" > "$RUN/load.pid"

  # Background RSS & queue sampler every 60 s
  (
    while kill -0 "$load_pid" 2>/dev/null && [ ! -f "$RUN/ALERT" ]; do
      local now el mem_json due
      now=$(date +%s); el=$((now - t0))
      mem_json=$(mem_snap 2>/dev/null | python3 -c 'import json,sys; d={}; [d.setdefault(f[0], {}) .__setitem__(f[1].replace("asptest-","").replace(".service",""), float(f[2])) for l in sys.stdin for f in [l.split()] if len(f)==3]; print(json.dumps(d))')
      due=$(sql "SELECT count(*) FROM jobs WHERE done_at IS NULL AND run_at <= now() AND kind <> 'peppol_report'" 2>/dev/null || echo "-1")
      echo "{\"t\":$el,\"due_jobs\":${due:-0},\"mem_mib\":$mem_json}" >> "$RUN/soak-mem.jsonl"
      sleep 60
    done
  ) &
  local mon_pid=$!

  soak_state() {
    local out
    out=$(sql "SELECT json_build_object(
      'outbound', (SELECT count(*) FROM documents WHERE direction='outbound'),
      'done', (SELECT count(*) FROM documents WHERE direction='outbound' AND state='delivered' AND fta_state='accepted'),
      'due_jobs', (SELECT count(*) FROM jobs WHERE done_at IS NULL AND run_at <= now() AND kind <> 'peppol_report'),
      'reclaims', (SELECT coalesce(sum(reclaims),0) FROM jobs),
      'peer_acceptances', (SELECT count(*) FROM peer_acceptances),
      'pa_pending_receipt', (SELECT count(*) FROM documents d WHERE d.direction='outbound' AND d.receipt IS NULL AND EXISTS (SELECT 1 FROM peer_acceptances pa WHERE pa.ref_id = d.id AND pa.transmission = 'document')),
      'leader', (SELECT json_agg(json_build_object('holder', holder, 'token', token)) FROM leader_leases)
    )" 2>/dev/null | tail -1) || true
    [[ $out == \{* ]] && echo "$out" || echo '{}'
  }

  wait_catchup() { # label tf tr before_json pa_peak
    local label=$1 tf=$2 tr=$3 before=$4 pa_peak=${5:-0}
    local caught=0 catch_at=$tr st due inflight
    for _ in $(seq 40); do
      [ -f "$RUN/ALERT" ] && break
      st=$(soak_state)
      if [ "$st" != "{}" ]; then
        read -r due inflight < <(python3 -c 'import json,sys
try:
  d=json.loads(sys.argv[1]); print(d.get("due_jobs",999), d.get("outbound",0)-d.get("done",0))
except Exception:
  print(999, 999)' "$st")
        if [ "$due" -le 5 ] && [ "$inflight" -le 20 ]; then
          catch_at=$(date +%s); caught=1; break
        fi
      fi
      sleep 5
    done
    local after; after=$(soak_state)
    python3 - "$label" "$t0" "$tf" "$tr" "$catch_at" "$caught" "$before" "$after" "$pa_peak" <<'PY' | tee -a "$RUN/soak-faults.jsonl"
import json, sys
label = sys.argv[1]
t0, tf, tr, ca = map(int, sys.argv[2:6])
caught = bool(int(sys.argv[6]))
b, a = json.loads(sys.argv[7] or "{}"), json.loads(sys.argv[8] or "{}")
pa_peak = int(sys.argv[9])
print(json.dumps({
    "fault": label, "start_s": tf - t0, "duration_s": tr - tf, "recovery_s": tr - t0,
    "catch_up_s": (ca - tr) if caught else None, "caught_up": caught,
    "reclaims_delta": a.get("reclaims", 0) - b.get("reclaims", 0),
    "leader_before": b.get("leader"), "leader_after": a.get("leader"),
    "peer_acceptances_peak": pa_peak,
    "outbound_after": a.get("outbound"), "done_after": a.get("done"), "due_jobs_after": a.get("due_jobs")
}))
PY
  }

  do_soak_fault() { # label fn...
    [ -f "$RUN/ALERT" ] && return 1
    local label=$1; shift
    local before tf tr pa_peak=0
    before=$(soak_state)
    tf=$(date +%s)
    log "SOAK FAULT START (+$((tf - t0))s): $label"
    case $1 in
      slow)
        faults_file "$2" "$3" "$4 $5 $6"; faults_file "$3" "$2" "$4 $5 $6"
        sleep "$7"
        faults_file "$2" "$3" "0 0 0"; faults_file "$3" "$2" "0 0 0" ;;
      kill-host)
        local units; units=$(ours "$2" | grep -v asptest-c5 | tr '\n' ' ')
        on "$2" "systemctl kill --signal=SIGKILL $units"
        sleep "$3"
        on "$2" "systemctl reset-failed 'asptest-*' 2>/dev/null; true"
        up_host "$2" ;;
      db-restart)
        stop_units "$DB_HOST" pg
        sleep "$2"
        up_host "$DB_HOST" pg ;;
      minio-restart)
        stop_units "$DB_HOST" minio
        sleep "$2"
        pa_peak=$(sql "SELECT count(*) FROM documents d WHERE (d.receipt IS NULL AND d.direction='outbound' AND EXISTS (SELECT 1 FROM peer_acceptances pa WHERE pa.ref_id=d.id AND pa.transmission='document')) OR (d.tdd_receipt IS NULL AND EXISTS (SELECT 1 FROM peer_acceptances pa WHERE pa.ref_id=d.id AND pa.transmission='tdd'))" 2>/dev/null | tail -1 || echo 0)
        [[ $pa_peak =~ ^[0-9]+$ ]] || pa_peak=0
        up_host "$DB_HOST" minio ;;
      partition)
        stop_units "$2" "link-to-$3"; stop_units "$3" "link-to-$2"
        sleep "$4"
        up_host "$2" "link-to-$3"; up_host "$3" "link-to-$2" ;;
    esac
    tr=$(date +%s)
    log "SOAK FAULT RECOVERED (+$((tr - t0))s): $label — waiting for catch-up"
    wait_catchup "$label" "$tf" "$tr" "$before" "$pa_peak"
  }

  # Warm-up baseline (60 s)
  sleep 60
  do_soak_fault "lag-jitter-loss ${APP_HOST}<->${DB_HOST} 150-300ms 3%drop 90s" slow "$APP_HOST" "$DB_HOST" 150 30 150 90
  sleep 20
  do_soak_fault "sigkill-worker-host $w 30s" kill-host "$w" 30
  sleep 20
  do_soak_fault "sigkill-app-host $APP_HOST 30s" kill-host "$APP_HOST" 30
  sleep 20
  do_soak_fault "db-restart $DB_HOST 30s" db-restart 30
  sleep 20
  do_soak_fault "minio-outage $DB_HOST 45s" minio-restart 45
  sleep 20
  do_soak_fault "network-partition ${APP_HOST}<->${DB_HOST} 40s" partition "$APP_HOST" "$DB_HOST" 40

  log "SOAK: all 6 faults injected & recovered; continuing steady soak tail until asp-load finishes"
  local load_rc=0
  wait "$load_pid" || load_rc=$?
  kill "$mon_pid" 2>/dev/null || true; wait "$mon_pid" 2>/dev/null || true
  t1=$(date +%s)
  cpu_snap > "$a_cpu"
  sleep 5; settle
  local chk ev_res ev_rc=0
  chk=$(check)

  log "SOAK: cryptographically verifying /v1/documents/{id}/evidence on 100% of accepted invoices (AP + C5)"
  if ! ev_res=$("$LOAD" --mode verify-evidence --api "$API" --seller-key "$KA" \
      --ids "$RUN/soak-ids.txt" --ap-cert "$RUN/secrets/ap.pem" --c5-cert "$RUN/secrets/c5.pem" \
      --concurrency 16); then
    ev_rc=$?
  fi
  [ -n "$ev_res" ] || ev_res='{"total":0,"cryptographically_verified":0,"missing_or_invalid":1,"error":"verify-evidence produced no output"}'
  log "SOAK EVIDENCE (rc=$ev_rc): $ev_res"

  local final_mem; final_mem=$(mem_snap | python3 -c 'import json,sys; d={}; [d.setdefault(f[0], {}) .__setitem__(f[1].replace("asptest-","").replace(".service",""), float(f[2])) for l in sys.stdin for f in [l.split()] if len(f)==3]; print(json.dumps(d))')
  python3 - "$RUN/soak-load.json" "$(cpu_report "$b_cpu" "$a_cpu" "$((t1 - t0))")" "$chk" "$ev_res" "$final_mem" "$RUN/soak-faults.jsonl" "$RUN/soak-mem.jsonl" "$load_rc" "$ev_rc" <<'PY' | tee "$RUN/soak-summary.json"
import json, sys
load = json.load(open(sys.argv[1])) if sys.argv[1] else {}
cpu = json.loads(sys.argv[2])
chk = json.loads(sys.argv[3])
ev = json.loads(sys.argv[4])
fmem = json.loads(sys.argv[5])
faults = [json.loads(l) for l in open(sys.argv[6]) if l.strip()]
mem = [json.loads(l) for l in open(sys.argv[7]) if l.strip()]
load_rc, ev_rc = int(sys.argv[8]), int(sys.argv[9])
print(json.dumps({"load_exit_code": load_rc, "evidence_exit_code": ev_rc, "load": load, "cpu": cpu, "check": chk, "evidence": ev, "final_mem_mib": fmem, "faults": faults, "mem_samples": mem}, indent=2))
PY
  rm -f "$b_cpu" "$a_cpu"
  if [ "$load_rc" -ne 0 ] || [ "$ev_rc" -ne 0 ]; then
    log "SOAK FAILED: load_rc=$load_rc evidence_rc=$ev_rc"
    return 1
  fi
}

# --- cleanup -----------------------------------------------------------------------------------------------------
cleanup() {
  down
  local h
  for h in $HOSTS; do
    log "$h: removing units, $ROOT, the asptest user"
    on "$h" "systemctl stop 'asptest-*' 2>/dev/null; systemctl reset-failed 'asptest-*' 2>/dev/null
      if id asptest >/dev/null 2>&1; then pkill -KILL -u asptest 2>/dev/null; sleep 1; fi
      rm -rf $ROOT; id asptest >/dev/null 2>&1 && userdel asptest; getent group asptest >/dev/null && groupdel asptest
      find /tmp /var/tmp -maxdepth 1 -user asptest 2>/dev/null; true"
  done
  rm -f "$RUN/migrated" "$RUN/clients.env"
}

cmd=${1:-}; shift || true
case $cmd in
  snapshot) snapshot "${1:?before|after}" ;;
  compare) compare ;;
  health) health ;;
  setup) setup ;;
  up) up ;;
  update) update ;;
  reset) reset ;;
  init) init ;;
  down) down ;;
  check) check ;;
  bench) tunnels_up; watch_start; trap 'watch_stop; tunnels_down' EXIT; bench ;;
  drain) tunnels_up; watch_start; trap 'watch_stop; tunnels_down' EXIT; drain ;;
  measure) tunnels_up; watch_start; trap 'watch_stop; tunnels_down' EXIT; measure "${1:-smoke}" "${2:-20}" ;;
  fault) tunnels_up; watch_start; trap 'watch_stop; tunnels_down' EXIT; fault "$@" ;;
  faults) # every scenario in turn: each host role killed, our PostgreSQL and MinIO restarted, links cut and slowed
    w=$(for h in $WORKER_HOSTS; do [ "$h" != "$DB_HOST" ] && [ "$h" != "$APP_HOST" ] && echo "$h"; done | head -1)
    for f in "kill-host $w" "kill-host $APP_HOST" "kill-host $DB_HOST" db-restart minio-restart \
             "partition $APP_HOST $DB_HOST" "partition $w $DB_HOST" "slow $APP_HOST $DB_HOST 100 20"; do
      [ -f "$RUN/ALERT" ] && { log "stopped by the watchdog"; exit 1; }
      [ "${f%% *}" = slow ] && export FAULT_FOR=60
      "$0" fault $f
    done ;;
  sql) sql "$1" ;;
  mem) mem_snap ;;
  soak) tunnels_up; watch_start; trap 'watch_stop; tunnels_down' EXIT; soak ;;
  cleanup) cleanup ;;
  *) sed -n '2,22p' "$0"; exit 2 ;;
esac
