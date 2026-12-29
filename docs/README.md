# Fiscenvo ASP documentation

Every guide, by category, with one line on what it covers. The [README](../README.md) has the overview and the
quick start; the API reference is [openapi.yaml](openapi.yaml).

- [Getting started](#getting-started)
- [Countries](#countries)
- [API](#api)
- [Architecture](#architecture)
- [Deployment and operations](#deployment-and-operations)
- [Security](#security)
- [Performance](#performance)
- [Compliance](#compliance)

## Getting started

| Guide | What it covers |
| ----- | -------------- |
| [CONNECTING.md](CONNECTING.md) | Connecting client software step by step: account and key, participant, webhooks, sending, follow-up, receiving, archive, limits |
| [SANDBOX.md](SANDBOX.md) | A sandbox company from zero to a first invoice in five minutes, test triggers, simulated inbound documents, what differs from production |

## Countries

| Guide | What it covers |
| ----- | -------------- |
| [COUNTRIES.md](COUNTRIES.md) | The 23 countries of `COUNTRY`: specifications, participant identifiers, what the operator has to obtain, what this release does not do |
| [ROADMAP.md](ROADMAP.md) | Each country's duties and dates, what is built and what blocks the rest, eDelivery networks, national platforms, sources |

## API

| Guide | What it covers |
| ----- | -------------- |
| [API.md](API.md) | How the client API `/v1` works: a generated client, keys and scopes, a document's life, what Malaysia, Singapore, Oman and Slovakia add, retrying safely, receiving, participants, archive, errors and limits |
| [openapi.yaml](openapi.yaml) | The OpenAPI 3.1 reference of the client, partner and sandbox API and every webhook; served at `GET /v1/openapi.json` |
| [JSON-INVOICES.md](JSON-INVOICES.md) | Invoices and credit notes as JSON, of PINT AE, BIS Billing 3.0, XRechnung and NLCIUS: every field ([schema](json-document.schema.json)), how the totals are calculated, examples, errors |
| [PARTNERS.md](PARTNERS.md) | The partner API `/v1/partner` for ERP and accounting vendors: onboarding, keys, participants and verification, going live |
| [Webhooks](API.md#webhooks) | Signed webhook deliveries, retries, the delivery history and signature verification in Python and Node.js |

## Architecture

| Guide | What it covers |
| ----- | -------------- |
| [ARCHITECTURE.md](ARCHITECTURE.md) | Specifications implemented, the Rust AS4 and SMP stack and its security reasoning, PINT AE versions, validation, document life cycle with each tax authority's step, scaling, open questions |

## Deployment and operations

| Guide | What it covers |
| ----- | -------------- |
| [INSTALL.md](INSTALL.md) | Installing published releases on Linux: GHCR container image, static binaries, PostgreSQL setup, systemd units |
| [RELEASES.md](RELEASES.md) | Published images and Linux archives, what is inside them, verifying signatures (`cosign`) and build provenance (`gh`), version policy, release notes |
| [DEPLOYMENT.md](DEPLOYMENT.md) | The services and how each scales, upgrades and the way back, the limits that Peppol asks for and the memory they take, docker compose profiles, Kubernetes, KEDA, PgBouncer, the database, CI checks |
| [OPERATIONS.md](OPERATIONS.md) | The runbook: the operator's commands, first start, participant verification and removal, the register of end users, Peppol onboarding, certificate and key rotation, backups, retention, the audit log, monitoring, the service levels of a month, incidents |
| [TESTBED.md](TESTBED.md) | Passing the Peppol Testbed: certificate, settings, each test case with its command and its evidence, the reporting and MLS suites, large files, what only the Testbed sees |
| [CONFIGURATION.md](CONFIGURATION.md) | Every environment variable: meaning, format, who issues it (OpenPeppol, the tax authorities) and how to verify it; the countries and the eDelivery partner file |

## Security

| Guide | What it covers |
| ----- | -------------- |
| [SECURITY-TESTS.md](SECURITY-TESTS.md) | Every security test suite, and each threat with its defence and test: OWASP API Top 10, MITRE ATT&CK, integrity under faults, outages, fuzzing |
| [REAL-WORLD-ERRORS.md](REAL-WORLD-ERRORS.md) | Mistakes and failures seen in practice (ERP exports, other access points, SMP answers, PINT AE) with the expected behaviour and tests |
| [SECURITY.md](../SECURITY.md) | How to report a vulnerability, which versions get fixes |

## Performance

| Guide | What it covers |
| ----- | -------------- |
| [BENCHMARK.md](BENCHMARK.md) | Methodology and results: end to end throughput and latency, inbound AS4, micro-benchmarks, memory, faults, separate hosts |
| [COMPARISON.md](COMPARISON.md) | Head-to-head Peppol AS4 v2.0.3 benchmark against Oxalis-NG, phase4 (`phoss-ap`) and Domibus under identical 2 vCPU / 2 GiB caps: throughput, latency, RAM/OOM limits, cold start and `SIGKILL` recovery |

## Compliance

| Guide | What it covers |
| ----- | -------------- |
| [ACCREDITATION.md](ACCREDITATION.md) | United Arab Emirates: the MoF requirements for ASPs mapped to what this code provides and what the operator must do, with sources |
| [LICENSE](../LICENSE) | The GNU Affero General Public License v3.0 or later, the licence of this repository (`third_party/`: MIT) |
| [THIRD-PARTY-LICENSES](../THIRD-PARTY-LICENSES) | The licences of every crate and library in the released programs |
