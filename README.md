<div align="center">

<img src="docs/assets/icon.svg" width="88" height="88" alt="Fiscenvo ASP logo">

# Fiscenvo ASP

**E-invoicing over Peppol for 23 countries, in Rust: access point, SMP, the official validation rules, and what each tax
authority asks for. Made for the UAE first.**

[![CI](https://github.com/pwn-all/Fiscenvo-ASP/actions/workflows/ci.yml/badge.svg)](https://github.com/pwn-all/Fiscenvo-ASP/actions/workflows/ci.yml)
[![CodeQL](https://img.shields.io/github/actions/workflow/status/pwn-all/Fiscenvo-ASP/security.yml?branch=main&label=CodeQL&logo=github)](https://github.com/pwn-all/Fiscenvo-ASP/actions/workflows/security.yml)
[![Rust](https://img.shields.io/badge/Rust-1.99%2B-orange.svg?logo=rust)](Cargo.toml)
[![23 countries](https://img.shields.io/badge/countries-23-0e7c66.svg)](docs/COUNTRIES.md)
[![PINT AE 1.0.5 (+1.0.4)](https://img.shields.io/badge/PINT%20AE-1.0.5%20%28%2B1.0.4%29-0e7c66.svg)](docs/ARCHITECTURE.md#pint-ae-versions)
[![Peppol AS4](https://img.shields.io/badge/Peppol-AS4%20%C2%B7%20SMP-1f6feb.svg)](docs/ARCHITECTURE.md#own-as4-access-point-and-smp-in-rust)
[![eDelivery AS4](https://img.shields.io/badge/eDelivery-AS4-1f6feb.svg)](docs/CONFIGURATION.md#edelivery-partners-outside-peppol)
[![License: AGPL v3](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](LICENSE)

[What it is](#what-it-is) · [Countries](#countries) · [Highlights](#highlights) · [Quick start](#quick-start) ·
[Documentation](#documentation) · [Security](#security) · [Licence](#licence)

</div>

---

> [!IMPORTANT]
> **Fiscenvo ASP is not an accredited service provider yet.** The software runs end to end against test peers,
> the official validation artefacts and a simulated network. Production use needs OpenPeppol membership and the
> Service Provider Agreement, a pass in the Peppol Testbed ([how](docs/TESTBED.md)), Peppol PKI certificates for
> the access point and the SMP, the SMP's registration in the SML, and what the country asks for: in the UAE
> accreditation by the Ministry of Finance and access to the FTA's corner 5
> ([what is covered and what is not](docs/ACCREDITATION.md)), elsewhere what [COUNTRIES.md](docs/COUNTRIES.md) lists.

## What it is

Fiscenvo ASP is the software of an e-invoicing service provider. Accounting software and ERPs send it invoices and
credit notes through a client API. It validates each one by the official rules of its specification, delivers it over
Peppol from its own AS4 access point, receives documents for its clients through its own SMP or the country's, and gives the tax
authority what it asks for. In the UAE, for which it was made, that is a report to the Federal Tax Authority (the "fifth
corner"), a Peppol AE Tax Data Document.

[Fiscenvo](https://github.com/pwn-all/Fiscenvo), the open-source accounting app for UAE businesses, connects to it
as a client through its generic ASP connector, like any other ERP.

```mermaid
flowchart LR
  ERP["Client software<br/>(Fiscenvo, ERPs)"] <-- "/v1 API,<br/>signed webhooks" --> ASP["<b>Fiscenvo ASP</b><br/>API · AS4 · SMP · workers"]
  ASP <-- "Peppol AS4" --> AP["Other access points"]
  ASP <-- "eDelivery AS4" --> PARTNERS["Partners outside Peppol"]
  ASP -- "Tax Data Documents" --> C5["Corner 5: UAE (FTA),<br/>Oman, Slovakia"]
  ASP -- "before the delivery" --> MY["MyInvois, Malaysia"]
  ASP -- "after the delivery" --> SG["IRAS, Singapore"]
  ASP --- DB[("PostgreSQL,<br/>S3-compatible store")]
```

## Countries

`COUNTRY=NO` sets it up for Norway: the specifications, the participant identifiers, the defaults. Each of these settings can
still be changed, and one installation can serve companies of several countries ([settings](docs/CONFIGURATION.md#country)).

| Country | Documents | Beside the exchange |
| ------- | --------- | ------------------- |
| United Arab Emirates | PINT AE | Tax Data Documents to the FTA's corner 5 |
| Oman | PINT OM | Tax Data Documents to corner 5; registration at the national SMP |
| Slovakia | BIS Billing 3.0 | Tax Data Documents to corner 5 |
| Malaysia | PINT MY | validation by MyInvois before the delivery |
| Singapore | PINT SG | submission to IRAS after the delivery |
| Australia, New Zealand | PINT A-NZ | – |
| Japan | PINT JP | – |
| Germany | XRechnung, BIS Billing 3.0 | – |
| Netherlands | NLCIUS, BIS Billing 3.0 | – |
| Austria, Belgium, Denmark, Estonia, Finland, Iceland, Ireland, Latvia, Lithuania, Luxembourg, Norway, Slovenia, Sweden | BIS Billing 3.0 | – |

The connections to the tax authorities are tested against stand-ins written from their public documents, not yet against the
authorities themselves. What the operator has to obtain in each country, and what this release does not do there, is in
[COUNTRIES.md](docs/COUNTRIES.md); what comes next is in [ROADMAP.md](docs/ROADMAP.md).

## Highlights

- **Own AS4 access point and SMP.** The whole Peppol stack is Rust: XML, canonicalisation, the XML-DSig and XML-Enc
  subsets, MIME, SBDH, SML/BDXL, PKI with OCSP and CRL, MLS, TSR and EUSR. Cryptography comes from RustCrypto,
  rustls-webpki and aws-lc. Tested both ways with Oxalis-NG, phoss AP, phase4 and Domibus.
  [ARCHITECTURE.md](docs/ARCHITECTURE.md#own-as4-access-point-and-smp-in-rust)
- **eDelivery partners outside Peppol.** Access points of the European Commission's eDelivery AS4 profile, on an endpoint of
  their own. [Partners](docs/CONFIGURATION.md#edelivery-partners-outside-peppol)
- **PINT AE rules equal to the official ones.** Every fatal rule of 1.0.5 and 1.0.4 runs in Rust; on more than
  23 000 generated documents per release, verdicts and rule ids match the official XSD and Schematron, two deliberate stricter checks aside. Every other
  specification is checked by its official Schematron itself, in the same process and with the verdicts of Saxon-HE.
  [Validation](docs/ARCHITECTURE.md#validation)
- **Errors that a developer can act on.** Each has the path and the line of its element; for PINT AE it says in plain words
  what is wrong and what to write instead, and links the rule's official page. Warnings say what the next release of the
  rules will refuse, and from which day. [What is wrong, and what will be](docs/API.md#what-is-wrong-and-what-will-be)
- **Reports to the tax authorities.** In the UAE a Tax Data Document for every sent document and UAE-originated received
  document (`TDT-006`: `S` submit, `R` resubmit, `W` withdraw on C3 rejection, `F` failed inbound validation; dynamic
  `TDT-011` `D`/`IP`/`INP`; `MLS_TYPE=ALWAYS_SEND`), sent over Peppol to `0242:000773` (configurable); corner 5's receipt
  and MLS confirmation are kept. Oman and Slovakia get theirs the same way, with corrections and cancellations. MyInvois
  (Malaysia) validates before the delivery, IRAS (Singapore) gets each sale after it, for companies that are not exempt.
  [Life cycle](docs/ARCHITECTURE.md#document-life-cycle)
- **Client API with an OpenAPI 3.1 reference.** Scoped keys, idempotent submissions, statuses and events, inbound
  documents, an NDJSON archive export; tests keep the reference equal to the code. A document that failed says why and
  what helps, and its sender sends it again. [API.md](docs/API.md) · [openapi.yaml](docs/openapi.yaml)
- **Signed webhooks.** HMAC-SHA256 with a replay window, retried for a day and a half, with a delivery history.
  [Webhooks](docs/API.md#webhooks)
- **JSON invoices.** Software without a UBL writer sends JSON; the service calculates the totals, writes the UBL (PINT AE,
  BIS Billing 3.0, XRechnung or NLCIUS), and names the JSON field of each error. [JSON-INVOICES.md](docs/JSON-INVOICES.md)
- **Partners and a sandbox.** ERP vendors onboard their customers through a partner API; sandbox companies use the
  same API on a simulated network. [PARTNERS.md](docs/PARTNERS.md) · [SANDBOX.md](docs/SANDBOX.md)
- **Scaling and failover.** API, access point, SMP and workers scale on their own over a leased, fenced job queue in
  PostgreSQL; each document is sent and reported once through crashes and failovers.
  [Scaling](docs/ARCHITECTURE.md#scaling) · [DEPLOYMENT.md](docs/DEPLOYMENT.md)
- **Sealed archive.** Every document, report, receipt and event sealed with XChaCha20-Poly1305 and a rotating key
  ring, kept 7 years by default (`RETENTION_YEARS`; with PINT AE never less, UAE PASR) in PostgreSQL or an S3-compatible store. [Data at rest](docs/ARCHITECTURE.md#data-at-rest)
- **Security testing.** OWASP API Top 10, MITRE ATT&CK, AS4 attacks, injection, fuzzing, slow clients, outages and a
  catalogue of real-world errors, each mapped to its test. [SECURITY-TESTS.md](docs/SECURITY-TESTS.md) ·
  [REAL-WORLD-ERRORS.md](docs/REAL-WORLD-ERRORS.md)
- **Measured throughput.** Median 2 765–3 170 invoices/min end to end (64–65 ms steady-state e2e p50 under 50–80 %
  open-loop load) and 7 591 cryptographically verified inbound AS4 messages/min on one 8-vCPU machine. Under an
  identical 2 vCPU / 2 GiB AP cap, single-instance inbound AS4 reaches 20 155 msg/min at 29.7 MiB peak RAM and 0.26 s
  cold start (2.0×–5.1× faster and 19×–69× lower 5 KB memory than Oxalis-NG, phoss-ap/phase4 and Domibus).
  [BENCHMARK.md](docs/BENCHMARK.md) · [COMPARISON.md](docs/COMPARISON.md)
- **Made to be run by a provider.** Commands instead of SQL: what needs somebody and why, a document by any id that the
  other side quotes, what an outage has left behind sent again. A record and a yearly check of every company served, an
  audit log that shows when somebody has changed it, and a monthly report of the service levels that Peppol and the
  authorities ask for. [OPERATIONS.md](docs/OPERATIONS.md) · [ACCREDITATION.md](docs/ACCREDITATION.md)
- **Operator-ready.** Every setting from the environment, with who issues it; Prometheus metrics, JSON logs, W3C
  tracing; a Kubernetes base. [CONFIGURATION.md](docs/CONFIGURATION.md) · [DEPLOYMENT.md](docs/DEPLOYMENT.md)

## Quick start

You need Docker with Compose v2, `make`, `openssl`, `python3` and `curl`. One command builds the image, starts the
service with PostgreSQL, MinIO and a test FTA corner 5, sends a first invoice end to end and creates a sandbox
company:

```sh
git clone https://github.com/pwn-all/Fiscenvo-ASP.git && cd Fiscenvo-ASP
make quickstart
```

The first run compiles the image (a few minutes). The keys it creates are in `secrets/quickstart.env`. Submit a
sandbox invoice as JSON, then read its status:

```sh
source secrets/quickstart.env

ID=$(curl -s $ASP_API/v1/documents -H "Authorization: Bearer $SANDBOX_KEY" -H 'Idempotency-Key: readme-1' \
  -H 'Content-Type: application/json' --data-binary @crates/asp/tests/json/standard-invoice.json \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')

curl -s $ASP_API/v1/documents/$ID -H "Authorization: Bearer $SANDBOX_KEY"
```

A few seconds later the status is `delivered` and `fta_state` is `accepted`, from the simulated network; nothing
leaves the service. `make down` removes the containers and volumes. For installing published releases on Linux
(container image or static binaries with systemd), see [INSTALL.md](docs/INSTALL.md) and
[RELEASES.md](docs/RELEASES.md): each release's archive also has the Compose file, the Kubernetes manifests and these
documents. [Upgrades](docs/DEPLOYMENT.md#upgrades) are one block to paste. Next: [SANDBOX.md](docs/SANDBOX.md) and
[CONNECTING.md](docs/CONNECTING.md).

## Documentation

The [documentation index](docs/README.md) lists every guide, by category:
[Getting started](docs/README.md#getting-started) ·
[Countries](docs/README.md#countries) ·
[API](docs/README.md#api) ·
[Architecture](docs/README.md#architecture) ·
[Deployment and operations](docs/README.md#deployment-and-operations) ·
[Security](docs/README.md#security) ·
[Performance](docs/README.md#performance) ·
[Compliance](docs/README.md#compliance).

| Command | What it does |
| ------- | ------------ |
| `make cluster` | Starts the scaled services: 2× API, 2× access point, 1× SMP, 3× worker |
| `make test` | Runs every test suite with throw-away PostgreSQL and MinIO containers |
| `make official` | Compares our validation with the official artefacts of every specification (needs Java and `xmllint`; some tests PostgreSQL in `DATABASE_URL_TEST`) |
| `make bench` | Runs the cluster benchmark and the micro-benchmarks |

## Security

Everything is deny-by-default: strict parsers, one accepted algorithm per role, nothing decrypted for an
unauthenticated sender, an SSRF-safe client for every URL someone else chose, documents sealed at rest, secrets only
from the environment, and a production mode that refuses test settings. Each threat and the test that covers it are
in [docs/SECURITY-TESTS.md](docs/SECURITY-TESTS.md); CodeQL, `cargo audit` and `cargo deny` run in CI. The code has
not had an external security audit yet. Report a vulnerability as [SECURITY.md](SECURITY.md) says.

## Licence

[GNU Affero General Public License v3.0 or later](LICENSE): use, modify and self-host it freely; if you offer a
modified version as a network service, publish your changes under the same licence. The code in `third_party/` is under
the MIT licence ([third_party/README.md](third_party/README.md)), and the dependencies in the released programs are under
those in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES). OpenPeppol specifications and validation artefacts are not part of
this repository or its image, because OpenPeppol's terms forbid redistributing them: `migrate` (or `serve`) downloads the
rules that the enabled specifications need into the database, and the tests download theirs.

> [!CAUTION]
> Fiscenvo ASP is provided "as is", without warranty of any kind. It is not an accredited service provider and not
> Peppol-certified; operating one takes the accreditation of the country, in the UAE by the Ministry of Finance. Nothing
> in this repository is legal or tax advice.
