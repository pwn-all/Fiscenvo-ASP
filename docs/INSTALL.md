# Installing Fiscenvo ASP on Linux

Two ways to run Fiscenvo ASP on Linux: with containers (Docker / Compose / Kubernetes) or directly from the
static Linux binary archive with systemd.

## With Docker or Compose

- **Try it locally on a simulated network:** follow the [Quick start](../README.md#quick-start) (`make quickstart`).
- **Run the published image (`ghcr.io/pwn-all/fiscenvo-asp:<version>`, `linux/amd64` and `linux/arm64`):** verify
  the image signature first ([RELEASES.md](RELEASES.md#verifying-a-release)), then see
  [DEPLOYMENT.md](DEPLOYMENT.md) for the `cluster` and `prod` Compose profiles and the Kubernetes base. The Compose file and the
  manifests are in the [Linux archive](RELEASES.md#the-files-of-a-release) of the same release.

```sh
docker pull ghcr.io/pwn-all/fiscenvo-asp:2.2.1
docker run --rm ghcr.io/pwn-all/fiscenvo-asp:2.2.1 --version
```

## Without containers (Linux binaries and systemd)

The Linux archives contain static PIE binaries (`x86_64` and `aarch64`, built against musl with no glibc
requirement). You need PostgreSQL 16+ (every change is tested on 16 and 18), an S3-compatible store (or `BLOB_STORE=db`),
and a TLS terminator in front of the public listeners ([OPERATIONS.md](OPERATIONS.md#components)).

### 1. Download and verify

Download the archive for your architecture (`x86_64` or `aarch64`), `SHA256SUMS` and `SHA256SUMS.sigstore.json`
from the [GitHub release](https://github.com/pwn-all/Fiscenvo-ASP/releases), then verify both the signature and
the checksum ([RELEASES.md](RELEASES.md#verifying-a-release)):

```sh
V=v2.2.1
ARCH=x86_64   # or aarch64
BASE="https://github.com/pwn-all/Fiscenvo-ASP/releases/download/$V"

curl -fsSLO "$BASE/fiscenvo-asp-${V#v}-linux-$ARCH.tar.gz"
curl -fsSLO "$BASE/SHA256SUMS"
curl -fsSLO "$BASE/SHA256SUMS.sigstore.json"

cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/pwn-all/Fiscenvo-ASP/.github/workflows/release.yml@refs/tags/$V" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com

sha256sum -c SHA256SUMS --ignore-missing
```

### 2. Unpack and install the binaries

```sh
tar -xzf "fiscenvo-asp-${V#v}-linux-$ARCH.tar.gz"
cd "fiscenvo-asp-${V#v}-linux-$ARCH"
sudo install -m 0755 fiscenvo-asp asp-api asp-ap asp-smp asp-worker /usr/local/bin/
fiscenvo-asp --version
```

### 3. Create system user(s) and directories

**All-in-one (single host):**

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin fiscenvo-asp
sudo install -d -o root -g fiscenvo-asp -m 0750 /etc/fiscenvo-asp /etc/fiscenvo-asp/secrets
```

**Scaled services (isolated users and per-service secrets, as in [DEPLOYMENT.md](DEPLOYMENT.md)):**

```sh
sudo install -d -o root -g root -m 0755 /etc/fiscenvo-asp
for u in asp-api asp-ap asp-smp asp-worker asp-cli; do   # asp-cli: the operator's commands
  sudo useradd --system --no-create-home --shell /usr/sbin/nologin "$u"
  sudo install -d -o root -g "$u" -m 0750 "/etc/fiscenvo-asp/secrets/${u#asp-}"
done
```

### 4. Set up PostgreSQL

Create a dedicated role and database on PostgreSQL 16+:

```sh
sudo -u postgres psql -v ON_ERROR_STOP=1 <<'SQL'
CREATE ROLE asp LOGIN PASSWORD 'CHANGE_ME';
CREATE DATABASE asp OWNER asp;
SQL
```

### 5. Generate secrets and configure environment files

Generate random 32-byte base64 values for `ARCHIVE_KEYS` (prefix with `k1:`) and `API_KEY_PEPPER`:

```sh
echo "ARCHIVE_KEYS=k1:$(fiscenvo-asp keygen)"
echo "API_KEY_PEPPER=$(fiscenvo-asp keygen)"
```

Every variable is documented in [CONFIGURATION.md](CONFIGURATION.md). For a local test-stage installation without
Peppol PKI certificates yet, you can generate self-signed test certificates with `openssl` (or `scripts/dev-setup.sh`
from a source checkout).

**All-in-one:** copy `.env.example` to `/etc/fiscenvo-asp/asp.env` (`root:fiscenvo-asp`, mode `0640`), set
`DATABASE_URL`, `ARCHIVE_KEYS`, `API_KEY_PEPPER`, `PEPPOL_STAGE`, outside the UAE `COUNTRY`
([CONFIGURATION.md](CONFIGURATION.md#country)), certificate paths under `/etc/fiscenvo-asp/secrets/`,
and storage (`BLOB_STORE=db` or S3 settings). Write nothing behind a value, no comment either: systemd takes it as part of the value.
Place private keys in `/etc/fiscenvo-asp/secrets/` owned by
`root:fiscenvo-asp` mode `0440` (production refuses world-readable private keys):

```sh
sudo install -o root -g fiscenvo-asp -m 0640 .env.example /etc/fiscenvo-asp/asp.env
```

**Scaled services:** keep `/etc/fiscenvo-asp/asp.env` strictly **non-secret** (`root:root`, mode `0644`: stage, country, URLs,
timeouts, trust root paths), and put each service's secrets in its own mode `0600` file owned by its dedicated user
(`/etc/fiscenvo-asp/api.env`, `ap.env`, `smp.env`, `worker.env`, and `cli.env` for the operator's commands), with private keys only
in that service's own `/etc/fiscenvo-asp/secrets/<service>/` directory (mode `0440`, `root:<user>`), matching the per-service table in
[DEPLOYMENT.md](DEPLOYMENT.md#docker-compose-the-prod-profile):

```sh
sudo install -o root -g root -m 0644 /dev/null /etc/fiscenvo-asp/asp.env
for s in api ap smp worker cli; do
  sudo install -o "asp-$s" -g "asp-$s" -m 0600 /dev/null "/etc/fiscenvo-asp/$s.env"
done
```

For example, `asp-smp` receives only `DATABASE_URL`, `SMP_ADDR`, and its own `smp.key` (readable only by `asp-smp`), never
`ARCHIVE_KEYS`, `API_KEY_PEPPER`, S3 credentials, or `ap.key`. Each scaled systemd unit sets its own default
`OPS_ADDR` (`127.0.0.1:9091` for `asp-api`, `9092` for `asp-ap`, `9093` for `asp-smp`, and `9094` for `asp-worker`) so
all four can run on one host without port collisions; remove `OPS_ADDR` from the shared `asp.env` (note `.env.example`
sets it for the all-in-one unit) and override it per service in `<service>.env` if needed.

### 6. Run database migrations

Run `migrate` through `systemd-run` so systemd parses `EnvironmentFile=` literally (`&` in PostgreSQL query strings
and `$` in secrets are never interpreted by a shell):

```sh
# All-in-one:
sudo systemd-run --pipe --wait --collect \
  -p User=fiscenvo-asp -p Group=fiscenvo-asp \
  -p EnvironmentFile=/etc/fiscenvo-asp/asp.env \
  /usr/local/bin/fiscenvo-asp migrate
```

For `DATABASE_PGBOUNCER=on` in `asp.env` or scaled deployments, pass a root-only `/etc/fiscenvo-asp/migrate.env`
(mode `0600`) with the direct `DATABASE_URL`, `DATABASE_PGBOUNCER=off`, and S3 credentials if `BLOB_STORE=s3`.
`migrate` also reads `PEPPOL_AP_CERT_PATH` (the public access point certificate, not its private key) to validate
configuration; in scaled deployments ensure `PEPPOL_AP_CERT_PATH` points to a copy readable by `asp-worker` (for
example `/etc/fiscenvo-asp/secrets/worker/ap.pem` in `migrate.env`, or a shared public certificate path):

```sh
# All-in-one with PgBouncer:
sudo systemd-run --pipe --wait --collect \
  -p User=fiscenvo-asp -p Group=fiscenvo-asp \
  -p EnvironmentFile=/etc/fiscenvo-asp/asp.env \
  -p EnvironmentFile=/etc/fiscenvo-asp/migrate.env \
  /usr/local/bin/fiscenvo-asp migrate

# Scaled services:
sudo systemd-run --pipe --wait --collect \
  -p User=asp-worker -p Group=asp-worker \
  -p EnvironmentFile=/etc/fiscenvo-asp/asp.env \
  -p EnvironmentFile=/etc/fiscenvo-asp/migrate.env \
  /usr/local/bin/fiscenvo-asp migrate
```

`migrate` validates the configuration, applies the database schema, stores the validation rules of the specifications
other than PINT AE (from `repo1.maven.org`; without internet access:
[`rules-import`](CONFIGURATION.md#country)), creates initial monthly partitions, and ensures the object-store bucket
when `BLOB_STORE=s3`. It ends with the number of the schema and how many migrations it has applied. (`--collect` forgets the run
also when it has failed: it would stay in `systemctl --failed` otherwise.)

### 7. Install and start systemd units

**All-in-one (single host):**

```sh
sudo install -m 0644 deploy/systemd/fiscenvo-asp.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now fiscenvo-asp.service
```

**Scaled services (separate processes, as in [DEPLOYMENT.md](DEPLOYMENT.md)):**

```sh
sudo install -m 0644 \
  deploy/systemd/asp-api.service \
  deploy/systemd/asp-ap.service \
  deploy/systemd/asp-smp.service \
  deploy/systemd/asp-worker.service \
  /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now asp-api asp-ap asp-smp asp-worker
```

### 8. Verify health and next steps

```sh
# All-in-one:
curl -s http://127.0.0.1:9090/healthz   # ok
curl -s http://127.0.0.1:9090/readyz    # ready
curl -s http://127.0.0.1:8080/healthz   # ok (client API)
journalctl -u fiscenvo-asp -n 20 --no-pager

# Scaled services (ops listeners on 9091..9094 by default):
for p in 9091 9092 9093 9094; do curl -s "http://127.0.0.1:$p/readyz"; echo " (:$p)"; done
```

Next ([how to run the operator's commands](OPERATIONS.md#operator-commands)):

1. Put a TLS terminator in front of the public listeners ([OPERATIONS.md](OPERATIONS.md#components)). The host must not have its own
   public name on `127.0.1.1` in `/etc/hosts`, where cloud images write it: the service sends to no private address, not even to
   itself, so messages between your own clients would fail.
2. Where you run an SMP, make the SML know it, once: `sml-smp-register <its public IP>`, then `sml-address-register` for your own
   address ([OPERATIONS.md](OPERATIONS.md#sml-management)). A participant that is verified before that ends `failed`.
3. Create your first client account and its API key ([OPERATIONS.md](OPERATIONS.md#first-start)).

Later: [upgrades](DEPLOYMENT.md#upgrades), and the way back.
