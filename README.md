<div align="center">

<img src="docs/assets/icon.svg" width="88" height="88" alt="Fiscenvo ASP logo">

# Fiscenvo ASP

**UAE e-invoicing Accredited Service Provider software, in Rust: PINT AE validation, Peppol AS4 and SMP, FTA
reporting.**

[![CI](https://github.com/pwn-all/Fiscenvo-ASP/actions/workflows/ci.yml/badge.svg)](https://github.com/pwn-all/Fiscenvo-ASP/actions/workflows/ci.yml)
[![CodeQL](https://img.shields.io/github/actions/workflow/status/pwn-all/Fiscenvo-ASP/security.yml?branch=main&label=CodeQL&logo=github)](https://github.com/pwn-all/Fiscenvo-ASP/actions/workflows/security.yml)
[![Rust](https://img.shields.io/badge/Rust-1.99%2B-orange.svg?logo=rust)](Cargo.toml)
[![PINT AE 1.0.5 (+1.0.4)](https://img.shields.io/badge/PINT%20AE-1.0.5%20%28%2B1.0.4%29-0e7c66.svg)](docs/ARCHITECTURE.md#pint-ae-versions)
[![Peppol AS4](https://img.shields.io/badge/Peppol-AS4%20%C2%B7%20SMP-1f6feb.svg)](docs/ARCHITECTURE.md#own-as4-access-point-and-smp-in-rust)
[![License: AGPL v3](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](LICENSE)

[What it is](#what-it-is) · [Highlights](#highlights) · [Quick start](#quick-start) ·
[Documentation](#documentation) · [Security](#security) · [Licence](#licence)

</div>

---

> [!IMPORTANT]
> **Fiscenvo ASP is not an accredited service provider yet.** The software runs end to end against test peers,
> the official validation artefacts and a simulated network. Production use needs OpenPeppol membership and the
> Service Provider Agreement, Peppol PKI certificates for the access point and the SMP, the SMP's registration in
> the SML, accreditation by the UAE Ministry of Finance, and access to the FTA's corner 5.
> [What is covered and what is not →](docs/ACCREDITATION.md)

## What it is

Fiscenvo ASP is the software of a UAE e-invoicing Accredited Service Provider. Accounting software and ERPs send it
invoices and credit notes through a client API. It validates each one against PINT AE, delivers it over Peppol from
its own AS4 access point, receives documents for its clients through its own SMP, and reports every document to the
Federal Tax Authority (the "fifth corner") as a Peppol AE Tax Data Document.

[Fiscenvo](https://github.com/pwn-all/Fiscenvo), the open-source accounting app for UAE businesses, connects to it
as a client through its generic ASP connector, like any other ERP.

```mermaid
flowchart LR
  C1["Client software<br/>(Fiscenvo, ERPs)"] -- "/v1 API" --> ASP["Fiscenvo ASP<br/>API · AS4 · SMP · workers"]
  ASP -- "signed webhooks" --> C1
  ASP -- "Peppol AS4" --> C3["Receivers' access points"]
  C2["Senders' access points"] -- "Peppol AS4" --> ASP
  ASP -- "Tax Data Documents" --> C5["FTA corner 5"]
  ASP --- DB[("PostgreSQL<br/>S3-compatible store")]
```

Made for the UAE first, it serves other countries too: `COUNTRY=NO` sets it up for Norway, and 22 more have a preset
([docs/COUNTRIES.md](docs/COUNTRIES.md)). It exchanges Peppol BIS Billing 3.0, XRechnung, NLCIUS, and PINT for the EU,
Singapore, Malaysia, Oman, Australia, New Zealand and Japan, each checked by its official rules in the same process
([settings](docs/CONFIGURATION.md#country), [roadmap](docs/ROADMAP.md)). What a country's tax authority wants beside the
exchange comes with it: validation by MyInvois before the delivery in Malaysia, reports to corner 5 in Oman and Slovakia,
the submission to IRAS in Singapore. These are tested against stand-ins, not yet against the authorities. Beside Peppol it
exchanges documents with access points of the European Commission's eDelivery profile
([partners](docs/CONFIGURATION.md#edelivery-partners-outside-peppol)).

## Highlights

- **Own AS4 access point and SMP.** The whole Peppol stack is Rust: XML, canonicalisation, the XML-DSig and XML-Enc
  subsets, MIME, SBDH, SML/BDXL, PKI with OCSP and CRL, MLS, TSR and EUSR. Cryptography comes from RustCrypto,
  rustls-webpki and aws-lc. [ARCHITECTURE.md](docs/ARCHITECTURE.md#own-as4-access-point-and-smp-in-rust)
- **PINT AE rules equal to the official ones.** Every fatal rule of 1.0.5 and 1.0.4 runs in Rust; on more than
  23 000 generated documents per release, verdicts and rule ids match the official XSD and Schematron.
  [Validation](docs/ARCHITECTURE.md#validation)
- **FTA corner-5 reporting.** A Tax Data Document for every sent document and UAE-originated received document
  (`TDT-006`: `S` submit, `R` resubmit, `W` withdraw on C3 rejection, `F` failed inbound validation; dynamic `TDT-011`
  `D`/`IP`/`INP`; `MLS_TYPE=ALWAYS_SEND`), sent over Peppol to `0242:000773` (configurable); corner 5's receipt and
  MLS confirmation are kept. [Life cycle](docs/ARCHITECTURE.md#document-life-cycle)
- **Client API with an OpenAPI 3.1 reference.** Scoped keys, idempotent submissions, statuses and events, inbound
  documents, an NDJSON archive export; tests keep the reference equal to the code. [API.md](docs/API.md) ·
  [openapi.yaml](docs/openapi.yaml)
- **Signed webhooks.** HMAC-SHA256 with a replay window, retried for a day and a half, with a delivery history.
  [Webhooks](docs/API.md#webhooks)
- **JSON invoices.** Software without a UBL writer sends JSON; the service calculates the totals, writes the PINT AE
  UBL, and names the JSON field of each error. [JSON-INVOICES.md](docs/JSON-INVOICES.md)
- **Partners and a sandbox.** ERP vendors onboard their customers through a partner API; sandbox companies use the
  same API on a simulated network. [PARTNERS.md](docs/PARTNERS.md) · [SANDBOX.md](docs/SANDBOX.md)
- **Scaling and failover.** API, access point, SMP and workers scale on their own over a leased, fenced job queue in
  PostgreSQL; each document is sent and reported once through crashes and failovers.
  [Scaling](docs/ARCHITECTURE.md#scaling) · [DEPLOYMENT.md](docs/DEPLOYMENT.md)
- **Sealed archive.** Every document, report, receipt and event sealed with XChaCha20-Poly1305 and a rotating key
  ring, kept at least 7 years (`RETENTION_YEARS`, UAE PASR) in PostgreSQL or an S3-compatible store. [Data at rest](docs/ARCHITECTURE.md#data-at-rest)
- **Security testing.** OWASP API Top 10, MITRE ATT&CK, AS4 attacks, injection, fuzzing, slow clients, outages and a
  catalogue of real-world errors, each mapped to its test. [SECURITY-TESTS.md](docs/SECURITY-TESTS.md) ·
  [REAL-WORLD-ERRORS.md](docs/REAL-WORLD-ERRORS.md)
- **Measured throughput.** Median 2 765–3 170 invoices/min end to end (64–65 ms steady-state e2e p50 under 50–80 %
  open-loop load) and 7 591 cryptographically verified inbound AS4 messages/min on one 8-vCPU machine. Under an
  identical 2 vCPU / 2 GiB AP cap, single-instance inbound AS4 reaches 20 155 msg/min at 29.7 MiB peak RAM and 0.26 s
  cold start (2.0×–5.1× faster and 19×–69× lower 5 KB memory than Oxalis-NG, phoss-ap/phase4 and Domibus).
  [BENCHMARK.md](docs/BENCHMARK.md) · [COMPARISON.md](docs/COMPARISON.md)
- **Operator-ready.** Every setting from the environment, with who issues it; Prometheus metrics, JSON logs, W3C
  tracing; a Kubernetes base. [CONFIGURATION.md](docs/CONFIGURATION.md) · [OPERATIONS.md](docs/OPERATIONS.md)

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
[RELEASES.md](docs/RELEASES.md). Next: [SANDBOX.md](docs/SANDBOX.md) and
[CONNECTING.md](docs/CONNECTING.md).

## Documentation

The [documentation index](docs/README.md) lists every guide, by category:
[Getting started](docs/README.md#getting-started) ·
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
| `make official` | Validates against the official OpenPeppol artefacts (needs Java) |
| `make bench` | Runs the cluster benchmark and the micro-benchmarks |

## Security

Everything is deny-by-default: strict parsers, one accepted algorithm per role, nothing decrypted for an
unauthenticated sender, an SSRF-safe client for every URL someone else chose, documents sealed at rest, secrets only
from the environment, and a production mode that refuses test settings. Each threat and the test that covers it are
in [docs/SECURITY-TESTS.md](docs/SECURITY-TESTS.md); CodeQL, `cargo audit` and `cargo deny` run in CI. The code has
not had an external security audit yet. Report a vulnerability as [SECURITY.md](SECURITY.md) says.

## Licence

[GNU Affero General Public License v3.0 or later](LICENSE): use, modify and self-host it freely; if you offer a
modified version as a network service, publish your changes under the same licence. OpenPeppol specifications and
validation artefacts are not part of this repository: they are downloaded at build or test time, because
OpenPeppol's terms forbid redistributing them.

> [!CAUTION]
> Fiscenvo ASP is provided "as is", without warranty of any kind. It is not an Accredited Service Provider and not
> Peppol-certified; operating an ASP in the UAE requires accreditation by the Ministry of Finance. Nothing in this
> repository is legal or tax advice.
