# Releases

Releases are built and signed by [`.github/workflows/release.yml`](../.github/workflows/release.yml) in
`pwn-all/Fiscenvo-ASP` when a tag `v<version>` is pushed, after [`ci.yml`](../.github/workflows/ci.yml) has passed for the
tag's commit: the workflow waits for it, and publishes nothing when it failed or never ran. Both `amd64`/`x86_64` and
`arm64`/`aarch64` artefacts are built natively on GitHub's Linux runners (no QEMU).

## What is published

### Container image

Multi-arch OCI image (`linux/amd64` and `linux/arm64`) on the GitHub Container Registry, built from
[`Dockerfile`](../Dockerfile) (`gcr.io/distroless/cc-debian13:nonroot`, no shell, non-root user, all five
service binaries in `/usr/local/bin/`, `LICENSE` and `THIRD-PARTY-LICENSES` in `/usr/share/doc/fiscenvo-asp/`):

| Tag | Updated for |
| --- | ----------- |
| `ghcr.io/pwn-all/fiscenvo-asp:<version>` (e.g. `2.2.1`) | Every release and pre-release |
| `ghcr.io/pwn-all/fiscenvo-asp:latest` | Highest stable release only (never pre-releases or older patch lines) |

### Linux archives

Static PIE Linux binaries (`statically linked` against musl, no glibc or shared-library dependency, works across
Linux distributions), attached to each GitHub Release:

| File | Content |
| ---- | ------- |
| `fiscenvo-asp-<version>-linux-x86_64.tar.gz` | `x86_64` static binaries (`fiscenvo-asp`, `asp-api`, `asp-ap`, `asp-smp`, `asp-worker`), [the files that go with them](#the-files-of-a-release), `INSTALL.txt`, `README.md`, `LICENSE`, `THIRD-PARTY-LICENSES` |
| `fiscenvo-asp-<version>-linux-aarch64.tar.gz` | Same contents for 64-bit ARM (`aarch64`) |
| `fiscenvo-asp-<version>-linux-<arch>.cdx.json` | What is in the archive's binaries: every crate they depend on, with its version and licence (CycloneDX 1.6) |
| `fiscenvo-asp-<version>-image-<arch>.cdx.json` | The same for the container image (`amd64`, `arm64`), with the Debian packages of its base |
| `SHA256SUMS` | SHA-256 checksums of the files above |
| `SHA256SUMS.sigstore.json` | Keyless Sigstore signature bundle for `SHA256SUMS` |

### The files of a release

The Compose file, `.env.example`, all of `deploy/` (systemd units, Kubernetes manifests, limits, alert rules, PgBouncer's settings) and
these documents are in the Linux archive, and so under the signed `SHA256SUMS`: [verify it](#verifying-a-release) and unpack it, also
where you run the image. The releases up to 2.2.0 have the Compose file, the manifests and the documents in the repository only, at their tag:

```sh
git clone --depth 1 --branch v2.2.0 https://github.com/pwn-all/Fiscenvo-ASP.git fiscenvo-asp-2.2.0
```

As a remote base of kustomize the repository needs `GIT_DEFAULT_HASH=sha256` in the environment, as its objects are SHA-256. And the
files in those older archives belong to another user: unpack them with `tar --no-same-owner` when you are root.

### What is inside

[`THIRD-PARTY-LICENSES`](../THIRD-PARTY-LICENSES) has the licence of every crate and library that is compiled into the
binaries. The `.cdx.json` files (a software bill of materials, SBOM) are for programs: `grype sbom:FILE`, for example, looks
for known vulnerabilities in what they list. A scanner that is pointed at the image or at a binary finds the crates too,
because each binary names them ([`cargo auditable`](https://github.com/rust-secure-code/cargo-auditable)). It also shows some
forty that are not in it: cargo counts parts of dependencies that are turned off and never compiled, SQLite and `ring` among
them. The files above list only what is there. Releases up to 2.0.0 have none of this, nor the build provenance below.

## Verifying a release

Verification uses [cosign](https://docs.sigstore.dev/cosign/system_config/installation/) v3 or later and
`sha256sum`. Signatures are keyless: GitHub issues a short-lived OIDC token to the release workflow, Sigstore
issues a certificate bound to `pwn-all/Fiscenvo-ASP` and the release tag, and the signature is recorded in the
public Rekor transparency log. The workflow verifies both signatures, and the build provenance, with the same commands
before publishing.

### Linux archives

Download the archive, `SHA256SUMS` and `SHA256SUMS.sigstore.json` into an empty directory, then:

```sh
V=v2.2.1

# 1. Verify that SHA256SUMS was signed by the release workflow for this tag.
cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/pwn-all/Fiscenvo-ASP/.github/workflows/release.yml@refs/tags/$V" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com

# 2. Verify the archive checksum.
sha256sum -c SHA256SUMS --ignore-missing
```

Both commands must succeed (`Verified OK` and `OK` for the archive).

### Container image

```sh
V=v2.2.1

cosign verify "ghcr.io/pwn-all/fiscenvo-asp:${V#v}" \
  --certificate-identity "https://github.com/pwn-all/Fiscenvo-ASP/.github/workflows/release.yml@refs/tags/$V" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

The command exits 0 and prints the verified signature payload as JSON. Both the multi-arch index and each
platform manifest are signed (`cosign sign --recursive`), and the workflow signs and verifies the immutable
manifest digest before promoting any public tag. To deploy the exact manifest you verified, pin the
`critical.image.docker-manifest-digest` value as `ghcr.io/pwn-all/fiscenvo-asp@sha256:<digest>`.

### Build provenance

A signed statement of GitHub ([artifact attestation](https://docs.github.com/en/actions/concepts/security/artifact-attestations),
SLSA provenance) says from which commit and in which run of the workflow each file and the image was built. To check it you need
GitHub's [`gh`](https://cli.github.com), signed in to any account:

```sh
V=v2.2.1
ID="https://github.com/pwn-all/Fiscenvo-ASP/.github/workflows/release.yml@refs/tags/$V"

gh attestation verify "fiscenvo-asp-${V#v}-linux-x86_64.tar.gz" --repo pwn-all/Fiscenvo-ASP --cert-identity "$ID"
gh attestation verify "oci://ghcr.io/pwn-all/fiscenvo-asp:${V#v}" --repo pwn-all/Fiscenvo-ASP --cert-identity "$ID"
```

Each command must exit 0. With `--format json --jq '.[0].verificationResult.signature.certificate'` it prints the commit
(`sourceRepositoryDigest`) and the run (`runInvocationURI`).

## Version policy

- Versions follow semantic versioning (`MAJOR.MINOR.PATCH`, with pre-release suffixes such as `0.1.1-beta` or
  `0.1.0-rc.1`).
- `[workspace.package].version` in [`Cargo.toml`](../Cargo.toml) is the single source of truth; every crate
  inherits it via `version.workspace = true`, and every binary prints it on `--version`.
- Release tags are `v<version>` (for example `v2.2.1`). The release workflow refuses to publish if the tag
  does not match `Cargo.toml`, if this file has no matching section under **Release notes**, if `ci.yml` has not passed
  for the tag's commit within an hour, or if the tag was moved or deleted meanwhile.
- Pre-releases (versions containing `-`) are marked as GitHub Pre-releases and publish only the versioned image
  tag (`:<version>`), never `:latest`.
- Stable releases (no `-`) publish as full GitHub Releases; `:latest` and GitHub's "Latest" release marker advance
  only when the version is at or above the highest existing stable semver tag. Delete the tag of a release that never came
  out: it would hold both back.
- Schema migrations are additive; run `fiscenvo-asp migrate` before rolling the services to a new release
  ([DEPLOYMENT.md](DEPLOYMENT.md#upgrades)). When upgrading from a release older than migration 0021, drain workers older
  than migration 0021 before running `migrate` so legacy workers do not record refusals into `jobs.peer_refused`
  after migration 0022 backfills single-transmission refusals into `peer_refusals` (and drain pre-0020 API
  replicas before issuing new operator suspensions or reactivations).
- Any `/v1` API change is recorded in [`openapi.yaml`](openapi.yaml) and the release notes below.

## Release notes

### 2.2.1

For whoever runs it: shorter restarts, commands that say more, and one text for every upgrade. Real installations, on systemd, Compose
and Kubernetes, went from 2.0.1, 2.1.0 and 2.2.0 to this release and back by these documents while invoices were flowing, and twice their
servers were switched off in the middle of it. None of 444 482 invoices was lost or doubled; what their operators stumbled over is
mended here.

Upgrading from 2.2.0: there is no migration, and the order does not matter. Take the new Compose file and `deploy/` too; on hosts with
their own database, [one line of the units](DEPLOYMENT.md#on-hosts). From 2.1 or 2.0.1 it is one step as well ([DEPLOYMENT.md](DEPLOYMENT.md#upgrades)). Before it:

- `migrate` wants the `MAX_BODY_BYTES_IN_FLIGHT` that `asp-api` and `asp-ap` have: on hosts it belongs into `asp.env`, not into `api.env` and
  `ap.env` only.
- If an external metrics adapter scales your workers on the queue, add [its patch](DEPLOYMENT.md#autoscaling-the-workers-on-the-queue) to
  your overlay, as the base looks at the CPU only now.
- Look at your scripts: `audit-verify` prints what it finds to its output (it was the error output; the exit code is 1 as before), and
  `end-users-due` is empty only when everybody has been checked.

New for operators:

- **Upgrades to paste.** [One block](DEPLOYMENT.md#upgrades) for each way to run it, and one for the way back: one process for everything,
  separate services on hosts, Compose, Kubernetes. Each ends at what fails, and what still runs goes on.
- **A restart of one process** is over in a moment. It finishes its jobs first and answers requests meanwhile; it was away for as long as
  its slowest receiver took, up to a minute. And it no longer looks through all stored documents at each start.
- **`migrate` says what it has done:** the number of the schema, and how many migrations it has applied. When a backup or a long report
  is in its way it says so in words. It refuses limits that `asp-api` and `asp-ap` would refuse, before these are replaced.
- **`fiscenvo-asp ready`** says whether the service is ready, or why not. The Compose profile `prod` has it as its health check, so that
  `docker compose up -d --wait` waits for the new container, and fails when it does not get there.
- **Which release runs** is in the first line of each log and in `asp_service_info{version=…}`. When the object store is not ready the
  log has its answer.
- **The archives** have the Compose file, all of `deploy/` and the documents, and their files belong to root.
- **The commands:** `document-retry <document-id>` also sends at once what waits for its next attempt. `end-users-due` names whom nobody
  has checked yet, however far the day is. `status` names registered participants for whom nothing is published, because their
  specification is not in `PEPPOL_SPECIFICATIONS`. `document-show` has the receiver's answer and its time. `-` in the place of a file is
  what you pipe into the command. A name (`--by`) is asked for only when something changes. `sml-smp-register`, `-update` and `-delete` say
  that it is done.
- **A new access point certificate:** [the steps](OPERATIONS.md#the-access-point-certificate) have a block for one process for everything
  too, and the log names each access point that still encrypts to the old one.
- **Compose:** the ports of the profile `prod` can be set (`ASP_PROD_API_PORT`, `ASP_PROD_AP_PORT`, `ASP_PROD_SMP_PORT`).
- **Kubernetes:** [a controller in the place of ingress-nginx](DEPLOYMENT.md#another-ingress-controller), which is retired, and [an object store
  with a certificate of your own CA](DEPLOYMENT.md#an-overlay), both as they were tried.

Mended:

- A client reads `413` for a document over the limit whatever its size, and also when it did not say the size first; through a web server
  it mostly got `502` for one of more than four times the limit, and repeated it.
- When the receiver's access point answers `413`, client and operator read that it takes no message of this size, not that it does not
  answer. When ours does, its operator finds that in the log and in `asp_as4_inbound_refused_total`.
- With one process for everything, documents and status messages between two of its own clients no longer fail during a restart, to be
  repeated minutes later. And a client that fetches its archive then holds it up for 15 s at most, not for a minute.
- When an access point, or corner 5, is slow and has as many of our messages in hand as it may (`PEER_SEND_MAX_CONCURRENT`), the others
  stand in line, and as a rule the oldest goes first (with thousands in line, for every second place). It was chance who came next, so that
  a report could miss its time while younger ones went; and a thousand that waited kept a worker busy with nothing else, and an autoscaler
  starting more of them. `status` shows documents and reports that wait so after ten minutes.
- A host that is shut down stops the service before its database: the units name PostgreSQL's.
- A worker that is stopped while it waits for a lock hands back in time what it has in hand, and begins nothing that it is given at that
  moment.
- A worker that does not reach the object store, while others do, leaves documents and reports to them, and goes on with status messages. It
  failed sooner than they were done, and so got most of them, each to be tried again later.
- When its worker or one of its periodic tasks crashes, a service starts them again. It went on answering that it was ready, and sent
  nothing until somebody restarted it.
- After the connection to MyInvois was ended, a client's cancellation was queued for it all the same, and with that no service started
  any more. It is refused now, with the reason.
- A container that is stopped, or replaced, while its service is still starting ends in seconds; it was killed after a minute and a half.
- `deploy/k8s`: the workers' autoscaler took no worker away as long as the queue's metrics could not be read; and a migration Job that
  fails keeps its log.
- `fiscenvo-asp` without a command prints the list of commands; it crashed. Slow statements are not logged into the terminal any more.
  `sml-smp-certificate` writes the serial number into the audit log also from a file with the whole chain. `document-retry` says that
  there is no such document, and names what it has queued, not what was on its way anyway. `document-show` no longer shows a receipt
  that never came for a document which its receiver has confirmed. `service-report` shows by how many milliseconds a receipt was late.
- `/readyz` names the database when that never answers, and a service that does not find it at its start says which one, and why.

### 2.2.0

For whoever connects software: invoices to Europe as JSON, errors that say what to write instead, and failed documents that their
sender repairs without the operator.

Upgrading from 2.1.0:

1. There is nothing to configure. Run `migrate` (migrations `0058` and `0059`; not through PgBouncer), then roll **every `asp-worker`**,
   only then `asp-ap` and `asp-smp`, and `asp-api` last ([DEPLOYMENT.md](DEPLOYMENT.md#upgrades), with the
   [way back](DEPLOYMENT.md#back-to-21-or-201)). What an access point has refused before the upgrade stays the same message when it is
   sent again, and may be refused once more ([what to do then](DEPLOYMENT.md#from-21)).
2. Tell your clients what is under "For clients" below, before the first `asp-worker` runs this release: webhooks have their new fields from
   then on.

What is new:

- **Invoices to Europe as JSON.** Invoices and credit notes in Peppol BIS Billing 3.0 (also self-billed), XRechnung and NLCIUS can be sent as
  JSON: name one of them in `specification`. We calculate the amounts, write the UBL and check it by the official rules. Without
  `specification` a JSON document is PINT AE, as before. An error names the JSON field where the rule is about one, and what XRechnung
  requires is said in English at the field, all of it at once ([JSON-INVOICES.md](JSON-INVOICES.md)).
- **Errors say what to write instead, and where.** `xpath` and `line` lead to the element in your UBL. For PINT AE each of the 294 rules says
  in plain words what it wants, with the element, its IBT or BTAE number and a `link` to the rule's official page.
- **Warnings, weeks ahead.** The answers of `POST /v1/documents` and `POST /v1/validate` have `warnings`, which refuse nothing: what the official
  rules only advise and, with the day in `mandatory_from`, what their next release will refuse in a document that passes today (Peppol
  BIS Billing 3.1.0 from 22 February 2027, the PINT releases from 8 March 2027). `POST /v1/validate?on=YYYY-MM-DD` checks by the rules of
  that day, so that a test suite can be green before it.
- **Who, and how much.** The list of documents, each document and the webhook `document.received` say who the seller and the buyer are, the
  currency, the amount due and the due date, for every specification, sent and received.
- **Why a document has failed.** `failure`, in `GET /v1/documents/{id}`, in the list and in the webhooks, has a code, a sentence, the
  receiver's or the tax authority's own reasons, and what helps: send it again, correct it under the same number, a credit note, or your
  service provider ([API.md](API.md#why-a-document-has-failed)). `document-show` prints it too.
- **Sent again by its client.** `POST /v1/documents/{id}/retry` sends a document again that could not be delivered, or whose report could not, up
  to five times an hour, and as another message 20 times at most, with an entry in the audit log. Not where another report would follow one
  that the tax authority has refused: `409`, and `repair` says `operator`. In the sandbox a buyer `0235:1999999905` shows it.
- **What was refused each time goes as a new message** when it is sent again, by the client or with `document-retry`: an access point that
  has refused a message with a signed error refuses its repeat for ever. After an attempt without an answer it stays the same message, so
  that nobody books it twice.
- An access point that the receiver has left can still confirm a document that went there. A report that never reached the tax authority is
  not sent any more once its document was cancelled or refused, but for that of a Slovak correction, which replaces the one before it. A
  cancellation no longer gets `503` because a worker was just ending the withdrawal.

For clients:

- New fields in answers and webhooks: `warnings`, a list that is mostly empty, and `failure`, `seller_name`, `buyer_name`, `currency`,
  `amount_due` and `due_date`, which are `null` where there is nothing to say (the names and amounts also for documents that were stored
  before, or refused); `earlier_transmissions`, mostly an empty list, in the evidence (`part=all`) and in each line of the archive export
  (one that you made before does not have it); `xpath`, `line` and `link` in an error, where they can be told. A client that refuses fields
  that it does not know has to be generated again. One that is generated again expects them in answers: use it for calls when every
  `asp-api` runs this release.
- Use `POST /v1/validate?on=` once every `asp-api` runs this release: an answer without `warnings` is of an older one, which takes no notice
  of `on` and has checked by today's rules.
- The texts of errors are new, the rule ids are not. An error of an official rule in a JSON document can come without `path`.
- A JSON document of a specification that the service does not exchange is refused at `specification` (`422 invalid_document`), and nothing
  is stored; it was stored as `rejected`.
- JSON, PINT AE too: a rate that you state in `totals.vat_breakdown` has to be ours, and each group may be there once. A wrong rate for
  `AE`, `E` and the like was taken without a word.
- In the UAE and Oman, where the receiver is looked up at once, one whose entry on Peppol names no SMP that can be used is
  `422 receiver_unreachable`, and no longer `receiver_not_on_peppol`.

For operators:

- Until the next releases of the rules are in force (22 February and 8 March 2027), checking a submitted document by its official rules
  takes about twice the processor time, 1 to 3 ms more for an ordinary invoice. `?on=` and the warnings about the next release are not there
  where you have set `VALIDATOR_URL`.
- `document-retry --failed-since` leaves out a document that would go out with another report after the tax authority has refused the last one,
  and names it. Look at the reason first, then run `document-retry <document-id>`. (A Slovak document goes again without a report, and is not
  left out.)

Known: the releases of the official rules that are in force from 22 February 2027 (BIS Billing 3.1.0, NLCIUS 2.0.3.14) refuse Greek VAT
numbers with their prefix `EL`. CEN has mended that on 20 December 2026 (issue 532); the archives that this service carries follow when a
release has it.

### 2.1.0

What Peppol and the tax authorities ask of an accredited provider, and commands instead of SQL for whoever runs one.

Upgrading from 2.0.1:

1. Take over `deploy/k8s` (memory, limits, `AP_CONTACT_URL`; new: `operator.yaml`), the Compose file with `deploy/peppol.env`, and
   `deploy/prometheus/alerts.yml` ([where they are](#the-files-of-a-release)), and keep those of 2.0.1 for the way back. Both deployments
   now take documents of 100 MB and wait 120 seconds, as Peppol asks:
   `asp-ap` and `asp-worker` may use 2 GiB of memory each and `asp-api` 3 GiB, your ingress controller needs
   `client-body-timeout: "120"`, and a smaller `MAX_BODY_BYTES_IN_FLIGHT` of your own has to go up
   ([DEPLOYMENT.md](DEPLOYMENT.md#what-peppol-asks-for)). On Kubernetes add `asp-operator` to the network policy that you have written
   for an object store of your own: `document-retry` reads from it.
2. Set `AP_CONTACT_URL`, a page or `mailto:` address where other providers reach you: our SMP publishes it.
3. Workers and, for `participant-migrate-out`, the operator's commands connect to `directory.peppol.eu` now (test stage:
   `test-directory.peppol.eu`), port 443. Open that, or set `DIRECTORY_API_URL=off`.
4. In production every command that changes something wants to know who runs it: give your scripts `--by "<name>"`, or set `OPERATOR`.
   `participant-verify` and `participant-migrate-in` also need `--against <register or document>`, a complete record of the company, and
   with `--record <n>` which version of it was checked.
5. Upgrade in this order, with the commands that [DEPLOYMENT.md](DEPLOYMENT.md#upgrades) has for systemd, Compose and
   Kubernetes (where `kubectl apply -k` alone rolls everything at once): `migrate` (migrations `0049` to `0057`; not through PgBouncer),
   **every `asp-worker`**, only then `asp-ap` and `asp-smp`, and `asp-api` last: a
   worker or an access point of 2.0 fails for good some of what the new nodes take. With separate services the operator's commands need
   [a user (`asp-cli`) or secrets (`cli.env`, `cli/`) of their own](DEPLOYMENT.md#from-201) from now on. At the end run
   `fiscenvo-asp end-users-deadline <day>`: by then everybody whom you serve already has to be checked, and without it they are due at once
   ([OPERATIONS.md](OPERATIONS.md#who-your-end-users-are)). The [way back](DEPLOYMENT.md#back-to-21-or-201) is there too.
6. Clients and partners send `end_user` and `directory` with a participant only when every `asp-api` runs this release: an older one
   takes a client's claim and drops them, and refuses a partner's (`422`).
7. When the last node of 2.0 has been gone for an hour, and everything it wrote is sealed: `fiscenvo-asp audit-verify`. It names each
   entry that those wrote into the audit log during the upgrade; look at them, and keep the head that it prints somewhere else.

What is new:

- **The person on call needs no SQL.** `fiscenvo-asp status` says on one screen what needs somebody and why (exit code 1 when anything
  does), also which reports a tax authority has refused (new alert `AspFtaReportsRefused`). `document-find` and `document-show` follow a
  document by any id that the other side quotes, and `document-retry --failed-since <time>` counts what an outage has left behind and
  sends it again with `--yes`: of each document what was given up, and nothing else. Further commands deal with status messages, clients,
  participants, the Peppol Directory and the monthly reports. All answer in JSON too (`--json`), and each deployment has a place for them
  ([OPERATIONS.md](OPERATIONS.md#operator-commands)).
- **Whom you serve, on record.** Every participant has a sealed record of the company behind it, with the items that Peppol's Internal
  Regulations ask for, its consent and the date of its contract. Clients and partners send it (`end_user`, or `PATCH …/end-user`), or you
  enter it. A change and a year make a check due again (`end-users-due`, alert `AspEndUsersDue`), a check is of the version that you have
  looked at and of no other, and `end-user-evidence` prints everything for an authority. Every participant in an answer carries
  `end_user_status`. With `PURGE_EXPIRED` it all goes `RETENTION_YEARS` after the participant was removed.
- **Who did what.** The audit log has an entry, with a name, for every command that changes something, every change with a partner key and
  what a client changes with its own (participants, webhook, archive export, cancellation). It shows when somebody with access to the
  database has changed, removed or put in an entry, or cut off its end: run `audit-verify` every day. `audit-log` lists it, `audit-export`
  writes it for your SIEM. `migrate` takes out of the entries of earlier releases what a partner's webhook address had after the host, as
  that may be a secret. Keep old `ARCHIVE_KEYS` as long as the entries: with `PURGE_EXPIRED` these go after `RETENTION_YEARS`.
- **Service levels.** `fiscenvo-asp service-report <YYYY-MM>` says how a month kept those of Peppol, the UAE, Oman and Slovakia, with every
  message that did not. Documents of earlier releases are not measured, nor those whose status message a node of 2.0 took, or was the
  first to send, while you upgraded.
- **A delay is told.** A client hears within ten minutes of the first attempt that a document has not reached its receiver yet: the event
  `delayed`, and `delay` in `GET /v1/documents/{id}`, have the reason and the next attempt. In the sandbox a buyer `0235:1999999904` shows it.
- **Removals in time.** The operator takes a participant off the network with `participant-remove`, and its client reads why in
  `status_detail`; a partner does it with `DELETE /v1/partner/clients/{id}/participants/{participant_id}`. One that is open longer than
  its country allows (1 working day in Oman, 2 in Italy, 3 elsewhere) raises an alert. A removal waits until no registration of that
  participant is under way: the SML could hear of the two in the wrong order, and kept the company.
- **Business cards and the Peppol Directory.** A participant whose claim says `"directory": true` is found in directory.peppol.eu by name and
  country; `participant-directory <id> on|off` changes it. Off by default, but on for Belgium's `0208:` and Germany's `0204:`
  participants, whose authorities want it. Those registered before stay as they are ([OPERATIONS.md](OPERATIONS.md) says how to find them).
  What the Directory has not taken, `status` names until it has, however long ago that was (`directory-retry`). A participant that moves to
  another provider leaves it first: `participant-migrate-out` prepares nothing before the Directory has deleted the entry.
- **An SMP's redirect is followed**, once, as SMP 1.4.0 asks: a receiver that has a document type at another SMP gets its documents; they
  failed for good.
- **The Peppol Testbed:** `testbed-send` (test stage only) sends the files that the Testbed hands out as they are and keeps the evidence;
  [TESTBED.md](TESTBED.md) leads through every test case, and names the MLS suite that is due by 28 February 2027.
- **Large documents.** An invoice of 10 MB is taken also when it is indented (a million XML nodes, attributes included; it was 500 000), and
  many at once no longer take down a service: each handles as many as it has memory for, the others wait or are answered `503`. Evidence
  (`part=all`) larger than `MAX_BODY_BYTES_IN_FLIGHT` got `503` each time, and is handed out now.
- **Whom to call.** Our SMP's entries name `AP_CONTACT_URL`; it was the AS4 address.
- A production service names at its start each setting that is below what Peppol asks for. The defaults have not changed.

### 2.0.1

Defects of 2.0.0, found by reading it against the specifications once more. Upgrade before the service carries invoices of the UAE.
Clients need no change, but tell those of the UAE and Oman about the two new answers to a submission (`422`, below).

Upgrading from 2.0.0:

1. Take over `deploy/k8s/ap.yaml` (it mounts both certificate pairs) and `deploy/prometheus/alerts.yml` (new: `AspMlsWaiting`).
2. Stop every worker of 2.0.0 (`asp-worker`, or `serve`). What is queued waits. Beside this release a worker of 2.0.0 would send a new
   report as a correction, and withdraw one that the tax authority has refused. Kubernetes: `kubectl -n fiscenvo-asp scale
   deployment/asp-worker --replicas=0`, then `kubectl -n fiscenvo-asp wait --timeout=120s --for=delete pod -l app.kubernetes.io/name=asp-worker`
   (with KEDA, which would start them again, `kubectl -n fiscenvo-asp annotate scaledobject/asp-worker
   autoscaling.keda.sh/paused-replicas=0` in place of the first one); Compose: `docker compose --profile prod stop prod-worker`.
3. Run `migrate` (migrations `0046` to `0048`) and roll `asp-ap`, `asp-api` and `asp-smp`. Then start the workers with this release
   too (Kubernetes: once the Deployment has the new image, `kubectl -n fiscenvo-asp scale deployment/asp-worker --replicas=2`, and the
   autoscaler goes on from there; with KEDA `annotate scaledobject/asp-worker autoscaling.keda.sh/paused-replicas-`). `migrate` also gives
   status messages and reports that are queued their new number of attempts: run it once more now, for those that 2.0.0 queued in the
   meantime.
4. The reports of documents that 2.0.0 gave up still stand. Have each document sent again (`fiscenvo-asp document-retry <id>`) or
   cancelled by its client. This finds them: `SELECT id, client_id, sender, number, fta_state FROM documents
   WHERE direction = 'outbound' AND state = 'failed' AND NOT (mls_rejected OR report_stands OR undelivered OR sandbox)
   AND fta_state IN ('pending', 'reported', 'accepted', 'failed') AND sender ~ '^(0235|0245|0248):'`

What is mended:

- **Reports of documents that never arrive (UAE, Oman, Slovakia).** The report to the tax authority stood when the document could not be
  delivered, and nobody could take it back. In the UAE and Oman it is now withdrawn, and comes anew when the document is sent again or its
  receiver confirms it after all. In Slovakia it stands until the document is sent again, corrected or cancelled. A document that has not
  arrived can be cancelled (`POST /v1/documents/{id}/cancel`); in the UAE also one whose receiver never says what became of it
  ([API.md](API.md#a-document-that-does-not-arrive)). A report that the authority has refused is not withdrawn any more: there is nothing to
  withdraw, and in Oman its number stayed blocked.
- **A buyer who is not on Peppol (UAE, Oman)** is refused at once, `422 receiver_not_on_peppol` (`receiver_unreachable`: on Peppol, but with
  an entry that cannot be used): 2.0.0 took the number and reported the sale before it found out. The sandbox does the same for
  `0235:1999999901`.
- **Status messages and reports are tried until they arrive**, for more than a year; it was three days and eight. A status message is tried
  again after 3 minutes at the earliest. The log has a record of each attempt, and after a day an alert tells of it: status messages have
  one of their own (`asp_mls_oldest_open_seconds`, `AspMlsWaiting`). Whom to call, and how to end a message that nobody will take, is in
  [OPERATIONS.md](OPERATIONS.md#incidents). A report that corner 5 never answers is sent again as what it was (`TDT-006=S`); it went as a
  correction (`R`).
- **A backlog after a quiet time** is worked off at full speed: with the statistics of an empty queue PostgreSQL read all that waited for each
  document, and a worker did a few in a second.
- **A receiver's refusal is not lost** when the database was away at that moment; the receiver's notice of a repeat then counted as delivery.
- **Renewing the SMP certificate:** `fiscenvo-asp sml-smp-certificate <new-certificate.pem> [YYYY-MM-DD]` announces it to the SML while the
  present one is valid. Without that the SML refuses every registration once the files are changed.
- **Renewing the access point certificate** refuses no message: `asp-ap` takes a second pair (`PEPPOL_AP_SECOND_CERT_PATH`,
  `PEPPOL_AP_SECOND_KEY_PATH`), and `asp_as4_inbound_second_certificate_total` shows when the old one can go. Have every `asp-ap` on this
  release first: 2.0.0 ignores the settings. [Certificate rotation](OPERATIONS.md#certificate-rotation) has the steps for both, with the
  commands for systemd, Compose and Kubernetes.
- **Clients generated from the API description** are complete and compile ([API.md](API.md#a-generated-client)); CI tries them in TypeScript
  and Python. `GET /v1/openapi.json` is one file, with the schema of the JSON document in it. Some types have other names in a client
  generated anew (`ErrorResponse`, `JsonDocument`). Pass `next_before` on exactly as it came: a client that makes a date with milliseconds of
  it, as a TypeScript client generated from 2.0.0 does, skips documents.
- **The issue date** of an XRechnung or NLCIUS invoice is a day in answers and filters, also where its sender wrote a time zone behind it.
- **Releases:** nothing is published before all tests have passed for its commit. Every archive and image has `THIRD-PARTY-LICENSES`, the
  release a list of what is in each (SBOM, CycloneDX), and GitHub's signed statement of where it was built
  ([RELEASES.md](RELEASES.md#what-is-inside)). The tests also run on PostgreSQL 16, the oldest supported version. Security fixes come
  out for the newest release only (`SECURITY.md`).

### 2.0.0

Fiscenvo ASP serves 23 countries, not the UAE alone. With the default, `COUNTRY=AE`, it exchanges and reports what it did.

Upgrading from 0.1.1-beta:

1. Take over the readiness probes of `deploy/k8s`, `deploy/prometheus/alerts.yml` and, with PgBouncer,
   `idle_transaction_timeout` of `deploy/pgbouncer/pgbouncer.ini`.
2. Run `migrate` (migrations `0034` to `0045`), then roll the services ([DEPLOYMENT.md](DEPLOYMENT.md#upgrades)). Set `COUNTRY` or
   other specifications only after that ([CONFIGURATION.md](CONFIGURATION.md#country)).
3. Run `sml-address-register` once, when your SMP is in the SML: without it nobody finds the address that status messages to
   you go to.
4. Tell the clients: participants carry `specifications`, and an upload that breaks off gets `408` instead of `400`.

What is new:

- **Other countries:** `COUNTRY` presets the service for one of 23 countries ([COUNTRIES.md](COUNTRIES.md),
  `fiscenvo-asp country`): Peppol BIS Billing 3.0, XRechnung, NLCIUS, and PINT for the EU, Singapore, Malaysia, Australia
  and New Zealand, Japan, and Oman, beside PINT AE ([CONFIGURATION.md](CONFIGURATION.md#country)). Their official rules run in
  this process; `migrate` downloads them (pinned by SHA-256), `rules-import` takes them from a file. The default is `AE`:
  without the setting the service exchanges what it did. Migrations `0034` to `0045`; roll every service before turning it
  on. What each country still needs is in [ROADMAP.md](ROADMAP.md).
- **Malaysia, MyInvois:** with `MYINVOIS_CLIENT_ID` a Malaysian participant's documents are converted, signed, submitted to
  the tax authority and sent over Peppol once it has validated them, with its reference in them
  ([API.md](API.md#malaysia-myinvois-first)). `tax_id` of a participant, `clearance` of a document,
  `POST /v1/documents/{id}/cancel`. Tested against an emulator written from the public SDK, not yet against MyInvois itself.
- **Singapore, IRAS:** with `IRAS_REPORTING` the sales of a participant with a `tax_id` are submitted to IRAS after the delivery
  ([API.md](API.md#singapore-iras-afterwards)). Tested against a stand-in written from the public API text, not yet
  against IRAS itself.
- **Oman and Slovakia, reports to the tax authority:** Tax Data Documents beside the exchange, with withdrawal, correction
  under the same number and cancellation as each country has them ([API.md](API.md#oman-and-slovakia-reports-and-corrections));
  `OM_C5_PARTICIPANT`, `SK_C5_PARTICIPANT`. Checked with the authorities' published samples, XSD and Schematron, not yet
  with the authorities themselves.
- **eDelivery partners outside Peppol:** `EDELIVERY_PARTNERS_PATH` lists access points of the European Commission's eDelivery
  AS4 profile to exchange documents with, on a path of their own
  ([CONFIGURATION.md](CONFIGURATION.md#edelivery-partners-outside-peppol)). Tested with Domibus and phase4.
- **National SMPs:** participants of Malaysia, Oman, Singapore and Slovakia are registered at their country's SMP, not at yours. The service tells
  Oman's over its API (`participants-republish` after a new certificate; tested against a stand-in, not yet against the
  authority's test SMP); in the other three countries you register them there and the service waits until the network shows it.
- **Your own address in the SML, also with the default setting:** `sml-address-register` (once) has the SML name your SMP for
  `0242:<SPID>`. Without it nobody finds the address that status messages to you go to, corner 5's included; no release did it
  before. Check yours with `GET /v1/lookup` of another access point, or `dig`.
- **API and operator commands, also with the default setting:** every participant in an answer carries `specifications`
  (`["pint-ae"]`; a client that refuses unknown fields must take it), and each line of `participant-pending` ends with
  the country and the specifications, after the evidence. `GET /v1/lookup` takes `specification`.
- **One message or document can take less, also with the default setting:** an unsigned AS4 message made of header lines took more
  than a gigabyte of memory; document checks run on as many threads as there are processors, however many requests wait or have
  given up; a number may have more than 28 digits (Java writes 34) and is calculated with 28; a code or an identifier has at
  most 4,096 bytes, an AS4 MessageId or SBDH InstanceIdentifier 512.
- **A lost database host needs no restart, also with the default setting:** when PostgreSQL's host vanished without closing its
  connections (power, network, a failover to another host), workers waited for its answers for ever. They now give up and go
  on with the new one, and PostgreSQL ends the transactions of a service whose own host vanished after two leases instead of
  two hours ([OPERATIONS.md](OPERATIONS.md#incidents)). With PgBouncer, take over `idle_transaction_timeout` from
  `deploy/pgbouncer/pgbouncer.ini`.
- **What passes fails nothing, also with the default setting.** Found by a search through published outages of 2025 and 2026
  and tests of each; the list is in [SECURITY-TESTS.md](SECURITY-TESTS.md#outages-and-failover):
  - Documents and status messages (MLS) are tried for three days (22 attempts), longer than a receiver is down over a weekend;
    it was 26 to 33 hours. Jobs already queued keep their old number.
  - While the SML's DNS fails, invoices wait. On hosts whose resolver has search domains (every Kubernetes pod) they were failed as
    "not registered". So do reports to the tax authority and the monthly Peppol reports when their receiver cannot be found; a
    monthly report of the last year that was never sent is queued again each day, old ones after the upgrade too.
  - A receiver whose certificate was revoked or is of a CA no longer trusted, and an SMP whose certificate has expired or was
    revoked, are waited for like an expired access point certificate; nothing is sent meanwhile. `GET /v1/lookup` says
    `reachable: false` with the reason in all these cases (an expired one was `502`).
  - After an outage the backlog of a receiver goes out in a few doublings instead of all at once, and a receiver that comes back
    weak costs nothing its attempts. Webhooks: `Retry-After` is respected, up to an hour.
  - A connection that does not come about is given up after 10 s, so that the host's next address is tried; a message has the time
    that its size needs at 100 KB/s on top of `HTTP_TIMEOUT_SECS`; the recorded reasons say why: refused, unknown host,
    certificate, timeout.
  - A failover of the database: connections to a server that takes no writes are dropped, and `/readyz` is ready only when it takes
    them (through PgBouncer run `RECONNECT` on its console). `DATABASE_READ_URL` is used by `asp-api`, `asp-smp` and `serve` only;
    the others start without it, and the SMP asks the primary before it answers `404`.
  - `/readyz` answers within 5 s. Take over the readiness probes of `deploy/k8s` (`timeoutSeconds: 6`, `periodSeconds: 4`,
    `failureThreshold: 3`).
  - A new access point certificate is in our SMP's answers as soon as the SMP has restarted, not up to ten minutes later.
- **New for the operator, also with the default setting:** once a day the registered participants are compared with the SML's DNS
  (`asp_participants_unpublished`, alert `AspParticipantsUnpublished`); `asp_documents_oldest_open_seconds` and
  `AspDocumentsWaiting` tell of a document that waits for more than a day: load the new `deploy/prometheus/alerts.yml`.
  `document-retry` also sends a status message that was given up, `participant-verify` registers a participant again whose
  registration `failed`. `ARCHIVE_KEYS` is rotated in two rolling restarts ([OPERATIONS.md](OPERATIONS.md#encryption-key-rotation-archive_keys)).
  Replication for production has to be synchronous ([DEPLOYMENT.md](DEPLOYMENT.md)).
- **API, also with the default setting:** an upload that stops or arrives too slowly gets `408` with `Retry-After` instead of
  `400`: send it again with the same `Idempotency-Key`. A key with other than ASCII characters is refused with `400`; it was
  ignored without a word. A document that a sender sends again in a new envelope has a `note` event with the id of the first.
- **`failed` is not always the last word, also with the default setting:** when the attempts ran out because every receipt was
  lost, a positive MLS that arrives later still counts: the receiver's makes `state` `delivered` (the document is then counted
  in the Peppol reports and not sent again), corner 5's makes `fta_state` `accepted`.
- **AS4 errors, also with the default setting:** the `category` of an ebMS error that `/as4` answers with follows its code
  (ebMS 3.0 Core 6.7); it was always `Content`.

### 0.1.1-beta

First public beta release of Fiscenvo ASP (multi-arch container image and static Linux archives), with full alignment
to published UAE PASR (2025.06.10), UAE – Peppol DCTCE EIA 1.0.0 / SA 1.0.5, and OpenPeppol eDEC (2026-07-02 / Code
Lists v9.8) specifications:

- **FTA corner-5 TDD lifecycle:** every TDD/TDS SBDH sets `MLS_TYPE=ALWAYS_SEND` (SA 1.0.5 §3.2/§15.5); dynamic
  `TDT-011` (`D` domestic, `IP` cross-border Peppol, `INP` predefined/report-only endpoints `0235:9900000097`,
  `0235:9900000098`, `0235:9900000099`); automatic Withdraw TDD (`TDT-006=W`, `fta_state=withdrawn`) when C3 rejects
  an outbound document after TDD submission; operator `fiscenvo-asp document-retry` queues Resubmit TDD (`TDT-006=R`)
  with a fresh SBDH `InstanceIdentifier` when C5 rejects a TDD (`fta_state=rejected`); C3 inbound skips TDD reporting
  (`fta_state=not_required`) for international non-`0235:*` senders (SA 1.0.5 §8, EIA 1.0.0 §5.4).
- **OpenPeppol eDEC 2026-07-02 MLS & Reporting:** strict `MLS_TO` SPIS 1.0.0 §3.4 syntax and C2 certificate SPID
  correlation validation (SBDH 2.0.2 §2.6.1, SPOG on MLS 1.0.0 §5.1) with SMP fallback to `0242:<c2_spid>`; PNP
  Rule MLS-3 default `FAILURE_ONLY` for non-PINT-AE documents while preserving UAE PASR §6 mandatory positive and
  negative MLS for PINT AE documents; inbound MLS recorded in TSR with `ReceiverCountry=AE` and excluded from EUSR
  (SPOG on MLS 1.0.0 §10–10.1).
- **UAE PASR SLAs & retention defaults (upgrade notes):**
  - `RETENTION_YEARS` default and minimum raised from `5` to `7` (UAE PASR Annexure Item 5). Deployments explicitly
    setting `RETENTION_YEARS=5` or `6` (including older copies of `deploy/k8s/config.yaml`) must raise it to at least
    `7` before upgrading. Pure additive DDL runs in `0030` and `0032` (fast `lock_timeout = '5s'`, zero blocking table
    backfills); after migrations finish, `fiscenvo-asp migrate` runs bounded 5 000-row per-transaction online backfills
    raising all real documents (including inbound rejected Peppol transactions with `TDT-006=F`, exempting only sandbox
    and client-API-refused outbound documents) to the 7-year floor while preserving longer deadlines (such as 15-year
    real-estate records), reconstructing `tdd_attempts`, and setting `positive_mls_expected` / `mls_required` /
    `tdd_withdraw_requested_at`. `purge_expired` also enforces the 7-year floor at runtime.
  - Production (`PEPPOL_STAGE=production`) now enforces `MLS_TYPE=ALWAYS_SEND` and `FTA_C5_CONFIRMATION=mls` (UAE DCTCE
    SA 1.0.5 §3.1/§3.2); `MLS_TYPE=FAILURE_ONLY` and `FTA_C5_CONFIRMATION=receipt` remain test-stage settings. Sites
    upgrading from historical `MLS_TYPE=FAILURE_ONLY` with domestic `sent` rows should run the cutover SQL in
    `docs/OPERATIONS.md` ("Migrations") so those historical rows do not keep `asp_mls_overdue` firing.
  - `FTA_REPORTING_DEADLINE_MINUTES` added with default `15` (UAE PASR Annexure Items 2–4); legacy
    `FTA_REPORTING_DEADLINE_HOURS` remains supported when `_MINUTES` is unset (setting both is refused).
  - `MLS_GRACE_SECONDS` added with default `300` (5 minutes; was hardcoded 600 s) and `MLS_DEADLINE_MINUTES` added with
    default `10` (UAE PASR Annexure Item 1), exporting Prometheus gauge `asp_mls_overdue` and alert `AspMlsOverdue`.
  - **Upgrade & rollback sequence (from pre-PASR releases up to migration `0026`):** raise `RETENTION_YEARS >= 7` and
    `MLS_TYPE=ALWAYS_SEND` / `FTA_C5_CONFIRMATION=mls` (production), then run `fiscenvo-asp migrate` (applying additive
    migrations `0027`–`0033`: schema DDL `0027`/`0030`/`0032`, concurrent index builds `0028`/`0029`/`0031`/`0033`,
    followed by idempotent 5 000-row batched online backfills, including backfilling `mls_sent_at` before
    `mls_required`). Because pre-PASR `asp-worker` replicas do not recognize `report_withdraw` jobs and would mark
    them permanently done, choose one of two zero-downtime rollout orders:
    1. **Gated rolling upgrade (any service order):** set `ENABLE_TDD_WITHDRAW=false` while rolling `asp-ap` and
       `asp-worker` to the new binary. During cutover, `asp-ap` still records `mls_rejected = true` and
       `tdd_withdraw_requested_at` without enqueueing `report_withdraw`. Once **all** `asp-worker` replicas run the
       new binary (no pre-PASR worker remains), run `fiscenvo-asp migrate` again (the idempotent backfill sets
       `mls_sent_at` from `peer_acceptances` for any inbound MLS delivered by a pre-PASR worker during the roll),
       flip `ENABLE_TDD_WITHDRAW=true`, roll `asp-ap` and `asp-worker`, and run `fiscenvo-asp document-retry <id>` for
       any document with `tdd_withdraw_requested_at IS NOT NULL AND tdd_withdraw_sent_at IS NULL` (also flagged by
       `asp_fta_reports_overdue` if left disabled).
    2. **Worker-first rolling upgrade:** roll **all** `asp-worker` replicas to the new binary strictly **before**
       rolling `asp-ap` (`asp-api` and `asp-smp` may roll before or after). Once all `asp-ap` replicas are on the new
       binary, run `fiscenvo-asp document-retry <id>` for any already-reported outbound document whose `mls_rejected = true`
       was recorded by a pre-PASR `asp-ap` without a Withdraw TDD (`tdd_withdraw_receipt IS NULL`).
    Do not run operator `document-retry` W/R lifecycle retries while any pre-PASR `asp-worker` replica is still active,
    and before rolling back to a pre-PASR release set `ENABLE_TDD_WITHDRAW=false` and drain any open `report_withdraw`
    or resubmitted `tdd-r-*`/`tdd-w-*` jobs. Overdue missing-C5-MLS retries (`fta_state = 'reported'` past
    `MLS_DEADLINE_MINUTES`) require explicit operator confirmation via
    `fiscenvo-asp document-retry <id> --confirm-c5-missing` after reconciling status with corner 5.

**What is in it**

- All-in-one binary (`fiscenvo-asp`) with operator CLI (`serve`, `migrate`, `keygen`, client/key/partner/participant
  management, SML commands, Peppol Reporting preview) and independently scalable service binaries (`asp-api`,
  `asp-ap`, `asp-smp`, `asp-worker`).
- Client HTTP API (`/v1`) with OpenAPI 3.1 reference (`GET /v1/openapi.json`), scoped keys, idempotent document
  submissions, status and event history, inbound documents, NDJSON archive export, signed webhooks with retries,
  JSON invoice and credit note conversion to PINT AE UBL, partner onboarding API (`/v1/partner`), and a simulated
  sandbox mode.
- Rust Peppol stack: AS4 access point (`POST /as4`) with XML-DSig/XML-Enc, SBDH, SML/BDXL lookup, SMP read API,
  PKI verification with OCSP and CRL revocation checks, MLS, and monthly Peppol Reporting (TSR/EUSR).
- Built-in PINT AE 1.0.5 and 1.0.4 validation and FTA corner-5 Tax Data Document reporting.
- Encrypted archive at rest (XChaCha20-Poly1305 with key rotation) over PostgreSQL or S3-compatible object storage,
  leased PostgreSQL job queue, Prometheus metrics, JSON logs, W3C tracing, Docker Compose profiles, Kubernetes base,
  and systemd unit files.

**What it needs**

- PostgreSQL 16 or later.
- An S3-compatible object store (`BLOB_STORE=s3`, recommended for scaled deployments) or the database store
  (`BLOB_STORE=db`).
- A TLS terminator (reverse proxy or load balancer) in front of the public listeners (`API_ADDR`, `AP_ADDR`,
  `SMP_ADDR`).

**What it is not yet**

- Fiscenvo ASP is **not an accredited service provider**.
- Operating in production requires OpenPeppol membership and a signed Service Provider Agreement, Peppol PKI
  certificates for the access point and SMP, SMP registration in the OpenPeppol SML, accreditation by the UAE
  Ministry of Finance, and access to the FTA's corner 5
  ([docs/ACCREDITATION.md](https://github.com/pwn-all/Fiscenvo-ASP/blob/main/docs/ACCREDITATION.md)).

**Known limitations**

- The EmaraTax end-user verification API is not publicly specified and is not implemented; participant ownership is
  verified manually by the operator (`fiscenvo-asp participant-verify`).
- Production deployment still requires live Peppol Testbed runs, SML/FTA corner-5 onboarding, production Peppol PKI
  certificates, and organisational accreditation requirements (ISO 27001, ISO 22301, insurance, MoF operations
  meetings, explicit end-user consent, 3-working-day SMP deregistration).
- Run-time validation uses the built-in Rust PINT AE engine (differential-tested against the official XSD and
  Schematron in CI); sites that also want external Schematron execution at run time can configure `VALIDATOR_URL`.
- The codebase has not undergone an external security audit yet.
