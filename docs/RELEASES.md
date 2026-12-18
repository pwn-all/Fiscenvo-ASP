# Releases

Releases are built and signed by [`.github/workflows/release.yml`](../.github/workflows/release.yml) in
`pwn-all/Fiscenvo-ASP` when a tag `v<version>` is pushed. Both `amd64`/`x86_64` and `arm64`/`aarch64`
artefacts are built natively on GitHub's Linux runners (no QEMU).

## What is published

### Container image

Multi-arch OCI image (`linux/amd64` and `linux/arm64`) on the GitHub Container Registry, built from
[`Dockerfile`](../Dockerfile) (`gcr.io/distroless/cc-debian13:nonroot`, no shell, non-root user, all five
service binaries in `/usr/local/bin/`):

| Tag | Updated for |
| --- | ----------- |
| `ghcr.io/pwn-all/fiscenvo-asp:<version>` (e.g. `0.1.0-beta`) | Every release and pre-release |
| `ghcr.io/pwn-all/fiscenvo-asp:latest` | Highest stable release only (never pre-releases or older patch lines) |

### Linux archives

Static PIE Linux binaries (`statically linked` against musl, no glibc or shared-library dependency, works across
Linux distributions), attached to each GitHub Release:

| File | Content |
| ---- | ------- |
| `fiscenvo-asp-<version>-linux-x86_64.tar.gz` | `x86_64` static binaries (`fiscenvo-asp`, `asp-api`, `asp-ap`, `asp-smp`, `asp-worker`), `deploy/systemd/*.service`, `.env.example`, `INSTALL.txt`, `README.md`, `LICENSE` |
| `fiscenvo-asp-<version>-linux-aarch64.tar.gz` | Same contents for 64-bit ARM (`aarch64`) |
| `SHA256SUMS` | SHA-256 checksums of the release archives |
| `SHA256SUMS.sigstore.json` | Keyless Sigstore signature bundle for `SHA256SUMS` |

## Verifying a release

Verification uses [cosign](https://docs.sigstore.dev/cosign/system_config/installation/) v3 or later and
`sha256sum`. Signatures are keyless: GitHub issues a short-lived OIDC token to the release workflow, Sigstore
issues a certificate bound to `pwn-all/Fiscenvo-ASP` and the release tag, and the signature is recorded in the
public Rekor transparency log. The workflow verifies both signatures with the same commands before publishing.

### Linux archives

Download the archive, `SHA256SUMS` and `SHA256SUMS.sigstore.json` into an empty directory, then:

```sh
V=v0.1.0-beta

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
V=v0.1.0-beta

cosign verify "ghcr.io/pwn-all/fiscenvo-asp:${V#v}" \
  --certificate-identity "https://github.com/pwn-all/Fiscenvo-ASP/.github/workflows/release.yml@refs/tags/$V" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

The command exits 0 and prints the verified signature payload as JSON. Both the multi-arch index and each
platform manifest are signed (`cosign sign --recursive`), and the workflow signs and verifies the immutable
manifest digest before promoting any public tag. To deploy the exact manifest you verified, pin the
`critical.image.docker-manifest-digest` value as `ghcr.io/pwn-all/fiscenvo-asp@sha256:<digest>`.

## Version policy

- Versions follow semantic versioning (`MAJOR.MINOR.PATCH`, with pre-release suffixes such as `0.1.0-beta` or
  `0.1.0-rc.1`).
- `[workspace.package].version` in [`Cargo.toml`](../Cargo.toml) is the single source of truth; every crate
  inherits it via `version.workspace = true`, and every binary prints it on `--version`.
- Release tags are `v<version>` (for example `v0.1.0-beta`). The release workflow refuses to publish if the tag
  does not match `Cargo.toml` or if this file has no matching section under **Release notes**.
- Pre-releases (versions containing `-`) are marked as GitHub Pre-releases and publish only the versioned image
  tag (`:<version>`), never `:latest`.
- Stable releases (no `-`) publish as full GitHub Releases; `:latest` and GitHub's "Latest" release marker advance
  only when the version is at or above the highest existing stable semver tag.
- Schema migrations are additive; run `fiscenvo-asp migrate` before rolling the services to a new release
  ([DEPLOYMENT.md](DEPLOYMENT.md)). When upgrading from a release older than migration 0021, drain workers older
  than migration 0021 before running `migrate` so legacy workers do not record refusals into `jobs.peer_refused`
  after migration 0022 backfills single-transmission refusals into `peer_refusals` (and drain pre-0020 API
  replicas before issuing new operator suspensions or reactivations).
- While on `0.x`, operational defaults and endpoints may still evolve before `1.0.0`; any `/v1` API change is
  recorded in [`openapi.yaml`](openapi.yaml) and the release notes below.

## Release notes

### 0.1.0-beta

First public beta release of Fiscenvo ASP (multi-arch container image and static Linux archives).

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
- The UAE Peppol Authority Specific Requirements (PASR) are not public; operators must review the configuration and
  implementation against the PASR obtained from the MoF.
- Run-time validation uses the built-in Rust PINT AE engine (differential-tested against the official XSD and
  Schematron in CI); sites that also want external Schematron execution at run time can configure `VALIDATOR_URL`.
- The codebase has not undergone an external security audit yet.
