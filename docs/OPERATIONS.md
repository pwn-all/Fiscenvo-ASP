# Operations runbook

## Components

| Component | Port | Exposure |
| --------- | ---- | -------- |
| Client API (`/v1`) | `API_ADDR` (8080) | Public over https (behind a TLS terminator / load balancer) |
| AS4 access point (`POST /as4`; with `EDELIVERY_PARTNERS_PATH` also `POST /edelivery/as4`) | `AP_ADDR` (8081) | Public on **443** with a publicly trusted TLS certificate (Peppol Policy for Transport Security 1.1.0: TLS 1.2+, Mozilla NSS root, SSL Labs grade A) |
| SMP read API | `SMP_ADDR` (8082) | Public on **443** (SMP 1.4.0: TLS mandatory) |
| Ops (`/healthz`, `/readyz`, `/metrics`) | `OPS_ADDR` (9090) | Internal only |
| PostgreSQL | 5432 | Internal only |
| Object store (`BLOB_STORE=s3`) | 443 | Internal / private endpoint, in a region that your country's rules allow (in the UAE a UAE region) |

The client API answers three paths without a key: `/healthz` (liveness, for load balancers), `/v1/openapi.json`
(the API reference) and `/v1/json-document.schema.json` (the JSON document's schema). The last two are static,
hold no client data and may be cached for an hour (`Cache-Control: public, max-age=3600`); every other answer is
`no-store`.

In production each part runs as its own service with its own replicas (`asp-api`, `asp-ap`, `asp-smp`,
`asp-worker`; [DEPLOYMENT.md](DEPLOYMENT.md)); `fiscenvo-asp serve` runs them all in one process for development
and small installations. Any replica can serve any request, workers share the queue (a document is sent and
reported once whatever the number of workers), one worker at a time runs the periodic tasks (leader lease), and
rate limits and quotas hold across all replicas.

TLS is terminated in front of the service (cloud load balancer, or a reverse proxy such as Caddy or nginx on the
host). Peppol's message-level security (signatures, encryption, receipts) does not depend on it. Slow clients are
cut off by the service's own listeners as well, whatever is in front: request heads and idle kept-alive connections
within `HEADER_READ_TIMEOUT_SECS` (10 s), request bodies at `BODY_MIN_RATE` (8 KiB/s) and at least half their own
pace so far once a large body has burst in, never more than that time
behind, peers that take
none of an answer for `HEADER_READ_TIMEOUT_SECS` or take it slower than `BODY_MIN_RATE` (counting only the time the
service waits on them, never more than `HEADER_READ_TIMEOUT_SECS` ahead, each answer on a kept-alive connection
afresh, so a proxy's pooled connection is never cut for earlier answers' waits), at most
`MAX_CONNECTIONS` per listener and `MAX_CONNECTIONS_PER_IP` per peer address (behind a terminator every connection
comes from its addresses: raise it accordingly, and keep the terminator's own header timeout, e.g. Caddy
`servers { timeouts { read_header 10s } }`, nginx `client_header_timeout 10s`, and per-address limits). The service
also limits concurrent requests per listener (`MAX_CONCURRENT_REQUESTS`; a streamed answer, an archive export,
keeps its slot until it is sent), request body bytes in memory at once per listener (`MAX_BODY_BYTES_IN_FLIGHT`,
before authentication: an AS4 sender is authenticated by the message itself), as many bytes of answers over 64 KiB
waiting for slow readers (an account's first answer whatever its size, more of them within a quarter, so one tenant cannot fill the listener's pool; static files
such as the OpenAPI document hold no memory of their own and take no room; an answer that does not fit gets `503`
with `Retry-After` when its request stored nothing, and otherwise is sent holding its request slot) and the time per request, body included
(`REQUEST_TIMEOUT_SECS`). A body over the size limit, whether it says so first or not (chunked), is read and dropped for at most
`HEADER_READ_TIMEOUT_SECS`, holding no request slot, so that the client can read its `413`; one that takes longer meets a closed
connection. HTTP/1.1 is served, and 1.0, but no HTTP/2 (AS4 and SMP are HTTP/1.1; terminators speak it upstream).

Stopping: `SIGTERM` (what container runtimes send) or `SIGINT` makes `/readyz` fail at once. A process that runs jobs begins no
more of them, and lets the running ones finish within `SHUTDOWN_DRAIN_SECS`; it hands the others back (another worker takes them
at once, the attempt not counted), and the leader lease. Requests are served all that time, and for `SHUTDOWN_DELAY_SECS` at
least (load balancers stop sending). Only then it stops accepting connections, finishes the requests that it has in hand, and
exits with 0: a restart of one process for everything is away for the moment between the two processes, not for as long as its
slowest receiver takes (up to 15 s more while a client still sends or fetches something large, and is cut off then). A job cut
off by a hard kill is taken over when its lease expires (`JOB_LEASE_SECS`, 60 s; the lease is renewed while the job runs); on
its last attempt it ends then, and its document or report is `failed`, unless the receiver's signed receipt is stored already.

## Operator commands

Everything that only the operator may do is a command, `fiscenvo-asp <command>`: nothing of it goes over HTTP. Without a command,
or with an unknown one, it prints them all; the chapters below use those that they need. What the person on call asks and does:

| Command | |
| ------- | - |
| `status` | What needs somebody now, on one screen: the queue and its workers, who does not answer, what was given up, overdue and refused reports, overdue status messages, participants, the monthly Peppol reports, certificates, end users. The exit code is 1 when anything does. (Not a sale that IRAS has refused: its seller corrects that there, [API.md](API.md#singapore-iras-afterwards)) |
| `document-find <what>` | The documents with this number, UUID, SBDH instance id or AS4 message id (theirs or ours, also that of a report or a status message; of a status message to us the AS4 message id, since release 2.1), or of this participant: those in its own account, and in the other accounts those of the last 30 days; the newest 100. The AS4 message id of what came to us is known for 400 days: look for an older document by its SBDH instance id. By its number you find the document that counts now; one that a correction has replaced, by its UUID |
| `document-show <document-id>` | What has failed and what helps, as its client reads it ([API.md](API.md#why-a-document-has-failed)); its way in time order, its messages with the ids that the other side sees and with its answer, its jobs with the attempts, the last error and the next attempt |
| `document-retry <document-id>`, or `--failed-since <time>`, or `--reports-unanswered` | Sends again what was given up, one document or all of them; one document that only waits for its next attempt, at once ([Incidents](#incidents)) |
| `mls-list`, `mls-send`, `mls-end` | Our status messages that an access point does not take: list them, send them now, end them ([Incidents](#incidents)) |
| `client-list`, `client-show <client-id>` | The accounts; one of them with its keys (never the secret), its participants and what became of its documents |
| `participant-list` | The participants, with `--client <client-id>`, `--status <status>` or `--unpublished` some of them; `untold` is what [the Peppol Directory](#verifying-participants) has not heard yet |
| `participant-remove <participant-id> <reason>` | [Takes one off the network](#removing-a-participant) |
| `directory-retry` | Tells the Peppol Directory what it has not heard yet ([Incidents](#incidents)) |
| `peppol-reports` | The monthly reports to OpenPeppol, and with `--resend <YYYY-MM>` one of them again ([Incidents](#incidents)) |

Each prints text for people, and with `--json` the same for a program. Neither says what is in a document, but both name companies
and invoice numbers: treat them like the log. What they change is in the audit log, under your name: `export OPERATOR="Jane Doe"` in
your shell, or `--by` ([Who did what](#who-did-what)). They answer within seconds with millions of documents too.

A command needs the settings of the service and the secrets of `cli` in [DEPLOYMENT.md](DEPLOYMENT.md#docker-compose-the-prod-profile).
Define the one of these that is yours in your shell (`bash`; in `zsh` say `setopt interactivecomments` first), and type `asp` where
this document says `fiscenvo-asp`: `asp status`. Each passes `OPERATOR` on. (Not for [`ready`](#monitoring), which asks a service at its own address.)

* On a host that [INSTALL.md](INSTALL.md) has set up, as root, with the all-in-one process:

  ```sh
  asp() { systemd-run --quiet --pipe --wait --collect --setenv=OPERATOR -p User=fiscenvo-asp -p Group=fiscenvo-asp \
    -p EnvironmentFile=/etc/fiscenvo-asp/asp.env /usr/local/bin/fiscenvo-asp "$@"; }
  ```

  and with scaled services:

  ```sh
  asp() { systemd-run --quiet --pipe --wait --collect --setenv=OPERATOR -p User=asp-cli -p Group=asp-cli \
    -p EnvironmentFile=/etc/fiscenvo-asp/asp.env -p EnvironmentFile=/etc/fiscenvo-asp/cli.env /usr/local/bin/fiscenvo-asp "$@"; }
  ```

  A file that a command reads needs its full path, and has to be readable for that user; `-` is what you pipe into it:
  `asp end-user-set <participant-id> - < record.json`. (Up to 2.2.0 only the path works here.)
* With Compose, and the variables that you start it with (`ASP_PROD_ENV_FILE`, `ASP_SECRETS_DIR`, `ASP_IMAGE`), in its
  [`.env`](DEPLOYMENT.md#docker-compose-the-prod-profile) or exported:

  ```sh
  # /srv/fiscenvo-asp: the directory of your docker-compose.yml
  asp() { docker compose --project-directory /srv/fiscenvo-asp run --rm -T -e OPERATOR prod-cli "$@"; }
  ```

  It reads a file from a pipe (`-`), or from `$ASP_SECRETS_DIR/cli/`, which is `/run/secrets/asp/` for it.
* On Kubernetes each command is a Job, made from the suspended CronJob `asp-operator`; it needs `jq`:

  ```sh
  asp() (
    k() { kubectl -n fiscenvo-asp "$@"; }
    job=asp-operator-$(od -An -N6 -tx1 /dev/urandom | tr -d ' ')
    gone() { k delete job "$job" --ignore-not-found --cascade=foreground >&2 ||               # (it waits until its pod has ended)
        echo "$job is still there, and runs as soon as it can: delete it" >&2; exit "$1"; }
    trap 'gone 130' INT        # Ctrl-C: it would still run by itself as soon as it can
    k create job "$job" --from=cronjob/asp-operator --dry-run=client -o json \
      | jq '.spec.template.spec.containers[0] |= (.args = $ARGS.positional | .env += [{name: "OPERATOR", value: $by}])' \
          --arg by "${OPERATOR:-}" --args -- "$@" | k create -f - > /dev/null || gone 1
    said= lost=0
    while :; do
      ended=$(k get job "$job" -o jsonpath='{.status.conditions[*].type}') && lost=0 || lost=$((lost + 1))
      case $ended in *Complete*|*Failed*) break ;; esac
      [ $lost -lt 60 ] || { echo "$job: nothing is known of it for a minute, perhaps it has run" >&2; exit 1; }
      sleep 1
      # Why its pod does not start, as long as it does not:
      why=$(k get events --field-selector type=Warning,reason!=BackoffLimitExceeded \
        -o custom-columns=:involvedObject.name,:message | grep "^$job" || true)
      [ "$why" = "$said" ] || echo "$why" >&2; said=$why
    done
    k logs "job/$job" || exit
    [ "$(k get job "$job" -o jsonpath='{.status.succeeded}')" = 1 ]
  )
  ```

  Ctrl-C takes back only a command that has not begun. One that runs goes on for up to 30 s, and `asp` waits for that: what it has
  changed is in [the audit log](#read-the-log), and of a step that only begins there see what has become before you repeat it.

  What it prints is in the pod's log, and so wherever you collect logs. `key-create`, `partner-key-create` and `keygen` print a key,
  which does not belong there; and of more than 10 MiB `kubectl logs` has
  [only the end](https://kubernetes.io/docs/concepts/cluster-administration/logging/#log-rotation): an `audit-export` may be that
  long, and `audit-verify` where it has very many entries to name, as after a rollback of days. Run these in a pod of `asp-api`,
  which has the secrets for it, but not your `OPERATOR`:
  `kubectl -n fiscenvo-asp exec -i deployment/asp-api -- /usr/local/bin/fiscenvo-asp key-create … --by "<your name>"`
  (`keygen` needs none: as long as there is no such pod, `docker run --rm <image> keygen`). A file that a command reads goes
  into the Secret `asp-operator-files` first, also the key for `participant-migrate-out`, which prints one when it gets none:

  ```sh
  ( kubectl -n fiscenvo-asp create secret generic asp-operator-files --from-file=smp-new.pem || exit
    trap 'kubectl -n fiscenvo-asp delete secret asp-operator-files || exit 1' EXIT; trap 'exit 130' INT
    asp sml-smp-certificate /run/secrets/asp/files/smp-new.pem 2027-02-10 )
  ```

  (`already exists`: another command is reading it at this moment, or one from before was left. Look, delete it then, and repeat.)

  Only the archives of `rules-import` are too large for that: run it like `key-create`, with `-` as the file. (Before the first
  start `asp-api` does not run without them. Then run it on any host that reaches the database, with the settings of `asp-api`.) And
  `participants-republish` (Oman) needs the access point's key: run it in a pod of `asp-worker`. `migrate` is no command for it but the
  Job `asp-migrate`, which goes to PostgreSQL itself where the services use PgBouncer.

## First start

```sh
fiscenvo-asp keygen                       # twice: ARCHIVE_KEYS (as k1:<value>) and API_KEY_PEPPER
fiscenvo-asp migrate                      # validates the settings that it uses, applies the migrations (only this
                                          # and `serve` migrate; the other commands need a current schema), stores the
                                          # rules of specifications other than PINT AE (CONFIGURATION.md, "Country")
fiscenvo-asp sml-smp-register <public IP of your SMP>      # once, where you run an SMP: the SML has to know it, and
fiscenvo-asp sml-address-register                          # once: our own address, for the status messages. Both before the
                                          # first participant, whose registration fails otherwise ("SML management" below)
fiscenvo-asp client-create "Falcon Trading L.L.C"          # prints the client id
fiscenvo-asp key-create <client-id> documents:write,documents:read,participants:write,participants:read,webhooks:write,archive:read "Fiscenvo"
                                          # prints the API key once; give it to the client over a secure channel
fiscenvo-asp serve
```

In production a command that changes something wants to know who you are: add `--by "<your name>"`, or set `OPERATOR` in your
environment ([Who did what](#who-did-what)). The examples in this document leave that out.

### Verifying participants

A client registers its company with `POST /v1/participants`; the participant is `unverified` and can do nothing
until the operator has checked that the client really is that company (in the UAE the TRN certificate from EmaraTax and the
trade licence, elsewhere its country's register; the person signing the contract), because whoever holds a participant sends
invoices and tax reports under that identifier and receives its invoices. Then:

```sh
fiscenvo-asp participant-pending                   # id, TIN, name, client, partner, when, the partner's evidence, country, specifications, the number of the record, what it lacks
fiscenvo-asp end-user-evidence <participant-id>    # the company's record, to compare with the register, and its number ("record 12 complete")
fiscenvo-asp participant-verify <participant-id> --against "EmaraTax, TRN certificate" --record 12
                                                   # pending -> registered in the SML by the job worker
fiscenvo-asp participant-reject <participant-id> <reason>   # the claim is removed; the client and partner see why
```

In production `participant-verify` refuses while [the company's record](#who-your-end-users-are) lacks something, and says what, and
wants to know what you checked it against, and which version of it: `--record` is the number that `end-user-evidence` printed with what
you have compared. Has the client changed it since, the command refuses, and nobody is taken on whom nobody has looked at. In the test
stage it asks for none of this. A registration that failed is repeated with the same command, without both as long as the check stands.

Another client's unverified claim on the same TIN does not block a verified one; a TIN can be verified for one
client only. A partner's submission carries its evidence (EmaraTax reference, trade licence, contact); check it
against the source, not against the partner's word, before verifying: the partner hears `participant.verified`,
then `participant.registered` ([PARTNERS.md](PARTNERS.md)). Sandbox participants never come here: they are never
verified or published.

A participant in Malaysia also names its TIN at the tax authority (`tax id` in its line): check that it is the
claimant's too, and that the company has appointed you as its intermediary in the MyInvois portal. The documents of whoever
is verified with a TIN are submitted in that taxpayer's name. `fiscenvo-asp participant-tax-id <participant-id>
<TIN[:registration number]|exempt>` corrects it for the documents still to come. The same holds in Singapore for the GST
registration number: verify the participant once it has activated the submission to IRAS at the national SMP, and set it to
`exempt` when it ends that: nothing is submitted for it from then on, and what still waited becomes `failed`.

`Peppol Directory` in a line, before what the record lacks: with the registration the company's name and country become public, as its
business card in your SMP (`GET /businesscard/{participant}`) and in the [Peppol
Directory](https://directory.peppol.eu). The client asked for it (`directory` in its claim: make sure that the company
agreed), or its country's Peppol authority wants it (Belgium's `0208:`, Germany's public bodies `0204:`;
[COUNTRIES.md](COUNTRIES.md)). `fiscenvo-asp participant-directory <participant-id> on|off` changes it at any time: the
card is there, or gone, at once, and the Directory is told (`on` again repeats that at once). Participants registered
before migration 0055 are off, since nobody asked them: `fiscenvo-asp participant-list --status registered` has `false` under
`directory` for them, also for those that Belgium and Germany want there.

What the Directory still has to hear stays with the participant until the Directory has taken it: its `entry`, or its
`deletion`, under `untold` in `fiscenvo-asp participant-list`, which names a removed participant too until then. A worker tells
it at once and goes on for three days; after that `status` names it, and `fiscenvo-asp directory-retry` tells it, however long
ago it was. So it does after a time with `DIRECTORY_API_URL=off`, in which nobody is told, or when a node of 2.0 has
registered or removed participants meanwhile. With `--all` it also repeats every entry that the Directory has. A deletion is not
sent any more once the SML names another provider for the company, as it would take that one's entry out: should your old entry
still be there then, only that provider can have it changed.

### Who your end users are

Peppol has you know everybody you serve, check that when you take them on, when it changes and at least once a year, and show it
to an authority that asks (OpenPeppol Internal Regulations Part II 5.0.0, §3.3.1 and §3.3.2; Service Provider Agreement 4.0.2,
clause 9.2). The service keeps a record of the company behind each participant, sealed, with every version and every check. The
client or its partner sends it with the claim or later ([API.md](API.md#who-the-company-is)), or you enter it. All of it is
required in production:

| Item of §3.3.1 | In the record | |
| -------------- | ------------- | - |
| 1. Legal identifier and its type | `legal_id` | It has to be active in its register. Of a public body without one, another official code. |
| 2. Legal name | `legal_name` | As the register has it. The participant's `name` may be one it trades under. |
| 3. Legal address | `address` | At least the country, and the territory where there are any. |
| 4. What it receives and sends | – | The participant's `specifications`, those of them that the service exchanges now. |
| 5. Its identifiers, with the name behind each | – | All participants of the client. |
| 6. How to reach it | `contact` | A name with an e-mail address or a phone number; in Australia and New Zealand both (A-NZ Guidance Note 10). |
| 7. Proof that the company itself gave all this | `proof_of_ownership` | In words. The Dutch authority (NPA best practice 2.4, §6) takes a small payment from the company's account, the representative's name in the trade register, or an electronic identification. |
| – | `signatory` | Who signed, and what shows that they may: the authority requirements of Finland (§2) and Norway (§1) ask for it. |
| 8. Intermediaries | `intermediaries` | Each with identifier, name and country; `[]` when there is none. A partner is one. |
| – | `consent` | To being registered: which text, when, by whom. The authority requirements of the UAE and Singapore (§1) want it explicit; in Oman (§1) the company gives it in the Fawtara portal. |
| – | `agreement_date` | Of the contract that clause 9.2 describes, with you or with the intermediary. |

It is personal data in part: write what you have seen, no numbers of identity documents. The sources, read on 27 December 2026:
[Internal Regulations](https://openpeppol.atlassian.net/wiki/spaces/AF/pages/3963191334),
[Service Provider Agreement](https://openpeppol.atlassian.net/wiki/spaces/AF/pages/2889089036),
[authority requirements](https://openpeppol.atlassian.net/wiki/spaces/AF/pages/2889318401),
[A-NZ Guidance Note 10](https://github.com/A-NZ-PEPPOL/Guidance-documents/blob/master/GuidanceNote10_EndUserIdentification.md),
[the Dutch authority's best practice](https://www.peppolautoriteit.nl/site/binaries/site-content/collections/documents/2025/08/13/end-user-identification-best-practice/eui-best-practise-npa-v2-4.pdf).

```sh
fiscenvo-asp end-user-set <participant-id> record.json   # any of the items, as in the API; - reads from a pipe
fiscenvo-asp participant-checked <participant-id> --against "brreg.no" --record 12   # compared again: due again in a year
fiscenvo-asp end-users-due                         # whose record lacks something, whom nobody has checked yet, and who is due within 30 days
fiscenvo-asp end-user-evidence <participant-id>    # everything with its history, by the items above: for you to compare, and for an authority
```

A check is yours to make: print the record, compare it with the register, then say so, with the number that the record had. The
client reads what `--against` says, and not who of you it was. When it has changed the record in between, the check is refused:
look at the new version. A change by anybody makes the participant due for a check at once, a year does too, and it stays on the
network meanwhile. Work through `end-users-due` every month: it lists who will be due within 30 days, whom nobody has checked
yet, with the day by which it has to be done, and whose record lacks something. In production `asp_end_users_due` counts those
who are due by now (`AspEndUsersDue` after a day) and `asp_end_users_incomplete` the incomplete records. Whoever is only being
removed counts until it is `deleted`: a national SMP may name you for it for weeks, and until then you receive its invoices and
have to know who it is.

**Participants from before release 2.1** stay on the network. Their records are empty and nobody has checked them, so all of them
are due as soon as `migrate` has run:

1. set a day by which you will have checked them, within a year: `fiscenvo-asp end-users-deadline 2027-06-30`. The alert is quiet
   until then. Nobody is taken off the network on that day;
2. have the clients and partners complete the records (`end_user_status` of each participant shows them what is missing), or
   enter what your contracts say with `end-user-set`;
3. check each with `participant-checked`, until `end-users-due` prints nothing. (That of 2.2.0 and older names somebody whom nobody has
   checked only in the 30 days before that day.) Whom you cannot identify you may not serve:
   [remove its participant](#removing-a-participant) and suspend the client.

Where to look a company up (where an authority points to a free automated service, you have to use it: §3.3.2):

| Country | Register |
| ------- | -------- |
| United Arab Emirates | EmaraTax for the TIN, the issuer of the trade licence |
| Australia | [ABN Lookup](https://abr.business.gov.au): the ABN active, one of its names |
| New Zealand | [NZBN register](https://www.nzbn.govt.nz): the NZBN registered, one of its names |
| Norway | [Brønnøysund Register Centre](https://www.brreg.no), the Central Coordinating Register for Legal Entities; look again regularly, and remove whom it has deleted |
| Finland | [YTJ](https://www.ytj.fi) for the business ID, the trade register's extract for the signatory |
| Iceland | [Company registry](https://www.skatturinn.is/fyrirtaekjaskra/) |
| Japan | The publication sites of the corporate numbers and of the registration numbers for qualified invoices |
| Netherlands | The Chamber of Commerce (KvK); of public bodies the OIN register of Logius |
| Belgium | The Crossroads Bank for Enterprises |
| Singapore | Corppass, at the national SMP |
| Oman | The Fawtara portal, where the company also connects its account to you |
| Every EU country | The [business registers through the e-Justice portal](https://e-justice.europa.eu/489/EN/business_registers__search_for_a_company_in_the_eu); VAT numbers in [VIES](https://ec.europa.eu/taxation_customs/vies/) |

### National SMPs and your own address

Participants of Malaysia (`0230:`), Oman (`0248:`), Singapore (`0195:`) and Slovakia (`0245:`) are published by the national SMP, never by
yours. After `participant-verify` the service registers an Omani one at the Oman Tax Authority's SMP; in the other countries you
register it there, with the endpoint `AP_PUBLIC_URL` and your access point certificate. Until it is done the participant stays
`pending` and its `status_detail` says what is missing: the registration, or in Oman the company's connection to you in the
Fawtara portal. It is looked at every 10 minutes and never fails for waiting. A [removal](#removing-a-participant) waits in the same
way (`deleting`): in Oman until the company has disconnected you in the portal, elsewhere until you have removed it there. Invoice
and credit note have to be there, self-billing need not.

Your own address, `0242:<SPID>` with the document type of the Message Level Status, has to be registered as well: the authority and
the other access points look it up to answer you, and until then every participant of these countries stays `pending`. With an SMP of your own run
`fiscenvo-asp sml-address-register`; without one the service registers it at Oman's SMP itself, and in the other countries you do.

### Removing a participant

A company that leaves you is taken off the network by itself (`DELETE /v1/participants/{id}`), by its partner
([PARTNERS.md](PARTNERS.md#participants-and-verification)) or by you, also while its account is suspended:

```sh
fiscenvo-asp participant-list --client <client-id>
fiscenvo-asp participant-remove <participant-id> "contract ended on 31 January"   # the client can read the reason, also afterwards
fiscenvo-asp participant-list --status deleting    # its detail: what it waits for
```

Nothing new is sent for it from that moment; what was accepted before still goes out. In Singapore its last sales go to IRAS too, as
long as it is `deleting`: its `status_detail` says so until they are through, and then asks you to take it out of the national SMP.
What was given up on the way there (`status` names it) send again with `document-retry` before that. Should IRAS, or a buyer, not
answer for days, your three working days do not wait: take it out there in time all the same.

Until it is `deleted` no other provider can register the company, so the authorities give you a time from the day on which it was
asked for: in Oman 1 working day, in Italy 2, in the UAE, Singapore, Slovakia, the Netherlands, Finland and Malaysia 3 (the
authority requirements of each, §5, of Italy and Malaysia §4), which the service also takes for every other country. One that is
later is in `status` and in `asp_participants_removal_overdue` (`AspRemovalsOverdue`). It counts Sunday to Thursday in Oman and
Monday to Friday elsewhere, and knows no holidays but the UAE's (`BUSINESS_HOLIDAYS`). `delete_failed` is one that the SML has
refused: its `detail` says why; remove it again once that is mended.

To move a participant to another provider with its registration, without a gap, see
[Migrating a participant between SMPs](#migrating-a-participant-between-smps).

### Partners

A partner (an ERP or accounting vendor reselling the service) onboards its customers through `/v1/partner`
([PARTNERS.md](PARTNERS.md)). The operator:

```sh
fiscenvo-asp partner-create "Desert ERP"                     # after the reseller contract; prints the id
fiscenvo-asp partner-key-create <partner-id>                 # all partner scopes; prints the key once
fiscenvo-asp partner-set <partner-id> scopes documents:write,documents:read,participants:read   # optional narrowing (its clients' keys too)
fiscenvo-asp partner-set <partner-id> production on          # once its sandbox integration passed (go-live list)
fiscenvo-asp partner-list ; fiscenvo-asp partner-audit <partner-id> 100
```

A new partner can create sandbox companies only. Allow production when its integration passed the sandbox and you
have vetted it as a reseller; each production company is still checked at its participant's verification.
Suspected leak of a partner key: `partner-key-revoke <key-id>` (it stops at once), then read `partner-audit` for the
keys it issued (`key.create`) and revoke those with `key-revoke`. `partner-set <id> disabled on` stops every key of
the partner and its webhook; its companies keep working (suspend them with `client-suspend` if the contract ends;
the partner cannot lift that suspension).

### Development stack

Certificates of a throw-away test CA, a fake FTA corner 5, everything on localhost:

```sh
scripts/dev-setup.sh
docker compose --env-file secrets/.env.dev --profile dev up --build
```

### Migrations

`fiscenvo-asp migrate` applies the migrations under an advisory lock it polls, so several processes may start at once; one that
waits logs "waiting for another process's migrations" every 10 s and gives up after 15 minutes (start it again once the other is
done). It ends with a line such as `The schema is at migration 59: 2 applied now`. When somebody else uses a table that it
needs, as a rule a backup or a long report, it waits for five seconds (with an index, below, for as long as that takes), and
whoever comes after it waits as well; then it says so. What it has done before that step stays, the step has changed nothing:
run it again once that is over. Migrations of a later release are left alone, so an older release still starts on the newer
schema: a rolling upgrade, and [the way back](DEPLOYMENT.md#upgrades) (0.1.1-beta takes [everybody for a participant of the
UAE](DEPLOYMENT.md#specifications-and-tax-authorities-on-off-and-back)). Migrations 0010, 0012, 0015, 0016, 0018, 0026, 0028,
0029, 0031, 0033, 0040 to 0042, 0044, 0051, 0053 and 0056 build indexes (on `documents`, `clients`, `participants`, `jobs`) with
`CREATE INDEX CONCURRENTLY`: writes go on, and the build waits for transactions older than itself (a long report query delays
it). After applying schema migrations, `fiscenvo-asp migrate` (and `serve`, when it has applied one itself; should they fail
there, its log says to run `migrate`) runs idempotent bounded 5 000-row per-transaction online backfills for the PASR columns,
and for the attempts of the status messages and reports that release 2.0.0 queued (run it once more when the last of its nodes
is gone, for those that it queued in the meantime), without holding any `ALTER TABLE` lock. 0011 and 0017 then swap indexes and
check a foreign key with `lock_timeout` set (a lock they wait for longer than 5 s fails them). 0017 locks several tables in one
transaction, so on a live database it can also meet a worker locking them the other way round: PostgreSQL then cancels one of
the two (`deadlock detected`); the migration rolls back whole, run `migrate` again. Migrations from 0019 on lock one existing
table each (`tests/partitions.rs` checks it). If a concurrent build fails, PostgreSQL leaves an invalid index behind and
`migrate` reports the error; then:

```sh
psql "$DATABASE_URL" -c "SELECT indexrelid::regclass FROM pg_index WHERE NOT indisvalid"   # e.g. documents_outbound_number_live
psql "$DATABASE_URL" -c "DROP INDEX CONCURRENTLY documents_outbound_number_live"
fiscenvo-asp migrate
```

A concurrent build runs outside a transaction and is recorded as applied after it: when the connection is lost
between the two, the index is there (and valid) but the migration is not recorded, and the next `migrate` fails with
`relation "…" already exists`. Drop that index the same way (`DROP INDEX CONCURRENTLY <name>`) and run `migrate`
again; it builds it anew and records it.

0010 makes outbound invoice numbers unique among production documents created from 2026-12-16 on (0007 makes them
unique from the moment it is applied). It fails for a duplicate only where two accepted documents with the same
issuer, kind and number were stored from that day until 0007 was applied (a database that ran a release without
0007 on or after that day; the published repository has 0007 to 0018 from its first commit); otherwise a failure means a long
transaction or a lock timeout, and running `migrate` again completes it. To look for duplicates: `SELECT lower(sender), kind, number, count(*) FROM documents WHERE direction = 'outbound' AND
state <> 'rejected' AND number IS NOT NULL AND created_at >= '2026-12-16' GROUP BY 1, 2, 3 HAVING count(*) > 1`.
Never edit a tax record to make an index build. When upgrading from a pre-PASR release (migration `0026` or earlier),
raise `RETENTION_YEARS` to at least `7` (including `deploy/k8s/config.yaml`), set `MLS_TYPE=ALWAYS_SEND` and
`FTA_C5_CONFIRMATION=mls` in production, and run `fiscenvo-asp migrate`. To prevent pre-PASR `asp-worker` replicas
from dead-lettering automatic `report_withdraw` jobs during a rolling upgrade, either set `ENABLE_TDD_WITHDRAW=false`
while rolling `asp-ap` and `asp-worker` (once no pre-PASR worker is running, run `fiscenvo-asp migrate` again so the
idempotent backfill records `mls_sent_at` for any inbound MLS sent by a pre-PASR worker during the roll, then flip
`ENABLE_TDD_WITHDRAW=true` and run `fiscenvo-asp document-retry <id>` for any rows with `tdd_withdraw_requested_at IS NOT NULL AND tdd_withdraw_sent_at IS NULL`),
or roll **all** `asp-worker` replicas strictly before rolling `asp-ap` (and run `document-retry` for any pre-PASR
`mls_rejected` outbound document that already has a TDD receipt and no Withdraw TDD). Do not issue W/R lifecycle retries
(`document-retry` resubmissions or withdrawals) until every worker is on the new binary, and before rolling back to a
pre-PASR binary set `ENABLE_TDD_WITHDRAW=false` and drain any open `report_withdraw` or resubmitted `tdd-r-*`/`tdd-w-*`
jobs first.
Sites upgrading from historical `MLS_TYPE=FAILURE_ONLY` with pre-cutover domestic rows still in `state = 'sent'`
(where receivers were asked not to send positive MLS) should run once after migration so `asp_mls_overdue` does not
page on those historical rows:

```sql
UPDATE documents SET positive_mls_expected = false WHERE direction = 'outbound' AND state = 'sent' AND created_at < '<cutover>';
```

Before you create the first partner or sandbox account (migrations 0009 to 0017), every worker has to know them: an older one would run
a sandbox account's jobs on the real network and deliver a partner's events to the client's webhook. A build from before migration
0021 has its workers stopped before `migrate`, and its API replicas from before 0020 before anybody is suspended or let in again
([RELEASES.md](RELEASES.md#version-policy)).

## Connecting Fiscenvo

In Fiscenvo, Settings → E-invoicing: provider `http` (generic bridge), endpoint `https://<api host>/v1`, API key
from `key-create`. Fiscenvo's `POST {endpoint}/documents` with `Idempotency-Key` and `GET {endpoint}/documents/{id}`
map to this API one to one (docs/API.md).

## Peppol onboarding (test network, then production)

1. Join OpenPeppol and sign the Peppol Service Provider Agreement with your country's Peppol Authority (in the
   UAE the Ministry of Finance). You receive a seat ID (in the UAE `PAE…`). `fiscenvo-asp country <code>` says what else your
   country asks for.
2. Enrol for a **test** AP certificate and a **test** SMP certificate (Peppol PKI 2025, G3). Download the Peppol
   **test** AP CA and SMP CA certificates; set `PEPPOL_AP_TRUST_ROOTS_PATH` and `PEPPOL_SMP_TRUST_ROOTS_PATH` to
   them (the issuing CAs, not the root).
3. Publish the AS4 endpoint and the SMP on https/443 (`AP_PUBLIC_URL`, `SMP_PUBLIC_URL`), and an address where other providers
   reach you (`AP_CONTACT_URL`).
4. [Register the SMP in the SMK](#sml-management) with the test SMP certificate and `SML_SMP_ID`. (With `COUNTRY`
   `MY`, `OM`, `SG` or `SK` and no participants elsewhere you need no SMP certificate, SMP or SML: the national SMP is there.)
   The SMP serves our own address (`0242:<SPID>`) for the status messages (MLS) sent to us; `fiscenvo-asp sml-address-register`
   makes the SML name our SMP for it. Without that nobody can send us one, corner 5 included.
5. Register a test participant through the API with `"directory": true`, verify it (`fiscenvo-asp participant-verify`) and check: `dig NAPTR <bdxl name>` resolves to your SMP; `GET
   /v1/lookup?participant=…` finds your own endpoint; `https://test-directory.peppol.eu` finds the company, a while later.
6. **Peppol Testbed** ([testbed.peppol.org](https://www.testbed.peppol.org)): pass its eDelivery suite with the test
   certificate. [TESTBED.md](TESTBED.md) has the settings, each test case with its command and its evidence
   (`fiscenvo-asp testbed-send` sends the files that the Testbed hands out), the reporting suite, and the MLS suite, which is
   due by 28 February 2027.
7. Submit the Testbed report to OpenPeppol for the **production** certificates; switch `PEPPOL_STAGE=production`
   and the CA files to the production CAs; register the SMP in the production SML.
8. In the UAE, MoF accreditation testing (MD 168/2026 Art. 12): PINT AE interoperability, TDD reporting tests with the FTA
   (`FTA_C5_PARTICIPANT` for the FTA's test environment), production trial. See docs/ACCREDITATION.md. Elsewhere what that
   country's authority asks for: [COUNTRIES.md](COUNTRIES.md).

Interoperability self-tests that need no Peppol certificate (Docker, `DATABASE_URL_TEST`): `make interop` (Oxalis-NG),
`make interop-phoss` (phoss AP) and `make interop-edelivery` (Domibus and phase4, for eDelivery partners). Each starts its
peers, runs its ignored tests (docs/ARCHITECTURE.md) and removes the peers.

### SML management

Start with the test SML (SMK). Set `PEPPOL_STAGE=test`, the test SMP certificate and key
(`SMP_CERT_PATH`, `SMP_KEY_PATH`), `SML_SMP_ID` and `SMP_PUBLIC_URL` on the operator host and workers.
Use the management URL and DNS zone for the same network. Confirm the SMP ID and certificate mapping
with the network operator. The SMP certificate authenticates the client. The SML server must present a
trusted HTTPS certificate.

1. Set `SMP_IP` in the shell to the public IP of the SMP. Run `fiscenvo-asp sml-smp-register "$SMP_IP"`
   once; it says `registered in the SML`. Run `fiscenvo-asp sml-smp-read "$SMP_IP"` to print the stored logical URL and physical IP.
   Read includes the configured endpoint because the published schema requires it. Confirm this request
   against the SMK during onboarding.
2. Have the client create its claim with `POST /v1/participants`. Check the TIN as described under
   [Verifying participants](#verifying-participants). Run `fiscenvo-asp participant-verify "$ID"`
   with the local participant UUID (in production also `--against` and `--record`). Check `status` and `status_detail` with `GET /v1/participants/{id}`.
   Expect `registered` and an SML confirmation. A local-only registration means the worker lacks SML
   configuration. Verify the NAPTR target and the signed SMP answer after DNS propagation.
3. When the SMP moves, change `SMP_PUBLIC_URL` and `SMP_IP` as applicable. Run
   `fiscenvo-asp sml-smp-update "$SMP_IP"`, then Read and check existing participants' NAPTR records.
4. For a permanent removal see [Removing a participant](#removing-a-participant). Only run `fiscenvo-asp sml-smp-delete` when
   retiring an empty SMP; `fiscenvo-asp sml-address-delete` takes our own address (`0242:<SPID>`) out of it first.
5. A new SMP certificate has to be announced to the SML before you use it: [Certificate rotation](#the-smp-certificate).

The CLI reports errors immediately. The worker retries transport failures, invalid success responses,
any other answer without a recognized SOAP fault (a proxy's page), `InternalErrorFault`, and a `BadRequestFault`
for a participant that DNS does not show (yet): the answer to an earlier registration may have been lost. An SML that is down
for longer than its attempts last (12, in about 14 to 18 hours) leaves the participant `failed`: run `participant-verify` again
once it is back. For an ownership conflict,
arrange migration with the current provider. Repeat onboarding separately for production with the
production certificates, stage, SMP ID and addresses. Clear any test overrides first.

### Migrating a participant between SMPs

Use each provider's local participant UUID. Agree on the destination URL and verify the customer's
authority on both sides. Avoid ordinary participant deletion during migration. Participants of Malaysia,
Oman, Singapore and Slovakia are moved at their national SMP: these commands refuse them.

1. On the old SMP, keep the participant registered. Generate a single-use key and prepare the move in
   the SML. Use a fresh file in a private directory.

   ```sh
   umask 077
   fiscenvo-asp participant-migrate-out "$OLD_ID" > migration.key
   ```

   Alternatively supply an existing key with `participant-migrate-out "$OLD_ID" migration.key`.
   The SML requires 8–24 characters, no whitespace, at least two each of lowercase letters, uppercase
   letters, digits and symbols from `@#$%()[]{}*^-!~|+=`. Send the key securely to the new operator after
   success. Keep it out of command arguments and logs.

   A participant in the Peppol Directory leaves it with this command, before the SML hears of the move: the new SMP can make its
   entry only after that, and a deletion of yours that came later would take that one out (Peppol Directory 1.1.1, §6.4). When the
   Directory does not answer, or is off here (`DIRECTORY_API_URL=off`) and may have the participant, the command says so, prints no
   key, and nothing is prepared: run it again later, with the setting on. Whom the Directory never had moves without it. If the move
   is called off, `participant-directory "$OLD_ID" on` puts the participant back; if the SML has refused it, `directory-retry` does.
2. On the new SMP, prepare the endpoint and create the claim via `POST /v1/participants`. After the
   check, run `fiscenvo-asp participant-migrate-in "$NEW_ID" migration.key --against "EmaraTax" --record 12` in place of
   `participant-verify`: in production it asks for the same complete record and check, whatever the old provider knew.
   An earlier failed registration can also be migrated. This command activates the
   local participant when Migrate succeeds. Check `registered`, the new SMP's signed answer and DNS.
   Remove both copies of the key after success.
3. Once the new operator confirms service and old DNS records have expired, run
   `fiscenvo-asp participant-migrate-finish "$OLD_ID" https://new-smp.example.ae` on the old SMP.
   This checks DNS and retires the prepared record locally without sending an SML Delete.

The database and SML cannot commit together. After a timeout or local commit error, check the SML
record, DNS and both local statuses before retrying. If ownership has switched but the new claim is
still unverified, confirm the new NAPTR target and use `participant-verify` to reconcile the registration.

## Certificate rotation

`asp_certificate_expiry_seconds` alerts 30 days before a certificate expires. Then get the new Peppol certificates (same seat
ID) from the Peppol PKI. The SMP's and the access point's are renewed independently of each other: not both in one night. Keep
the old files until you are done.

Every pair is a PEM file with the certificate, then its chain, and one with the key ([CONFIGURATION.md](CONFIGURATION.md)).
Look at a new one before you begin:

```sh
openssl x509 -in new.pem -noout -subject -issuer -dates   # your seat ID; the AP CA or the SMP CA, of your stage; valid already
cmp <(openssl x509 -in new.pem -noout -pubkey) <(openssl pkey -in new.key -pubout) && echo "one pair"
```

The commands (for `bash`) that change the files and restart the services are at the end: [on hosts](#on-hosts) (systemd, or the
`prod` profile of Compose) and [on Kubernetes](#on-kubernetes). The all-in-one process (`fiscenvo-asp serve`) stands for every service that is named;
its files are in `/etc/fiscenvo-asp/secrets/`, its settings in `asp.env`.

### The SMP certificate

The SML knows your SMP by this certificate, and hears of the next one only from the present one, while that is valid. If it has
not heard of it, it refuses every registration and removal once you change the files. (Without an SMP of your own, `SML_SMP_ID`,
nothing of this concerns you.) The Peppol Directory knows it by the same certificate, and needs no announcement.

1. **Announce it**, at least some days before the present one expires, on the operator host, where `SMP_CERT_PATH` and
   `SMP_KEY_PATH` still name the present files. Choose the day of the change: one on which somebody is at work, before the
   present certificate expires, and tomorrow at the earliest (by the SML's clock, two hours ahead of UTC).

   ```sh
   fiscenvo-asp sml-smp-certificate smp-new.pem 2027-02-10
   ```

   `Announced for 2027-02-10` is the answer. After any other, mend what it says and run it again: a repeat does no harm, and with
   another day it moves the change. A certificate that would not go on (another seat ID or CA, not valid yet, or not any more on
   that day) is refused before the SML hears of it.
2. **Until that day leave the files alone**, on Kubernetes the Secret too (a pod started meanwhile would read it): the SML takes
   the present certificate only.
3. **On that day** the SML changes at about one or two o'clock at night, Brussels time. See that it has, with the new files:

   ```sh
   SMP_CERT_PATH=smp-new.pem SMP_KEY_PATH=smp-new.key fiscenvo-asp sml-smp-read "$SMP_IP"
   ```

   prints the URL and the address of your SMP. `UnauthorizedFault` means that it has not changed yet: leave everything as it is
   and try again later; if it still has not by noon, ask OpenPeppol's service desk. (The functions of
   [Operator commands](#operator-commands) pass no settings on. There ask with the present files, `asp sml-smp-read "$SMP_IP"`: it
   prints your SMP until the SML has changed, and `UnauthorizedFault` from then on.)
4. **Put the new files in the place of the present ones** for `asp-worker`, `asp-smp` and the operator host, and restart
   `asp-worker`, then `asp-smp`.
5. **Repeat what the SML has refused** between its change and that restart, whose `detail` names `UnauthorizedFault`:

   ```sh
   fiscenvo-asp participant-list --status failed          # participant-verify <participant-id> for each
   fiscenvo-asp participant-list --status delete_failed   # participant-remove <participant-id> <reason> for each
   ```

6. Check: `asp_certificate_expiry_seconds{certificate="smp"}` has gone up on every `asp-smp` and `asp-worker`, and
   `GET /v1/lookup` still finds one of your participants.

Were the files changed without an announcement? While the old certificate is valid, put the old files back and begin with step 1.
Once it has expired, only OpenPeppol can help: ask its service desk to put the new certificate in for your `SML_SMP_ID`, then go
on with step 3.

### The access point certificate

Senders encrypt to the certificate that our SMP named when they last asked, minutes or hours ago, and take a receipt only when it
is signed with that same one. So `asp-ap` holds two pairs for some days. `PEPPOL_AP_CERT_PATH` and `PEPPOL_AP_KEY_PATH` are the
current one: we send with it, and our SMP publishes it. `PEPPOL_AP_SECOND_CERT_PATH` and `PEPPOL_AP_SECOND_KEY_PATH` only open
what is encrypted to them, and sign the answer to that. Three steps; let each restart finish before you begin the next step:

| Step | Current pair | Second pair | Restart |
| ---- | ------------ | ----------- | ------- |
| 1 | the old one | the new one | `asp-ap` |
| 2 | the new one | the old one | `asp-ap`, `asp-smp`, `asp-worker`, `asp-api`, in any order |
| 3 | the new one | none (remove both settings) | `asp-ap` |

After step 1 every replica of `asp-ap` opens messages for either certificate. That is why it does not matter in step 2 which
replica has restarted already and which certificate an SMP names. (With one all-in-one process and no other replica begin with
step 2: put both pairs in place and add the two settings to `asp.env`, then restart it once.)

* **Before step 1, eDelivery partners** without an `own_cert_path`: they know the access point's certificate. Give each of them
  the old files as `own_cert_path` and `own_key_path` in `EDELIVERY_PARTNERS_PATH`, restart `asp-api`, `asp-ap` and `asp-worker`,
  and change them later, on the day agreed on with the partner.
* **After step 1**, every `asp-ap` is ready and has logged `PEPPOL_AP_SECOND_CERT_PATH is used` (`RUST_LOG` is `info`, the default).
  If one says `… is not used`, the new certificate is not valid yet: wait until it is. If one says neither, it holds no second pair,
  and after step 2 it would refuse every sender that still has the old certificate: a setting is misspelt, or it runs 2.0.0 or
  older, which knows none. A replica that refuses to start names the reason; the ones before it go on meanwhile.
* **After step 2** no copy of the old one may be left: `migrate` and the operator's commands have the certificate as well, and for
  Oman's SMP these also the key. The commands below replace every copy that is where
  [DEPLOYMENT.md](DEPLOYMENT.md#docker-compose-the-prod-profile) wants it; see to any other yourself. Then tell the national SMPs,
  which publish the old one until they hear of the new:
  `fiscenvo-asp participants-republish` tells Oman's, in Malaysia, Singapore and Slovakia you enter it yourself; without an SMP of your
  own also for your address `0242:<SPID>`, to which the status messages come, and which `GET /v1/lookup` does not show. (The command
  leaves out Omani participants that are `failed`, `deleting` or `delete_failed`. One that is still published there keeps the old
  certificate, so have it registered or removed before step 3.) Now look:
  `GET /v1/lookup` for one of your participants, of each country with an SMP of its own too (with their `specification`), shows the
  new certificate (`certificate.not_after`; an answer is kept for ten minutes, `SMP_LOOKUP_CACHE_SECS`),
  `asp_certificate_expiry_seconds{certificate="ap"}` has gone up everywhere, and a test document that you send arrives. If
  anything is wrong, go back to the settings of step 1: they open both as well.
* **Step 3 when nobody uses the old one any more**: `sum(increase(asp_as4_inbound_second_certificate_total[1d]))` has been 0 for
  a day or two. It counts what other access points encrypted to the second certificate. While it rises, somebody still has the
  old one: a national SMP, or a sender that keeps our SMP's answer for long. The log of `asp-ap` names the access point of each
  message that it has taken so (`from`, in the line `encrypted to PEPPOL_AP_SECOND_CERT_PATH`). After step 3 such a sender gets
  `EBMS:0102` and has to look us up again.

An expired second certificate is not used, as if you had taken it away, and stops nothing: `asp_certificate_expiry_seconds` does
not watch it.

### On hosts

These blocks want the new pair in the current directory, as `ap-new.pem` and `ap-new.key`, and a copy of the present one as `ap-old.pem`
and `ap-old.key`; the SMP's new one is `smp-new.*`.

**One process for everything,** as root. The access point's certificate is one step here, step 2 with both pairs:

```sh
S=/etc/fiscenvo-asp/secrets; put() { install -o root -g fiscenvo-asp -m 0440 "$1" "$S/$2"; }   # put <file> <its name there>
restart() { systemctl restart fiscenvo-asp && curl -fs --retry 60 --retry-delay 1 --retry-max-time 60 --retry-connrefused 127.0.0.1:9090/readyz &&
  echo || { curl -sS 127.0.0.1:9090/readyz; echo; return 1; }; }     # waits for a minute, then says why not
put ap-old.pem ap-second.pem && put ap-old.key ap-second.key && put ap-new.pem ap.pem && put ap-new.key ap.key &&
printf '\nPEPPOL_AP_SECOND_CERT_PATH=%s/ap-second.pem\nPEPPOL_AP_SECOND_KEY_PATH=%s/ap-second.key\n' $S $S >> /etc/fiscenvo-asp/asp.env && restart
```

Step 3, days later: take the two settings out again, `restart`, and remove the two files. The SMP's certificate in its step 4:
`put smp-new.pem smp.pem && put smp-new.key smp.key && restart`.

**Separate services:** the files are named as in [DEPLOYMENT.md](DEPLOYMENT.md#docker-compose-the-prod-profile). Do a step on one host
after the other. `restart` takes one service after the other, and stops at one that does not get ready again. Look into its log then; the
others still run, with the files that they have read before. With systemd, as root:

```sh
S=/etc/fiscenvo-asp/secrets
put() { install -o root -g "asp-$1" -m 0440 "$2" "$S/$1/$3"; }   # put <service> <file> <its name there>
ready() { for p; do curl -fs --retry 60 --retry-delay 1 --retry-max-time 60 --retry-connrefused "127.0.0.1:$p/readyz" &&
  echo " :$p" || { curl -sS "127.0.0.1:$p/readyz"; echo; return 1; }; done; }
declare -A OPS=([api]=9091 [ap]=9092 [smp]=9093 [worker]=9094)
restart() { for s; do systemctl restart "asp-$s" && ready "${OPS[$s]}" || return; done; }
```

With Compose, as root in the directory of `docker-compose.yml` and its [`.env`](DEPLOYMENT.md#docker-compose-the-prod-profile) (or
with the variables exported that you start it with, the ports too, where you have set them), with the new files there:

```sh
S=${ASP_SECRETS_DIR:-$(sed -n 's/^ASP_SECRETS_DIR=//p' .env)}
put() { install -o root -g 65532 -m 0440 "$2" "$S/$1/$3"; }
restart() { for s; do docker compose --profile prod up -d --no-deps --force-recreate --wait "prod-$s" || return; done; }
```

The SMP's in step 4:

```sh
put worker smp-new.pem smp.pem && put worker smp-new.key smp.key && restart worker &&
put smp smp-new.pem smp.pem && put smp smp-new.key smp.key && restart smp &&
put cli smp-new.pem smp.pem && put cli smp-new.key smp.key   # the operator's commands, where they are run here
```

The access point's, step 1. Before it add the two settings to `/etc/fiscenvo-asp/ap.env`, or with Compose to
`$S/ap.env`, where the files are in `/run/secrets/asp/`:

```sh
# PEPPOL_AP_SECOND_CERT_PATH=/etc/fiscenvo-asp/secrets/ap/ap-second.pem
# PEPPOL_AP_SECOND_KEY_PATH=/etc/fiscenvo-asp/secrets/ap/ap-second.key
put ap ap-new.pem ap-second.pem && put ap ap-new.key ap-second.key && restart ap
```

Step 2, when every `asp-ap` holds both pairs:

```sh
put ap ap-old.pem ap-second.pem && put ap ap-old.key ap-second.key &&
# Every copy there is: each service has the certificate (with Compose `migrate` too), `ap` and `worker` the key as well,
# and where you serve Oman `cli`.
(for s in $(ls "$S"); do
  for x in pem key; do [ ! -e "$S/$s/ap.$x" ] || put "$s" "ap-new.$x" "ap.$x" || exit; done
done) && restart ap smp worker api
```

Step 3, days later, when nobody uses the old one any more: take the two settings out again, `restart ap`, and remove
`ap-second.pem` and `ap-second.key`.

### On Kubernetes

The SMP's Secret in step 4, then the restart:

```sh
kubectl -n fiscenvo-asp create secret tls asp-peppol-smp --cert=smp-new.pem --key=smp-new.key --dry-run=client -o yaml \
  | kubectl -n fiscenvo-asp replace -f - &&
kubectl -n fiscenvo-asp rollout restart deployment/asp-worker deployment/asp-smp &&
finished asp-worker asp-smp   # as defined below: a worker with the old certificate would be refused what you repeat in step 5
```

The access point's Secret holds both pairs, so that a pod which starts at any moment finds the two that belong together:

```sh
ap_secret() {
  kubectl -n fiscenvo-asp create secret generic asp-peppol-ap --type=kubernetes.io/tls "$@" --dry-run=client -o yaml \
    | kubectl -n fiscenvo-asp replace -f -
}
finished() {
  for d in "$@"; do kubectl -n fiscenvo-asp rollout status "deployment/$d" || return; done
  until pods=$(kubectl -n fiscenvo-asp get pods) && ! grep Terminating <<< "$pods"; do sleep 5; done   # the old ones still answer
}
```

Step 1, which ends with a line from each pod:

```sh
ap_secret --from-file=tls.crt=ap-old.pem --from-file=tls.key=ap-old.key \
  --from-file=second.crt=ap-new.pem --from-file=second.key=ap-new.key &&
kubectl -n fiscenvo-asp set env deployment/asp-ap \
  PEPPOL_AP_SECOND_CERT_PATH=/run/secrets/asp/ap/second.crt PEPPOL_AP_SECOND_KEY_PATH=/run/secrets/asp/ap/second.key &&
finished asp-ap &&
kubectl -n fiscenvo-asp logs -l app.kubernetes.io/name=asp-ap --prefix --tail=-1 | grep 'PEPPOL_AP_SECOND_CERT_PATH is used'
```

Step 2:

```sh
ap_secret --from-file=tls.crt=ap-new.pem --from-file=tls.key=ap-new.key \
  --from-file=second.crt=ap-old.pem --from-file=second.key=ap-old.key &&
kubectl -n fiscenvo-asp rollout restart deployment/asp-ap deployment/asp-smp deployment/asp-worker deployment/asp-api &&
finished asp-ap asp-smp asp-worker asp-api
```

Step 3, days later, when nobody uses the old one any more:

```sh
kubectl -n fiscenvo-asp set env deployment/asp-ap PEPPOL_AP_SECOND_CERT_PATH- PEPPOL_AP_SECOND_KEY_PATH- &&
finished asp-ap &&
ap_secret --from-file=tls.crt=ap-new.pem --from-file=tls.key=ap-new.key
```

Where a controller keeps the cluster as it is in git, set the two variables of `asp-ap` in your overlay instead of with `set env`.

### Other certificates

* **A new generation of the Peppol CA:** put the old and the new issuing CAs in the trust files during the overlap.
* **MyInvois:** replace `MYINVOIS_CERT_PATH` and `MYINVOIS_KEY_PATH` together and restart `asp-worker`.
* **An eDelivery partner:** replace the files that `EDELIVERY_PARTNERS_PATH` names, on the day agreed on with it, and restart
  `asp-api`, `asp-ap` and `asp-worker`.

## Encryption key rotation (`ARCHIVE_KEYS`)

In two rolling restarts: first append the new key (`k1:<old>,k2:<new>`), so that every service can open what it seals, then put
it first (`k2:<new>,k1:<old>`). New data is sealed with `k2`, old data still opens with `k1`. Prepended at once, the services
that were not restarted yet meet data that they cannot open: workers leave it to the others ("sealed with a key that
ARCHIVE_KEYS does not have here"), and the API shows a document's names, amount, errors and events empty until then. The
operator's commands have a copy of the keys (`cli.env`; on Kubernetes the same Secret): change it with the first restart, or
they cannot read what is sealed from the second one on, and `audit-verify` fails. Keep every key as long as data sealed with it
is retained (7+ years per UAE PASR Annexure Item 5; the record of an [end user](#who-your-end-users-are) for as long as you
serve it, and `RETENTION_YEARS` more; the [audit log](#who-did-what) as long as documents). Re-sealing old rows with the new key
is not automated yet. `API_KEY_PEPPER` cannot rotate without reissuing every API key.

## Backups and restore

* PostgreSQL holds everything (sealed), or, with `BLOB_STORE=s3`, everything but the documents and receipts, which
  are sealed objects in the bucket. Use continuous archiving (WAL) plus daily base backups, encrypted, kept in a
  region that your country's rules allow (in the UAE a UAE region), retention at least the document retention; for the bucket,
  versioning (deletes recoverable for the backup window) and replication, for the UAE within its regions. Restore both from the same point in time. Test a restore monthly
  into an `asp_restore_*` database and run `fiscenvo-asp migrate` and `audit-verify` against it. The UNLOGGED tables (rate buckets,
  quota slots, shared cache) are not in backups and need not be.
* Back up the **keys separately** from the database (secrets manager / KMS): a database backup is useless without
  `ARCHIVE_KEYS`, and leaked backups are useless without them.
* Clients can export their own archive at any time (`GET /v1/archive/export`), e.g. for their own 7-year storage.

## Retention

`RETENTION_YEARS` (default `7`; with PINT AE also the minimum, per UAE PASR Annexure Item 5, covering ASP transaction logs,
business documents, acknowledgements, and MLS with timestamps; without it at least `1`: what your country's tax law asks for)
sets `retain_until`. UAE statutory rules also include Tax
Procedures Executive Regulation (Cabinet Decision 74/2023) Art. 3 (5 years after the tax period, 7 for real estate,
longer during audits or disputes) and VAT Executive Regulation Art. 71(2) (**15 years** for real-estate records).
MD 243/2025 Art. 11 (as amended by MD 197/2026) ties e-invoice retention to the Tax Procedures Law period. Purging
(`PURGE_EXPIRED=true`) deletes documents after `retain_until`; leave it off until the retention policy per client is
settled.

Sandbox documents are no tax records: they are kept `SANDBOX_RETENTION_DAYS` (default 30) and the leader removes
them every hour with their objects and events, whatever `PURGE_EXPIRED` says (`fiscenvo-asp sandbox-cleanup` runs it
at once and prints how many it removed). What sandbox companies said of themselves (`end_user`) goes after as many days. Production
documents and records are never touched by it.

The append-only tables are monthly partitions (docs/ARCHITECTURE.md, "Database"). The leader creates three months
ahead every hour (and `fiscenvo-asp migrate` does on every release); `SELECT * FROM asp_partitions` lists them with
their bounds. Whole months of webhook events and finished jobs (`job_history`, where finished jobs move a week
after they finished) are dropped after `RETENTION_OPERATIONAL_DAYS` (90), and AS4 duplicate markers after 400
days, whether purging is on or not. With purging on, document events and transmissions go too, after
`RETENTION_YEARS` (a month of events only once none of its documents is left); so does what is known of an
[end user](#who-your-end-users-are), the partner's evidence included, `RETENTION_YEARS` after its participant was removed, and so do
entries of the [audit log](#who-did-what) that are as old.
After the upgrade to migration 0005 everything older sits in `<table>_legacy` partitions; they go as a whole once
their newest row is past retention. If the leader was down for months (`asp_partitions_ahead_days` below 0),
inserts into those tables fail: run `fiscenvo-asp migrate` (it creates the missing months) and investigate the
workers.

## Data residency (UAE)

MD 168/2026 Art. 8(5) requires compliance with end-user-specific hosting, storage, archival and residency rules
(national cloud security policy, critical information infrastructure policy). MD 197/2026 dropped "within the
State" from the e-invoice storage rule. Recommended: host the service, PostgreSQL, backups, logs and the KMS in a
UAE cloud region (e.g. a UAE region of a major cloud, or a UAE sovereign cloud for government clients), and record
the region per client in the contract.

## Who did what

Peppol wants every account to belong to one person, and everything that is done on its systems logged, protected against
changes and reviewed frequently: §6.6.2.6 and §6.6.2.7 of OpenPeppol's
[Internal Regulations Part II 5.0.0](https://openpeppol.atlassian.net/wiki/spaces/AF/pages/3963191334), read on
28 December 2026. The audit log covers what is changed through the service: every operator command that changes something, every
change with a partner key, and of what a client does with its own key the participants, the records of the companies behind
them, its webhook, an export of its archive, a cancellation and a document sent again. That a document was submitted or acknowledged is with that
document (its event `received`, its `acknowledged_at`), and that a webhook was tested is among its deliveries (`webhook.test`), both
without the key that did it.

The rest is yours to log, to protect and to review, on the host where the commands run:

* **Who has read something.** A command that only reads, such as `end-user-evidence` or `audit-export`, asks for no name and leaves
  no entry. Keep who ran which command, and when: the log of the bastion, of `sudo` or of `auditd`; on Kubernetes the
  [API server's audit log](https://kubernetes.io/docs/tasks/debug/debug-cluster/audit/) of Jobs and `exec`, at the level `Request`.
* **What is changed past the service:** with SQL, in the settings and secrets, in the deployment. Give the database's password to
  nobody who can do without.

**Whoever may run commands has a privileged account** in the sense of §6.6.2.7, like whoever reaches the certificates and private keys.
The regulation wants it given only to those who need it, and only while they do: somebody approves the access, and it ends after a set
time. The account is separate from the person's ordinary one, its credentials are kept in a vault, rotated and never shared, and its
second factor is phishing-resistant: a security key or passkey (FIDO2) or a smart card, not a code that one types
([NIST SP 800-63B-4](https://pages.nist.gov/800-63-4/sp800-63b.html), 3.2.5). None of that is in the service: your identity
provider and your bastion have to do it.

### Say who you are

In production every command that changes something is refused without a name: `--by "Jane Doe"`, or `OPERATOR` in the
environment; the option wins. Set the variable where each person signs in, never in a file that several of you use:

```sh
echo 'export OPERATOR="Jane Doe"' >> ~/.profile          # on the operator host, each in their own account
sudo --preserve-env=OPERATOR -u fiscenvo-asp …           # sudo drops it otherwise, as containers do; the asp functions above pass it on
kubectl -n fiscenvo-asp exec deploy/asp-api -- /usr/local/bin/fiscenvo-asp client-suspend <client-id> --by "Jane Doe"
```

The service takes the name as you write it. That it is true has to come from the host: a privileged account for each person, as
above, and nobody else who can run commands there. Commands that only read or count want no name (`document-retry
--failed-since` without `--yes`, `peppol-reports` without `--resend`), and neither do `serve` and `migrate`, which your
deployment runs (`SELECT * FROM _sqlx_migrations` says which migration was applied when).

### Read the log

```sh
fiscenvo-asp audit-log person "Jane Doe"                  # what she did, the newest first: 50 entries, or as many as you say
fiscenvo-asp audit-log client <client-id> 200             # what happened to a client; also partner, participant and document
fiscenvo-asp audit-log person key:3f2a9c0d1e2f            # what was done with a key; partner_key:<id>; system: the service itself
fiscenvo-asp audit-export 2027-01-01 2027-02-01           # the days from the first to the one before the second, as lines of JSON
```

An entry has the time, who it was, the client and its partner, the action, its target and some details; never a secret,
and not what the record of a company says. What is changed outside this database (the SML, a national SMP), or in many
steps, has two: `"step":"begins"` before it, and `"done"`, or `"failed"` with the reason, after it. One that only begins
was interrupted: see what has become of it. For your SIEM, run every night, but not in the first minutes after midnight
UTC (an entry has the time at which its change began)

```sh
fiscenvo-asp audit-export "$(date -u -d yesterday +%F)" "$(date -u +%F)"
```

### See whether somebody has touched it

The database refuses to change or delete an entry. Whoever owns the database can get past that, but not unseen: every
entry is sealed over itself and the entry before it, with a key derived from `ARCHIVE_KEYS`, which the database does not
have. That protects what the log holds: somebody who changes its tables or triggers can still have the entries that come
after that written wrong, or not at all. `\d audit_log` in `psql` shows the triggers: `audit_log_chained`, `audit_log_host`,
`audit_log_stays` and `audit_log_stays_whole`, and no other.

```sh
fiscenvo-asp audit-verify "$(cat head)" > said && sed -n 's/^head //p' said | grep . > next && mv next head   # (the first time without a head)
```

It reads the whole log and ends with `head <number>:<seal>`, the last entry. Keep that outside the database and give it the next
time: an end that was cut off shows nowhere else. (The leader writes the head into the workers' log too, every hour: "the audit
log ends here". Wherever you send that log, there is one. So is there in the lines of an export: `n` and `mac`, null for an
entry that has no seal.) The command above puts the new head in the place of the one that you have only when nothing was found,
and never an empty one. Run it from cron once a day. When it finds something it exits with 1, and `said` has all of it, the new
head too. What it finds it names again every day, but for entries that were not sealed by who wrote them: those not any more
once you have looked at each and keep that head yourself (`sed -n 's/^head //p' said > head`; one with `no place in the chain`
gets its place within the hour, so wait for that before).

| | |
| - | - |
| `not as it was written: entry …` | Somebody has changed this entry in the database, or its seal. |
| `removed: …` | These are gone, and not by the retention. |
| `the end was cut off: …` | So are the last ones, those before the head that you have kept. |
| `… the log was written anew` | So are the last ones, and the service has written others in their place since then; or somebody who has `ARCHIVE_KEYS` too has written all of it. |
| `not sealed by who wrote it: …` | No node of this release has written it. A node of 2.0 has, during the upgrade, or somebody put it into the database by hand. Every one of them is named, however many they are. Look at each; the head that is printed with them stands for your having done so, and with it they are not named again. |
| `cannot be checked without the key …` | Put this key back into `ARCHIVE_KEYS`. |

Of the others it names fifty, and counts the rest. After the database was restored to an earlier time, or failed over to a copy that
lagged behind, its log ends earlier too: note that, and go on with the new head. Else everything but the last two is a security
incident: copy the database as it is, and compare the log with what your SIEM has.

**Upgrading from 2.0:** the entries from before the upgrade have no seal; `audit-verify` says how many they are. Nodes
that still run 2.0 go on writing such entries, and the next node of 2.1 seals them where it finds them, within an hour
at the latest. When the last old node has been gone for an hour, run `audit-verify`, look at what it names, and keep the
head.

**Retention:** with `PURGE_EXPIRED` entries go `RETENTION_YEARS` after they were written, the oldest first, and an entry
`audit.purge` says up to where; `audit-verify` begins there. Nothing is deleted while the part that is due is not as it
was written, or not that old by the clock of the service.

## Monitoring

* `/readyz` (the database takes writes, the read replica where it is used, the object store, whose own answer is in the log when
  it is not; `503 draining` during shutdown) for load balancers and Kubernetes. It answers within 5 s, and while the database is
  busy not much sooner: give probes a longer timeout than that (`deploy/k8s` has 6 s). `fiscenvo-asp ready` asks it at
  `OPS_ADDR`, says why not, and exits with 0 only for `ready`: the health check of the Compose profile `prod`. On hosts with
  separate services name the one that you ask: `OPS_ADDR=127.0.0.1:9091 fiscenvo-asp ready`. Which release a process runs is in
  the first line of its log and in `asp_service_info{service=…,version=…}` (since 2.2.1).
  `/metrics` for Prometheus on every service: submitted, rejected, received, AS4 sent and failed, inbound refused, receipts that
  took more than 2 s (`asp_as4_receipts_late_total`), inbound for the second certificate of a renewal
  (`asp_as4_inbound_second_certificate_total`), TDDs reported, MLS sent, webhooks delivered and failed; jobs done, failed,
  retried, deferred; lease expiries (`asp_job_lease_expiries_total`: a worker died), leases lost and handed back; rate-limit and
  quota refusals, requests shed by a listener at its limits (`asp_requests_shed_total`); leadership (`asp_leader`,
  `asp_leader_terms_total`, `asp_singleton_runs_total`); revocation by OCSP, by CRL, soft-failed; latency histograms
  (`asp_validate_seconds`, `asp_as4_build_seconds`, `asp_as4_send_seconds`, `asp_as4_receive_seconds`, `asp_job_seconds{kind}`).
  Workers add the cluster-wide queue: `asp_jobs_due`, `asp_jobs_ready`, `asp_jobs_running`, `asp_jobs_oldest_ready_seconds`,
  `asp_jobs_dead`, `asp_documents_oldest_open_seconds` (the oldest document or report still to be sent, cleared or reported,
  also while it only waits), `asp_mls_oldest_open_seconds` (the same of status messages), `asp_documents_delayed` (documents
  without a receipt ten minutes after their sending began, but for Slovak ones whose buyer is not on Peppol),
  `asp_partitions_ahead_days`, `asp_fta_reports_overdue`, `asp_fta_reports_refused`, `asp_mls_overdue`,
  `asp_participants_unpublished`, `asp_participants_removal_overdue`, `asp_end_users_incomplete`, `asp_end_users_due` (take the
  max across workers, not the sum). `asp_jobs_dead` counts what was given up in the last seven days, also what has been sent
  again since: `fiscenvo-asp status` names what is still open. Every listener counts `asp_connections_refused_total` and
  `asp_slow_clients_cut_total`; `asp_documents_late_total` counts UAE submissions after the 14-Business-Day transmission
  deadline. Sandbox documents count in none of the document counters (`asp_documents_*_total`): they are no tax records.
* Also: `asp_certificate_expiry_seconds{certificate="ap"|"smp"|"myinvois"|"edelivery:<name>"|"edelivery:<name>:own"}` (seconds
  until our certificates and those of eDelivery partners expire, negative once expired), `asp_log_lines_dropped_total` (log lines lost to a full disk or a closed stderr: the
  service keeps running). Every failed AS4 attempt counts in `asp_as4_send_failed_total`, an unreachable or
  hung receiver too.
* Ready-made rules: `deploy/prometheus/alerts.yml` (every metric they read is exported; a test checks it).
  `AspNotReady` matches scrape jobs named `asp-*` or, for pods found by their annotations, the pod label
  `app_kubernetes_io_name` (keep the usual `labelmap` of `__meta_kubernetes_pod_label_(.+)`).
* Alert on: `asp_jobs_dead > 0`; `asp_jobs_oldest_ready_seconds > 300` (workers too few or stuck);
  `asp_documents_delayed > 0` (Incidents, "A receiving access point down for hours"); `asp_as4_receipts_late_total` rising
  ("Service levels"); `asp_documents_oldest_open_seconds > 86400` (Incidents, "A document or its report waits for more than a day");
  `asp_mls_oldest_open_seconds > 86400` (Incidents, "Our status message does not reach the access point"); `sum(asp_leader)
  != 1` for 5 minutes; `asp_job_lease_expiries_total` rising (workers dying); `asp_as4_send_failed_total` rising;
  `asp_revocation_soft_failed_total > 0` in production (should be impossible); `fta_state = failed` documents;
  `asp_fta_reports_overdue > 0` (pending TDD submissions or withdrawals not delivered to corner 5, or Singaporean sales not taken by IRAS after their delivery, within `FTA_REPORTING_DEADLINE_MINUTES`, default 15 min per
  UAE PASR Annexure Items 2–4); `asp_fta_reports_refused > 0` (Incidents, "A document whose attempts ran out or whose TDD was
  rejected by corner 5"; what IRAS has refused does not count, as only the seller can correct it, at IRAS); `asp_mls_overdue > 0`
  (documents awaiting or missing an MLS past
  `MLS_DEADLINE_MINUTES`, default 10 min per UAE PASR Annexure Item 1);
  `asp_partitions_ahead_days < 31` (the leader has not created partitions ahead);
  `asp_participants_unpublished > 0` (below, "Registered, and not in the SML's DNS"); `asp_participants_removal_overdue > 0`
  ([above](#removing-a-participant)); `asp_end_users_due > 0`
  for a day ([above](#who-your-end-users-are): a company has changed, or nobody has checked it for a year); `asp_slow_clients_cut_total` or
  `asp_connections_refused_total` rising fast (a slow-client or connection flood);
  certificates expiring within 30 days.
* JSON submissions (docs/JSON-INVOICES.md) need nothing to configure: they become documents of the specification that they
  name, of those that this service exchanges (PINT AE when they name none). They cost CPU in the API: reading the JSON
  and writing its UBL (bounded by `MAX_DOCUMENT_BYTES` and `REQUEST_TIMEOUT_SECS`, off the async runtime), and for a
  document that the rules refuse or warn about, up to 120 validations of cut-down copies to name the field (only for bodies up to
  512 KiB, and with official rules within a bound of work, a few seconds at most). `asp_validate_seconds` and the API's
  CPU show it; refused JSON documents count in `asp_documents_rejected_total` only when their UBL was stored, as for XML.
* Logs are JSON on stderr with the `trace_id` and `span_id` of the request or job; they never contain document
  contents, keys or API keys. Every API answer carries `X-Request-Id` (the trace id) and `traceparent`; quote it
  when a client reports a problem. With `OTEL_EXPORTER_OTLP_ENDPOINT` set, spans go to your OpenTelemetry
  collector and one trace shows a document's request, its jobs and the AS4 exchange.

## Service levels

What Peppol and some authorities ask of an access point by the clock is measured for every document and kept with it.

```sh
fiscenvo-asp service-report 2027-01            # that month (UTC, by the day a document was stored); --json for a program
```

It prints for each level how many messages it applied to, how many kept it, their share, whether that is enough, and each one that
did not: document id, access point, and from when to when it took (`to` is `-` where that has not happened). With that you can answer an
authority that asks, or the operator at the other end. In JSON a level has `messages`, `kept`, `share_percent`, `met` and
`breaches`, each of those with `document_id`, `access_point`, `from`, `first_attempt_at`, `to` and `seconds`. A month that is not over
can be asked for too.

| Level | From | To | Within | Of all messages |
| ----- | ---- | -- | ------ | --------------- |
| `mls-sent` | a received document's AS4 timestamp | that of our status message (MLS) about it, when it went out for the **first** time | 20 min | 99.5 % |
| `mls-received` | our AS4 timestamp of a document or report, from the **first** attempt that may have arrived | the arrival of the status message of its receiver or of corner 5 | 25 min | 99.5 % |
| `receipt` | the last byte of a received document | our receipt | 2 s | all |
| `client-told` | our first attempt to send a document that then has no receipt | its client is told ([API.md](API.md#a-document-that-is-delayed)) | 10 min | all |
| `ae-mls-sent`, `ae-mls-received` | as above, UAE | the arrival of the status message, ours and theirs | 10 min | all |
| `ae-report` | the validation of a document that a UAE participant sends | corner 5's receipt for its report, or its status message where that came first | 15 min | all |
| `om-report`, `om-report-consumer`, `om-report-received` | the validation (or arrival) of an Omani participant's document | the same | 15 min, to a consumer 30 | all |
| `sk-mls-sent`, `sk-report` | the arrival, and the submission, of a Slovak participant's document | our status message went out for the first time, and the same as above | 10 and 15 min | all |

The first two are the service levels MLS-1 and MLS-2 of the Peppol Network Policy 1.0.0 (4.3), for documents and reports below 10 MB,
each by its own size, and are judged monthly. M2 is "the first sending attempt" (Service Provider Operational Guideline on MLS 1.0.0,
5.4), so that a sender whose access point is down does not count against you. Nothing has gone out, though, as long as that access
point has no address for status messages, or a certificate of yours has expired. M1 is in the message that the receiver has got (7.2). That
is the first one that may have arrived: where only its receipt was lost a repeat starts no new clock, and an attempt that found no
connection starts none. (Where a proxy in front of an access point that is down took the message, nobody can tell, and `mls-received`
counts from there.) What had failed for good and you send again with `document-retry` is another transmission, with a clock of its own.

The next two are from the Peppol Service Level Requirements 1.0.1 (6 and 7). A document that failed, or that its client cancelled,
before the client was told of the delay is not in `client-told`, however late that would have been. Then those of the authorities:
the UAE's requirements 2025.06.10 (annexure, 1 to 4), Oman's (annex A), and the times of Slovakia's testbed (solution architecture
1.2.2, appendix C), as its law names none. They give no percentage, so every message counts; they are left out in a month without
such a message.

* **Two clocks.** An AS4 timestamp is taken from the clock of the access point that sent the message. Keep yours right with NTP.
* **When a receipt was late.** How long it took is measured, and that decides. `from` and `to` are reckoned from the moment at which the
  document was stored: both may be early by as long as the database took, and where a repeat waited for its receipt they are those of
  the first message.
* **Not measured:** your own availability (99.5 % of a month, where 10 s without an answer are an outage; Service Level Requirements
  1.0.1, 3 and 4). A service does not notice its own absence: have the access point and the SMP asked from outside, every few seconds.
  An answer counts from when it is stored here, a moment after it came. The report names this, and what else it cannot know, at its
  end.
* **What you do afterwards changes nothing.** A status message that you have ended (`mls-end`) was due all the same, and stays in the
  list. A document that you have sent again counts in `client-told` once for each sending that took so long.
* **Beside nodes of 2.0**, during the upgrade or after a rollback: they do not write down when a status message came that they take,
  nor when one went out that they are the first to send, nor that a client has cancelled a document for want of one. Such a document
  counts as not measured, and is no breach for that. But in `client-told` it is one: they tell nobody of a delay.
* **Not in it:** documents of sandbox accounts, and those of eDelivery partners, except in the number of documents. What a release
  before 2.1 has stored lacks some of the times, whoever sends or reports it since: the report says how many documents that are.
* **What it costs.** It reads the month's documents once, day by day through an index, from the read replica where
  `DATABASE_READ_URL` is set, over one connection. A month of 1.6 million documents took 26 s, and 96 s when PostgreSQL had to read
  all of it from the disk first (measured with PostgreSQL 18 on a busy machine of 8 processors).

`asp_as4_receipts_late_total` (alert `AspReceiptsLate`) tells of a receipt that took longer than 2 s while there is still something to
be done about it: look at the time to the database and the object store, and at the processors of `asp-ap`; documents of tens of
megabytes take that long by themselves ([DEPLOYMENT.md](DEPLOYMENT.md#what-peppol-asks-for)).

## Incidents

Begin with `fiscenvo-asp status`: what needs somebody has `!!` in front, with who does not answer, since when and why, and a document
as an example; `document-show` tells the rest of that one, `status --json` names up to a hundred of them.
([Operator commands](#operator-commands): how to run one where you are.)

What the service does by itself during each outage is tested (docs/SECURITY-TESTS.md, "Outages and failover"; `make test`
runs the in-process faults, `scripts/chaos.sh` the ones with real PostgreSQL and MinIO containers and with lines that really lose
packets). In short:
nothing accepted is lost or sent twice; clients get `503` with `Retry-After` and retry with their
Idempotency-Key; peers get HTTP 503 and retry; jobs back off (30 s, a status message 3 minutes, doubling to 6 h) and are taken over from dead
workers when their leases expire; and when a receiver (an access point, corner 5, an SMP, the SML's DNS, MyInvois, IRAS, a client's webhook endpoint)
answers again after an outage, what waits for it does not stay on its backoff schedule: each success makes the next few
due, so a backlog drains within moments, and a receiver that comes back weak is not knocked over again. Being woken so costs a
job none of its attempts, and each time that did not help the next is later (30 s, a minute, two and so on); a webhook endpoint
that answers `429` or `503` with `Retry-After` is left alone that long (an hour at most).

* **PostgreSQL down, restarting or failing over:** the API answers `503 unavailable` (also for writes that reach
  a standby after a failover), `/readyz` fails, the AS4 endpoint answers 503; workers retry. (On Kubernetes no pod is ready then,
  and the controller in front answers in their place: `502`, `503` or `504`, without `Retry-After`.) Nothing to do
  after it is back: a connection whose server takes no writes (a standby, the old primary that came back as one) is
  dropped when it returns to the pool, and `/readyz` says `the database takes no writes` until the name leads to the new
  primary. PgBouncer keeps its own connections to the old server: run `RECONNECT` on its console. Else through PgBouncer the same: its own errors are SQLSTATE `08P01` (the first requests wait up
  to `query_wait_timeout`, 30 s, then `server_login_retry` answers at once), which the services treat as an
  outage (checked against PgBouncer 1.26.1 with PostgreSQL stopped).
* **PostgreSQL's host vanished** (power, network, a failover to another host) without closing its connections: no answer
  ever comes on them. The services give up a statement of the queue after a lease (`JOB_LEASE_SECS`), a job after five, or
  after five times `HTTP_TIMEOUT_SECS` when that is longer, and go on with new connections: no restart is needed.
* **The host of a service vanished** in the middle of a transaction: PostgreSQL ends it, and with it its locks, after two
  leases without a word (the services set `idle_in_transaction_session_timeout` and TCP keepalives for their sessions;
  through PgBouncer `idle_transaction_timeout` does it), and another worker takes the work over. If it was adding to the
  [audit log](#who-did-what) at that moment, what is recorded there is refused until then (`503`; a command says "lock
  timeout"): changes of clients, partners and participants, archive exports, cancellations. Documents go on.
* **A receiving access point down for hours:** its documents stay `submitted`/`accepted`, `status` has the reason; they are sent
  soon after its first successful answer, to an old document or a new one. They are retried for three days (22 attempts), longer
  than a weekend, before they fail; so are those to a receiver whose certificate has expired, was revoked or is of a CA no
  longer trusted, or whose SMP's certificate has expired or was revoked: nothing is sent meanwhile. Once it answers again,
  `fiscenvo-asp document-retry --failed-since 2026-12-27 --receiver POP000333 --yes` sends again what was given up meanwhile;
  without `--yes` it counts (below, with what to ask before).
  The client is told within ten minutes, in words without addresses (the event `delayed`; the event `failed` has the reason once
  the attempts have run out), and `asp_documents_delayed` counts these documents: Peppol asks you to look into it at once
  (Service Level Requirements 1.0.1, 7). What they wait for is `who` under "Waiting" in `status`: `ap:<name>` is an access point
  that does not answer: tell its operator (the receiver's entry in the SMP has a `TechnicalContactUrl`). `ap:<name> (HTTP 413)`
  takes no message of this size: its operator raises the limit, and the document arrives. (Its client issues a smaller one in its place
  only after [cancelling](API.md#a-document-that-does-not-arrive) it, where that is possible: else the buyer gets both.) `certificate`: a
  certificate of the receiver's provider is not valid. `registration`: the SML does not know the receiver. `smp:<host>` or
  `sml`: the receiver's SMP or the SML's DNS does not answer. Nothing: a problem of this service, or that access point is busy
  with our other messages; the `reason` says which. Has the receiver moved to another access point, or do you know that it works
  again? `fiscenvo-asp document-retry <document-id>` tries what waits at once, and says until when it would have waited. However often
  you ask, it is given up no earlier for that. (Where a receiver is, is remembered for ten minutes: ask again then if it has just moved.)
* **Our access point certificate expired:** nothing is sent (jobs wait with "our access point certificate …
  expired"); put the new one in at once, as in step 2 [above](#the-access-point-certificate) but without a second pair (an
  expired one is not used); the waiting jobs go out on their next attempt. The `asp_certificate_expiry_seconds`
  alert should have fired 30 days before.
* **Log disk full:** the service keeps working and counts the lost lines (`asp_log_lines_dropped_total`); free
  the disk.
* **Receiving AP answers EBMS:4001 DuplicateDetected (phase4):** when our earlier attempt got no answer, the
  document counts as sent (the signed notice is the evidence, see its events); when the receiver had refused the
  earlier attempt, the document fails with the reason: ask the receiver's operator, it does not have it. Sent again it
  is another message, which that access point looks at anew. It stays the same one, and is refused again (`repair`
  `operator`), where one attempt had no answer and another was refused, as it may be there, and where it was refused before
  release 2.2, which counts the attempts. `document-show` has the ids to ask with. If they have the document, their status
  message makes it `delivered`; if not, they have to forget the message id, or the client issues the sale anew under another
  number, and first cancels this document where a tax authority has it.

* **Registered, and not in the SML's DNS** (`asp_participants_unpublished`): once a day the leader looks up every participant
  registered in the SML and compares the SMP that DNS names with `SMP_PUBLIC_URL`. The workers' log names each one
  ("registered here, and the SML's DNS does not name our SMP for it") and what DNS shows; `fiscenvo-asp participant-list
  --unpublished` lists them. Nobody can send to such a participant. `no SMP`: ask OpenPeppol's service desk (from 17 November to 8 December 2026 the SML confirmed
  registrations that it never published). Another SMP: it moved to another provider; finish the migration (above) or
  ask the client. The number is that of the last check, so it goes down the day after the repair.
* **Registered, and nothing published for it** ("Participants" in `status`, with the specification): that one is not in
  `PEPPOL_SPECIFICATIONS`, taken out too early, or lost with older settings. Nobody can send to these participants, and those who try
  are told that they are not on Peppol: [turn it on again](DEPLOYMENT.md#specifications-and-tax-authorities-on-off-and-back).
* **The Peppol Directory was not told** ("Participants" in `status`: what it has not taken, and why): the attempts last three days, and
  the participant's registration has nothing to do with it. `TLS alert UnknownCA`: the SMP certificate is not one of this stage. Once
  that is settled, `fiscenvo-asp directory-retry` tells it everything that it has missed, as it is by then. Do not let a `deletion`
  wait: the name of a company that has left is public until the Directory has heard of it. With `DIRECTORY_API_URL=off` only
  deletions are named here: turn it on again for them. What another provider has entered since is not touched.
* **A monthly Peppol report not sent** (`fiscenvo-asp peppol-reports`): a period of the last twelve months is queued again each day,
  to `PEPPOL_REPORTING_RECEIVER` as it is set by then. Not one that OpenPeppol refused (the list has its reason): once that is
  settled, `fiscenvo-asp peppol-reports --resend 2026-12` sends it.
* **A document or its report waits for more than a day** (`asp_documents_oldest_open_seconds`; "Waiting" in `status`). Where `who` names
  somebody, that one does not answer (a report: "A tax authority's corner 5 unreachable"). Elsewhere it waits without end, and the
  reason says for what: a withdrawal for its report, which has not arrived itself; for MyInvois, which still says "Submitted" (ask
  IRBM); for an eDelivery partner that is not in `EDELIVERY_PARTNERS_PATH` any more, or whose certificate has expired; or for a worker
  with the connection or the corner 5 that it needs.
* **Our status message does not reach the access point** that sent us the document (MLS; `asp_mls_overdue`, after a day
  `asp_mls_oldest_open_seconds`): it is tried until it arrives, again after 3 minutes, then at longer intervals up to 7.5 hours,
  or sooner when that access point answers something else, though never within 3 minutes of the last attempt. Until 28 February
  2027 it may not have an address for them yet (Peppol MLS Phase-in 1.0.0, 4; the reason is then "unavailable in SMP"); they go
  out once it has. When one has not arrived 24 hours after the first attempt, tell that access point's operator (Service
  Provider Operational Guideline on MLS 1.0.0, 5.5). What both of you need is in the workers' log, at each attempt ("not
  delivered yet", later "not delivered for more than a day"; "not delivered, and not tried again" when that access point has
  refused it for good), and here:

  ```sh
  fiscenvo-asp mls-list                                  # all that are overdue; mls-list POP000333: those to one access point
  fiscenvo-asp mls-send <document-id | access point>     # they say that it works again: now, also what they had refused
  fiscenvo-asp mls-end <document-id | access point> <reason>   # never: it is gone for good, or they do not want them
  ```

  `sbdh id` is the id of their document, `mls id` that of our message about it; one that was `given up` was refused for good. The six
  digits of the access point are its SPID. Whom to call: `GET /v1/lookup?participant=0242:<SPID>` names its `smp`, and the entry of
  that participant there has a `TechnicalContactUrl`; without one, the list of service providers on peppol.org. What you end is not
  sent any more, and ends these two alerts (one that was refused stays in `asp_jobs_dead` for a week); the reason stays with the
  document, where its client can read it. It stays in the [service report](#service-levels): it was due. One that a worker is sending
  at that moment is left, as it may arrive: the command says so, run it again in a minute.
* **Malaysian documents wait although MyInvois answers:** it allows 12 logins, 12 searches and 100 submissions a minute for your
  client id, whichever taxpayer they are for. A document whose submission had no answer is searched for before it is submitted
  again, and so is one that MyInvois calls a repeat (DV302): after an outage in the middle of the submissions, or when a taxpayer
  exports hundreds of invoices again that another system has just submitted, they take up to an hour.
* **A tax authority's corner 5 unreachable** (the FTA's, Oman's, Slovakia's) or not to be found (its SMP or the SML does not know
  it), or IRAS: reports, their withdrawals and the submissions to IRAS are tried until they arrive, at intervals up to 7.5 hours, and
  at once when it answers another one. The log has a record of each attempt with both SBDH ids, as for a status message. In the UAE, per the MoF guidelines (V2.1 §15.4), notify affected clients and the FTA (e-invoicingsupport@tax.gov.ae) of the disruption, and make sure delayed
  documents are reported once service is restored ("Overdue" in `status` is empty then).
* **Our AP down:** senders retry; after restore, `status` has under "Given up" what we could not send for so long that its attempts ran
  out.
* **A document whose attempts ran out or whose TDD was rejected by corner 5** (`state` or `fta_state` `failed`, or
  `fta_state = rejected`): once the receiver or corner 5 answers again, `fiscenvo-asp document-retry <document-id>`
  moves a sending that failed before delivery back to `validated`, moves a report to the tax authority that failed back to `pending`,
  reconciles any durable `peer_acceptances` receipt, or (for an authenticated corner-5 MLS rejection `fta_state = rejected`
  or rejected Withdraw TDD, even if the synchronous AS4 receipt was lost) preserves the prior attempt immutably in
  `tdd_attempts`, increments `tdd_attempt`/`tdd_withdraw_attempt` and queues a fresh Resubmit TDD (`TDT-006=R`) or
  Withdraw TDD (`TDT-006=W`) with a new SBDH `InstanceIdentifier` (UAE DCTCE SA 1.0.5 §3.2.1/§4.2.1/§5.2.1/§7.2.1),
  each with an event and a webhook in one transaction. What the other access point has refused with a signed error each
  time that it went out, the document, its report or its withdrawal, goes as another message, with a new SBDH id and
  MessageId: it would refuse the same one as a repeat for ever. After an attempt without an answer (one that found no
  connection is none) it stays the same message, so that nobody books it twice.

  After an outage take all of them together, as far back as finished jobs are kept (`RETENTION_OPERATIONAL_DAYS`). **Ask first**
  whether a client has invoiced one of these sales anew, under another number: the buyer would get both. (In the UAE, Oman and
  Slovakia the client cancels the first one, and in Malaysia what MyInvois has validated in the last 72 hours; once it is cancelled it
  is left out. Elsewhere that is not possible, and the sale should not have been invoiced anew.) If one has, send the others one by one,
  `document-retry <document-id>`, instead of this:

  ```sh
  fiscenvo-asp document-retry --failed-since 2026-12-27         # only counts them, by whom they were for and why
  fiscenvo-asp document-retry --failed-since 2026-12-27T14:00:00Z --receiver POP000333 --yes   # to one access point, or 0235:…
  ```

  Of each document it sends again what was given up since then, and nothing else: a report without its document, a document with the
  report that it needs. It names what it leaves out, and why: a document that has arrived since, that its receiver has refused, that its
  client has cancelled, or whose report is still being taken back. Also one whose cancellation MyInvois did not answer before the
  attempts ran out: nobody but its client can ask for that again, within 72 hours of the validation
  ([API.md](API.md#malaysia-myinvois-first)). Tell it; `status` goes on naming the document. Stopped in the middle, the command goes on
  where it was when you repeat it. A report that corner 5 has rejected is not among them, nor a document that another one
  would go out with: it needs a look first, and its own `document-retry <document-id>`.

  A client can do the same for its own document with `POST /v1/documents/{id}/retry`, five times an hour, and as another message
  20 times at most, but not where another report would follow one that corner 5 has rejected: `failure` tells it when to ask you
  (`repair` `operator`).

  For an overdue `fta_state = 'reported'` document awaiting a
  missing C5 MLS past `MLS_DEADLINE_MINUTES` (UAE DCTCE SA §§3.2.2/4.2.2/5.2.2/7.2.2), reconcile status with corner 5
  first and then pass `--confirm-c5-missing` (`fiscenvo-asp document-retry <document-id> --confirm-c5-missing`), which
  records an audited operator confirmation note and sends the same report again as what it was (`TDT-006=S`, or `F` for a
  received document that failed validation). For all of them:

  ```sh
  fiscenvo-asp document-retry --reports-unanswered     # counts them, and prints the second command with the time of this count (--json: `until`)
  fiscenvo-asp document-retry --reports-unanswered --until 2026-12-28T14:05:00Z --confirm-c5-missing --yes
  ```

  Ask corner 5 between the two. The second one takes what was overdue at that time and still has no answer. It leaves alone what has
  become overdue while you asked, and what has changed in any way since, which it names: both are for the next count. It sends the
  reports, or their withdrawals, and never a document to its buyer. Not for an Omani report: the architecture forbids
  to send it again without an answer (SA 1.0.5 §5.6, §6.6), the authority has to repeat its answer. When C3 rejects an outbound document
  via MLS `RE`, or it cannot be delivered for good (its receiver has not answered for three days, or refuses the message),
  after its TDD was already submitted or dispatched, a Withdraw TDD (`TDT-006=W`; in Oman `D`) is queued automatically
  (`fta_state = withdrawn` once C5 confirms); none when C5 has refused the TDD, and so has nothing to withdraw (`not_required`). One
  that was only not delivered can be sent again with `document-retry`: at once while the withdrawal has not gone out, which is then
  dropped and the first report stands, or with a new report once the withdrawal is over (in the UAE always, where the document goes
  as another message, as its report names the message); the command says so when it is too early, and
  only has the withdrawal tried again at once. Nobody can send the document after its issuer has cancelled it. When C5 has refused the
  withdrawal of such a document, the
  command sends the document too, as its first report still stands; is it to be given up instead, let its issuer cancel it first, and
  the command sends the withdrawal again. A Slovak report stands until the client corrects or cancels the
  document, or you send it again
  ([API.md](API.md#oman-and-slovakia-reports-and-corrections)); a cancelled correction whose own report failed for good needs
  `document-retry`, which sends that report and then its withdrawal. A receiver's earlier signed refusal of the same message stays recorded
  (`peer_refusals`, kept with the document): if it then answers EBMS:4001, the document fails again with that reason.
  A received document whose status message (MLS) the sender's access point refused for good (`asp_mls_overdue`) gets it sent
  again by the same command, also when its report, which corner 5 has rejected, cannot be corrected: the command says both.
  A document already delivered, one rejected by its receiver's MLS after delivery (sending is not retried), or one
  whose job is still running is left alone (the command says so).
* **A worker or node lost:** nothing to do; its jobs are taken over when their leases expire and the leader lease
  moves to another worker (`asp_leader_terms_total`). If every worker is down, the queue grows
  (`asp_jobs_oldest_ready_seconds`) and drains when they return.
* **OCSP responder or CRL point down:** OCSP falls back to the CRL; with neither, deliveries and inbound messages
  are retried (hard-fail), never accepted unchecked. Cached answers keep working until their `nextUpdate`.
* **Object store down:** submissions answer `503 storage_unavailable`, inbound senders get 503 and retry,
  `/readyz` fails (on Kubernetes the controller in front answers then, as above); nothing is half-stored. A worker that does not reach it says so in its log and begins no document and no report
  until it does (it looks every ten seconds), so that others who reach it have them; status messages go on. An object that the store
  does not have (it failed over to a copy that lags
  behind, or was restored to an earlier time) is waited for like the store itself; when the attempts run out, the document
  is `failed` with "object … is missing" in its events: bring the object back and run `document-retry`.
* **Key compromise (AP or SMP):** revoke at the Peppol PKI and get a new certificate. The access point's takes the place of the
  old one at once, everywhere, without a second pair: a revoked certificate opens and signs nothing any more, and senders look us
  up again. For the SMP's ask OpenPeppol's service desk to put the new one in: the SML takes no announcement from a revoked
  certificate, and would change on the next day at the earliest.
* **API key leak:** `fiscenvo-asp key-revoke <key-id>`; issue a new one.

## Across hosts, zones and regions

Measured on three separate cloud VMs across three continents (São Paulo ↔ Boston 116.3 ms RTT, São Paulo ↔ Frankfurt
208.4 ms, Boston ↔ Frankfurt 92.1 ms; see docs/BENCHMARK.md, "Real hosts"):

* **Keep the services next to the database.** A submission makes about 26 database round trips one after the
  other, a read about 9: with the database 116.3 ms away a submission takes about 3.3 s (median 3.26–3.34 s) and
  end-to-end throughput plateaus at 156–161 docs/min, compared with ~10 ms steady-state submission and 2 765–3 170
  docs/min on one machine (or 1 165–1 630 docs/min at 2 ms DB RTT). Every millisecond between the API (or a worker) and
  PostgreSQL adds about 26 ms to a submission. Put the API, the access points and the workers in the database's zone
  (in the UAE in a UAE region); across zones expect 1–2 ms per round trip, across regions do not split them.
* **Pool sizing for a database that is not local:** the pool does not ping before each query (a connection idle
  for a second or more is checked first), but a released connection is asked whether its server takes writes
  and then pinged by sqlx, in the background, so a connection is busy for three round trips per query. Allow for it in `DATABASE_MAX_CONNECTIONS`.
* **Webhooks to distant clients** hold a worker slot for the whole exchange (p50 337 ms to a client 85.6–209.1 ms
  away), 12 per invoice: raise `WORKER_CONCURRENCY` (I/O, not CPU) rather than adding cores.
* **Clients retry with an `Idempotency-Key`:** a submission whose answer is lost (an API replica or host gone) is
  sent again under the same key and answered `200` with the same document; during the 30-minute chaos soak, all 421
  client retries returned the original document with zero duplicates.
* **CPU limits and runtime threads:** a service held to one CPU or less by a quota should not run eight runtime
  threads; set `TOKIO_WORKER_THREADS` to the quota (two for up to two CPUs). Bursts of runnable threads otherwise
  raise the host's load and the service's own CPU waiting without any more work done.
* **Outages, failover, and catch-up:** across the 30-minute real-host chaos soak (link lag/drops, worker `SIGKILL`,
  worker `SIGTERM` rolling drain, PostgreSQL restart, 45 s MinIO outage with 3 receipts buffered in `peer_acceptances`,
  and inter-host network partition), all 3 056/3 056 invoices completed with zero loss, zero duplicates, and 100 %
  cryptographically verified AP + C5 receipts; the leader lease failed over cleanly A → B → C (tokens 1 → 2 → 3) and
  MinIO catch-up took 3 s. On PostgreSQL 18 streaming-replica failover under live load, standby promotion took 0.28 s
  and `/readyz` returned 200 in 0.70 s (200/200 invoices completed, 0 lost/duplicated). On `SIGTERM`, a release worker
  drained mid-flight jobs and exited in 0.87 s with 0 lease reclaims. Shorten `JOB_LEASE_SECS` (30 s on the real hosts)
  if a dead worker's jobs should move faster.
* Between hosts use the database's and object store's own TLS (`sslmode=verify-full`, an `https` S3 endpoint) on
  a private network; the benchmark on separate hosts uses `asp-link` tunnels instead, because its services listen
  on 127.0.0.1 only.

## Running tests on hosts shared with other services

`scripts/hosts/asp-hosts.sh` runs the benchmark on hosts that also run other services, without changing anything
else on them: an unprivileged user and one directory (`/opt/asp-test`), transient systemd units with CPU and memory
limits, a read-only system and private `/tmp`, ports 18000-18999 only (checked free first), no packages, firewall,
sysctl or service changes, a PostgreSQL cluster of its own from the host's binaries on its own port, and a
before/after snapshot of every host (services with their main PIDs, ports, users, crontabs, timers, disk, firewall
and sysctl hashes). Its watchdog stops every test unit when a configured health page changes or takes more than 5 s, when another
service's cgroup waits for CPU, I/O or memory more than 10 % of the time, or when a host's load average is over 1.5 times its
CPUs; host-wide pressure is not used, because it counts the test's own throttled threads too.
