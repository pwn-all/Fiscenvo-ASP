# Deployment

How to run Fiscenvo ASP at scale: the services, upgrades and other specifications, the docker compose `cluster` and `prod`
profiles, Kubernetes, the database, and what was measured. The design behind it is in [ARCHITECTURE.md](ARCHITECTURE.md), "Scaling"; every variable is
in [CONFIGURATION.md](CONFIGURATION.md); day-to-day operation in [OPERATIONS.md](OPERATIONS.md).

## The services

| Binary | Listens on | Needs | Replicas |
| ------ | ---------- | ----- | -------- |
| `asp-api` | `API_ADDR` (client API), `OPS_ADDR` | database, object store, archive keys, API key pepper; the AP certificate (not its key) | 2 or more behind a load balancer |
| `asp-ap` | `AP_ADDR` (`POST /as4`; for eDelivery partners `POST /edelivery/as4`), `OPS_ADDR` | database, object store, archive keys, the AP certificate and key (two pairs while they are renewed) | 2 or more behind TLS on 443 (`AP_PUBLIC_URL`) |
| `asp-smp` | `SMP_ADDR`, `OPS_ADDR` | database, the SMP certificate and key, the AP certificate; no archive keys, pepper or object store | 2 behind TLS on 443 (`SMP_PUBLIC_URL`); none when national SMPs publish all your participants (Malaysia, Oman, Singapore, Slovakia) |
| `asp-worker` | `OPS_ADDR` only | database, object store, archive keys, the AP and SMP certificates and keys; for MyInvois its client secret and signing certificate and key, for IRAS its API key | 2 or more; scale on queue depth |
| `fiscenvo-asp migrate` | – | the database directly (not through PgBouncer), the object store, the AP certificate; for other specifications than PINT AE `repo1.maven.org` on 443 | once per release, before the services |

Each binary reads only the secrets in its row (CONFIGURATION.md, "Scaling"): give it no others.

The manifests and the Compose file have an SMP of your own in them. Where you need none, take `asp-smp` out in your overlay
(and its certificate, the Secret `asp-peppol-smp`, out of `asp-worker` and `asp-operator`) or in your override file, and out
of the lines under [Upgrades](#upgrades).

All binaries are in one image (`docker build -t fiscenvo-asp .`, distroless, non-root, read-only); the command picks
the service (`/usr/local/bin/asp-api` …). Each refuses to start on a schema older than its own (run `migrate` first)
and on any inconsistent setting.

## Upgrades

From 2.0.1, 2.1 or 2.2 to the present release is one step, with one `migrate`: do what is under [From 2.0.1](#from-201) and
[From 2.1](#from-21), as far as it is about you. An older release goes to 2.0.1 first, as its [notes](RELEASES.md#201) and
those of [2.0.0](RELEASES.md#200) say.

**The order** is `migrate`, every `asp-worker`, then `asp-ap` and `asp-smp`, and `asp-api` last; on the way back the other way
round. Newer workers know what older nodes write, not the other way round.

**Before you begin:**

* Read the [notes](RELEASES.md#release-notes) of every release in between, and fetch [the files of the
  release](RELEASES.md#the-files-of-a-release). Keep those of the present one for the way back.
* Be able to restore the database to this moment ([OPERATIONS.md](OPERATIONS.md#backups-and-restore)). You will hardly need it:
  migrations only add, and an older release runs on the newer schema.
* No backup (`pg_dump`) or long report may be running: `migrate` waits five seconds for a table that is in use, the clients
  wait with it, and then it gives up. What it has applied by then stays, and does no harm: run it again later. (Where it builds an
  index it waits until that is over, and nobody waits with it.)
* With many stored documents `migrate` is silent for a while, as it looks through all of them, also when there is nothing to apply: 2 to
  16 s were measured for each 100 000. Everything goes on meanwhile.

**What others see:** nothing on Kubernetes, or where a load balancer has a second replica and looks at `/readyz`. On one host
the web server in front answers `502` while a process is replaced: for 0.5 to 4 s with separate services or Compose (13 s were
seen on a busy host), for 0.5 to 2 s with one process for everything (one of a release before 2.2.1 first ends its last job, up
to a minute). While somebody still sends or fetches something large, or exports an archive, it takes longer: up to a
minute (`SHUTDOWN_DRAIN_SECS`), with one process 15 s; then that is cut off. Clients [repeat](API.md#retrying-safely), and so
do other access points. A worker finishes what it has in hand, a large document in up to a minute; nothing else is sent
meanwhile.

**Each block is one chain,** for `bash`: it waits after each step until the new process is ready, what fails ends it, and what
still runs goes on. Mend what it says, or what the log of a program says that does not start, and paste it again; or go back
from there. The way back stops twice until you press Enter: to 2.1 or 2.0.1 [a query](#back-to-21-or-201) has to be empty
first. (Ctrl-D ends it there.) Read that section before you begin: on the way to 2.0.1 your limits go out of the settings first.

### On hosts

As root in the unpacked archive. (`migrate` runs from `fiscenvo-asp.new`: until it has gone through, your commands and a service
that starts again after a crash stay with the release that you have.) **One process for everything** (where several such
processes run, stop all of them before the first one starts again):

```sh
ready() { for p; do curl -fs --retry 60 --retry-delay 1 --retry-max-time 60 --retry-connrefused "127.0.0.1:$p/readyz" &&
  echo " :$p" || { curl -sS "127.0.0.1:$p/readyz"; echo; return 1; }; done; }     # waits for a minute, then says why not
install -m 0755 fiscenvo-asp /usr/local/bin/fiscenvo-asp.new &&
systemd-run --pipe --wait --collect -p User=fiscenvo-asp -p Group=fiscenvo-asp \
  -p EnvironmentFile=/etc/fiscenvo-asp/asp.env /usr/local/bin/fiscenvo-asp.new migrate &&
install -m 0755 fiscenvo-asp asp-* /usr/local/bin/ && rm -f /usr/local/bin/fiscenvo-asp.new &&
systemctl restart fiscenvo-asp && ready 9090
```

Back it is the same block, in the unpacked archive of the older release: to 2.1 or 2.0.1 once the query is empty.

**Separate services.** With several hosts run the block as far as `migrate` on one of them. Then `ready` and each further line,
without the `&&` at its end, on one host after the other before you go on to the next line. Leave out what a host does not run.

```sh
ready() { for p; do curl -fs --retry 60 --retry-delay 1 --retry-max-time 60 --retry-connrefused "127.0.0.1:$p/readyz" &&
  echo " :$p" || { curl -sS "127.0.0.1:$p/readyz"; echo; return 1; }; done; }
install -m 0755 fiscenvo-asp /usr/local/bin/fiscenvo-asp.new &&
systemd-run --pipe --wait --collect -p User=asp-worker -p Group=asp-worker -p EnvironmentFile=/etc/fiscenvo-asp/asp.env \
  -p EnvironmentFile=/etc/fiscenvo-asp/migrate.env /usr/local/bin/fiscenvo-asp.new migrate &&
install -m 0755 fiscenvo-asp asp-* /usr/local/bin/ && rm -f /usr/local/bin/fiscenvo-asp.new &&
systemctl restart asp-worker && ready 9094 &&
systemctl restart asp-ap asp-smp && ready 9092 9093 &&
systemctl restart asp-api && ready 9091
```

`migrate` refuses limits that do not go together, as far as they are in `asp.env`. One that is in `ap.env` or `api.env` only is seen
when that service starts, and its addresses are away until you have mended it.

Back, in the unpacked archive of the older release, with `ready` from above:

```sh
install -m 0755 asp-api /usr/local/bin/ && systemctl restart asp-api && ready 9091 &&
read -rp 'To 2.0.1 only when the query is empty [Enter] ' &&
install -m 0755 asp-ap asp-smp /usr/local/bin/ && systemctl restart asp-ap asp-smp && ready 9092 9093 &&
read -rp 'To 2.1 or 2.0.1 only when the query is empty [Enter] ' &&
install -m 0755 asp-worker fiscenvo-asp /usr/local/bin/ && systemctl restart asp-worker && ready 9094
```

**The units** in `deploy/systemd` are those of 2.0.1 but for one line: since 2.2.1 `After=` also names PostgreSQL's and PgBouncer's. Where
one of them runs on the same host, take that line over into your units (`systemctl daemon-reload`). Without it a host that is shut down
stops the database while the service still ends its work, and what it cannot write down any more goes out twice.

### With Compose

As root in the directory of your `docker-compose.yml`, with the variables that you start it with. The block replaces
that file: what you have changed in it goes into [your override file](#docker-compose-the-prod-profile) first.

```sh
up() { docker compose --profile prod up -d --no-deps --wait --wait-timeout 120 "$@" &&     # may end well when the time is over, so:
  all=$(docker compose --profile prod ps -a --format '{{.Name}} {{.Health}}' "$@") && [ -n "$all" ] && ! grep -v ' healthy$' <<< "$all"; }
docker compose --profile prod rm -f prod-worker prod-ap prod-smp prod-api &&   # what an attempt that broke off has left
\cp -r ../fiscenvo-asp-2.2.1-linux-x86_64/{docker-compose.yml,deploy} . &&     # from the unpacked archive (\: Red Hat's `cp` asks)
export ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.2.1 &&                         # also where you keep it for later
docker compose --profile prod run --rm prod-migrate &&
up prod-worker && up prod-ap prod-smp && up prod-api
```

Paste it in `tmux` or `screen`: when the connection is lost, or you press Ctrl-C, while Compose replaces a service, that service stays
stopped, also after a restart of the host, until you paste the block again. When it has ended at a service that failed, and you have
mended a file or its database is back, wait a minute first: Docker starts such a service only after a pause, which grows up to that, and
calls it `unhealthy` until then. (A setting needs no wait: with another one Compose makes a new container.)

No plain `up -d` instead: it runs `migrate` once more while the old containers are gone already, and Compose up to 2.29.0
(Debian 13 has 2.26.1) recreates everything that `--no-deps` has started, all at once. There the next plain `up -d` does that
in any case: choose its hour.

Back, with the older files in the place of the newer ones, so that every later command stays at the older release too. Those up
to 2.2.0 know no variables for the ports: where you have set some, put [the `ports` lines](#docker-compose-the-prod-profile) into
your override file first, or your addresses are away although every service is ready. Nor have they a health check, and `--wait`
is content with a container that runs: so `ready` asks each one.

```sh
up() { docker compose --profile prod up -d --no-deps --wait --wait-timeout 120 "$@" && ready "$@"; }
ready() { for s; do all=$(docker compose --profile prod ps -aq "$s") && [ -n "$all" ] || return
  for c in $all; do t=60
    until ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' "$c") &&
        curl -fs -m 6 "${ip%% *}:9090/readyz"; do
      [ $((t -= 1)) -gt 0 ] || { echo "$s is not ready:"; docker logs --tail 3 "$c"; return 1; }; sleep 1
    done; echo " $s"
  done; done; }
docker compose --profile prod rm -f prod-worker prod-ap prod-smp prod-api &&
\cp -r ../fiscenvo-asp-2.2.0/{docker-compose.yml,deploy} . &&
export ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.2.0 &&                         # also where you keep it
up prod-api &&
read -rp 'To 2.0.1 only when the query is empty [Enter] ' &&
up prod-ap prod-smp &&
read -rp 'To 2.1 or 2.0.1 only when the query is empty [Enter] ' &&
up prod-worker
```

### On Kubernetes

`kubectl apply -k` alone would roll everything at once, so it finds the Deployments paused. `overlay` is [yours](#an-overlay),
and names the manifests of the new release now. As long as the migration has not ended, its pods and the last line of their logs come
every five seconds. A backup that is in its way: wait, the Job tries again by itself, for ten minutes; after a longer one paste
the block again. An image that is not to be had, or settings that it refuses: Ctrl-C, mend it, and paste the block again.

```sh
k() { kubectl -n fiscenvo-asp "$@"; }
hold() { for d; do k patch "deployment/$d" -p '{"spec":{"paused":true}}' || return; done; }
finished() { for d; do k rollout status "deployment/$d" || return; done    # the new pods are ready, and the old ones gone
  until pods=$(k get pods) && ! grep Terminating <<< "$pods"; do sleep 5; done; }
migrated() { until k get job asp-migrate -o jsonpath='{.status.conditions[*].type}' | grep -Eq 'Complete|Failed'; do sleep 5
    k get pods -l job-name=asp-migrate --no-headers; k logs -l job-name=asp-migrate --tail 1; done
  k logs "$(k get pods -l job-name=asp-migrate --sort-by=.metadata.creationTimestamp -o name | tail -1)"    # the last attempt's
  [ "$(k get job asp-migrate -o jsonpath='{.status.succeeded}')" = 1 ]; }
hold asp-worker asp-ap asp-smp asp-api &&
k delete job asp-migrate --ignore-not-found && kubectl apply -k overlay && migrated &&
k rollout resume deployment/asp-worker && finished asp-worker &&
k rollout resume deployment/asp-ap deployment/asp-smp && finished asp-ap asp-smp &&
k rollout resume deployment/asp-api && finished asp-api
```

Back, with these functions, once the overlay names the older manifests again. Its settings stay **as they are now**: a
specification that you have turned on since would be off otherwise, and its participants refuse everything.

```sh
hold asp-worker asp-ap asp-smp asp-api &&
k delete job asp-migrate --ignore-not-found && kubectl apply -k overlay &&
k rollout resume deployment/asp-api && finished asp-api &&
read -rp 'To 2.0.1 only when the query is empty [Enter] ' &&
k rollout resume deployment/asp-ap deployment/asp-smp && finished asp-ap asp-smp &&
read -rp 'To 2.1 or 2.0.1 only when the query is empty [Enter] ' &&
k rollout resume deployment/asp-worker && finished asp-worker
```

### From 2.0.1

**Before it:** since 2.1 the operator's commands have secrets of their own, except with one process for everything. On hosts
they run as `asp-cli`, with the settings and files of `asp-api` and the SMP's certificate (for Oman there is
[more](#docker-compose-the-prod-profile), under `cli`). Where these are on one host:

```sh
E=/etc/fiscenvo-asp
{ id asp-cli || useradd --system --no-create-home --shell /usr/sbin/nologin asp-cli; } &&
install -d -o root -g asp-cli -m 0750 $E/secrets/cli && install -o root -g asp-cli -m 0440 -t $E/secrets/cli $E/secrets/api/* &&
install -o asp-cli -g asp-cli -m 0600 $E/api.env $E/cli.env && sed -i 's#/secrets/api/#/secrets/cli/#' $E/cli.env &&
if [ -e $E/secrets/worker/smp.key ]; then      # where you run an SMP of your own
  install -o root -g asp-cli -m 0440 -t $E/secrets/cli $E/secrets/worker/smp.{pem,key} &&
  printf '\nSMP_CERT_PATH=%s/smp.pem\nSMP_KEY_PATH=%s/smp.key\n' $E/secrets/cli $E/secrets/cli >> $E/cli.env
fi
```

With Compose:

```sh
S=${ASP_SECRETS_DIR:-$(sed -n 's/^ASP_SECRETS_DIR=//p' .env)}; [ -d "$S/api" ] && install -d -o root -g 65532 -m 0750 "$S/cli" &&
install -o root -g 65532 -m 0440 -t "$S/cli" "$S"/api/* && install -m 0600 "$S/api.env" "$S/cli.env" &&
if [ -e "$S/worker/smp.key" ]; then            # where you run an SMP of your own
  install -o root -g 65532 -m 0440 -t "$S/cli" "$S"/worker/smp.{pem,key}
fi
```

The Compose file and the manifests take [documents of 100 MB](#what-peppol-asks-for) now: see to the memory, and to what stands
in front. On Kubernetes add `asp-operator` to your own network policy for the object store, and choose an hour without many
large documents: a pod of 2.0.1 that starts between `apply` and its turn has the new limits with its old memory.

**After it**, with the function `asp` for your deployment ([OPERATIONS.md](OPERATIONS.md#operator-commands)):

* `asp end-users-deadline 2027-06-30`: until then you check [everybody whom you serve
  already](OPERATIONS.md#who-your-end-users-are). Without it they are due at once.
* Clients and partners may send `end_user` and `directory` with a participant: 2.0.1 drops both from a client's claim, and
  refuses a partner's.
* An hour later `asp audit-verify` names [what nodes of 2.0.1 have written](OPERATIONS.md#see-whether-somebody-has-touched-it)
  into the audit log.

### From 2.1

* Clients use what is new once every `asp-api` runs the new release. One of 2.1 answers `404` to `/retry`, takes no notice of
  `?on=`, and refuses a JSON document that names its `specification`.
* What an access point has refused before the upgrade goes again as the same message, since nobody has counted its attempts,
  and may be refused once more (`repair`: `operator`). That access point's operator has to forget the message id, which
  `document-show` has; or the client issues the sale anew under another number, and first cancels this document where a tax
  authority has it.

### Back to 2.1 or 2.0.1

An older worker cannot do all that newer nodes have taken. So this has to be empty where the blocks above stop:

```sql
SELECT j.kind, j.ref_id AS document, d.envelope_bytes, j.waits_for, j.first_attempt_at AS since, left(j.last_error, 60) AS error
  FROM jobs j JOIN documents d ON d.id = j.ref_id
 WHERE j.done_at IS NULL AND j.run_at < now() + interval '1 day' AND j.kind NOT IN ('mls', 'delay') AND (false
    OR j.kind = 'send' AND d.send_no > 0     -- without this line where 2.2 has never run: it brought the column
    OR d.envelope_bytes > 5000000            -- without this line on the way to 2.1
 );
```

Most of it is through in a moment, and whatever else is queued may stay. What the query goes on showing waits for somebody who
does not answer (`waits_for`). A `report` may stay then: it is built already. A `send` goes on for up to three days: put it aside
like this, or have its client cancel the document, [where that is possible](API.md#a-document-that-does-not-arrive). (No row: it is
being tried at this moment, repeat it.) Tell the client, who hears nothing more of the delay, and keep the document's id: once the newer
release is back, `document-retry <document>` sends it.

```sql
WITH aside AS (
  UPDATE jobs SET run_at = now() + interval '1 year', waits_for = NULL
   WHERE ref_id = '<document>' AND kind = 'send' AND done_at IS NULL AND locked_until IS NULL RETURNING ref_id
), told AS (
  UPDATE jobs SET done_at = now() WHERE kind = 'delay' AND done_at IS NULL AND ref_id IN (SELECT ref_id FROM aside)
) SELECT ref_id AS put_aside FROM aside;
```

* **Clients go first:** no `/retry`, `?on=` or `specification` any more, for 2.0.1 no `end_user` and `directory` either, and no
  client that was generated from the reference of 2.2: the older answers lack its fields.
* **No `document-retry` of the newer release** from the first step on. It makes another message (`send_no`) of what an access
  point has refused, and an older worker sends that under the id of the first one, to be refused again or booked twice. So leave
  alone what has failed as such a message (`SELECT id FROM documents WHERE send_no > 0 AND state = 'failed'`), also with
  `document-retry --failed-since … --yes` of the older release: it takes them along.

**To 2.0.1 also:**

* **Large documents may not wait.** Its workers fail for good at the report of an invoice of more than 500 000 XML nodes (some
  5 MB of lines), and its access point refuses for good what is larger than its `MAX_DOCUMENT_BYTES`, also from a client of
  yours that has a `202` for it. Nor does it find a receiver behind its SMP's redirect, which is rare and shows in no query. What
  has failed so, `document-retry` sends once the newer release is back.
* **It gets the limits that it had**, as it does not bound what many large documents take at once: take [the
  five](#what-peppol-asks-for) out of your own settings first (on hosts `asp.env`, `ap.env` and `smp.env`). Its Compose file and
  its manifests have none.
* **On Kubernetes, at the first stop** and in another shell: what waits still has to pass the Ingress (where your overlay is for
  [another controller](#another-ingress-controller) it has that limit already), and the operator's commands need the Internet,
  which the manifests of 2.0.1 do not give them. (Every later `apply` takes both back.)

  ```sh
  kubectl -n fiscenvo-asp annotate ingress asp --overwrite nginx.ingress.kubernetes.io/proxy-body-size=201m
  kubectl -n fiscenvo-asp patch networkpolicy to-public-internet --type json \
    -p '[{"op":"add","path":"/spec/podSelector/matchExpressions/0/values/-","value":"asp-operator"}]'
  ```

* **When the last newer worker has gone:** `UPDATE jobs SET done_at = now() WHERE kind IN ('delay', 'directory') AND done_at IS
  NULL`. Workers of 2.0.1 leave these alone, and they would count as work that nobody does. The clients of documents that wait
  then hear nothing of the delay (`service-report` lists them under `client-told`), and a company whose removal was among them
  stays in the Peppol Directory until the next upgrade.
* **The operator's commands** of the newer release work beside it, all but `document-retry`: on Kubernetes with the CronJob
  `asp-operator`, which stays; on hosts under another name (`install -m 0755 fiscenvo-asp /usr/local/bin/fiscenvo-asp-2.2.1` in
  the newer archive, and that name in the function `asp`). The Compose file of 2.0.1 has no `prod-cli`: take the newer one.

  ```sh
  \cp ../fiscenvo-asp-2.2.1-linux-x86_64/docker-compose.yml docker-compose.cli.yml
  asp() ( cd /srv/fiscenvo-asp && export ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.2.1 &&
    docker compose -f docker-compose.cli.yml -f docker-compose.override.yml run --rm -T -e OPERATOR prod-cli "$@" )
  # (without `-f docker-compose.override.yml` where you have none)
  ```

* **As long as it runs** a document larger than the old `MAX_BODY_BYTES_IN_FLIGHT` (64 MiB) cannot be read (`503`), and the
  report of one with more than 500 000 nodes is neither corrected nor withdrawn. Move no participant that is in the Peppol
  Directory to another provider: its entry would stay there. After the next upgrade `status` names what the Directory has not
  heard, and `end-users-deadline` has to run again.

## Specifications and tax authorities: on, off and back

**To turn a specification on**, run `migrate` with the new `COUNTRY` or `PEPPOL_SPECIFICATIONS`: it stores the validation rules
(from `repo1.maven.org`, port 443, or with [`rules-import`](CONFIGURATION.md#country)), without which `asp-api` and `asp-ap` do
not start. With `DATABASE_READ_URL` let the replica catch up before you restart `asp-smp`. Set it in every `asp-ap` and
`asp-worker`, then in `asp-smp`, then in `asp-api`, and only then verify its first participant: an access point without it
refuses its documents for good (`PEPPOL:NOT_SERVICED`), one sent before the SMP publishes it fails for good, and a worker or
operator's command without it registers nobody who has no other. On Kubernetes a pod keeps the settings that it was started
with, so (with the functions [above](#on-kubernetes)):

```sh
k delete job asp-migrate --ignore-not-found && kubectl apply -k overlay && migrated &&
k rollout restart deployment/asp-ap deployment/asp-worker && finished asp-ap asp-worker &&
k rollout restart deployment/asp-smp && finished asp-smp &&
k rollout restart deployment/asp-api && finished asp-api
```

**To turn one off** (not the last one, as an empty setting means those of `COUNTRY`; not `pint-ae` once there was a UAE
participant outside the sandbox, or while a `report` or `report_withdraw` job of a sandbox account is open; nor `pint-om`, or
`bis-billing-3` with `SK_C5_PARTICIPANT`, once there was an Omani or a Slovak participant):

1. For those whose sales go to MyInvois or IRAS: their clients and partners stop first, as what is taken from an `exempt` participant goes
   to the buyer alone: submitting, sending again, cancelling, and claiming participants. Let them say so once the last of their requests
   has its answer, an upload too, and begin again after step 2. What this query shows then is still on its way there, a cancellation too,
   or has failed, and neither of the two hears of it after this step. Wait, send again what can be sent, and ask its client about the
   rest. Repeat it right before `participant-tax-id <id> exempt`: what was sent again may have failed again.

   ```sql
   SELECT d.id, d.number, d.sender, d.state, d.fta_state, d.created_at
     FROM documents d LEFT JOIN clearances c ON c.document_id = d.id
    WHERE d.direction = 'outbound' AND d.state <> 'rejected'
      AND (c.state IN ('queued', 'submitted') OR c.state = 'valid' AND c.cancel_reason IS NOT NULL
           OR starts_with(d.sender, '0195:') AND d.fta_state IN ('pending', 'failed'));
   ```
2. Take it out of `asp-api` and of your operator's commands, and wait until the old `asp-api` processes are gone. With `pint-my` or
   `pint-sg` go, here and in each service below, all settings of MyInvois or IRAS, which do not start without it. (Where you run its
   SMP, `status` says from now on that nothing is published for its participants. That is so only after step 4.)
3. Wait until no participant is `pending`, and none of its documents is still to be sent (`SELECT count(*) FROM jobs j JOIN
   documents d ON d.id = j.ref_id WHERE j.done_at IS NULL AND j.kind IN ('clear', 'send', 'iras') AND d.doctype LIKE ANY
   ('{%<its CustomizationID>%,%<its self-billing one>%}')`; `SELECT DISTINCT doctype FROM documents` shows them). Another one that
   failed can still be sent later: it was accepted.
4. Take it out of `asp-smp`, and for participants of Malaysia, Oman, Singapore and Slovakia out of their entry at the national SMP. Then
   wait until no more of its documents arrive: senders cache their lookups, and a participant that is removed before refuses them for good.
5. Remove or migrate the participants that have no other (`participant-list --status registered` names the specifications of
   each): senders would find nothing for them. Then take it out of `asp-ap` and `asp-worker`.

On Kubernetes all four read one ConfigMap, and a pod that starts while you wait (the autoscaler's, one of a drained node) would
have the new list already and refuse its documents for good. So before step 2 three of them get the present settings for
themselves, as `asp-config` has them now: the list, and with `pint-sg` or `pint-my` what is there of IRAS (`IRAS_REPORTING=on`) or
MyInvois (`MYINVOIS_CLIENT_ID=…` and any other). With the functions [above](#on-kubernetes):

```sh
k set env deployment/asp-smp deployment/asp-ap deployment/asp-worker PEPPOL_SPECIFICATIONS=pint-ae,bis-billing-3 &&
finished asp-smp asp-ap asp-worker
```

Step 2, with the shorter list in the overlay:

```sh
kubectl apply -k overlay && k rollout restart deployment/asp-api && finished asp-api
```

Step 4, after what step 3 waits for:

```sh
off="PEPPOL_SPECIFICATIONS-"      # and each other that you have set above: IRAS_REPORTING-, MYINVOIS_CLIENT_ID-, …
k set env deployment/asp-smp $off && finished asp-smp
```

Step 5, after what step 4 waits for, and without what the overlay has given `asp-worker` for MyInvois or IRAS:

```sh
hold asp-worker && kubectl apply -k overlay && k set env deployment/asp-ap deployment/asp-worker $off &&       # `off` as in step 4
k rollout resume deployment/asp-worker && finished asp-ap asp-worker
```

One process for everything does it all at once: have the clients stop, and stop every old process before the first new one
starts. To turn one off without refusing documents of senders with a cached lookup, run `asp-smp` on its own for the change.

**On the way back** participants of other countries stay: 2.0.0 and later know them. (For 0.1.1-beta, which takes everybody for
a participant of the UAE, see the guide of 2.0.0 at its tag.)

**The reports of Oman** (`pint-om`) **or Slovakia** (`SK_C5_PARTICIPANT`): set the corner 5 in every service, `asp-worker`
first and `asp-api` last. Only documents submitted from then on are reported. Once there was such a participant outside the
sandbox no service starts without the setting, as with `pint-ae`. MyInvois and IRAS, and their specifications, can be turned
off once every participant's `tax_id` is `exempt`, no `clear` or `iras` job is open, and none of their documents is still to be sent (the
query in step 3). Without the connection nobody can cancel here what MyInvois has validated in the last 72 hours; and what is cancelled
in its portal is not stopped here.

**`pint-ae` in a service that ran without it:** as above, with the UAE settings (`FTA_C5_PARTICIPANT`, `FTA_REPORTING`,
`MLS_TYPE`, `RETENTION_YEARS` of at least `7`, and in the worker `SML_SMP_ID` with the certificate and key of your own SMP) in
every service, `asp-api` last: once that has taken the first claim of a UAE participant outside the sandbox, no service starts
without `pint-ae`. A worker without it leaves the FTA reports to the others. If you have a service at `VALIDATOR_URL`, it has
to run the rules of PINT AE when asked with `?pint=` ([CONFIGURATION.md](CONFIGURATION.md)).

## What Peppol asks for

The Peppol Service Level Requirements 1.0.1 (1 and 2; [ACCREDITATION.md](ACCREDITATION.md), requirement 35) ask an access point to
take documents of 100 MB and not to end a connection for 120 s because nothing moves on it, an SMP for 20 s. The defaults are lower,
so that a small installation needs little memory: a production service says at its start which of them are below that, and goes on.
`deploy/k8s` and the Compose profile `prod` are set to it (`deploy/peppol.env`, where your own settings win, and
`HEADER_READ_TIMEOUT_SECS` of `asp-ap` and `asp-smp` in `docker-compose.yml` itself). On hosts put the first four into `asp.env`, and
`HEADER_READ_TIMEOUT_SECS` into `ap.env` and `smp.env`; one process for everything has all five in `asp.env`, the last with 120:

| Setting | Default | Peppol asks for | `deploy/k8s`, profile `prod` |
| ------- | ------: | --------------: | ---------------------------: |
| `MAX_DOCUMENT_BYTES` | 20 MiB | 100 MB | 100 MiB |
| `MAX_BODY_BYTES_IN_FLIGHT` | 64 MiB | – | 201 MiB: 2 × `MAX_DOCUMENT_BYTES` + 1 MiB, the least that goes with it |
| `REQUEST_TIMEOUT_SECS` | 120 | 120 | 300 |
| `HTTP_TIMEOUT_SECS` | 60 | 120 | 120 |
| `HEADER_READ_TIMEOUT_SECS` | 10 | 120 (`asp-ap`), 20 (`asp-smp`) | the same; `asp-api` keeps the 10 |

**It takes 2 GiB of memory for each of `asp-ap` and `asp-worker` and 3 GiB for `asp-api`**, only while large documents are there
(`deploy/k8s` requests far less and has these as the limits: the nodes need the difference to spare), and 2 GiB for an operator's command
that opens one (`document-retry`). Handling one takes several times
its size, so a process has no more of them in hand at once than `MAX_BODY_BYTES_IN_FLIGHT` bytes (one on its way to its receiver takes
a quarter of its size): other jobs of the worker come back some seconds later, and one that was queued more than a minute ago gets the
next room that there is, so that smaller ones do not pass it over for ever. Received messages wait before they are unpacked, and
whoever sends, submits or reads one too many gets `503` with `Retry-After`. Documents up to 64 KiB do not count and go on meanwhile.
Those that release 2.0 has stored, or still stores while you upgrade, count like the others. What an eDelivery partner sends
uncompressed is read whole to check its signature: it waits before that, and counts as twenty times its size. What came compressed
counts as its bytes only, although an invoice of nothing but lines takes some 160 MB for 10 MB while it is read, and each processor may
have one of them in hand: on a host with more than eight give `asp-ap` 200 MB more for each, or fewer processors (`CPUQuota`, `--cpus`).
Measured with the release binaries and invoices that carry a scan, in an object store and in the database (`BLOB_STORE`; the larger
figure), the most memory that a process had:

| At once | `asp-api` | `asp-ap` | `asp-worker` |
| ------- | --------: | -------: | -----------: |
| nothing | 21 MiB | 20 MiB | 22 MiB |
| 1 document of 100 MB | 590 MiB | 560 MiB | 590 MiB |
| 2 of them | 1 150 MiB (as JSON 1 330) | 1 110 MiB | 790 MiB |
| 8 of them; delivered and reported after a minute | 1 150 MiB | 1 080 MiB | 800 MiB |
| 24 of 30 MB; after half a minute | 1 610 MiB | 1 280 MiB | 1 200 MiB |
| 12 of 100 MB that a worker finds when it starts | – | – | 810 MiB |
| 16 received ones of 100 MB that were 1 MB on their way | – | 1 060 MiB | – |
| 2 of 100 MB submitted, 8 read, and 4 archives of such documents exported | 2 040 MiB | – | – |

Before there was this bound, eight of 100 MB ended a worker of 2 GiB, and eight that were 1 MB on their way an access point. With
other settings give `asp-ap` and `asp-worker` about ten times `MAX_BODY_BYTES_IN_FLIGHT` and `asp-api` fifteen times; with the defaults
1 GiB is enough for each. An archive export has one document more in memory for as long as it runs, and a client may run two:
where many export documents of that size at once, `asp-api` needs more. More replicas take more documents at once, and one process for
everything needs the sum (with one document of 95 MB at a time it took 0.6 GB). A host with less memory is better off with the defaults. A
client gets `413` for a larger document then. Another access point gets it too, or `EBMS:0303`: with a `413` it mostly tries again
for days, and what waits arrives by itself once you raise the limits.

**Not every document of 100 MB is taken.** Whatever the settings say, a document has at most a million XML nodes. An invoice of
nothing but lines has that many at about 11 MB; what is larger than that has to be so by its attachments.

**100 MB take their time.** Our receipt for them took 2.3 to 3 s after the last byte at best, where Peppol allows 2: the
[service report](OPERATIONS.md#service-levels) will list it. On busy machines with 8 processors it took 4 to 6 s with an object store,
and 5 to 9 s with the documents in the database (`BLOB_STORE=db`), once 28. To send them, a worker needs a line of more than 1 Mbit/s
(a job has five times `HTTP_TIMEOUT_SECS`).

**Patience has a price.** Somebody who sends the head of a request and then nothing holds one of the `MAX_CONCURRENT_REQUESTS` (64) of
`asp-ap` for two minutes instead of ten seconds. So whatever stands in front has to take the whole request, of up to 201 MB, before
it passes it on; to be patient with the sender for 120 s itself; to wait 310 s for the service's answer; and to limit the connections
of each address:

* nginx takes the whole request by default: `client_max_body_size 201m; client_body_timeout 120s; proxy_read_timeout 310s;`.
* Caddy with `request_buffers 201MiB` in `reverse_proxy`; before 2.6.4 (Debian 13 has 2.6.2) with `buffer_requests` and
  `max_buffer_size 201MiB` in its place. Better a newer one: before 2.7.6 it ends an answer that broke off as if it were whole, and a
  client takes half an archive export for all of it.
* ingress-nginx, for which `deploy/k8s/ingress.yaml` is made, also needs `client-body-timeout: "120"` in the controller's ConfigMap (it
  has 60). It is retired: [another controller](#another-ingress-controller).

**Idle connections** between the web server and `asp-api` end after 10 s (`HEADER_READ_TIMEOUT_SECS`), and what the web server sends on
one in that very moment gets `502`. Clients repeat it, but have the web server end them first: ingress-nginx with
`upstream-keepalive-timeout: "8"` in its ConfigMap, nginx with `keepalive_timeout 8s` in its `upstream`, Caddy with `keepalive 8s` in
`transport http`. Where it has a time of its own that you cannot change, give `asp-api` a longer one than that.

## docker compose: the `cluster` profile

On one machine, for testing the scaled setup and for the benchmark: PostgreSQL, MinIO, 2× `asp-api`, 2× `asp-ap`,
1× `asp-smp`, 3× `asp-worker`, the fake corner 5, and the one-shot `migrate` (schema and bucket) the services wait
for. Test stage, certificates of a throw-away CA, a static directory routing every participant to the cluster's own AP.

```sh
scripts/dev-setup.sh                      # secrets/ (gitignored): test certificates, keys, .env.dev, .env.cluster
export ASP_ENV_FILE=secrets/.env.cluster
docker compose --env-file secrets/.env.cluster --profile cluster up -d --build
docker compose --env-file secrets/.env.cluster --profile cluster up -d --scale worker=5   # more workers
# client API replicas: 127.0.0.1:18080 and :18081; AS4 replicas: :18181, :18182; SMP: :18082; ops: 1908x, 1918x, 1928x
docker compose --env-file secrets/.env.cluster --profile cluster run --rm migrate client-create "Falcon Trading"
docker compose --env-file secrets/.env.cluster --profile cluster down -v                  # everything, volumes too
```

`scripts/bench-cluster.sh` does all of it, creates two clients with registered participants, runs the load test
for 1, 2 and 3 workers and cleans up ([BENCHMARK.md](BENCHMARK.md)).

## docker compose: the `prod` profile

The scaled services on one host with real secrets (`make prod`), PEPPOL_STAGE forced to production, your own
database and object store. Each service gets only its own secrets, as on Kubernetes: a compromised SMP reads no
archive key and no access point key. Three things are named, none has a default:

* `ASP_PROD_ENV_FILE`: the settings every service shares, without secrets (`.env.example` minus the secret values);
* `$ASP_SECRETS_DIR/<service>.env`: that service's secret values;
* `$ASP_SECRETS_DIR/<service>/`: that service's certificate and key files, mounted read-only at
  `/run/secrets/asp` (owner `root`, group `65532`, mode `0440`: production refuses a key every user can read).

| Service | `<service>.env` | Files |
| ------- | --------------- | ----- |
| `migrate` | `DATABASE_URL` (PostgreSQL itself: `prod-migrate` runs with `DATABASE_PGBOUNCER=off` whatever the shared settings say), `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY` | `ap.pem`, the trust roots |
| `api` | `DATABASE_URL`, `ARCHIVE_KEYS`, `API_KEY_PEPPER`, `S3_*` keys | `ap.pem`, the trust roots |
| `ap` | `DATABASE_URL`, `ARCHIVE_KEYS`, `S3_*` keys | `ap.pem`, `ap.key` ([a second pair](OPERATIONS.md#the-access-point-certificate) while they are renewed), the trust roots |
| `smp` | `DATABASE_URL` | `ap.pem`, `smp.pem`, `smp.key`, the trust roots |
| `worker` | `DATABASE_URL`, `ARCHIVE_KEYS`, `S3_*` keys; for MyInvois `MYINVOIS_CLIENT_SECRET`, for IRAS `IRAS_API_KEY` | `ap.pem`, `ap.key`, `smp.pem`, `smp.key`, the trust roots; for MyInvois its signing certificate and key |
| `cli` (`prod-cli`, the [operator's commands](OPERATIONS.md#operator-commands); `up` does not start it) | `DATABASE_URL`, `ARCHIVE_KEYS`, `API_KEY_PEPPER`, `S3_*` keys | `ap.pem`, `smp.pem`, `smp.key`, the trust roots; for `participants-republish` (Oman) also `ap.key` and the secrets of `worker` |

With `EDELIVERY_PARTNERS_PATH` all of them but `smp` need that file and the partners' certificates, `ap` and `worker` also your
own certificate and key with a partner, where it is not the access point's.

Keep them in a file `.env` beside `docker-compose.yml`, which Compose reads by itself, for every command and after the next
login. (What your shell has exported counts more.)

```sh
ASP_PROD_ENV_FILE=/etc/fiscenvo-asp/asp.env
ASP_SECRETS_DIR=/etc/fiscenvo-asp/secrets
ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.2.1
```

```sh
docker compose --profile prod up -d && docker compose run --rm prod-cli status
```

* **A value with a `$`** (a password in `DATABASE_URL`) stands in single quotes in these files: Compose takes what follows the `$`
  for the name of a variable, and leaves it out. (systemd takes it as it is.)
* **`service "prod-migrate" didn't complete successfully`,** after two minutes, in which it was tried again: `docker compose
  --profile prod logs prod-migrate` says why.
* **Ports:** `127.0.0.1:8080` (client API), `8081` (AS4) and `8082` (SMP), or `ASP_PROD_API_PORT`, `ASP_PROD_AP_PORT` and
  `ASP_PROD_SMP_PORT`. (Compose files up to 2.2.0 do not know these: `ports: !override ["127.0.0.1:18080:8080"]` for each
  service in the override file does it there, and here too.)
* **What else is your own** goes into `docker-compose.override.yml`, as an upgrade replaces `docker-compose.yml`. A database on the
  same host, for one: its `127.0.0.1` is not that of the containers, so put it on a Docker network, and name that:

  ```yaml
  networks:
    default: { name: my-database, external: true }
  ```

* **After a restart of the host, or of Docker,** what ran runs again by itself, where Docker starts with the host (`systemctl
  enable docker`): the services wait for the database, also one in a container beside them, and `prod-migrate` stays `Exited (0)` and
  is not needed. What you have stopped yourself (`docker compose stop`) stays stopped.
* **Logs:** a container that is replaced takes its log with it. Before an upgrade `docker compose --profile prod logs > before.log`
  keeps it; or collect the logs, for example with `logging: { driver: journald }` for each service in the override file.

## Kubernetes

`deploy/k8s/` ([where it is](RELEASES.md#the-files-of-a-release)) is a kustomize base for [an overlay of yours](#an-overlay). It has:

* namespace `fiscenvo-asp` with the `restricted` Pod Security Standard;
* `asp-config` (ConfigMap) with the non-secret settings: the public URLs, the bucket and the region are placeholders;
* the `asp-migrate` Job (direct database URL, creates the bucket, stores the validation rules of other specifications);
* the suspended CronJob `asp-operator`, from which each of the [operator's commands](OPERATIONS.md#operator-commands) is made as a
  Job; it has the secrets of `asp-api`, the SMP's certificate and key, and the files of the Secret `asp-operator-files` if there is one;
* Deployments `asp-api`, `asp-ap`, `asp-smp`, `asp-worker`: non-root, read-only root filesystem, no capabilities,
  seccomp `RuntimeDefault`, no service account token, startup/liveness (`/healthz`) and readiness (`/readyz`)
  probes on the ops port, requests and limits, spread over zones and nodes, `maxUnavailable: 0` rolling updates,
  `terminationGracePeriodSeconds: 90` (> 15 s delay + 60 s drain; the delay outlasts the readiness probe's
  12 s to notice); each mounts only the certificates and keys its service uses (the AP private key is in `asp-ap`
  and `asp-worker` pods only) and gets only its own secrets (the SMP no archive keys, pepper or object store);
  Secret files are mounted `root:65532` mode `0440` (`fsGroup` and `defaultMode`): production refuses a key
  every user can read, and Kubernetes' default (`0644`) is that. No `replicas` in the Deployments: the
  autoscalers own them;
* Services, an Ingress for the class `nginx`, that of ingress-nginx, which is retired ([another
  controller](#another-ingress-controller)). TLS ends there: a public CA, TLS 1.2+, short header timeouts. The AS4 host (`/as4`, and
  `/edelivery/as4` for eDelivery partners) must allow bodies of 2 × `MAX_DOCUMENT_BYTES` + 1 MiB; proxy timeouts 310 s, above
  `REQUEST_TIMEOUT_SECS`. Behind it every connection comes from the ingress pods, so `MAX_CONNECTIONS_PER_IP` is raised to 4096;
* PodDisruptionBudgets (`minAvailable: 1`);
* HorizontalPodAutoscalers on CPU; the workers can follow [the queue](#autoscaling-the-workers-on-the-queue) too;
* NetworkPolicies: default deny; ingress only from the ingress controller (to 8080/8081/8082) and monitoring (to
  9090); egress to DNS and the database for all, to public addresses on 80/443 (other access points, SMPs,
  OCSP/CRL, webhooks; private ranges excluded) for `asp-api`, `asp-ap`, `asp-worker` and `asp-operator`, and on 443 only for the
  migrate Job (the bucket, and `repo1.maven.org` for the validation rules). `asp-smp` reaches nothing but DNS and the database. The database rule in the base is a
  placeholder that reaches nothing (`192.0.2.10/32`, a documentation address): replace it in an overlay with your
  database's address or namespace. That, and an object store on a private address (MinIO in the cluster), names
  exactly its pods or address, never a whole private range (that would open the cluster's API server and every
  internal service):

  ```yaml
  apiVersion: networking.k8s.io/v1
  kind: NetworkPolicy
  metadata: { name: to-minio }
  spec:
    podSelector:
      matchExpressions:
        - { key: app.kubernetes.io/name, operator: In, values: [asp-api, asp-ap, asp-worker, asp-operator, asp-migrate] }
    policyTypes: [Egress]
    egress:
      - to: [{ namespaceSelector: { matchLabels: { kubernetes.io/metadata.name: minio } },
               podSelector: { matchLabels: { app: minio } } }]
        ports: [{ port: 9000, protocol: TCP }]
  ```

### An overlay

A directory of your own beside the files of the release, here `overlay/kustomization.yaml`. An upgrade changes the path under
`resources`, and nothing else; so does the way back. (If you pin the image by its digest, `digest: sha256:…` under `images`, change
that line too: it outweighs the tag that the release brings, and the old program would go on running.)

```yaml
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
namespace: fiscenvo-asp
resources:
  - ../fiscenvo-asp-2.2.1-linux-x86_64/deploy/k8s
images:
  - name: registry.example.ae/fiscenvo-asp      # as the base names it: `fiscenvo-asp` alone would match nothing
    newName: ghcr.io/pwn-all/fiscenvo-asp
patches:
  - patch: |-
      apiVersion: v1
      kind: ConfigMap
      metadata: { name: asp-config }
      data:
        AP_PUBLIC_URL: "https://ap.example.ae/as4"
        AP_CONTACT_URL: "mailto:peppol-support@example.ae"
        SMP_PUBLIC_URL: "https://smp.example.ae"
        S3_BUCKET: "example-asp-archive"
  - target: { kind: Ingress, name: asp }
    patch: |-
      - { op: replace, path: /spec/tls/0/hosts, value: [api.example.ae, ap.example.ae, smp.example.ae] }
      - { op: replace, path: /spec/rules/0/host, value: api.example.ae }
      - { op: replace, path: /spec/rules/1/host, value: ap.example.ae }
      - { op: replace, path: /spec/rules/2/host, value: smp.example.ae }
  - target: { kind: NetworkPolicy, name: to-dns-and-database }
    patch: |-
      # The addresses of PgBouncer, and of PostgreSQL for `migrate`.
      - { op: replace, path: /spec/egress/1/to, value: [{ ipBlock: { cidr: 10.20.30.40/32 } }, { ipBlock: { cidr: 10.20.30.41/32 } }] }
```

`kubectl kustomize overlay` prints what comes of it. The first time make [the Secrets](#secrets-never-in-git), then
`kubectl apply -k overlay`. (Until the Job `asp-migrate` is through the pods end and start again, `CrashLoopBackOff`: some minutes
later all of them are ready.) **A setting that you change later** reaches only pods that start afterwards: restart the services
after the `apply`, in the order that the change asks for ([a specification](#specifications-and-tax-authorities-on-off-and-back), for
example), otherwise `k rollout restart deployment/asp-{worker,ap,smp,api}`.

**An object store with a certificate of your own CA** (production wants https): the image has the public CAs, so put your CA's
certificate (not its key) beside the overlay as `own-ca.pem`, and add

```yaml
resources:
  - to-minio.yaml                                # the policy above, where the store is in the cluster
configMapGenerator:
  - name: own-ca
    files: [own-ca.pem]
patches:
  - patch: |-
      apiVersion: v1
      kind: ConfigMap
      metadata: { name: asp-config }
      data:
        S3_ENDPOINT: "https://minio.minio:9000"
        S3_PATH_STYLE: "on"                                       # as MinIO has it
        SSL_CERT_DIR: "/etc/ssl/certs:/run/secrets/asp/own-ca"    # the public CAs, and yours
  - target: { kind: Deployment|Job }
    patch: |-
      - { op: add, path: /spec/template/spec/volumes/-, value: { name: own-ca, configMap: { name: own-ca } } }
      - op: add
        path: /spec/template/spec/containers/0/volumeMounts/-
        value: { name: own-ca, mountPath: /run/secrets/asp/own-ca, readOnly: true }
  - target: { kind: CronJob }
    patch: |-
      - { op: add, path: /spec/jobTemplate/spec/template/spec/volumes/-, value: { name: own-ca, configMap: { name: own-ca } } }
      - op: add
        path: /spec/jobTemplate/spec/template/spec/containers/0/volumeMounts/-
        value: { name: own-ca, mountPath: /run/secrets/asp/own-ca, readOnly: true }
```

A changed file replaces the pods by itself, so take [the block of an upgrade](#on-kubernetes) for it: its Job asks the store first, and
says so when the certificate is not the right one, before anything is replaced. To change the CA, have the old and the new certificate
in the file first, then give the store its new one. **Nothing warns you before the store's own certificate expires:** that shows when a pod starts or needs a
new connection. All outgoing connections trust this CA then, not only those to the store.

The manifests are validated with kubeconform (Kubernetes 1.31 schemas, strict) and on a kind cluster (Kubernetes
1.37: a server-side dry run of every object, and `asp-ap` started with `PEPPOL_STAGE=production` and real Secret
volumes; without `fsGroup` and `defaultMode` Kubernetes mounts them `0644` and the service refuses the key).

### Another ingress controller

[ingress-nginx](https://github.com/kubernetes/ingress-nginx) was retired in March 2026: no release will mend a hole in it any more. Do
not begin with it, and leave it when you can. What stands there instead takes no notice of its annotations, and has to do [what Peppol
asks for](#what-peppol-asks-for) its own way: take a whole request, of up to 201 MiB, before it passes it on; wait 120 s for a sender who
pauses, and 310 s for the service's answer; limit the requests that one address has open at a time (the services see only the
controller's address, and believe no header about the client's); offer TLS 1.2 or later, and speak HTTP/1.1 to the services.

[F5's NGINX Ingress Controller](https://github.com/nginx/kubernetes-ingress), the open source edition, does all of it from release 5.8 on (its
LTS releases lack the limit). It was tried with 5.8.2 on Kubernetes 1.37 like this, `nginx-ingress.values.yaml`:

```yaml
controller:
  replicaCount: 2
  ingressClass:
    name: nginx-f5                                  # its default, `nginx`, is the class of ingress-nginx, too
  config:
    entries:
      http-snippets: client_body_timeout 120s;      # its patience with a sender who pauses; nginx has 60
      ssl-ciphers: ECDHE+AESGCM:ECDHE+CHACHA20      # for TLS 1.2 only those with forward secrecy
  lifecycle:
    preStop: { sleep: { seconds: 15 } }             # a pod that has to go answers until nobody asks it any more,
  terminationGracePeriodSeconds: 345                # and finishes what it has begun
  telemetryReporting:
    enable: false                                   # it reports to F5 once a day otherwise
```

```sh
helm install nginx-ingress oci://ghcr.io/nginx/charts/nginx-ingress --version 2.9.2 \
  --namespace nginx-ingress --create-namespace --values nginx-ingress.values.yaml
```

In your overlay a file `connections.yaml`,

```yaml
# At most 256 requests at a time from one address, for each pod of the controller
apiVersion: k8s.nginx.org/v1
kind: Policy
metadata: { name: asp-connections }
spec:
  connectionLimit: { connections: 256 }
```

and in its `kustomization.yaml`

```yaml
resources:
  - connections.yaml
patches:
  - target: { kind: Ingress, name: asp }
    patch: |-
      - { op: replace, path: /spec/ingressClassName, value: nginx-f5 }
      - op: replace
        path: /metadata/annotations
        value:
          nginx.org/client-max-body-size: "201m"    # 2 x MAX_DOCUMENT_BYTES + 1 MiB
          nginx.org/proxy-read-timeout: "310s"      # above REQUEST_TIMEOUT_SECS
          nginx.org/proxy-send-timeout: "310s"
          nginx.org/policies: asp-connections
          nginx.org/use-cluster-ip: "true"          # who is still sending while the services restart gets through, too
          nginx.org/proxy-connect-timeout: "5s"     # else a request hangs for a minute while no pod is ready
  - target: { kind: NetworkPolicy, name: from-ingress-controller }
    patch: |-
      - op: replace
        path: /spec/ingress/0/from/0/namespaceSelector/matchLabels
        value: { kubernetes.io/metadata.name: nginx-ingress }
```

* The controller comes first: it brings the kind `Policy`. Without the object `asp-connections` it answers everything with `500`.
* The limit counts by the address that the controller sees. If another proxy ends the connection in front of it, add
  `set-real-ip-from: "<its address>"` and `real-ip-header: X-Forwarded-For` to `entries`, or all clients count as one.
* When a pod of a service crashes, some requests get `502` for about two seconds; senders repeat them.
* The controller goes on over the connections that it has: a pod that the autoscaler adds gets little work for the first minutes. Before
  a peak that you know of raise `minReplicas`.
* **To change over,** run both side by side: a second Ingress with the new class, these annotations and your hosts, and
  `from-ingress-controller` for both namespaces. Move the DNS names, apply the overlay, and delete the second Ingress and then
  ingress-nginx. While a host goes from one Ingress to the other nobody answers for up to half a second.

### Secrets (never in git)

Create them from your secrets manager (or with sealed-secrets / external-secrets); names and keys the manifests use. Outside
the UAE leave `fta-c5-participant` empty and set `COUNTRY` in the `asp-config` of your overlay, in Oman with `OM_C5_PARTICIPANT`, in
Slovakia with `SK_C5_PARTICIPANT`. The manifests have no Secret for MyInvois or IRAS: give `asp-worker` theirs ("The services" above)
in the overlay. The others, and before them the namespace that they are in, from the directory of the release:

```sh
kubectl apply -f deploy/k8s/namespace.yaml
kubectl -n fiscenvo-asp create secret generic asp-db --from-literal=url='postgres://…@pgbouncer:6432/asp' \
  --from-literal=direct-url='postgres://…@postgres:5432/asp?sslmode=require'
kubectl -n fiscenvo-asp create secret generic asp-keys --from-literal=archive-keys='k1:…' --from-literal=api-key-pepper='…'
kubectl -n fiscenvo-asp create secret generic asp-s3 --from-literal=access-key-id='…' --from-literal=secret-access-key='…'
kubectl -n fiscenvo-asp create secret generic asp-peppol --from-literal=spid='…' --from-literal=sml-smp-id='…' \
  --from-literal=fta-c5-participant='0242:…'
kubectl -n fiscenvo-asp create secret tls asp-peppol-ap --cert=ap.pem --key=ap.key        # Peppol AP certificate
kubectl -n fiscenvo-asp create secret tls asp-peppol-smp --cert=smp.pem --key=smp.key     # Peppol SMP certificate
kubectl -n fiscenvo-asp create secret generic asp-peppol-trust --from-file=peppol-ap-ca.pem --from-file=peppol-smp-ca.pem
kubectl -n fiscenvo-asp create secret tls asp-public-tls --cert=public.pem --key=public.key  # the hosts' TLS
```

## Autoscaling the workers on the queue

The base scales them on CPU. Most jobs wait for somebody else's answer, so with many of them the queue says more.

**With KEDA.** `deploy/k8s-keda` is the base with the workers scaled by [KEDA](https://keda.sh) 2.x instead of the base's HPA: name it
instead of `deploy/k8s` in your overlay, once KEDA is installed and the Secret `asp-db` has the key `keda-url` (a
read-only database role is enough; through PgBouncer or direct). `apply` deletes nothing: where the base runs already take its
autoscaler away first, `kubectl -n fiscenvo-asp delete hpa asp-worker`, and on the way back the `scaledobject` of that name. The
ScaledObject has three triggers, the largest
answer wins: the jobs that are due (ready or running; target 64 per worker, each worker runs 32 at once), the age
of the oldest ready job (target 60 s per worker, catches a small but stuck backlog) and CPU (70 %, needs
metrics-server). Scale-up doubles at most every 15 s; scale-down waits 5 minutes and removes two workers a minute.
Both queries use the partial index `jobs_lanes` and read no document data.

Tested on a local kind cluster (`make keda-kind`, `scripts/keda-kind.sh`; KEDA 2.21.2,
Kubernetes 1.34 in kind 0.33, the cluster limited to 4 CPUs): the real manifests through the test overlay
`deploy/k8s-kind-test` (test stage, PostgreSQL and the fake corner 5 beside it, small workers: 0.3 CPU and 4 jobs
at once each, 16 due jobs per worker as target, 30 s scale-down window). 600 invoices submitted in 1.3 s
through the API; every invoice delivered, acknowledged and FTA-accepted (600/600):

| Seconds | Workers | Jobs due | Running | Invoices done |
| ------: | ------: | -------: | ------: | ------------: |
| 120 | 1 | 0 | 0 | 0 |
| 136 | 1 | 3 444 | 4 | 15 |
| 152 | 2 | 5 649 | 5 | 600 |
| 169 | 4 | 2 013 | 8 | 600 |
| 184 | 4 | 0 | 0 | 600 |
| 233 | 2 | 0 | 0 | 600 |
| 280 | 1 | 0 | 0 | 600 |

The workers scaled out from one to four within about 35 s of the backlog and back to one about 100 s after it
drained (the script fails unless the workers went above one and back to one).

**With an external metrics adapter,** for example prometheus-adapter with rules for `max(asp_jobs_ready)` and
`max(asp_jobs_oldest_ready_seconds)` (every worker reports the same value, that of the whole queue), add this to the patches of your
overlay: 40 jobs that are due for each worker, and one worker for each minute that the oldest one waits. Only where both can be
read: as long as one is missing Kubernetes adds workers, and takes none away. (The base has had both until 2.2.0. This patch fits
older and newer ones; one of yours that takes them out has to go.)

```yaml
  - target: { kind: HorizontalPodAutoscaler, name: asp-worker }
    patch: |-
      - op: replace
        path: /spec/metrics
        value:
          - type: Resource
            resource: { name: cpu, target: { type: Utilization, averageUtilization: 70 } }
          - type: External
            external: { metric: { name: asp_jobs_ready }, target: { type: AverageValue, averageValue: "40" } }
          - type: External
            external: { metric: { name: asp_jobs_oldest_ready_seconds }, target: { type: AverageValue, averageValue: "60" } }
```

## PgBouncer

`deploy/pgbouncer/pgbouncer.ini` is the tested configuration (PgBouncer 1.26.1): transaction pooling,
`max_prepared_statements = 200` (required: the services' statements are named and PgBouncer prepares them on
whichever server connection a client gets), `default_pool_size` 40 per database and user, `max_client_conn` 2000
(the sum of `DATABASE_MAX_CONNECTIONS` over every replica, with room for a rolling update), no reset query,
`query_wait_timeout` 30 s, `idle_transaction_timeout` 120 s (two `JOB_LEASE_SECS`: a service whose host vanished keeps its
locks no longer). Services: `DATABASE_URL` through PgBouncer, `DATABASE_PGBOUNCER=on`; the migrations go
to PostgreSQL itself (`fiscenvo-asp migrate` with the direct URL, or `DATABASE_DIRECT_URL`).

* docker compose: add the profile `pgbouncer` to `cluster` (`ASP_DB_HOST=pgbouncer ASP_DB_PORT=6432
  DATABASE_PGBOUNCER=on`, see the header of docker-compose.yml); `scripts/dev-setup.sh` writes its password file.
* Tests: `make test-pgbouncer` runs every suite through a PgBouncer container (each test in a database of its own;
  `migrate` directly); what it covers is in [SECURITY-TESTS.md](SECURITY-TESTS.md#pgbouncer-and-transaction-pooling).
* Kubernetes: run PgBouncer as its own Deployment (or the managed database's pooler) with the same settings;
  the Secret `asp-db` keeps `url` (PgBouncer) and `direct-url` (PostgreSQL, for the migrate Job).

## Database

* One PostgreSQL primary (managed; for the UAE in a UAE region), optionally a streaming replica for `DATABASE_READ_URL` (only `asp-api`,
  `asp-smp`, which are not ready without it, and `fiscenvo-asp service-report` read from it).
* **Replication for production has to be synchronous.** PostgreSQL's standbys are asynchronous by default: a failover then loses
  the last transactions that the primary had confirmed. A client holds a `202` for an invoice that no longer exists, another
  access point our signed receipt for one that its buyer never sees, and neither sends it again. Set
  `synchronous_standby_names`, with two standbys for instance `ANY 1 (a, b)`, so that the loss of one does not stop the writes,
  and leave `synchronous_commit` at `on`. Managed services call it Multi-AZ (Amazon RDS), zone-redundant high availability (Azure)
  or regional availability (Cloud SQL); their additional read replicas are asynchronous, and none to fail over to.
* PgBouncer in transaction mode in front of the services is supported and tested ("PgBouncer" above); `migrate`
  goes to the database directly.
* Sizing: the sum of `DATABASE_MAX_CONNECTIONS` over all replicas (default 10 each) must fit PostgreSQL's (or
  PgBouncer's) limit. Workers use about one connection per two running jobs at peak.
* Backups and point-in-time recovery: docs/OPERATIONS.md. The object store needs its own versioning/backup policy
  (S3 versioning or replication, for the UAE within its regions); objects are useless without `ARCHIVE_KEYS`.
* The large append-only tables are monthly partitions, created ahead and dropped whole after retention:
  ARCHITECTURE.md, "Database"; OPERATIONS.md, "Retention".

## Measured performance

The full methodology, open-loop steady-state latency, overload shedding, PgBouncer economics, PostgreSQL 18 HA
failover, micro-benchmarks, memory breakdown, and three-continent real-host runs are in [BENCHMARK.md](BENCHMARK.md).
Summary of the compose cluster on one 8-vCPU machine (2× `asp-api`, 2× `asp-ap`, 1× `asp-smp`, 1–3× `asp-worker`,
PostgreSQL 18.7, MinIO, 5× repeated 300-invoice bursts; end to end = API submit → AS4 delivery → buyer ack → MLS `AP` →
both Tax Data Documents accepted by corner 5):

| Workers (CPU each) | Docs/min median (min–max) | Scaling | e2e p50 / p95 / p99 (med) | Submit/min (med) | Submit p50 / p95 (med) | Host CPU busy (steal) |
| -----------------: | ------------------------: | ------: | ------------------------: | ---------------: | ---------------------: | --------------------: |
| 1 (unlimited) | 2 765 (2 468–2 979) | ×1.00 | 6.02 / 6.30 / 6.37 s | 20 285 | 92 / 171 ms | 59.6 % (2.8 %) |
| 2 (unlimited) | 3 170 (2 914–3 438) | ×1.15 | 5.14 / 5.57 / 5.58 s | 23 178 | 46 / 179 ms | 57.6 % (1.4 %) |
| 3 (unlimited) | 3 021 (2 728–3 184) | ×1.09 | 5.68 / 5.82 / 5.85 s | 26 050 | 44 / 187 ms | 58.8 % (1.3 %) |

Under 60 s open-loop paced load at 50 % (1 395 docs/min) and 80 % (2 221 docs/min) of single-worker peak, steady-state
end-to-end latency is **64–65 ms** median (**115–167 ms** p95, **698–724 ms** p99) with zero queue buildup. With each
worker capped to 0.5 CPU, throughput scales across 1 → 2 → 3 workers (median **1 338 → 2 800 → 3 317 docs/min**,
×2.48). Inbound AS4 across two `asp-ap` replicas sustains a median of **7 591 messages/min** (~3 795 per replica), with
every signed receipt cryptographically verified. Idle cgroup memory after drain is 18.1–29.5 MiB per `asp-api` /
`asp-ap` / `asp-worker` container (`VmRSS` 33.1–44.2 MiB; `asp-smp` 2.4 MiB cgroup / 15.5 MiB `VmRSS`). With PgBouncer
in transaction mode, peak PostgreSQL backend connections drop 38 % (66 → 41) for a 15.9 % single-host peak throughput
trade-off (2 966 → 2 494 docs/min over 1 000 invoices). Details, storage economics (+60.7 MiB DB and +44.4 MiB / 7 000
objects in MinIO per 1 000 invoices), and per-stage latencies: [BENCHMARK.md](BENCHMARK.md).

## Continuous integration and hardening checks

`.github/workflows/ci.yml` (any CI can run the same commands): `cargo fmt --check`, `cargo clippy -D warnings`,
every suite with throw-away PostgreSQL and MinIO (`scripts/test.sh`, chaos suites included) on PostgreSQL 18 and on 16, the
oldest that is supported (`TEST_POSTGRES=16`), and through PgBouncer, nodes replaced under load from the last release to this
build and back (`scripts/upgrade-test.sh`), `cargo audit`, `cargo deny check` and whether `THIRD-PARTY-LICENSES` is up to date
(`scripts/audit.sh`, `deny.toml`; after a change of `Cargo.lock` run `scripts/licenses.sh`), a short fuzzing run
(`scripts/fuzz.sh short`; ten minutes per target nightly), clients generated from the API description
(`scripts/check-client.sh`: complete, compiled, tried), the image check (`scripts/check-image.sh`: non-root, no shell, runs
read-only without capabilities, has the licences), the list of what is in the image (`scripts/sbom.sh`) and the official rules of
every specification (nightly also the whole PINT AE corpus). Nightly the `Cargo.lock` of the newest release is audited too: a
finding there calls for a release. A release is published only after this workflow has passed for its commit
([RELEASES.md](RELEASES.md)). `crates/asp/tests/hardening.rs` keeps docker-compose.yml
and deploy/k8s at the restricted level (read-only root, no capabilities, no privilege escalation, seccomp,
no service account token, resource limits). `.github/workflows/security.yml` runs CodeQL on the Rust code and the
workflows; `.github/dependabot.yml` proposes dependency, action and image updates weekly. Every action is pinned to
a full commit SHA with its version in a comment (a moved tag cannot change what runs; Dependabot updates both),
the Rust toolchain comes from the runner's `rustup`, and `cargo-fuzz` is installed at a fixed version with its
lock file. Run `actionlint` after editing a workflow. Alerting rules:
`deploy/prometheus/alerts.yml`.

