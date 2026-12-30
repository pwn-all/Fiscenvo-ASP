# Configuration

Everything that is secret or specific to the operator comes from environment variables, or from files whose
paths are in environment variables. Nothing of the kind is in the repository: `.env*`, `*.pem`, `*.key`, `*.p12`
and `secrets/` are ignored by git, and `.env.example` holds placeholders only.

The service reads its configuration once at start and refuses to start on anything inconsistent, including a
number out of its range: durations in seconds are at most a year, counts that limit connections, requests, bytes
or jobs at most what a semaphore counts, and the bounds given below. To check a
configuration without serving, run `fiscenvo-asp migrate`: it loads and validates the settings that it uses, opens the access
point's certificate and the CA files (none of the keys: "Scaling" below), connects to the database, applies the migrations
and stores the validation rules.

Sources include [UAE Ministry of Finance PASR (2025.06.10)](https://peppol.org/documentation/governance-documentation/peppol-authority-specific-requirements/),
[UAE – Peppol DCTCE Enterprise Interoperability Architecture 1.0.0 & Solution Architecture 1.0.5](https://openpeppol.atlassian.net/wiki/spaces/PAE/pages/4267835414/Peppol+UAE+DCTCE),
[OpenPeppol eDEC Specifications](https://docs.peppol.eu/edelivery/) (2026-07-02: Peppol Network Policy 1.0.0, SBDH 2.0.2, MLS 1.1.0, SPOG on MLS 1.0.0, SPIS 1.0.0, Peppol Reporting SPOG 1.0.2),
[eDEC Code Lists 9.8](https://docs.peppol.eu/edelivery/codelists/),
[MoF UAE Electronic Invoice Mandatory Field Requirements](https://mof.gov.ae/wp-content/uploads/2026/10/UAE-Electronic-Invoice-Mandatory-Field-Requirements.pdf),
and [PINT AE / AE TDD](https://docs.peppol.eu/poac/ae/) ([v1.0.5](https://docs.peppol.eu/poac/ae/v1.0.5/)).
Environment-specific identifiers and secrets are always supplied through configuration rather than hardcoded.

## Who issues what

| What | Issued by | How to get it |
| ---- | --------- | ------------- |
| Peppol Service Provider status, the **seat ID** (`PXX000000`) and with it the SPID (the six digits, scheme `0242`) | OpenPeppol, after the Service Provider Agreement is signed with a Peppol Authority. For the UAE the Peppol Authority is the **Ministry of Finance** ([peppol.org, Peppol Authorities](https://peppol.org/about/peppol-authorities/)) | Join OpenPeppol, sign the Service Provider Agreement with the Peppol Authority of your country ([COUNTRIES.md](COUNTRIES.md)); in the UAE that is the MoF (it is also document 6 of the MoF accreditation file, see [ACCREDITATION.md](ACCREDITATION.md)). |
| Peppol **AP certificate** (test, then production) | The Peppol PKI. Since 2025 the CAs are "PEPPOL Root CA - G3" with an Access Point CA and an SMP CA, operated through DigiCert ([Peppol PKI 2025 – Certificate Authorities](https://openpeppol.atlassian.net/wiki/spaces/OPMA/pages/4344053761/Peppol+PKI+2025+-+Certificate+Authorities)). G2 certificates were revoked in April 2026. | Enrol per OpenPeppol's "Peppol PKI 2025 – Issuing and Enrolment Process". A **test** certificate comes first; it is needed for the [Peppol Testbed](https://peppol.org/tools-support/testbed/). The **production** certificate is issued after the Testbed accreditation (eDelivery) report is accepted. RSA-2048, SHA-256. |
| Peppol **SMP certificate** | Same PKI, SMP CA | Same enrolment; one per SMP. It signs SMP answers and authenticates the SMP to the SML (mutual TLS). |
| **SML registration** of our SMP (the SMP ID) | OpenPeppol's SML (insourced from the European Commission on 2 September 2026) | Registered once with the SMP certificate through the SML's ManageServiceMetadata service; the SMP ID is chosen by us. |
| FTA **corner 5** Peppol participant (`0242:…`) | UAE – Peppol DCTCE Solution Architecture 1.0.5 §13.5 publishes `0242:000773` as the FTA corner-5 participant identifier | Set `FTA_C5_PARTICIPANT=0242:000773` for production; confirm any test/sandbox override with the MoF eInvoicing Office (einvoicingoffice@mof.gov.ae) during accreditation testing (MD 168/2026 Art. 12). |
| TLS server certificate for the AS4 and SMP hosts | Any CA in the Mozilla NSS root store (Peppol Policy for Transport Security 1.1.0: no self-signed TLS, SSL Labs grade A or better) | Your usual public CA; terminate TLS on 443 in front of the service (docs/OPERATIONS.md). This is *not* the Peppol certificate. |
| Encryption keys, API key pepper, database password | The operator | `fiscenvo-asp keygen` prints 32 random bytes in base64. Keep them in a secrets manager or KMS in a region that your country's rules allow (in the UAE a UAE region). |

## Variables

Paths are paths inside the container. "Test" and "production" refer to `PEPPOL_STAGE`.

### Service

| Variable | Meaning | Format and default | Test vs production | How to verify |
| -------- | ------- | ------------------ | ------------------ | ------------- |
| `DATABASE_URL` | PostgreSQL connection | `postgres://user:pass@host:5432/db`; required. Use `?sslmode=require` when the database is not local. | Production: a managed PostgreSQL in a region that your country's rules allow, in the UAE a UAE region (docs/OPERATIONS.md, data residency). | `fiscenvo-asp migrate` exits 0. |
| `API_ADDR` | Client API listener | `ip:port`, default `0.0.0.0:8080` | Behind TLS in production. | `curl http://ADDR/healthz` → `ok` |
| `AP_ADDR` | AS4 receiving endpoint listener (`POST /as4`) | default `0.0.0.0:8081` | Must be reachable as `AP_PUBLIC_URL` on port 443 with TLS. | An AS4 POST without a body answers with an ebMS error. |
| `SMP_ADDR` | SMP read API listener; unset = no SMP in `serve`, and `asp-smp` refuses to start | e.g. `0.0.0.0:8082` | Production: reachable as `SMP_PUBLIC_URL` on 443 with TLS (SMP 1.4.0 makes TLS mandatory). | `curl $SMP_PUBLIC_URL/iso6523-actorid-upis%3A%3A0235%3A<tin>` returns a ServiceGroup for a registered participant. |
| `OPS_ADDR` | Health, readiness, metrics | default `127.0.0.1:9090`; never expose publicly | – | `/healthz`, `/readyz` (checks that the database takes writes), `/metrics` (Prometheus). |
| `ARCHIVE_KEYS` | Keys that seal documents, events, receipts, webhook payloads and webhook secrets at rest (XChaCha20-Poly1305), and from which those are derived that seal the [audit log](OPERATIONS.md#who-did-what) | `id:base64key[,id:base64key…]`, each key 32 bytes; the **first** seals new data, the others still open old data. Not read by `asp-smp` and `fiscenvo-asp migrate` ("Scaling" below) | Different keys per environment. | Start the service; a wrong or missing key for existing data shows as errors reading documents. Rotation: docs/OPERATIONS.md. |
| `API_KEY_PEPPER` | HMAC key for hashing client, sandbox and partner API keys | base64, at least 32 bytes. Read by `asp-api`, `serve` and the operator commands only (partner webhooks are signed with each partner's own secret, sealed with `ARCHIVE_KEYS`, which the worker opens) | Different per environment; changing it invalidates every API key. | `fiscenvo-asp key-create …` then `GET /v1/me` with the key. |
| `RETENTION_YEARS` | How long documents, transaction logs, acknowledgements/MLS and the entries of the audit log are kept | integer, default `7`, minimum `7` with `pint-ae` (UAE PASR Annexure Item 5), else `1`, at most `100` | Real-estate records: 15 years (VAT Executive Regulation Art. 71(2)); see docs/OPERATIONS.md. | `retain_until` of new documents. |
| `PURGE_EXPIRED` | Delete documents past their retention, then drop whole monthly partitions of their records past retention (document events and transmissions after `RETENTION_YEARS`; a month of events only once none of its documents is left). What is known of an [end user](OPERATIONS.md#who-your-end-users-are) goes `RETENTION_YEARS` after its participant was removed, an entry of the [audit log](OPERATIONS.md#who-did-what) as long after it was written. Operational records go regardless of this switch (`RETENTION_OPERATIONAL_DAYS`, AS4 duplicate markers after 400 days) | `true`/`on` to enable; default off; any other value than on/off/true/false refuses to start | Leave off until legal review. | Log lines "expired documents purged", "partitions past retention dropped". |
| `RETENTION_OPERATIONAL_DAYS` | How long webhook events and finished jobs (`job_history`) are kept; whole months go after it, with or without `PURGE_EXPIRED` | days, default `90`, at least `7`, at most `36500` | – | `SELECT * FROM asp_partitions` |
| `MAX_DOCUMENT_BYTES` | Largest accepted document (API: a UBL document, a JSON document, and the UBL written from a JSON document) and AS4 payload (twice this for the MIME message). Whatever it is, a document has at most a million XML nodes: elements, their attributes, texts and the blanks that indent it (an invoice of 10 MB has up to 870 000) | bytes, default 20 MiB, 64 KiB to 100 MiB | Peppol asks for 100 MB: production says at its start when it is less ([DEPLOYMENT.md](DEPLOYMENT.md#what-peppol-asks-for): what that takes). | `413` above the limit. |
| `RATE_LIMIT_PER_MINUTE` | Requests per API key per minute, across all replicas ("Scaling" below). Only requests with the key's right secret count (the key id is not secret: wrong secrets cannot use up somebody's limit); a key over its limit on a replica is refused there without a database query | default `600` | – | `429 rate_limited`. |
| `MAX_CONCURRENT_REQUESTS` | Requests handled at once per public listener (client API, AS4, SMP); more are answered `503` with `Retry-After` at once. A streamed answer (an archive export) keeps its slot until it has been sent, any other request gives it back once it is handled | default `64` | Size to the database pool and CPU. | `503` under a flood. |
| `MAX_BODY_BYTES_IN_FLIGHT` | The services that take request bodies (`asp-api`, `asp-ap`, the all-in-one process), per public listener: bytes of request bodies held in memory at once, reserved as they arrive (a slow sender holds only what it has sent) and given back when the request is handled; a request that finds them used up gets `503` with `Retry-After`. Every public listener holds as many bytes of answers over 64 KiB waiting for their readers: an idle account may take one answer of any size (so historical documents larger than a single account's share remain downloadable; one that is larger than all of this, as the evidence of a document with several large reports may be, goes out beside the others, one such at a time), and further concurrent answers stay within one quarter per account; a GET, validation, or idempotent replay whose answer does not fit gets `503` with `Retry-After`, other answers are sent holding their request slot. Every service has as many bytes of documents over 64 KiB in hand at once: `asp-worker` those that it sends and reports (a quarter once they are on their way; its other jobs wait some seconds, and after a minute they are next; room for two of the largest it has in any case), `asp-ap` those that it has unpacked, `asp-api` those that it reads from the store (`503`) | bytes, default 64 MiB; at least `2 × MAX_DOCUMENT_BYTES + 1 MiB` (the largest AS4 message) | Handling a document takes several times its size in memory: give `asp-ap` and `asp-worker` about ten times this value and `asp-api` fifteen times ([DEPLOYMENT.md](DEPLOYMENT.md#what-peppol-asks-for): what was measured). | `503` while large bodies are in progress; `asp_requests_shed_total`. |
| `REQUEST_TIMEOUT_SECS` | Time one request may take, body upload included | default `120` | More with large documents: 100 MB in 120 s take a line of 7 Mbit/s. Keep the TLS terminator's timeout above it. | `408` for a sender that trickles its body. |
| `HEADER_READ_TIMEOUT_SECS` | Every listener: time for a request's head, and for the next request on a kept-alive connection (slowloris, idle connections); also how long a peer may take none of our answer (a client that stops reading), the grace before `BODY_MIN_RATE` applies to bodies and answers, and how long a body over the size limit is read and dropped before its `413` | default `10` | Peppol asks for 120 of the access point and 20 of the SMP: production says at its start when it is less. | The connection is closed; `asp_slow_clients_cut_total`. |
| `BODY_MIN_RATE` | Every listener: bytes per second a request body must keep arriving at (and at least half its own pace so far once a large body has burst in, capped at `32 × BODY_MIN_RATE`), never more than `HEADER_READ_TIMEOUT_SECS` behind (slow POST; a fast start buys neither silence nor a trickle after it), and the rate a peer must take our answers at, counting only the time spent waiting on it, never more than `HEADER_READ_TIMEOUT_SECS` ahead and each answer afresh (slow read; a fast start buys no trickle after it); `0` = no minimum | default `8192` | Keep above 0. | The request gets `408` and its slot is freed; `asp_slow_clients_cut_total`. |
| `MAX_CONNECTIONS` | Every listener: open connections at most; more are closed at once | default `4096` | – | `asp_connections_refused_total` |
| `MAX_CONNECTIONS_PER_IP` | Every listener: open connections from one peer address; more are closed at once. Behind a TLS terminator or load balancer every connection comes from its addresses: raise it to cover them and limit per client there (`deploy/k8s`: 4096 here, `limit-connections` on the ingress) | default `256` | – | `asp_connections_refused_total` |
| `HTTP_TIMEOUT_SECS` | Outbound HTTP timeout (AS4, SMP, CRL, SML, validator, object store, MyInvois, IRAS, Oman's SMP; at most 10 s of it for the connection), also of the Peppol Directory (the connection may take all of it). An AS4 message gets on top of it the time that its size needs at 100 KB/s, but a job no more than five times this setting | default `60` | Peppol asks for 120: production says at its start when it is less. | – |
| `OPERATOR` | Who runs an operator command, for the [audit log](OPERATIONS.md#say-who-you-are): each person sets it for themselves, and `--by "<name>"` goes before it. No service reads it | text, at most 300 bytes; no default | Production refuses a command that changes something without either; in the test stage it is recorded as `operator` | `fiscenvo-asp audit-log person "<name>"` |
| `RUST_LOG` | Log filter | default `info,sqlx=warn`; logs are JSON and never contain document contents or secrets | – | – |
| `HOSTNAME` | Names this process in the leader lease and the logs, with a random suffix; container runtimes set it | default `asp` | – | `holder` in `leader_leases` |

### Peppol access point

| Variable | Meaning | Format and default | Test vs production | How to verify |
| -------- | ------- | ------------------ | ------------------ | ------------- |
| `PEPPOL_STAGE` | Network | `test` or `production`; **required** (a forgotten variable must not mean "test stage") | Production enforces: CA files set, revocation on, reports on and the corner 5 of each tax authority set (with `pint-ae`, `pint-om` and `COUNTRY=SK`), https AP URL, no static directory, SML registration configured (worker; see `SML_SMP_ID`), private keys not world-readable, no test-stage flags. | Start-up refuses inconsistent settings with a message naming the variable. |
| `PEPPOL_AP_CERT_PATH` | Our AP certificate, then its chain | PEM; the certificate's CN is our seat ID and the AS4 PartyId | Test certificate from the Peppol test CA; production from the production CA. | `openssl x509 -in FILE -noout -subject -issuer -dates`; CN must match `P[A-Z]{2}[0-9]{6}`. |
| `PEPPOL_AP_KEY_PATH` | Its private key | unencrypted PKCS#8 PEM. From a `.p12`: `openssl pkcs12 -in ap.p12 -nocerts -nodes \| openssl pkcs8 -topk8 -nocrypt -out ap.key` | Mount read-only, owner-only: production refuses to start when every user can read it. | Start-up checks the key matches the certificate. |
| `PEPPOL_AP_SECOND_CERT_PATH`, `PEPPOL_AP_SECOND_KEY_PATH` | A second pair while the first is being renewed ([the steps](OPERATIONS.md#the-access-point-certificate)): it opens messages encrypted to its certificate and signs the answers to them, nothing else. Not used once it has expired, and not watched by `asp_certificate_expiry_seconds`. Read by `asp-ap` and `serve` | as the two above; both or neither; default none | – | `asp-ap` logs at its start whether it is used; `asp_as4_inbound_second_certificate_total` counts the messages that still come for it. |
| `AP_PUBLIC_URL` | Our AS4 endpoint as published in our SMP | `https://ap.example.ae/as4` (port 443); no credentials, query or fragment | Must be https in production. | It appears in our SignedServiceMetadata; the Testbed's receiving tests post to it ([TESTBED.md](TESTBED.md)). |
| `AP_CONTACT_URL` | Where the operators of other access points reach yours when a message does not arrive: a page, or an e-mail address. Our SMP publishes it in every entry (`TechnicalContactUrl`), and so does Oman's | `https://…` or `mailto:support@example.ae`; default: `AP_PUBLIC_URL`, where nobody answers a question | Set it in production: a warning at start says when it is missing. | `GET $SMP_PUBLIC_URL/…/services/…` of one of your participants. |
| `AP_MESSAGE_DOMAIN` | Right-hand side of ebMS message ids | default: lowercased host of `AP_PUBLIC_URL` (an IPv6 address in brackets); when upgrading with in-flight jobs from a mixed-case `AP_PUBLIC_URL` host, set `AP_MESSAGE_DOMAIN` explicitly to the previous spelling until those jobs drain so retry MessageIds do not change | – | – |
| `PEPPOL_SPID` | Our Service Provider ID (scheme `0242`) for MLS and the TDD representative | default: the digits of the certificate CN (`PAE000123` → `000123`) | – | `GET $SMP_PUBLIC_URL/iso6523-actorid-upis%3A%3A0242%3A<spid>` lists the MLS document type. |
| `PEPPOL_AP_TRUST_ROOTS_PATH` | The Peppol **Access Point CA** certificate(s) other APs' certificates must chain to | PEM. Put the AP CA (G3) here, **not** the root, so that SMP certificates are not accepted as AP certificates. | Test AP CA vs production AP CA. Required in production; in the test stage required unless `PEPPOL_TRUST_ANY=true`. | `fiscenvo-asp migrate`; a message signed by a non-Peppol certificate is refused with `EBMS:0101`. |
| `PEPPOL_TRUST_ANY` | Run without trust roots: accept any access point certificate | `true` only in the test stage (refused in production); default `false` | Development and self-signed interop tests only. | A warning at start. |
| `PEPPOL_SMP_TRUST_ROOTS_PATH` | The Peppol **SMP CA** certificate(s) SMP signatures must chain to | PEM | Test vs production SMP CA. Required in production. | `GET /v1/lookup?participant=0235:…` succeeds for a known participant. |
| `PEPPOL_REVOCATION_CHECK` | Check the revocation status of every peer certificate (other access points, SMP signers), by the methods below. A downloaded CRL is used only once it verifies against the issuer and is current (CRLs travel over plain HTTP); refreshed every 6 h at most, and kept in use until its `nextUpdate` when a refresh fails. | `on` (default) / `off`; anything else refuses to start | `off` only in the test stage. | A revoked certificate is refused. |
| `PEPPOL_REVOCATION_METHODS` | Which methods, in which order: the first that gives an answer decides ("revoked" is final whichever method says it; OCSP "unknown", an unusable OCSP answer or an unreachable responder go on to the next method) | `ocsp,crl` (default), `crl,ocsp`, `ocsp`, `crl` | Same in both. The Peppol PKI G3 certificates name both an OCSP responder and a CRL. | `asp_revocation_ocsp_total` / `asp_revocation_crl_total` count which method decided. |
| `PEPPOL_REVOCATION_SOFT_FAIL` | When no method can answer: `false` = hard-fail, "try again later" (a sending job retries with backoff; an inbound message gets HTTP 503 and the sender retries); `true` = accept with a warning | `false` (default); `true` only in the test stage (refused in production) | Production is always hard-fail. | `asp_revocation_soft_failed_total`; the log line "accepted without a revocation status". |
| `OCSP_NONCE` | Send a nonce (id-pkix-ocsp-nonce) with OCSP requests; an answer that carries one must echo ours | `on` (default) / `off` / `required` (an answer without our nonce is refused; most CA responders send pre-signed answers without one, so with `required` the CRL usually decides) | – | – |
| `OCSP_MAX_AGE_SECS` | Freshness: an answer whose `thisUpdate` is older is stale; no answer is reused past it. An answer without `nextUpdate` is current for five minutes after its `thisUpdate` only | default `604800` (7 days) | – | A stale answer is never used (the CRL decides). |
| `OCSP_TIMEOUT_SECS` | Time one OCSP request may take; a responder that failed is skipped by that replica for a minute | default `10` | – | – |
| `PEPPOL_DIRECTORY` | How receivers are found | unset or `sml` = SML (BDXL U-NAPTR) then SMP; `static:/path/directory.json` = fixed table (development only); anything else refuses to start | Static refused in production. | `GET /v1/lookup?participant=…` |
| `PEPPOL_SML_ZONE` | SML DNS zone | default `participant.sml.test.tech.peppol.org` / `participant.sml.prod.tech.peppol.org` (OpenPeppol SML since 2026-09-02) | – | `dig NAPTR <hash>.iso6523-actorid-upis.<zone>` (the hash is base32 SHA-256 of the lower-cased participant value; `peppol::smp::bdxl_name`). |
| `PEPPOL_DNS_SERVERS` | DNS servers for NAPTR lookups | `ip:port,…` (the port is used); default: the system resolver | – | – |
| `MLS_TYPE` | What MLS we ask receivers for on outbound business documents (SBDH `MLS_TYPE`); TDDs to corner 5 always send `ALWAYS_SEND` (SA 1.0.5 §3.2/§15.5) | `ALWAYS_SEND` or `FAILURE_ONLY`; default that of `COUNTRY` (`FAILURE_ONLY` for `BE`, else `ALWAYS_SEND`) | `FAILURE_ONLY` is test-stage only with `pint-ae` or `pint-om` (the UAE and Oman require `ALWAYS_SEND`). | Outbound documents reach `delivered` when the receiving AP sends MLS `AP`/`AB`. |
| `MLS_GRACE_SECONDS` | Delay before C3 sends MLS `AB` when C4 has not yet acknowledged an inbound document | seconds, default `300` (5 minutes), `0` to `3600`, strictly less than `MLS_DEADLINE_MINUTES` | Keeps C3 within the 10-minute UAE PASR Annexure Item 1 MLS SLA. | `run_at - created_at` on `mls` jobs. |
| `MLS_DEADLINE_MINUTES` | Maximum time for MLS receipt/delivery before alerting (UAE PASR Annexure Item 1: 10 minutes); also how long a withdrawal or a correction waits for corner 5's answer to the report before it (Oman, Slovakia) | minutes, default `10`, `1` to `527040` | – | Gauge `asp_mls_overdue`; alert above 0. |

### SMP and SML

| Variable | Meaning | Format and default | Test vs production | How to verify |
| -------- | ------- | ------------------ | ------------------ | ------------- |
| `SMP_PUBLIC_URL` | Base URL of our SMP, the target of our participants' NAPTR records | `https://smp.example.ae`; no credentials, query or fragment | https on 443 (plain http is refused in production). | `curl` a ServiceGroup (see `SMP_ADDR`). |
| `SMP_CERT_PATH`, `SMP_KEY_PATH` | Peppol SMP certificate and key (PEM, PKCS#8). Both are read by `asp-smp` (signs its answers), `asp-worker`, `serve` and the operator commands (SML client) only; `asp-smp` refuses to start without `SMP_PUBLIC_URL`, the certificate and the key. The SML has to hear of a new certificate before it goes in ([the steps](OPERATIONS.md#the-smp-certificate)) | as for the AP | Test vs production SMP CA. | Our SignedServiceMetadata verifies in any Peppol AP (and in our own `GET /v1/lookup`). |
| `SML_API_URL` | SML management endpoint | default `https://api.sml.test.tech.peppol.org/edelivery-sml` / `https://api.sml.prod.tech.peppol.org/edelivery-sml` | – | A participant registered by the client (`POST /v1/participants`) and verified by the operator (`fiscenvo-asp participant-verify`) ends `registered` with detail "registered in the SML". |
| `SML_TEST_CA_PATH` | Extra TLS trust anchor for the servers of the SML and the Peppol Directory only | One PEM certificate, unset by default | Local emulator only, refused in production. Leave unset for the live SMK and SML. | Use `sml-smp-read` against the emulator. |
| `SML_SMP_ID` | Our SMP's ID in the SML | chosen when the SMP is registered in the SML; unset = participants are only recorded locally (test stage only) | Production: required, with `SMP_CERT_PATH` and `SMP_KEY_PATH`, for `asp-worker` and `serve`, except with a `COUNTRY` that has an SMP of its own (MY, OM, SG, SK) and without `pint-ae`. | `dig NAPTR` for a new participant returns our `SMP_PUBLIC_URL`. |
| `DIRECTORY_API_URL` | The indexer of the Peppol Directory. `asp-worker` tells it, with the SMP certificate, about every participant whose name and country are published ([`directory`](API.md#participants)), when it is registered and when that changes, and so does [`participant-migrate-out`](OPERATIONS.md#migrating-a-participant-between-smps); the Directory then reads the business card from our SMP | default `https://test-directory.peppol.eu/indexer/1.0` / `https://directory.peppol.eu/indexer/1.0`; https only; `off` = nobody is told, the cards stay, and so does what the Directory has (`directory-retry` tells it once it is on again: [OPERATIONS.md](OPERATIONS.md#verifying-participants)); a participant that it may have cannot be moved to another SMP meanwhile | Nobody is told without `SML_SMP_ID`: the Directory finds our SMP through the SML. | `https://test-directory.peppol.eu` / `https://directory.peppol.eu` finds the participant, once the indexer got to it. |
| `OM_SMP_API_URL` | The SMP of the Oman Tax Authority, which publishes `0248:` participants; called with the access point certificate | URL; test stage only, e.g. `https://test-smp-ext-api.taxoman.gov.om/v1/secure/smp/wrapper`; unset there = nobody is told. Production: always the authority's | – | `status_detail` of a verified participant: `published by the OTA's SMP` |

The SML client uses SOAP 1.1 and the SMP certificate for mutual TLS. The base URL has no credentials, query
or fragment. Use HTTPS. Plain HTTP is permitted only with `ALLOW_PRIVATE_NETWORK=true` in development.
The client appends `/manageservicemetadata` for SMP registration, `/manageparticipantidentifier` for
participant jobs and migration, and `/bdmslservice` to announce the next SMP certificate. Configure the same identity and
public URL on the CLI and worker. If `SML_SMP_ID` is set, missing credentials fail the job. See
[SML management](OPERATIONS.md#sml-management).

The client validates the SOAP envelope and the namespace of the fault detail. A participant Delete returning
`NotFoundFault` is complete. On Create, `BadRequestFault` counts as a duplicate for this SMP only when the
participant's NAPTR target matches `SMP_PUBLIC_URL`. An HTTP success needs a valid SOAP answer.

The wire contract is [SML 1.3.0](https://docs.peppol.eu/edelivery/sml/Peppol-EDN-Service-Metadata-Locator-1.3.0-2025-02-06.pdf)
with the v1.2.0 [participant WSDL](https://docs.peppol.eu/edelivery/sml/peppol-sml-manage-business-identifier-service-v1.wsdl),
[SMP WSDL](https://docs.peppol.eu/edelivery/sml/peppol-sml-manage-service-metadata-service-v1.wsdl),
[SML types](https://docs.peppol.eu/edelivery/sml/peppol-sml-types-v1.xsd) and
[identifier types](https://docs.peppol.eu/edelivery/sml/peppol-identifiers-v1.xsd), accessed 2026-12-16.
Every participant SOAPAction includes nine spaces before the colon. The SMP actions have none.
A certificate is announced with `PrepareChangeCertificate` of the SML's software, the European Commission's
[DomiSML](https://docs.edelivery.tech.ec.europa.eu/domisml/latest/#sml_uc12), as OpenPeppol
[asks for](https://openpeppol.atlassian.net/wiki/spaces/OPMA/pages/693796875/Peppol+PKI+2025+-+Dedicated+Migration+Guideline).

### Reports to the tax authority (corner 5)

| Variable | Meaning | Format and default | Test vs production | How to verify |
| -------- | ------- | ------------------ | ------------------ | ------------- |
| `FTA_C5_PARTICIPANT` | The FTA's corner-5 service provider on Peppol; Tax Data Documents are sent there and its SPID is the TDD `ReceivingParty` | `0242:<SPID>` (official value `0242:000773` per UAE DCTCE SA 1.0.5 §13.5) | Required in production (with `pint-ae`); override for testbed/sandbox environments as instructed by the MoF. | Documents reach `fta_state: reported` (AS4 receipt from C5); `accepted` once C5's MLS arrives. |
| `OM_C5_PARTICIPANT` | The same of the Oman Tax Authority (OTA), for documents of `0248:` participants | `0242:<SPIS>`, no default: the authority names it when it takes you on (its Solution Architecture 1.0.5 shows `0242:001090-TaxAuthority.OMN`) | Required in production with `pint-om` | As above |
| `SK_C5_PARTICIPANT` | The same of the Slovak Financial Administration, for domestic sales of `0245:` participants. Setting it turns these reports on; with `COUNTRY=SK` they are on | `0242:<SPIS>`, no default (Solution Architecture 1.2.2 shows `0242:001180-TaxAuthority.SVK`) | Required in production with `COUNTRY=SK`; without it no `0245:` participant is taken on in production | As above |
| `FTA_REPORTING` | Report Tax Data Documents, to all three authorities | `on` / `off`; anything else refuses to start. The default is `on` where there is an authority to report to: with `pint-ae`, `pint-om`, `COUNTRY=SK` or `SK_C5_PARTICIPANT` | `off` only in the test stage (production refuses to start), or without such an authority. | – |
| `ENABLE_TDD_WITHDRAW` | Automatically enqueue Withdraw Tax Data Document (`report_withdraw`; `TDT-006=W`, in Oman `D`) jobs when C3 rejects an outbound document after TDD submission, or it cannot be delivered. Not in Slovakia, where the report stands until the document is corrected or cancelled | `on` / `true` (default) or `off` / `false`; anything else refuses to start | Keep `true` in steady-state production. Set `false` only while rolling from a pre-PASR (migration `0026`) release so legacy `asp-worker` replicas cannot dead-letter `report_withdraw` jobs; when `false`, `tdd_withdraw_requested_at` is still recorded (`asp_fta_reports_overdue` flags it if left disabled) and `fiscenvo-asp document-retry` queues the withdrawal once re-enabled (a document that was only not delivered it sends again; have that one cancelled for its report to be withdrawn). | C3 MLS `RE` on a reported outbound invoice queues `report_withdraw` when `true`, or records a deferred note and `tdd_withdraw_requested_at` when `false`. |
| `REPORT_ONLY_ENDPOINTS` | Predefined / substitute buyer endpoints reported to the authority without Peppol C2→C3 exchange (UAE DCTCE SA 1.0.5 §5.2, §13.4). A document that its authority wants no report of is sent instead; with `FTA_REPORTING=off` (test stage) it is neither sent nor reported. A document that MyInvois validates is not sent to a listed endpoint either (none is preset for Malaysia) | comma-separated; default with `pint-om` `0248:997770000095` to `…99` (consumers, exports, imports and others outside Peppol; Oman SA 1.0.5), with `pint-ae` `0235:9900000097,0235:9900000098,0235:9900000099` (`97` deemed supply `X1XXXXXX`, `98` buyer not subject to UAE e-invoicing, `99` non-Peppol exports `XXXXXXX1`); set empty or `none` to disable | – | Such documents stay `validated`, send TDD with `TDT-011=INP` (Oman: `INP` for `…97` and `…98`, exports and imports, `D` for the others), and become `delivered` once reported. |
| `FTA_C5_CONFIRMATION` | How corner 5 confirms a Tax Data Document: `mls` = with a Peppol MLS (standard per UAE DCTCE SA 1.0.5 §3.2; AS4 receipt means `reported`, MLS means `accepted`/`rejected`/`withdrawn`); `receipt` = its signed AS4 receipt is the confirmation (`accepted`/`withdrawn` at once; a subsequent MLS `RE` still turns `accepted` into `rejected`) | `mls` (default) / `receipt` | Production requires `mls`; `receipt` is refused in production and intended only for test environments without a corner-5 MLS responder. | `fta_state` after the report job; the event says which. |
| `FTA_REPORTING_DEADLINE_MINUTES` | Maximum time for C2 to deliver TDD submissions or withdrawals to corner 5, and a delivered Singaporean sale to IRAS, before alerting (UAE PASR Annexure Items 2, 3, 4: 15 minutes for domestic, cross-border, and no-exchange scenarios). Backwards-compatible `FTA_REPORTING_DEADLINE_HOURS` is still honoured if `_MINUTES` is unset (setting both is refused) | minutes, default `15`, `1` to `527040` | Default `15` matches UAE PASR Annexure Items 2–4. | Gauge `asp_fta_reports_overdue`; alert above 0. |
| `TRANSMISSION_DEADLINE_BUSINESS_DAYS` | MD 197/2026 (MD 243/2025 Art. 6(5)), for documents of UAE participants: issue and transmit within this many Business Days of the transaction. A later submission is still sent and reported, with a note in its events | default `14`, at most `366` | – | `asp_documents_late_total`; event `note` "transmitted after the deadline". |
| `BUSINESS_HOLIDAYS` | Official holidays of the Federal Government (not Business Days; Saturdays and Sundays never are) | `YYYY-MM-DD,…`, default none | Update yearly from the official calendar. | – |

Not implemented, pending the FTA's documentation: the **EmaraTax end-user verification API** that MD 168/2026
Art. 12(2)(d) requires in testing and production. Its endpoint and credentials will be further variables here once
the FTA provides them.

### Peppol Reporting, validation, webhooks

| Variable | Meaning | Format and default | How to verify |
| -------- | ------- | ------------------ | ------------- |
| `PEPPOL_REPORTING_RECEIVER` | Where the monthly TSR and EUSR go, and those that `testbed-send` sends ([TESTBED.md](TESTBED.md#the-reporting-suite)) | default `9925:be0848934496` (OpenPeppol) | `fiscenvo-asp report-preview YYYY-MM`; `peppol_reports.sent_at`. |
| `VALIDATOR_URL` | Optional second validation stage for PINT AE with the official XSD and Schematron (docs/ARCHITECTURE.md, "Validation"); for every other specification it takes the place of the rules in the process ("Country" below). The operator's own service, so it may be on a private network | an http(s) URL without credentials (checked at start); `POST` XML with `?pint=<PINT AE release>` → `{"errors":[{"rule","severity","message"}]}` (answer at most 4 MiB). When it cannot answer, submissions get `503` and inbound messages HTTP 503 (the sender retries): an outage never rejects a document. | A known-bad document is rejected with the official rule id. |
| `ALLOW_PRIVATE_NETWORK` | Let outbound calls (AS4, SMP, CRL, SML, webhooks) reach loopback and private addresses, and webhooks use http | `true` only in the test stage (refused in production); default `false`: every outbound call to an address someone else chose must resolve to public addresses only (checked at connection time, so DNS rebinding does not help). With `true`, SML NAPTR records may also point at plain-http SMPs. For development stacks where peers run on a private network. | `GET /v1/lookup` for an SMP that publishes a private endpoint answers "not a public address". |

### PINT AE versions

| Variable | Meaning | Format and default | Test vs production | How to verify |
| -------- | ------- | ------------------ | ------------------ | ------------- |
| `PINT_AE_VERSIONS` | The PINT AE releases accepted for submitted and received documents. Each document is checked against them, current first, and recorded with the first one it satisfies (`pint_version` in the API and the archive); it is refused only when it fails all of them, with the rule ids of the first one tried. The supported releases are listed in one place, `asp::pint::VERSIONS` (current first); see [ARCHITECTURE.md](ARCHITECTURE.md), "PINT AE versions". | comma-separated; default `1.0.5,1.0.4` (current and legacy) | Same. Drop the legacy version once the UAE Peppol Authority ends its transition. | A 1.0.4-only document is answered `pint_version: "1.0.4"`; with `PINT_AE_VERSIONS=1.0.5` it is refused with `ibr-…` rule ids. |

### Country

`COUNTRY` is the one setting that makes this service one of another country: it presets the specifications, the MLS your
receivers' providers are asked for, and what a participant's identifier may be. `fiscenvo-asp country` lists the countries;
`fiscenvo-asp country NO` prints what the choice sets, what you still have to obtain, and what this release does not do
there ([COUNTRIES.md](COUNTRIES.md) has all of them). Every preset can be set by hand, and one service can serve
participants of several countries. Give every service the same values.

| Variable | Meaning | Format and default | How to verify |
| -------- | ------- | ------------------ | ------------- |
| `COUNTRY` | The country you are a service provider in. Presets `PEPPOL_SPECIFICATIONS` and `MLS_TYPE`; the country of a participant that names none (with `AE` it must name it); your own country in Peppol Reporting and MLS (`COUNTRY_C1`) | ISO 3166-1 alpha-2; default `AE`. A country without a preset needs `PEPPOL_SPECIFICATIONS` | `fiscenvo-asp country XX`; `fiscenvo-asp report-preview YYYY-MM` of a month in which an MLS came in since: its `ReceiverCountry` in the TSR. |
| `MYINVOIS_CLIENT_ID` | Turns the MyInvois connection on (Malaysia); needs `pint-my` | the client id of your ERP in the MyInvois portal; in every service | `asp-api` takes a `tax_id`; a document's `clearance` in `GET /v1/documents/{id}` |
| `MYINVOIS_CLIENT_SECRET` | Its secret; `asp-worker` and `serve` only | text | a wrong one: `fiscenvo-asp status` shows `MyInvois login …` as the reason of what waits |
| `MYINVOIS_CERT_PATH`, `MYINVOIS_KEY_PATH` | The certificate and RSA key that sign what is submitted; `asp-worker` and `serve` only | PEM, PKCS#8; the key must not be readable by everyone in production | `asp_certificate_expiry_seconds{certificate="myinvois"}` |
| `MYINVOIS_API_URL` | Another address of the API (a stand-in for tests) | URL; test stage only; default by `PEPPOL_STAGE` | – |
| `IRAS_REPORTING` | Submits the sales of Singaporean participants with a `tax_id` to IRAS (GST InvoiceNow Requirement); needs `pint-sg` | `on` / `off` (default); in every service | `fta_state` of a document: `accepted`, with IRAS's acknowledgement id in the event |
| `IRAS_API_KEY` | The `KeyId` that APEX issued for the API; `asp-worker` and `serve` only | text | a wrong one: `fiscenvo-asp status` shows why the `iras` jobs wait |
| `IRAS_API_URL` | Another address of the API (a stand-in for tests) | URL; test stage only; default by `PEPPOL_STAGE`: IRAS's sandbox or production | – |
| `PEPPOL_SPECIFICATIONS` | The specifications sent and received | comma-separated; default those of `COUNTRY`: `pint-ae`, `bis-billing-3`, `xrechnung`, `nlcius`, `pint-eu`, `pint-sg`, `pint-my`, `pint-om`, `pint-aunz`, `pint-jp`, `pint-jp-nontax` (identifiers of the OpenPeppol code list 9.8, `asp::spec`) | `GET /v1/lookup?participant=…&specification=bis-billing-3`; a participant's ServiceGroup at our SMP lists its own document types only. |

* **Validation.** PINT AE's rules are written in Rust. Every other specification is checked for the UBL 2.1 structure, its
  process and its issuer, then by its **official rules**, which run in this process too: no Java, no second service.
  OpenPeppol forbids redistributing its files, so they are not in the image: `fiscenvo-asp migrate` (and `serve`) downloads
  the archives the enabled specifications need from Maven Central (`repo1.maven.org`, HTTPS), checks their pinned SHA-256
  and stores them in the database, where every replica finds them. Without internet access, import the files yourself:
  `fiscenvo-asp rules-import phive-rules-peppol-5.1.4.jar`; the error of `migrate` names the one it misses. `asp-api`, `asp-ap` and
  `serve` do not start without them. Each specification changes to its next release on the day OpenPeppol makes it mandatory
  (`asp::rules`). Until then the answer to a document that passes says what that release will refuse
  ([API.md](API.md#what-is-wrong-and-what-will-be)). How the rules were checked: [ARCHITECTURE.md](ARCHITECTURE.md), "Validation".
* **A validation service of your own** (`VALIDATOR_URL`, optional) takes the place of the rules in the process: a document
  goes to `VALIDATOR_URL?customization=<CustomizationID, percent-encoded>`, the service answers `200` with
  `{"customization":"<the same CustomizationID>","errors":[…]}`. Any other status, or an answer without the same
  `customization`, counts as an outage (`503`, the sender retries): rules that were not run accept nothing. An error
  refuses the document unless its `severity` is `warning` or `warn`, which the client gets as a warning, or `information` or
  `info`, which nobody gets. It checks PINT AE documents too (`?pint=…`, above). It is never asked about another day than today:
  clients hear nothing of a next release, and `POST /v1/validate?on=` is refused (`400`). Without the rules in the process
  an error of a JSON document names its field (`path`) only where the rule can be about no other.
* **Participants.** `POST /v1/participants` takes an identifier of any scheme participants register under (Peppol
  code list 9.8), with `country` and `specifications` where they differ from your country and its preset. A number that
  breaks its scheme's rule (length, check digits) is refused; whether it is the claimant's, the operator verifies as for
  a UAE one. Identifiers are compared without regard to case by the database, whose locale must not be Turkish or Azeri
  (`lower('I')` is `i`). The SMP publishes, and the access point accepts, the participant's own specifications only.
* **The UAE's rules stay.** A `0235:` participant exchanges PINT AE and nothing else, a document of another
  specification with a UAE seller or issuer is refused (`asp-uae-issuer`), and every production check
  (`FTA_REPORTING`, `FTA_C5_PARTICIPANT`, `MLS_TYPE`) applies while `pint-ae` is listed. Without `pint-ae` the services
  refuse to start on a database that ever had a UAE participant (its reports may still need a retry or a withdrawal;
  a sandbox account's is no such participant) and while a report job is open.
* **Oman and Slovakia: reports to the tax authority**, beside the Peppol exchange, as in the UAE and over the same network
  (`OM_C5_PARTICIPANT`, `SK_C5_PARTICIPANT`). What is reported, and what becomes of the report when the receiver refuses the
  document: [API.md](API.md#oman-and-slovakia-reports-and-corrections). A `0248:` participant exchanges PINT OM only, and
  nobody else does.
* **Malaysia, Oman, Singapore and Slovakia have an SMP of their own**, which publishes their participants in place of yours. The
  service registers Omani ones there itself. In the other three you do, at the national SMP, once you have verified the
  participant here: it stays `pending` until the network finds it at `AP_PUBLIC_URL` with your certificate, and `deleting`
  until the network no longer does ([OPERATIONS.md](OPERATIONS.md#verifying-participants)). In production an SMP of your own
  (`SML_SMP_ID`) is then only needed with `pint-ae`, or for participants of yet other countries.
* **Singapore: IRAS.** `IRAS_REPORTING` has the worker submit every sale of a participant with a `tax_id` once the receiver's
  access point has signed for it ([API.md](API.md#singapore-iras-afterwards)); without it only participants with `tax_id`
  `exempt` are taken. Give a participant its `tax_id` after it has activated the submission at the national SMP: IRAS takes
  documents of activated senders only.
* **Malaysia: MyInvois.** `MYINVOIS_CLIENT_ID` connects the service to the tax authority's platform. Every document of a
  participant with a `tax_id` is then submitted there and sent only once validated ([API.md](API.md#malaysia-myinvois-first));
  without it only participants with `tax_id` `exempt` are taken. You need the client id and secret of an ERP registered as
  *intermediary* in the MyInvois portal, a signing certificate with an RSA key from a licensed Malaysian CA, and every
  client's appointment of you as its intermediary (with the right to submit, view and cancel). The host follows
  `PEPPOL_STAGE`: preprod for `test`. A sandbox account's documents are checked and never submitted.
* **Retention.** `RETENTION_YEARS` is at least 7 with `pint-ae`; elsewhere set what your country's tax law asks for.
* **Turning it on.** Migrate with the new variables (that stores the validation rules too), roll every service to this release, then
  set them in `asp-ap` and `asp-worker`, in `asp-smp`, and in `asp-api` last ([DEPLOYMENT.md](DEPLOYMENT.md)).

### eDelivery partners outside Peppol

`EDELIVERY_PARTNERS_PATH` names a JSON file with access points that you exchange documents with by agreement, over the
European Commission's [eDelivery AS4 1.15/1.16](https://ec.europa.eu/digital-building-blocks/sites/spaces/DIGITAL/pages/943227070/eDelivery+AS4+-+1.16)
common profile: Domibus, phase4 and others. Without it nothing changes. Give `asp-api`, `asp-ap` and `asp-worker` the same file
and restart them after a change; a mistake in it stops the start.

```json
[
  {
    "name": "ministry",
    "url": "https://as4.example.org/domibus/services/msh",
    "cert_path": "/etc/fiscenvo/ministry.pem",
    "party": { "value": "ministry-ap", "type": "urn:oasis:names:tc:ebcore:partyid-type:unregistered" },
    "own_party": { "value": "our-ap", "type": "urn:oasis:names:tc:ebcore:partyid-type:unregistered" },
    "agreement": { "value": "A1", "type": "T1" },
    "participants": ["9930:de123456789"]
  }
]
```

| Key | Meaning | Default |
| --- | ------- | ------- |
| `name` | Your name for it; `edelivery:<name>` in events and metrics. Documents are bound to it: keep it for this party, whatever else changes, and never give it to another | required |
| `url`, `cert_path` | Its AS4 address, https in production, and the one certificate that signs its messages and gets ours encrypted | required |
| `party`, `own_party` | Its and your `PartyId`, each with its `type`, if any. Messages are told apart by it: no two partners have the same | required |
| `own_cert_path`, `own_key_path` | Your certificate and key with it | the Peppol access point's (set them before [that one is renewed](OPERATIONS.md#the-access-point-certificate)) |
| `agreement` | `AgreementRef` with its `type`; sent, and required from it | none sent, none taken |
| `initiator_role`, `responder_role` | The roles of the sending and the receiving side | those of ebMS 3.0 |
| `service` (`value`, `type`), `action` | What stands there for every document | the process and the document type, as in Peppol |
| `sign_only` | The payload is signed and not encrypted, both ways: for a network that departs from the profile here, which demands encryption. Its content is then protected by https alone | `false` |
| `compress` | We send payloads compressed; both are taken | `true` |
| `bare` | We send the document itself instead of an SBDH with it; both are taken | `false` |
| `payload_id`, `payload_type` | The Content-ID and `MimeType` of the payload, where it checks them | generated; `application/xml` |
| `participants` | Whose documents go to it, and who sends through it: a document of any other sender is refused. In production none of the UAE (`0235`) or Oman (`0248`), whose tax authorities ask for Peppol | required, may be empty |

It sends to `https://<your access point>/edelivery/as4`. That path takes messages of listed partners only, signed with the
certificate in the file; `/as4` stays strictly Peppol. Documents are checked and stored as any other, and a tax authority
gets what it gets of any other. A document for one of the `participants` goes to the partner without an SMP lookup, and has no MLS
and no part in Peppol Reporting: the signed receipt is the whole answer. A sandbox account's never does.

The partner's address and certificate are yours to keep up to date
(`asp_certificate_expiry_seconds{certificate="edelivery:<name>"}`); documents wait while the certificate is not valid or the
partner of that name with that receiver is missing in the file, which counts as no failed attempt.

What the partner has to agree to, beside the table:

* Four corners: every message names `originalSender` and `finalRecipient`. A document without an SBDH has to have the same two as
  its endpoints.
* One message, one payload, one way, pushed: no pull, no two-way exchange, no split and join. One agreement for each party.
* The receipt is the only answer. One that does not come has the message repeated under the same `MessageId`, as over Peppol, until
  the attempts end and the document is `failed`; no ebMS error (`EBMS:0301`) is sent to the partner about it.
* Other message or part properties (`trackingIdentifier`, `ConversationId`) are taken and not passed on.

Some tax authorities take a sale outside Peppol in another form than the exchanged document. A Singaporean one is submitted with
`iras=false`, and IRAS gets it as data from the accounting system. In production a document of a UAE or Omani sender to a partner is
refused (`403`): submit it with the endpoint that the authority names for such buyers (`REPORT_ONLY_ENDPOINTS`), which has it reported,
and give it to the buyer yourself.

### Scaling: services, database, queue, storage, caches, limits

A deployment runs the services separately (`asp-api`, `asp-ap`, `asp-smp`, `asp-worker`), each with as many
replicas as it needs; [DEPLOYMENT.md](DEPLOYMENT.md) explains the design. Each reads only the secrets it uses (one
that is set but not used is never read, so give each service only its own):

| Secret | `asp-api` | `asp-ap` | `asp-smp` | `asp-worker` | `migrate` | `serve`, other commands |
| ------ | --------- | -------- | --------- | ------------ | --------- | ----------------------- |
| `ARCHIVE_KEYS` | yes | yes | – | yes | – | yes |
| `API_KEY_PEPPER` | yes | – | – | – | – | yes |
| `S3_*` (with `BLOB_STORE=s3`) | yes | yes | – | yes | yes (the bucket) | yes |
| `PEPPOL_AP_KEY_PATH` | – | yes | – | yes | – | `serve`, `participants-republish`, `testbed-send` |
| `PEPPOL_AP_SECOND_KEY_PATH`, `PEPPOL_AP_SECOND_CERT_PATH` | – | yes | – | – | – | `serve` |
| `SMP_KEY_PATH`, `SMP_CERT_PATH` | – | – | yes | yes | – | yes |
| `MYINVOIS_CLIENT_SECRET`, `MYINVOIS_KEY_PATH`, `MYINVOIS_CERT_PATH`, `IRAS_API_KEY` | – | – | – | yes | – | `serve`, `participants-republish`, `testbed-send` |
| `own_key_path`, `own_cert_path` of an eDelivery partner | – | yes | – | yes | – | `serve`, `participants-republish`, `testbed-send` |

Outbound HTTP never uses a proxy from `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (a proxy resolves host names itself,
past the public-address check); give the services direct egress (Kubernetes: the network policies).

| Variable | Meaning | Format and default | How to verify |
| -------- | ------- | ------------------ | ------------- |
| `DATABASE_MAX_CONNECTIONS` | Connections this process keeps open (per replica: size `max_connections` of PostgreSQL or PgBouncer to the sum over all replicas) | default `10` | `SELECT count(*) FROM pg_stat_activity` |
| `DATABASE_PGBOUNCER` | The database URL goes through PgBouncer in transaction mode. The services hold no session state (no `SET`, `LISTEN`, advisory locks, temporary tables); their prepared statements are named and need PgBouncer 1.21+ with `max_prepared_statements` > 0 (deploy/pgbouncer/pgbouncer.ini). Migrations (`serve` and `fiscenvo-asp migrate`; no other command migrates) go to `DATABASE_DIRECT_URL` | `on` / `off` (default) | `make test-pgbouncer` runs every suite through PgBouncer. |
| `DATABASE_DIRECT_URL` | PostgreSQL itself, not PgBouncer: used for migrations when `DATABASE_PGBOUNCER=on` (they take a session lock that transaction pooling cannot keep) | URL; required with `DATABASE_PGBOUNCER=on` for `serve` and `fiscenvo-asp migrate` | `fiscenvo-asp migrate` refuses without it when PgBouncer is on. |
| `DATABASE_READ_URL` | A read replica for queries that may lag: document lists (but `acknowledged=false`), archive exports, usage, the SMP read API (which asks the primary before it answers `404`; Peppol Reporting counts on the primary), and for `fiscenvo-asp service-report` | URL; unset = the primary. Used by `asp-api`, `asp-smp` and `serve`, which are not ready without it | Lists keep working when the primary is busy; replica lag shows as documents appearing a moment later in lists. |
| `WORKER_CONCURRENCY` | Jobs one worker runs at once; most of them only wait for an answer. A slow access point holds up to `PEER_SEND_MAX_CONCURRENT` (16) of them, those of all workers together: where several may be slow at the same time, or you raise that one, have three times as many places or more, or everybody else waits for them too | default `32` | `asp_jobs_running` |
| `WORKER_BATCH` | Most jobs claimed in one round (fair shares are cut from it) | default `16` | – |
| `WORKER_POLL_MS` | How often an idle worker looks for work (work queued in the same process wakes it at once) | default `500`, at most `60000` | – |
| `JOB_LEASE_SECS` | A claimed job's lease: renewed every third of it while the job runs; when a worker dies, its jobs are taken over this long after its last renewal | default `60`, 3 to 86400 | `asp_job_lease_expiries_total` |
| `LEADER_LEASE_SECS` | The leader lease for the periodic tasks: another worker takes over at most this long (plus a third) after the leader died; at once after a graceful stop | default `30`, 3 to 86400 | `asp_leader` is 1 on exactly one worker |
| `SHUTDOWN_DELAY_SECS` | After SIGTERM readiness fails at once, and requests are still served for this long at least, so that load balancers stop sending (`asp-worker`, which none sends to, does not wait) | default `5` (Kubernetes: keep it below `terminationGracePeriodSeconds` minus `SHUTDOWN_DRAIN_SECS`) | `/readyz` answers `503 draining` |
| `SHUTDOWN_DRAIN_SECS` | From SIGTERM on no job is begun, and the running ones get this long to finish, while requests are still served; unfinished ones are handed back (their attempt not counted). Then the requests in hand get what is left of it, 15 s at least (and no more with one process for everything, as nobody else answers meanwhile). So a process with jobs is gone after this and 20 s, another after `SHUTDOWN_DELAY_SECS` and this; systemd, Compose and `deploy/k8s` kill it after 90 s: with more here raise `TimeoutStopSec`, `stop_grace_period` or `terminationGracePeriodSeconds` too | default `60` | `asp_job_leases_released_total` |
| `BLOB_STORE` | Where document payloads, Tax Data Documents and AS4 receipts are kept, sealed with `ARCHIVE_KEYS` before they leave the process | `db` (default: in PostgreSQL) or `s3` (an S3-compatible object store); a database can hold both (moving to `s3` needs no rewrite) | `fiscenvo-asp migrate` creates the bucket when missing; `/readyz` checks it |
| `S3_ENDPOINT` | The object store | `https://s3.me-central-1.amazonaws.com` (AWS, UAE region) or your store's URL: scheme, host and port only (no path, credentials or query); https in production | – |
| `S3_REGION`, `S3_BUCKET`, `S3_PREFIX` | Region (SigV4), bucket, optional key prefix | default region `us-east-1` (lower-case letters, digits, `-`); bucket required; prefix default empty, letters, digits, `- _ / .`, not starting with `/`, without `//`, `.` or `..` segments | – |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_SESSION_TOKEN` | Credentials, from the operator's secrets manager; a key for this bucket only, with `s3:GetObject`, `s3:PutObject` and `s3:DeleteObject` on `<bucket>/*` and `s3:ListBucket` on `<bucket>`; that of `migrate` also with `s3:CreateBucket` where there is no bucket yet | required with `BLOB_STORE=s3`; session token optional (temporary credentials) | Without `s3:ListBucket` `/readyz` says `object store unavailable`, and the log has the store's answer. |
| `S3_PATH_STYLE` | `https://endpoint/bucket/key` (MinIO and most S3-compatible stores) instead of `https://bucket.endpoint/key` | `on` (default) / `off` | – |
| `SSL_CERT_DIR` | The directories with the certificates of the CAs (PEM) that outgoing https trusts: for an object store with a certificate of your own CA ([on Kubernetes](DEPLOYMENT.md#an-overlay)) | with the image `/etc/ssl/certs:<your directory>`, the public CAs and yours; default: the public CAs of the image, or the host's own list (on hosts add yours to that one, with `update-ca-certificates` for example) | `/readyz`; the log has `UnknownIssuer` when it is missing |
| `SMP_LOOKUP_CACHE_SECS` | How long a receiver's signed SMP answer is reused (per replica and shared by all replicas); while its SMP cannot be reached, for as long again. The signature is checked on every use. | default `600`; `0` = no cache | – |
| `CACHE_LOCAL_ENTRIES` | Entries each replica keeps in memory in front of the shared cache table | default `10000` | – |
| `CLIENT_MAX_CONCURRENT` | Cluster-wide: API requests one client may have in progress (more: `429 rate_limited`) | default `32`; at most 2147483647, like `PEER_MAX_CONCURRENT` and `PEER_SEND_MAX_CONCURRENT` | – |
| `PEER_MAX_CONCURRENT` | Cluster-wide: inbound AS4 messages from one access point being stored at once (more: HTTP 503, the sender retries) | default `32` | `asp_quota_refused_total` |
| `PEER_SEND_MAX_CONCURRENT` | Cluster-wide: our AS4 messages in flight to one access point (more wait their turn, no attempt counted). Corner 5 receives two reports per document (sender's and receiver's), so at high volume this is what bounds reporting: raise it once the FTA states what its access point accepts, and `WORKER_CONCURRENCY` with it. | default `16` | `asp_jobs_deferred_total` |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | OpenTelemetry collector (OTLP/HTTP, JSON) for request and job spans; trace ids are logged and propagated (`traceparent`) whether or not this is set | URL, e.g. `http://otel-collector:4318`, without credentials, query or fragment (they would be logged with the configuration: put tokens in `OTEL_EXPORTER_OTLP_HEADERS`); unset = no export | Spans named `POST /v1/documents`, `job send`, `POST /as4` in one trace |
| `OTEL_EXPORTER_OTLP_HEADERS` | Headers for the collector (e.g. an API key); never in the logs, like the database URLs | `key=value,key=value` | – |
| `OTEL_SERVICE_NAME` | Service name on exported spans | default `asp-api`, `asp-ap`, `asp-smp`, `asp-worker`, `asp-all` | – |

`RATE_LIMIT_PER_MINUTE` holds cluster-wide: a token bucket per API key in PostgreSQL (capacity and refill per
minute = the setting), behind a per-replica check that refuses a key already over the limit without asking the
database. The answer is unchanged: `429` with `{"error":"rate_limited"}`.

### Partners and the sandbox

Partners and sandbox accounts are created by the operator and the partner API ([PARTNERS.md](PARTNERS.md),
[SANDBOX.md](SANDBOX.md)); these settings only bound them. Nothing here is secret.

| Variable | Meaning | Format and default | Test vs production | How to verify |
| -------- | ------- | ------------------ | ------------------ | ------------- |
| `PARTNER_RATE_LIMIT_PER_MINUTE` | Requests per partner key per minute on `/v1/partner`, across all replicas; only requests with the key's right secret count, as for API keys | default `300`, above 0 | Same. | `429 rate_limited` on the next request. |
| `SANDBOX_RATE_LIMIT_PER_MINUTE` | Requests per sandbox key (`fasp_test_`) per minute; production keys keep `RATE_LIMIT_PER_MINUTE` | default `120`, above 0 | Same. | `429 rate_limited`. |
| `SANDBOX_DAILY_DOCUMENTS` | Documents one sandbox company may store in any 24 hours (submitted and simulated inbound, refused ones too) | default `1000`, above 0 | Same. | `429 quota_exceeded`; the partner's webhook gets `quota.reached` once a day. |
| `SANDBOX_RETENTION_DAYS` | How long sandbox documents are kept (refused ones at most 30 days), and what a sandbox company said of itself (`end_user`); the leader removes them hourly, with their objects and events, whatever `PURGE_EXPIRED` says (they are no tax records) | days, `1` to `366`, default `30` | Same. | `retain_until` of a sandbox document; `fiscenvo-asp sandbox-cleanup` prints how many it removed. |
| `SANDBOX_STEP_SECS` | Pause between the simulated network's steps (delivery, then the receiver's MLS; the report, then corner 5's verdict) | seconds, `0` to `3600`, default `2` | Same. | A sandbox document's `events` times. |

### Development only

`fiscenvo-asp fake-peer` (a stand-in corner 5 / access point) reads `FAKE_PEER_ADDR`, `FAKE_PEER_CERT_PATH`,
`FAKE_PEER_KEY_PATH` and, to confirm Tax Data Documents with an MLS, `FAKE_PEER_CONFIRM_URL` and
`FAKE_PEER_CONFIRM_CERT_PATH`. `docker-compose.yml` sets them and `scripts/dev-setup.sh` writes the certificates, for `docker compose --profile dev`.

## The static directory file (development only)

```json
{
  "0235:1007654321": { "url": "http://asp:8081/as4", "cert_path": "/run/secrets/asp/ap.pem" },
  "0242:000773":     { "url": "http://fake-c5:8090/as4", "cert_pem": "-----BEGIN CERTIFICATE-----\n…" },
  "*":               { "url": "http://asp:8081/as4", "cert_pem": "…" }
}
```

Keys are participant values (scheme `iso6523-actorid-upis`); `*` matches any other.
