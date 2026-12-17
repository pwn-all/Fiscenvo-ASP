# Benchmark

Throughput, latency, resources and fault behaviour of Fiscenvo ASP on three setups, with the commands to reproduce.

* [Methodology](#methodology): [one machine](#machine-and-software), [what is measured](#what-is-measured),
  [simulated hosts](#simulated-hosts), [separate servers](#separate-servers), [reproduce](#reproduce)
* [Results](#results): [summary](#summary), [end to end](#end-to-end), [latency per stage](#latency-per-stage),
  [inbound AS4](#inbound-as4), [micro-benchmarks](#micro-benchmarks-one-core-criterion-median),
  [limits and the queue](#limits-and-the-queue-in-postgresql), [memory](#memory-per-service),
  [quick start](#quick-start), [under faults](#under-faults), [several hosts](#several-hosts-simulated),
  [KEDA](#autoscaling-with-keda-kind), [real hosts](#real-hosts)
* [Test coverage](#test-coverage)

## Methodology

### Machine and software

One machine: every service, the database, the object store, the fake corner 5 and the load generator.

| | |
| - | - |
| Date | 16 December 2026 |
| Hardware | 8 vCPU AMD EPYC 9355P (virtual machine, 1 thread per core, some CPU steal), 31 GiB RAM, local SSD |
| OS and runtime | Linux 7.0.0, Docker 29.1.3, Compose 2.40.3 |
| Build | release profile, Rust 1.100, the distroless image of this repository |
| Services | compose profile `cluster`: 2× `asp-api`, 2× `asp-ap`, 1× `asp-smp`, 1–3× `asp-worker`, the fake corner 5 |
| CPU and memory limits | none; second series: 0.5 CPU per worker (`WORKER_CPUS=0.5`) |
| Database | PostgreSQL 17 (alpine image), default settings except `max_connections=400`, `synchronous_commit` on |
| Object store | MinIO (Chainguard image), one node, same disk; documents stored sealed |
| Data set | the 5 KB PINT AE invoice `crates/asp/tests/fixtures/invoice.xml`, a fresh UUID and number each; 1 000 invoices per run |
| Concurrency | 32 submissions at a time, through both API replicas |
| Duration | until every invoice is done; the queue empty before each run |
| Fake corner 5 | answers at once; 16 MLS confirmations in flight, retried with backoff when an AP replica sheds load |
| Tool | `asp-load` on the same machine, webhook receiver included |
| Other load | other workloads on about 3 of the 8 cores; the machine 79–92 % busy during the runs |

### What is measured

| Measure | Definition |
| ------- | ---------- |
| Done | delivered **and** accepted by the FTA, as reported to the seller by signed webhooks |
| Delivered | validated; sent over AS4 (signed, compressed, encrypted) to the buyer's access point (one of the two `asp-ap` replicas, both clients being on this ASP); verified, decrypted, validated and stored there; the buyer notified by webhook and acknowledged it; MLS `AP` back over AS4 |
| Accepted by the FTA | Tax Data Document built, sent over AS4 to corner 5 and receipted; corner 5's MLS confirmation back over AS4 |
| Work per invoice | 6 AS4 transmissions (the invoice, 2 Tax Data Documents, the MLS, 2 corner-5 confirmations), about 12 signed webhooks and as many jobs; the buyer's side reports its own Tax Data Document in the same run |
| Throughput (docs/min) | invoices done ÷ time from the first submission to the last completion |
| Stage latency | each service's Prometheus histograms (`/metrics` on the ops listeners), read before and after the run, quantiles interpolated inside the buckets like `histogram_quantile`: validation; AS4 build (sign, compress, encrypt); AS4 send (build + HTTP + receipt verification); AS4 receive (verify, decrypt); job durations per kind |
| Inbound AS4 | 2 000 messages signed and encrypted by a test access point (built before the clock starts), posted to the two `asp-ap` replicas, 32 at a time; counted when the signed receipt comes back (verified, decrypted, validated, stored with its events, jobs and webhook in one transaction) |
| Micro-benchmarks | `cargo bench -p peppol`, criterion, one core: XML parsing, exclusive C14N, AS4 build and receive, signed receipts, SMP sign and verify; 5 KB and 1 MB invoices |
| Limits and queue | `cluster::limits_and_claims_throughput` (an ignored test): rate-limit decisions, quota slots and job claims per second |
| Memory | `docker stats` right after the run |
| Under faults | the suites `chaos_nodes`, `user_cases_faults`, `chaos` and `revocation`, debug builds |

### Simulated hosts

| | |
| - | - |
| Date | 16 December 2026 |
| Machine | the one machine above; load average 16–33 on 8 cores during the run |
| Host | one container running every service in one process (`fiscenvo-asp serve`: client API, AS4 endpoint, SMP, worker, leader election); **1 CPU**, 1 GiB; a network of its own plus a shared "WAN" network |
| Database host | PostgreSQL 17, 2 CPUs, documents stored in the database; the fake corner 5 on the same WAN |
| Network delay | `tc netem` on every packet each container sends: **1 ms** (round trip host ↔ database 2 ms, neighbouring availability zones); second series **5 ms** (10 ms, different regions or a remote managed database) |
| Routing | AS4 to the network alias `ap`, held by every host, so invoices travel between hosts; submissions spread over the hosts' APIs |
| Data set | 1 000 invoices per run, measured end to end as for one machine |
| Concurrency | 32 |
| Tool | `scripts/bench-hosts.sh` (`make bench-hosts`), `asp-load` |

### Separate servers

Three cloud virtual machines (shared hosts, capped resources); the client is the one machine above.

| Host | Machine | Services (CPU quota / memory limit) | CPU quota in all | Round trip to A / B / C / client |
| ---- | ------- | ----------------------------------- | ---------------: | -------------------------------- |
| A (database host) | 8 vCPU, 31 GiB, Debian 13 | PostgreSQL 17 0.6 / 3 GiB; MinIO 0.25 / 1 GiB; receiving `asp-ap` 0.25 / 512 MiB; `asp-worker` 0.25 / 1 GiB; tunnels 0.55 | 1.9 | – / 117 / 208 / 209 ms |
| B (application host) | 8 vCPU, 31 GiB, Debian 13 | `asp-api` 0.8 / 1 GiB; sending `asp-ap` 0.6 / 1 GiB; `asp-smp` 0.1 / 256 MiB; `asp-worker` 0.8 / 1 GiB; fake corner 5 0.3 / 512 MiB; tunnels 0.7 | 3.3 | 117 / – / 92 / 85 ms |
| C (outbound only, inbound firewalled) | 2 vCPU, 7 GiB, Ubuntu 26.04 | `asp-worker` 0.7 / 1 GiB; tunnels 0.3 | 1 | 208 / 92 / – / 4 ms |
| client | the one machine above | `asp-load` and its webhook receiver | – | 209 / 85 / 4 / – |

| | |
| - | - |
| Date | 16 December 2026 |
| Build | release binaries built in `rust:1-slim-trixie` (glibc 2.38 or newer); MinIO's static binary |
| Processes | transient systemd units of an unprivileged user; read-only system, private `/tmp`; 2 runtime threads per service (`TOKIO_WORKER_THREADS=2`) |
| Between hosts | every service listens on 127.0.0.1; `asp-link` (`crates/asp-link`) carries connections between hosts: mutual TLS 1.3, certificates from a test CA, tunnel ends accepting only the hosts' and the client's addresses; +2–3 ms per round trip (a query from host B: 118–120 ms; ICMP: 116 ms); a service on the same host reached directly |
| Routing | both clients' participants resolve to the receiving access point on A; corner 5 confirms to the sending access point on B; webhooks go to the client; each invoice crosses hosts several times (API on B → database and object store on A; AS4 from the workers to A; Tax Data Documents to corner 5 on B; MLS; webhooks) |
| Data set | 600 invoices per run (fault runs: 300), measured end to end as for one machine |
| Concurrency | 16 submissions, each under its own Idempotency-Key and retried under it |
| Resources measured | CPU of every unit (systemd accounting) and of every host |
| Checks after each run | once the retries settle: every invoice delivered and FTA-accepted; one inbound copy each; no lifecycle event twice; one transmission per invoice and per Tax Data Document; one Tax Data Document per document and direction, received by corner 5 once (by SBDH instance id); no dead jobs |
| Fault runs | the fault starts 20 s into the run and lasts 30 s (the slow link 60 s), then everything starts again; the run ends when every invoice is done and the retries settle; corner 5 (standing in for the FTA) is never killed; catch-up = end of the fault → last invoice done |
| Tool | `scripts/hosts/asp-hosts.sh`; hosts and roles from an environment file (`scripts/hosts/hosts.env.example`) |

### Reproduce

One machine:

```sh
INBOUND=2000 OUT=results.jsonl scripts/bench-cluster.sh               # COUNT=1000 CONCURRENCY=32 WORKERS="1 2 3"
WORKER_CPUS=0.5 INBOUND=2000 OUT=limited.jsonl scripts/bench-cluster.sh
python3 scripts/bench-report.py results.jsonl
cargo bench -p peppol -j 3                   # micro-benchmarks
DATABASE_URL_TEST=postgres://…/asp_test_x cargo test -p fiscenvo-asp --release --test cluster -- --ignored --nocapture limits_and_claims_throughput
scripts/chaos.sh                             # the fault suites with real PostgreSQL and MinIO containers
make keda-kind                               # KEDA on a local kind cluster
```

`scripts/bench-cluster.sh`: builds the image; starts compose project `asp-bench`; creates the clients and
participants; runs each worker count in turn (scaling up without restarting the rest, the queue empty in between),
then the inbound test; removes its containers and volumes.

Simulated hosts: `make bench-hosts`. The same script on real servers (remote Docker daemons, host networking, no
injected latency): `DOCKER_HOSTS="ssh://root@h1 ssh://root@h2 ssh://root@h3" HOST_ADDRS="…" DB_DOCKER=ssh://root@db
DB_ADDR=… LOAD_ADDR=… scripts/bench-hosts.sh`.

Separate servers:

```sh
scripts/hosts/asp-hosts.sh snapshot before && scripts/hosts/asp-hosts.sh setup
scripts/hosts/asp-hosts.sh up && scripts/hosts/asp-hosts.sh init
scripts/hosts/asp-hosts.sh bench                  # workers on 1, 2, 3 hosts (COUNT=600 CONCURRENCY=16)
scripts/hosts/asp-hosts.sh drain                  # the worker tier alone
FAULT_COUNT=300 scripts/hosts/asp-hosts.sh faults # every fault scenario in turn
python3 scripts/hosts/report.py scripts/hosts/run/bench.jsonl scripts/hosts/run/drain.jsonl scripts/hosts/run/faults.jsonl
scripts/hosts/asp-hosts.sh cleanup && scripts/hosts/asp-hosts.sh snapshot after && scripts/hosts/asp-hosts.sh compare
```

## Results

### Summary

| Result | Value | Setup |
| ------ | ----- | ----- |
| End to end | 2 000–2 400 invoices/min (120 000–140 000/hour), machine 84–92 % busy | one machine |
| Submissions (2 API replicas, 32 clients, both PINT AE versions validated) | 5 900–18 400/min, p50 96–299 ms | one machine |
| 1 000 invoices submitted in | 4–10 s; end-to-end p50 ≈ half the run | one machine |
| Worker scaling at 0.5 CPU each | 2nd worker +26 %, 3rd +6 %; machine then 92 % busy | one machine |
| Inbound AS4 | 6 565 messages/min (about 3 000 per AP replica) | one machine |
| One invoice on an idle stack | 0.24 s end to end | quick start |
| Hosts 1 → 2 → 3 (1 CPU each, 1 ms delay) | 1 026 → 1 499 → 1 902 invoices/min (×1.85) | simulated hosts |
| Separate servers, database 117 ms away | 210 invoices/min on about one core | real hosts |
| Faults on separate servers (8 scenarios) | 2 400/2 400 done; lost 0, duplicated 0; catch-up 37–70 s | real hosts |

### End to end

One machine, 16 December 2026. All 1 000 invoices of every run done; no submission failed.

Every service unrestricted:

| Workers (CPU each) | Invoices | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | Machine CPU busy |
| -----------------: | -------: | --------------------: | ------: | ------: | ------: | ----------------: | ---------------: | ---------------: |
| 1 (unlimited) | 1000/1000 | 2364 | ×1.00 | 23.2 s | 24.7 s | 12669 | 136 ms / 279 ms | 84 % |
| 2 (unlimited) | 1000/1000 | 1973 | ×0.83 | 27.8 s | 29.5 s | 9264 | 203 ms / 425 ms | 91 % |
| 3 (unlimited) | 1000/1000 | 2277 | ×0.96 | 22.6 s | 25.4 s | 7591 | 235 ms / 490 ms | 89 % |

Bound by the machine's CPU: one unrestricted worker already uses what the other tiers and workloads leave.

Each worker limited to half a CPU (`WORKER_CPUS=0.5`):

| Workers (CPU each) | Invoices | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | Machine CPU busy |
| -----------------: | -------: | --------------------: | ------: | ------: | ------: | ----------------: | ---------------: | ---------------: |
| 1 (0.5) | 1000/1000 | 1472 | ×1.00 | 38.7 s | 39.7 s | 18435 | 96 ms / 203 ms | 79 % |
| 2 (0.5) | 1000/1000 | 1854 | ×1.26 | 27.9 s | 31.3 s | 6682 | 248 ms / 653 ms | 92 % |
| 3 (0.5) | 1000/1000 | 1971 | ×1.34 | 26.1 s | 29.4 s | 5875 | 299 ms / 706 ms | 91 % |

Bound by the worker tier until the machine saturates (92 %).

### Latency per stage

One machine, unrestricted runs, 16 December 2026; p50 / p95 / p99.

| Stage | Count | 1 worker | 2 workers | 3 workers |
| ----- | ----: | -------: | --------: | --------: |
| validate (PINT AE, both versions) | 2000 | 1 / 4 / 8 ms | 1 / 5 / 9 ms | 1 / 4 / 8 ms |
| AS4 build: sign, compress, encrypt | 4000 | 6 / 23 / 38 ms | 8 / 24 / 41 ms | 5 / 21 / 25 ms |
| AS4 send: build + HTTP + receipt verified | 4000 | 38 / 174 / 237 ms | 80 / 453 / 630 ms | 75 / 788 / 962 ms |
| AS4 receive: verify, decrypt (receiving AP) | 4000 | 5 / 20 / 25 ms | 8 / 24 / 40 ms | 6 / 22 / 25 ms |
| job: send an invoice | 1000 | 179 / 382 / 487 ms | 442 / 929 / 986 ms | 720 / 986 / 1944 ms |
| job: report a TDD to corner 5 | 2000 | 154 / 244 / 384 ms | 239 / 479 / 565 ms | 267 / 486 / 756 ms |
| job: send an MLS | 1000 | 40 / 91 / 190 ms | 79 / 237 / 419 ms | 167 / 404 / 488 ms |
| job: deliver a webhook | 11546 / 11988 / 12000 | 6 / 22 / 40 ms | 13 / 44 / 71 ms | 16 / 49 / 90 ms |

Sends slow down as workers are added: they contend for the same two AP replicas and corner 5 on one machine.

### Inbound AS4

One machine, 16 December 2026: 2 000 messages to 2 AP replicas, 32 at a time.

| Workers | Messages | Messages/min | p50 | p95 | p99 | Failures |
| ------- | -------: | -----------: | --: | --: | --: | -------: |
| unrestricted | 2000/2000 | **6565** | 289 ms | 451 ms | 495 ms | 0 |
| 0.5 CPU each | 2000/2000 | 5930 | 324 ms | 496 ms | 641 ms | 0 |

About 3 000 messages/min per AP replica, each validated against both PINT AE versions and stored before the receipt.

### Micro-benchmarks (one core, criterion, median)

`cargo bench -p peppol`, 16 December 2026, on the shared machine (up to about 20 % slower than on an idle core).

| Operation | 5 KB invoice | 1 MB invoice |
| --------- | -----------: | -----------: |
| XML parse (strict parser) | 30 µs (164 MiB/s) | 6.7 ms (148 MiB/s) |
| Exclusive C14N of the document | 51 µs (96 MiB/s) | 11.2 ms (89 MiB/s) |
| AS4 build: SBDH, sign (RSA-2048), gzip, encrypt (AES-128-GCM, RSA-OAEP) | 2.0 ms | 3.3 ms |
| AS4 receive: verify, decrypt, decompress | 2.1 ms | 1.9 ms |
| Signed AS4 receipt | 1.6 ms | – |
| SMP: sign service metadata | 2.5 ms | – |
| SMP: verify signed service metadata | 122 µs | – |

Bound by RSA-2048 (about 1.5 ms per signature or decryption); the 1 MB invoice repeats one line and compresses well.

### Limits and the queue in PostgreSQL

`cluster::limits_and_claims_throughput`, 16 December 2026: release build, 32 concurrent tasks, the test database
on the one machine.

| Operation | Per second |
| --------- | ---------: |
| Rate-limit decisions, 1 000 keys | 28 900 |
| Rate-limit decisions, one hot key | 22 300 |
| Concurrency slot acquire + release, 100 keys | 9 700 |
| Job claims of 16 with 5 000 jobs of one client queued (one claimer) | 172 (2 750 jobs/s) |

Two orders of magnitude above the end-to-end need (ARCHITECTURE.md, "Limits across replicas").

### Memory per service

One machine, right after the unrestricted runs, 16 December 2026 (resident memory of each container).

| Container | Memory after the run | CPU at that moment |
| --------- | -------------------: | -----------------: |
| asp-bench-ap-1 | 25.84MiB | 24.01% |
| asp-bench-ap-2 | 27.86MiB | 34.36% |
| asp-bench-api-1 | 34.89MiB | 0.00% |
| asp-bench-api-2 | 27.5MiB | 0.00% |
| asp-bench-db-1 | 620.5MiB | 58.05% |
| asp-bench-fake-c5-1 | 132.3MiB | 26.26% |
| asp-bench-minio-1 | 458.7MiB | 6.54% |
| asp-bench-smp-1 | 2.84MiB | 0.00% |
| asp-bench-worker-1 | 27.89MiB | 0.06% |
| asp-bench-worker-2 | 24.68MiB | 0.07% |
| asp-bench-worker-3 | 27.86MiB | 21.27% |

Services 25–35 MiB each under load (the idle SMP 3 MiB); the fake corner 5 keeps every message in memory.

### Quick start

`make quickstart` from a fresh clone, 16 December 2026, one machine, base images already pulled.

| Step | Time |
| ---- | ---: |
| The whole quick start (almost all of it compiling the image) | **200 s** |
| Sample invoice on the idle stack: submitted → sent with a signed receipt, its Tax Data Document reported | 37 ms |
| … → FTA-accepted (corner 5's MLS) | 47 ms |
| … → delivered (the buyer acknowledged it, MLS `AP` back) | **0.24 s** |

### Under faults

One machine, debug builds, 16 December 2026.

| Scenario | Recovery | Outcome | Test |
| -------- | -------- | ------- | ---- |
| 60 invoices from one client through a load balancer onto two nodes (`fiscenvo-asp serve`, real processes), `JOB_LEASE_SECS=3`; one node SIGKILLed after a third; a third node, clock two hours ahead, joining | all accepted after 3.0 s; all sent and FTA-accepted after 7.2 s | 22 jobs taken over from the dead node; lost 0, duplicated 0 | `chaos_nodes` |
| 6 invoices; the receiving access point and corner 5 down for eight backoff steps (about two hours) | sent and reported 1.2 s after both answer again (per-job backoff alone: up to 6 h) | all sent and reported | `user_cases_faults` |
| A worker partitioned from PostgreSQL while it holds jobs (`JOB_LEASE_SECS=2`) | seconds: once the leases expire | another worker finishes the jobs; the partitioned worker records nothing | `chaos` |
| OCSP responder hung (`OCSP_TIMEOUT_SECS=1`) | the CRL decides in under 4 s; OCSP and CRL both hung: a retry in under 8 s | – | `revocation` |

Steady-state cost: none (`jobs::recovered` runs only after a failed attempt; one unique index; one header read).

### Several hosts (simulated)

Setup: [Simulated hosts](#simulated-hosts), 16 December 2026. 1 000 invoices per run, every one done.

1 ms per packet:

| Hosts (1 CPU each) | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit p50 / p95 |
| -----------------: | --------------------: | ------: | ------: | ------: | ---------------: |
| 1 | 1 026 | ×1.00 | 51.4 s | 54.5 s | 329 ms / 395 ms |
| 2 | 1 499 | ×1.46 | 33.4 s | 37.8 s | 388 ms / 625 ms |
| 3 | 1 902 | ×1.85 | 25.1 s | 28.9 s | 345 ms / 474 ms |

About 0.45 of a host's throughput added per host; bound by the shared machine and the single database host.

5 ms per packet:

| Hosts (1 CPU each) | End to end (docs/min) | Scaling | e2e p50 |
| -----------------: | --------------------: | ------: | ------: |
| 1 | 491 | ×1.00 | 106 s |
| 3 | 1 260 | ×2.57 | 37 s |

Bound by the 10 ms database round trip (OPERATIONS.md, "Across hosts, zones and regions").

### Autoscaling with KEDA (kind)

`make keda-kind`, 16 December 2026; timeline in DEPLOYMENT.md, "Autoscaling the workers on the queue (KEDA)".

| | |
| - | - |
| Cluster | kind 0.33, Kubernetes 1.34, KEDA 2.21.2; limited to 4 CPUs |
| Manifests | `deploy/k8s-keda` through the test overlay `deploy/k8s-kind-test` (test stage, PostgreSQL and the fake corner 5 beside it) |
| Workers | 0.3 CPU and 4 jobs at once each; target 16 due jobs per worker; 30 s scale-down window |
| Load | 600 invoices submitted in 1.3 s through the API |
| Invoices done | 600/600 delivered, acknowledged and FTA-accepted |
| Scale-out | 1 → 4 workers within about 35 s of the backlog |
| Scale-in | back to 1 about 100 s after the queue drained |

### Real hosts

Setup: [Separate servers](#separate-servers), 16 December 2026.

#### End to end, workers on 1, 2 and 3 hosts

600 invoices per run; all delivered and FTA-accepted, every check passed.

| Workers on | Invoices done | End to end (docs/min) | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | CPU: host busy (cores used by the services) |
| ---------- | ------------: | --------------------: | ------: | ------: | ----------------: | ---------------: | ------------------------------------------- |
| A | 600/600 | 210 | 30.9 s | 46.9 s | 286 | 3.1 s / 4.1 s | A 15 % (0.69), B 5 % (0.28), C 5 % (0) |
| A, B | 600/600 | 213 | 31.0 s | 51.2 s | 304 | 3.0 s / 3.9 s | A 17 % (0.74), B 8 % (0.38), C 5 % (0) |
| A, B, C | 600/600 | 210 | 31.6 s | 53.5 s | 304 | 3.0 s / 3.7 s | A 20 % (0.73), B 9 % (0.38), C 9 % (0.04) |

Bound by the 117 ms database round trip: a submission is about 26 in a row (3.0–3.1 s; milliseconds next to it).

Per stage, workers on all three hosts:

| Stage | Count | p50 | p95 | p99 |
| ----- | ----: | --: | --: | --: |
| validate (PINT AE, both versions) | 1200 | 1 ms | 2 ms | 10 ms |
| AS4 build: sign, compress, encrypt | 2400 | 5 ms | 141 ms | 324 ms |
| AS4 send: build + HTTP + receipt verified | 2400 | 181 ms | 1319 ms | 3125 ms |
| AS4 receive: verify, decrypt (receiving AP) | 2400 | 4 ms | 23 ms | 93 ms |
| job: send an invoice | 600 | 614 ms | 6351 ms | 9595 ms |
| job: report a TDD to corner 5 | 1200 | 778 ms | 4941 ms | 9038 ms |
| job: send an MLS | 600 | 1273 ms | 4785 ms | 8421 ms |
| job: deliver a webhook | 7192 | 313 ms | 979 ms | 2215 ms |

Webhooks to a client 209 ms away hold a worker slot for p50 313 ms, about 12 per invoice: concurrency, not cores.

#### The worker tier alone (a queue drained)

600 invoices submitted with no worker running, then workers started; drained = workers' start → last invoice done.

| Workers on | Invoices | Queue drained in | Drained (docs/min) | Scaling | Cores used (A / B / C) | Checks |
| ---------- | -------: | ---------------: | -----------------: | ------: | ---------------------- | ------ |
| A | 600/600 | 154 s | 233 | ×1.00 | 0.67 / 0.25 / 0.00 | ok |
| A, B | 600/600 | 164 s | 220 | ×0.94 | 0.67 / 0.30 / 0.00 | ok |
| A, B, C | 600/600 | 163 s | 221 | ×0.95 | 0.68 / 0.28 / 0.06 | ok |

Bound by host A's quotas (receiving AP throttled in 1/3 of its periods, MinIO in 1/6) and B, C 117/208 ms from the DB.

#### Faults

300 invoices per scenario, workers on all three hosts.

| Fault | Invoices done | Lost / duplicated | Client retries (same key) | Documents | Leases taken over | Repeated AS4 MessageIds at corner 5 (dropped) | Leader | Catch-up | Checks |
| ----- | ------------: | ----------------: | ------------------------: | --------: | ----------------: | --------------------------------------------: | ------ | -------: | ------ |
| SIGKILL of every service on C (worker) | 300/300 | 0 / 0 | 0 | 300 | 19 | 10 | stayed on A | 37 s | ok |
| SIGKILL on B (API, sending AP, SMP, worker, tunnels) | 300/300 | 0 / 0 | 70 | 300 | 3 | 1 | stayed on A | 69 s | ok |
| SIGKILL on A (PostgreSQL, MinIO, receiving AP, worker — the leader —, tunnels) | 300/300 | 0 / 0 | 88 | 300 | 35 | 9 | A → C (token 4 → 5) | 65 s | ok |
| PostgreSQL stopped for 30 s, started again | 300/300 | 0 / 0 | 144 | 300 | 65 | 18 | C → A (5 → 6) | 70 s | ok |
| MinIO stopped for 30 s, started again | 300/300 | 0 / 0 | 112 | 300 | 0 | 0 | stayed | 69 s | ok |
| B and A cut apart (their tunnels stopped) | 300/300 | 0 / 0 | 54 | 300 | 36 | 0 | stayed | 70 s | ok |
| C and A cut apart | 300/300 | 0 / 0 | 0 | 300 | 26 | 3 | stayed | 38 s | ok |
| B–A link slow and lossy: +100 ms each way, 2 % of chunks break their connection, 60 s | 300/300 | 0 / 0 | 91 | 300 | 2 | 16 | stayed | 58 s | ok |

#### Totals over every run on the real hosts

| | |
| - | - |
| Invoices (3 probes, 1 800 benchmark, 1 800 drain, 2 400 fault runs) | 6 003, all delivered and FTA-accepted |
| Inbound copies | 6 003, all distinct |
| Transmissions | 6 003 invoices, 12 006 Tax Data Documents |
| Tax Data Documents kept by corner 5 | 12 006, each once by SBDH instance id; 57 repeats of an AS4 MessageId dropped (resends after a cut or killed connection) |
| Events recorded twice, jobs failed or dead | 0 |
| Leases taken over | 186 |
| Leader lease changes | 5 (handed over by workers the drain test stopped, taken over after host A was killed, once when the database went away) |
| Five-minute revocation-refresh periods | 13, each run exactly once, by the lease holder of the time |
| Submissions lost or duplicated | 0: every retry carried its Idempotency-Key and got the same document back |

## Test coverage

`cargo llvm-cov --workspace --exclude asp-load` (the load generator is a tool, not part of the product), with
PostgreSQL and MinIO for the integration suites and `CHAOS_FAKETIME_LIB` set.

| | |
| - | - |
| Date | 16 December 2026 |
| Lines | **94.96 %** |
| Regions | 91.98 % |
| Tests | 379 passed, 11 on-demand ones ignored |
| Through PgBouncer (`make test-pgbouncer`) | the same 379 passed |
| Every module | at least 85 % of lines |

The lowest modules:

| Module | Lines |
| ------ | ----: |
| `asp/src/cache.rs` | 85.00 % |
| `asp/src/cli.rs` | 86.28 % |
| `asp/src/validator.rs` | 86.79 % |
| `asp/src/lib.rs` | 87.08 % |
