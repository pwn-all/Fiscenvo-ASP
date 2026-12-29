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

All binaries are in one image (`docker build -t fiscenvo-asp .`, distroless, non-root, read-only); the command picks
the service (`/usr/local/bin/asp-api` …). Each refuses to start on a schema older than its own (run `migrate` first)
and on any inconsistent setting.

## Upgrades

A rolling upgrade: run `migrate` (migrations only add; the previous release keeps working on the new schema), then
roll the services in any order (CI does it under load from the last release, and back: `make upgrade-test`), unless the release says
otherwise in [RELEASES.md](RELEASES.md): [2.2](#from-21-to-22-and-back) and [2.1](#from-20-to-21-and-back) want their workers first, 2.0.1 wants those of 2.0.0
stopped first, and `migrate` once more in the end. Migrations from 0009 on apply to a live database without long strong locks: one that
runs in a transaction sets `lock_timeout` (a migration that would queue behind a long transaction fails and is run again,
instead of blocking every query) and adds foreign keys `NOT VALID` first; indexes on existing tables are built `CONCURRENTLY`,
in files of their own without a transaction;
from 0019 on, a migration that runs in a transaction takes strong locks on one existing table at most, so it never
holds one table while it waits for another (`tests/partitions.rs` checks every new file). 0001-0008 are for an empty database (a fresh installation): they
take strong locks while they build. A service drains on SIGTERM (readiness fails, requests still served for
`SHUTDOWN_DELAY_SECS`, then up to `SHUTDOWN_DRAIN_SECS` to finish); workers hand unfinished jobs back.

Upgrading to partners and the sandbox (migrations 0009–0017): roll **every** worker to this release before you
create the first partner or sandbox account. An older worker knows neither: it would run a sandbox account's jobs
on the real network and deliver a partner's events to the client's webhook. Migrations 0010, 0012, 0015, 0016, 0018, 0026, 0028,
0029, 0031, 0033, 0040 to 0042, 0044, 0051, 0053 and 0056 build indexes with `CREATE INDEX CONCURRENTLY` (writes go on meanwhile; each waits for transactions older than
itself). `migrate` and
`serve` run them under an advisory lock that they poll, so two processes starting at once take turns (`asp::migrate`); the
services only check the schema.

Upgrading from a release older than migration 0021: drain workers older than migration 0021 before running
`fiscenvo-asp migrate` so legacy workers cannot write to the retired `jobs.peer_refused` column after migration 0022
backfills `peer_refusals` (migration 0022 carries over single-transmission `send` and `report` refusals; multi-transmission
`mls` and `peppol_report` refusals from before 0021 did not record which part failed and are not guessed). When
upgrading from before migration 0020, migration 0022 preserves `clients.disabled = true` on carried-over operator
suspensions so still-running pre-0020 API replicas never reactivate suspended accounts during a rolling upgrade or
rollback; drain pre-0020 API replicas before issuing new operator suspensions or reactivations.

Upgrading from a pre-PASR release (migration `0026` or earlier): raise `RETENTION_YEARS >= 7` (and
`MLS_TYPE=ALWAYS_SEND`, `FTA_C5_CONFIRMATION=mls` in production) and run `fiscenvo-asp migrate` first. Because older
`asp-worker` replicas do not recognize `report_withdraw` jobs, either set `ENABLE_TDD_WITHDRAW=false` while rolling
`asp-ap` and `asp-worker` (then flip `ENABLE_TDD_WITHDRAW=true` once every `asp-worker` runs the new binary and run
`fiscenvo-asp document-retry` for any withdrawals requested during cutover), or roll **all** `asp-worker` replicas
strictly before rolling `asp-ap` ([RELEASES.md](RELEASES.md), [OPERATIONS.md](OPERATIONS.md)).

### From 2.0 to 2.1, and back

The workers go first, and back last. A node of 2.1 takes what a worker of 2.0 cannot do: an invoice of more than 500 000
XML nodes (some 7 MB of lines), from a client or from another access point, and a receiver that is found through its
SMP's redirect. At a worker of 2.0 the report of the one and the sending of the other fail for good, whichever node has
taken them (`fiscenvo-asp document-retry <id>` repeats them later). And an access point of 2.0 refuses for good what is
larger than its `MAX_DOCUMENT_BYTES`, also when the new API has taken it for another client of yours. So the order is:
`migrate`, `end-users-deadline`, every `asp-worker`, once no worker of 2.0 is left `asp-ap` and `asp-smp`, and `asp-api`
last. `asp` is the function for your deployment from [Operator commands](OPERATIONS.md#operator-commands), with your name in
`OPERATOR`; the day is explained in [Who your end users are](OPERATIONS.md#who-your-end-users-are).

**On hosts**, as root in the unpacked archive of 2.1. With scaled services the operator's commands have an account of
their own from now on, with the settings and files of `asp-api` and the SMP's certificate (for Oman there is
[more](#docker-compose-the-prod-profile), under `cli`). Where these are on one host:

```sh
E=/etc/fiscenvo-asp
useradd --system --no-create-home --shell /usr/sbin/nologin asp-cli
install -d -o root -g asp-cli -m 0750 $E/secrets/cli
install -o root -g asp-cli -m 0440 -t $E/secrets/cli $E/secrets/api/*
sed 's#/secrets/api/#/secrets/cli/#' $E/api.env | install -o asp-cli -g asp-cli -m 0600 /dev/stdin $E/cli.env
# only where you run an SMP of your own:
install -o root -g asp-cli -m 0440 -t $E/secrets/cli $E/secrets/worker/smp.{pem,key}
printf '\nSMP_%s_PATH=%s' CERT $E/secrets/cli/smp.pem KEY $E/secrets/cli/smp.key >> $E/cli.env; echo >> $E/cli.env
```

Then, with the function `asp` for scaled services:

```sh
install -m 0755 fiscenvo-asp asp-api asp-ap asp-smp asp-worker /usr/local/bin/   # on every host; what runs goes on
systemd-run --pipe --wait -p User=asp-worker -p Group=asp-worker -p EnvironmentFile=/etc/fiscenvo-asp/asp.env \
  -p EnvironmentFile=/etc/fiscenvo-asp/migrate.env /usr/local/bin/fiscenvo-asp migrate
asp end-users-deadline 2027-06-30
systemctl restart asp-worker                 # on every host that has one, and only then,
systemctl restart asp-ap asp-smp             # on one host after the other, and at last,
systemctl restart asp-api                    # on one host after the other
```

`migrate.env` has the database's own address where the services go through PgBouncer
([INSTALL.md](INSTALL.md#6-run-database-migrations); there also `migrate` for the all-in-one process). An all-in-one
process is a worker too: `systemctl restart fiscenvo-asp` in place of the last three lines, and where several run, stop
all of them before the first starts again.

**With Compose**, once `docker-compose.yml` and `deploy/peppol.env` are those of 2.1, as root and with the variables
exported that you start it with. Keep the `docker-compose.yml` of 2.0.1 beside the new one, as `docker-compose.2.0.1.yml`:
the way back needs it. The operator's commands have secrets of their own from now on:

```sh
S=$ASP_SECRETS_DIR
install -d -o root -g 65532 -m 0750 "$S/cli"
install -o root -g 65532 -m 0440 -t "$S/cli" "$S"/api/*
install -o root -g 65532 -m 0440 -t "$S/cli" "$S"/worker/smp.{pem,key}   # where you run an SMP of your own
install -m 0600 "$S/api.env" "$S/cli.env"
```

Then:

```sh
export ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.1.0
docker compose --profile prod run --rm prod-migrate
asp end-users-deadline 2027-06-30
docker compose --profile prod up -d --no-deps prod-worker   # is over when the old ones have stopped
docker compose --profile prod up -d --no-deps prod-ap prod-smp
docker compose --profile prod up -d
```

**On Kubernetes** `kubectl apply -k` alone would roll everything at once, so it finds the Deployments paused (`finished`
is the function [here](OPERATIONS.md#on-kubernetes)). A pod of 2.0 that starts between the `apply` and its turn has the new limits
with its old memory: choose an hour without many large documents.

```sh
k() { kubectl -n fiscenvo-asp "$@"; }
k rollout pause deployment/asp-worker deployment/asp-ap deployment/asp-smp deployment/asp-api
k delete job asp-migrate --ignore-not-found
kubectl apply -k deploy/k8s                                 # or your overlay
k wait --for=condition=complete --timeout=30m job/asp-migrate
asp end-users-deadline 2027-06-30
k rollout resume deployment/asp-worker && finished asp-worker
k rollout resume deployment/asp-ap deployment/asp-smp && finished asp-ap asp-smp
k rollout resume deployment/asp-api && finished asp-api
```

**Clients and partners** may send `end_user` and `directory` with a participant once every `asp-api` runs 2.1: one of
2.0 takes a client's claim, answers `201` and drops both, and refuses a partner's (`422`). What nodes of 2.0 write into the
audit log until the last of them is gone is named by `audit-verify` an hour later, when it is sealed
([OPERATIONS.md](OPERATIONS.md#see-whether-somebody-has-touched-it)).

**Back to 2.0** it is the other way round, and clients stop sending the two fields first:

1. `asp-api`, `asp-ap` and `asp-smp`, with the limits that they had, as 2.0.1 does not bound what many documents of 100 MB
   take at once. The workers and the operator's commands stay at 2.1.
   * On hosts: if you have raised the limits in `asp.env` since, put the old ones back. Install these three programs of
     2.0.1 only, and restart them.
   * Compose: with the file of 2.0.1 (`git show v2.0.1:docker-compose.yml`) in the directory of the present one, as the
     project has to be the same:

     ```sh
     ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.0.1 docker compose -f docker-compose.2.0.1.yml \
       --profile prod up -d --no-deps prod-api prod-ap prod-smp
     ```

   * Kubernetes: `k rollout pause deployment/asp-worker`, delete the Job as above, apply what you had with 2.0.1 (with its
     `config.yaml`, which has none of the new limits), let the operator's commands reach the Internet again, which the
     policies of 2.0.1 do not know, and `finished asp-api asp-ap asp-smp`:

     ```sh
     k patch networkpolicy to-public-internet --type json \
       -p '[{"op":"add","path":"/spec/podSelector/matchExpressions/0/values/-","value":"asp-operator"}]'
     ```

   A worker that runs keeps the settings that it was started with. One that starts now, on a host or on Kubernetes, has
   the old limits: it takes the large documents that are left one at a time.
2. Wait until the workers are through with what was there by then: `SELECT kind, count(*) FROM jobs WHERE done_at IS
   NULL AND created_at < '<the end of step 1>' GROUP BY kind`. What only waits for a receiver that does not answer may
   stay, but for the two cases above, and where there are many large documents: a worker of 2.0.1 opens up to 32 of them at
   once (and with `BLOB_STORE=db`, to delete them, up to 500 that expire), so start it with `WORKER_CONCURRENCY=2` until they
   are through. An open `directory` job may be a deletion: until it is through, the name of a company that has left is public.
3. `asp-worker` and what else there is: with the programs of 2.0.1; with Compose by the command above, without
   `--no-deps` and the three names; on Kubernetes `k rollout resume deployment/asp-worker && finished asp-worker`.
   Workers of 2.0 leave `delay` and `directory` jobs alone, and one that is open counts as work that nobody takes
   (`asp_jobs_oldest_ready_seconds`, the autoscaler), so end them once the last worker of 2.1 has gone: `UPDATE jobs SET
   done_at = now() WHERE kind IN ('delay', 'directory') AND done_at IS NULL`. What the Peppol Directory has not heard is
   not forgotten with them, nor what 2.0 changes without telling it: at the next upgrade `fiscenvo-asp status` names it,
   and `directory-retry` tells it.

As long as everything runs 2.0.1:

* A document that only 2.1 takes is kept, but one larger than the old `MAX_BODY_BYTES_IN_FLIGHT` (64 MiB, if you had not set it)
  cannot be read (`GET /v1/documents/{id}/xml` is answered `503`), and of one with more than 500 000 XML nodes no report can be
  corrected or withdrawn, should its client cancel it: that fails, and `document-retry` sends it once you are at 2.1 again.
* Move no participant that is in the Peppol Directory to another provider: 2.0.1 does not take its entry out, and nobody may do that
  any more once the next provider has the company.

### From 2.1 to 2.2, and back

There is nothing to configure, and a Compose file of 2.1 does. The commands are those
[from 2.0 to 2.1](#from-20-to-21-and-back) with the archive, the image (`ASP_IMAGE=ghcr.io/pwn-all/fiscenvo-asp:2.2.0`) or the
manifests of 2.2, without the operator's account and secrets, which you have by now, and without `end-users-deadline`. Their order
is the same too: `migrate`, every `asp-worker`, once no worker of 2.1 is left `asp-ap` and `asp-smp`, and `asp-api` last. This time
because a document that an access point has refused each time that it went out is another message when 2.2 sends it again: a worker
of 2.1 would send that one under the id of the first, to be refused once more. Where one process does everything, stop every such
process of 2.1 before the first one of 2.2 starts.

* **Clients** use what is new once every `asp-api` runs 2.2. One of 2.1 answers `404` to `/retry`, checks by the rules of
  today whatever `?on=` says, and refuses a JSON document that names its `specification`.
* **What an access point has refused before the upgrade** stays the same message when the document is sent again, as nobody
  has counted its attempts. An access point that remembers what it has refused refuses it again, and `repair` says `operator`
  then: its operator has to forget the message id, which `document-show` has, or the client issues the sale anew under another
  number, and first cancels this document where a tax authority has it.

**Back to 2.1**, clients go first: no `/retry`, `?on=` or `specification` any more, and no client that was generated from the
reference of 2.2, as the answers of 2.1 lack the new fields. Nobody runs `document-retry` of 2.2 any more either:

1. `asp-api`, then `asp-ap` and `asp-smp`: on hosts with these programs of 2.1.0, with Compose by its image, on Kubernetes
   with what you had, once the Job `asp-migrate` is deleted as above, and while the other Deployments are paused. The workers stay
   at 2.2.
2. Wait until no document is on its way as another message than its first one, whose id a worker of 2.1 would give it:

   ```sql
   SELECT count(*) FROM documents d JOIN jobs j ON j.ref_id = d.id
    WHERE d.send_no > 0 AND j.kind = 'send' AND j.done_at IS NULL;
   ```

3. `asp-worker`. (Where one process does everything, leave out the first step, and stop every such process of 2.2 here before
   the first one of 2.1 starts.)

As long as 2.1 runs, leave alone what has failed as such a message (`SELECT id FROM documents WHERE send_no > 0 AND state =
'failed'`). Where an attempt had no answer its receiver may have it, and could take what `document-retry` of 2.1 sends for
another one.

### Specifications and tax authorities: on, off and back

Upgrading to other specifications (migrations `0034` to `0045`): run `migrate` with the new `COUNTRY` or
`PEPPOL_SPECIFICATIONS`, so that it stores their validation rules (it needs `repo1.maven.org` on port 443, or
[`rules-import`](CONFIGURATION.md#country)): `asp-api` and `asp-ap` do not start without them. With `DATABASE_READ_URL`, let the replica catch up with
the migration before you roll `asp-smp` (its lookups answer `503` until then). Roll **every** service to this release before you
set `PEPPOL_SPECIFICATIONS`. Turn a specification on in every `asp-ap` and `asp-worker` first, then in `asp-smp`, then in
`asp-api`, and only then verify its first participant: an access point without it refuses its documents for good
(`PEPPOL:NOT_SERVICED`), a document sent before the SMP publishes it fails for good, and a worker or operator command
without it does not register a participant that has no other.

To turn a specification off (not the last one: an empty setting means those of `COUNTRY`, `pint-ae` by default; not `pint-ae` once there was a UAE participant
outside the sandbox or while a `report` or `report_withdraw` job of a sandbox account is open; nor `pint-om`, or `bis-billing-3`
with `SK_C5_PARTICIPANT`, once there was an Omani or a Slovak participant). A participant whose sales go to MyInvois or IRAS is told
`exempt` first (`fiscenvo-asp participant-tax-id <id> exempt`), once its documents are through:

1. let nothing new in: take it out of `PEPPOL_SPECIFICATIONS` of `asp-api` and of your operator commands, and wait until the
   old `asp-api` processes are gone;
2. wait until none of its documents is still to be sent (`SELECT count(*) FROM jobs j JOIN documents d ON d.id = j.ref_id
   WHERE j.done_at IS NULL AND j.kind IN ('clear', 'send', 'iras') AND d.doctype LIKE ANY ('{%<its CustomizationID>%,%<its self-billing one>%}')`)
   and no participant is `pending`. One that failed can still be sent later (`document-retry`): it was accepted before;
3. take it out of `asp-smp` and wait until no more of its documents arrive (senders cache their lookups): a participant
   removed before that refuses them for good;
4. remove or migrate the participants that have no other
   (`fiscenvo-asp participant-list --status registered` names the specifications of each): they would stay registered, but
   senders would find no document type for them;
5. take it out of `asp-ap` and `asp-worker`.

All-in-one processes do everything at once. Have the clients stop, and stop the old processes before you start the new ones,
to turn a specification on or off; to turn one off without refusing documents of senders with a cached lookup, run
`asp-smp` on its own for the change.

There is no way back to an older release once there was a participant of Oman, or with `SK_C5_PARTICIPANT` one of Slovakia,
outside the sandbox: their reports may still have to be corrected or withdrawn, only this release can do that, and no service
starts without their settings. For the others:

An older release takes every participant for a UAE one: its SMP would publish PINT AE for a participant of another
country, and its worker would not know the country of a sender that was removed. So before you go back to an older
release, on this one:

1. let no new foreign document in: have the clients whose sales go to MyInvois or IRAS stop, wait until no `clear`, `send`
   or `iras` job is open (a sale goes to IRAS once it is sent) and tell their participants `exempt` (no service starts without the connection before that); then set
   `PEPPOL_SPECIFICATIONS=pint-ae` on `asp-api` alone and wait until its old
   processes are gone (with the all-in-one process, have the clients stop instead), and verify or migrate in no participant
   of another country. A service that ran without `pint-ae` first adds it (below): the older release needs those settings
   too;
2. wait until no `send`, `clear`, `iras` or `smp_register` job is open (`fiscenvo-asp status` counts the open ones by kind);
3. set `PEPPOL_SPECIFICATIONS=pint-ae` on `asp-smp` too and wait until no more foreign documents arrive: a participant
   removed before that refuses those of senders with a cached lookup for good (as it does where `asp-smp` cannot be set
   apart);
4. remove the participants of other countries (`fiscenvo-asp participant-remove <id> <reason>`) and wait until each is `deleted`
   (`delete_failed`: the SML has not confirmed it; look into the failure, [OPERATIONS.md](OPERATIONS.md), and remove it again),
   with `DATABASE_READ_URL` on the replica too;
5. restart `asp-ap`, so that no document is still being received for them, and wait until no `mls` job is open.

Do not retry their documents on the older release. It states `AE` as your own country in every MLS and Peppol report: with
another `COUNTRY` there is no way back to it.

Adding the reports of Oman (`pint-om`) or Slovakia (`SK_C5_PARTICIPANT`): set the corner 5 in **every** service, `asp-worker` first and
`asp-api` last. Only documents submitted from then on are reported. As with `pint-ae` there is no way back once there was such a
participant outside the sandbox: no service starts without the setting. MyInvois and IRAS can be turned off again once no
participant has a `tax_id` other than `exempt`, no `clear` or `iras` job is open and no sale for IRAS is still to be sent; so
can their specifications.

Adding `pint-ae` to a service that ran without it: turn it on as above, with the UAE settings (`FTA_C5_PARTICIPANT`,
`FTA_REPORTING`, `MLS_TYPE`, `RETENTION_YEARS` of at least `7`, and in the worker `SML_SMP_ID` with the certificate and key of
your own SMP), in **every** service and in `asp-api` last: once that has taken the first claim of a UAE
participant outside the sandbox, no service starts without `pint-ae`. Before that, see that the service at
`VALIDATOR_URL`, if you have one, runs the rules of PINT AE when asked with `?pint=` ([CONFIGURATION.md](CONFIGURATION.md)): that answer
does not say which rules ran, so nothing here notices others. A worker without `pint-ae` leaves the FTA reports to the
others.

## What Peppol asks for

The Peppol Service Level Requirements 1.0.1 (1 and 2; [ACCREDITATION.md](ACCREDITATION.md), requirement 35) ask an access point to
take documents of 100 MB and not to end a connection for 120 s because nothing moves on it, an SMP for 20 s. The defaults are lower,
so that a small installation needs little memory: a production service says at its start which of them are below that, and goes on.
`deploy/k8s` and the Compose profile `prod` are set to it (`deploy/peppol.env`, where your own settings win, and
`HEADER_READ_TIMEOUT_SECS` of `asp-ap` and `asp-smp` in `docker-compose.yml` itself):

| Setting | Default | Peppol asks for | `deploy/k8s`, profile `prod` |
| ------- | ------: | --------------: | ---------------------------: |
| `MAX_DOCUMENT_BYTES` | 20 MiB | 100 MB | 100 MiB |
| `MAX_BODY_BYTES_IN_FLIGHT` | 64 MiB | – | 201 MiB: 2 × `MAX_DOCUMENT_BYTES` + 1 MiB, the least that goes with it |
| `HEADER_READ_TIMEOUT_SECS` | 10 | 120 (`asp-ap`), 20 (`asp-smp`) | the same; `asp-api` keeps the 10 |
| `REQUEST_TIMEOUT_SECS` | 120 | 120 | 300 |
| `HTTP_TIMEOUT_SECS` | 60 | 120 | 120 |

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
everything needs the sum. A host with less memory is better off with the defaults: a larger document is
refused then, with `413` or `EBMS:0303`.

**Not every document of 100 MB is taken.** Whatever the settings say, a document has at most a million XML nodes. An invoice of
nothing but lines has that many at about 11 MB; what is larger than that has to be so by its attachments.

**100 MB take their time.** Our receipt for them took 2.3 to 3 s after the last byte, where Peppol allows 2: the
[service report](OPERATIONS.md#service-levels) will list it. To send them, a worker needs a line of more than 1 Mbit/s (a job has five
times `HTTP_TIMEOUT_SECS`).

**Patience has a price.** Somebody who sends the head of a request and then nothing holds one of the `MAX_CONCURRENT_REQUESTS` (64) of
`asp-ap` for two minutes instead of ten seconds. So let what stands in front take the whole request before it passes it on, and limit
the connections of each address there. The patience with the sender is then its own:

* ingress-nginx takes the whole request by default. Set `client-body-timeout: "120"` in the controller's ConfigMap (it has 60);
  `deploy/k8s/ingress.yaml` has the rest.
* nginx the same: `client_max_body_size 201m; client_body_timeout 120s; proxy_read_timeout 310s;`.
* Caddy with `request_buffers 201MiB` in `reverse_proxy`.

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

```sh
ASP_PROD_ENV_FILE=/etc/fiscenvo-asp/asp.env ASP_SECRETS_DIR=/etc/fiscenvo-asp/secrets \
  ASP_IMAGE=registry/fiscenvo-asp:2.2.0 docker compose --profile prod up -d
docker compose run --rm prod-cli status   # with the same three variables
```

## Kubernetes

`deploy/k8s/` is a kustomize base: `kubectl apply -k deploy/k8s` after the Secrets exist. It has:

* namespace `fiscenvo-asp` with the `restricted` Pod Security Standard;
* `asp-config` (ConfigMap) with the non-secret settings — set the real public URLs, bucket and region in an overlay;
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
* Services, an Ingress for the `nginx` class (TLS ends there: a public CA, TLS 1.2+, short header timeouts; the
  AS4 host (`/as4`, and `/edelivery/as4` for eDelivery partners) must allow bodies of 2 × `MAX_DOCUMENT_BYTES` + 1 MiB; proxy timeouts 310 s, above
  `REQUEST_TIMEOUT_SECS`; [what else it has to be told](#what-peppol-asks-for)); behind it every connection comes from the ingress
  pods, so `MAX_CONNECTIONS_PER_IP` is raised to 4096;
* PodDisruptionBudgets (`minAvailable: 1`);
* HorizontalPodAutoscalers: CPU for all; for the workers also the queue (`asp_jobs_ready` per worker, and
  `asp_jobs_oldest_ready_seconds`, one worker per minute of waiting, both `AverageValue`) as External metrics — this needs an external metrics adapter, e.g.
  prometheus-adapter with rules exposing `max(asp_jobs_ready)` and `max(asp_jobs_oldest_ready_seconds)` (every worker
  reports the same cluster-wide value); without it the HPA scales on CPU. Or use KEDA ("Autoscaling" below);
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

The manifests are validated with kubeconform (Kubernetes 1.31 schemas, strict) and on a kind cluster (Kubernetes
1.37: a server-side dry run of every object, and `asp-ap` started with `PEPPOL_STAGE=production` and real Secret
volumes; without `fsGroup` and `defaultMode` Kubernetes mounts them `0644` and the service refuses the key).

### Secrets (never in git)

Create them from your secrets manager (or with sealed-secrets / external-secrets); names and keys the manifests use. Outside
the UAE leave `fta-c5-participant` empty and set `COUNTRY` in `config.yaml`, in Oman with `OM_C5_PARTICIPANT`, in Slovakia with
`SK_C5_PARTICIPANT`. The manifests have no Secret for MyInvois or IRAS: give `asp-worker` theirs ("The services" above) in an
overlay. The others:

```sh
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

## Autoscaling the workers on the queue (KEDA)

`deploy/k8s-keda` is the base with the workers scaled by [KEDA](https://keda.sh) 2.x instead of the base's HPA:
`kubectl apply -k deploy/k8s-keda` once KEDA is installed and the Secret `asp-db` has the key `keda-url` (a
read-only database role is enough; through PgBouncer or direct). The ScaledObject has three triggers, the largest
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

