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
| Date | 18 December 2026 |
| Hardware | 8 vCPU AMD EPYC 9355P (virtual machine, 1 thread per core, some CPU steal), 31 GiB RAM, local SSD |
| OS and runtime | Linux 7.0.0, Docker 29.1.3, Compose 2.40.3 |
| Build | release profile, Rust 1.100, the distroless image of this repository |
| Services | compose profile `cluster`: 2× `asp-api`, 2× `asp-ap`, 1× `asp-smp`, 1–3× `asp-worker`, the fake corner 5 |
| CPU and memory limits | none; second series: 0.5 CPU per worker (`WORKER_CPUS=0.5`) |
| Database | PostgreSQL 18 (alpine image), default settings except `max_connections=400`, `synchronous_commit` on |
| Object store | MinIO (Chainguard image), one node, same disk; documents stored sealed |
| Data set | the 5 KB PINT AE invoice `crates/asp/tests/fixtures/invoice.xml`, a fresh UUID and number each; 1 000 invoices per run |
| Concurrency | 32 submissions at a time, through both API replicas |
| Duration | until every invoice is done; the queue empty before each run |
| Fake corner 5 | answers at once; 16 MLS confirmations in flight, retried with backoff when an AP replica sheds load |
| Tool | `asp-load` on the same machine, webhook receiver included |
| Other load | shared 8-core host; the machine 60–88 % busy during the runs |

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
| Date | 18 December 2026 |
| Machine | the one machine above |
| Host | one container running every service in one process (`fiscenvo-asp serve`: client API, AS4 endpoint, SMP, worker, leader election); **1 CPU**, 1 GiB; a network of its own plus a shared "WAN" network |
| Database host | PostgreSQL 18, 2 CPUs, documents stored in the database; the fake corner 5 on the same WAN |
| Network delay | `tc netem` on every packet each container sends: **1 ms** (round trip host ↔ database 2 ms, neighbouring availability zones); second series **5 ms** (10 ms, different regions or a remote managed database) |
| Routing | AS4 to the network alias `ap`, held by every host, so invoices travel between hosts; submissions spread over the hosts' APIs |
| Data set | 1 000 invoices per run, measured end to end as for one machine |
| Concurrency | 32 |
| Tool | `scripts/bench-hosts.sh` (`make bench-hosts`), `asp-load` |

### Separate servers

Three cloud virtual machines (shared hosts, capped resources); the client is the one machine above.

| Host | Machine | Services (CPU quota / memory limit) | CPU quota in all | Round trip to A / B / C / client |
| ---- | ------- | ----------------------------------- | ---------------: | -------------------------------- |
| A (database host) | 8 vCPU, 31 GiB, Debian 13 | PostgreSQL 17 0.6 / 3 GiB; MinIO 0.25 / 1 GiB; receiving `asp-ap` 0.25 / 512 MiB; `asp-worker` 0.25 / 1 GiB; tunnels 0.55 | 1.9 | – / 116 / 209 / 210 ms |
| B (application host) | 8 vCPU, 31 GiB, Debian 13 | `asp-api` 0.8 / 1 GiB; sending `asp-ap` 0.6 / 1 GiB; `asp-smp` 0.1 / 256 MiB; `asp-worker` 0.8 / 1 GiB; fake corner 5 0.3 / 512 MiB; tunnels 0.7 | 3.3 | 116 / – / 96 / 156 ms |
| C (outbound only, inbound firewalled) | 2 vCPU, 7 GiB, Ubuntu 26.04 | `asp-worker` 0.7 / 1 GiB; tunnels 0.3 | 1 | 209 / 96 / – / 4 ms |
| client | the one machine above | `asp-load` and its webhook receiver | – | 210 / 156 / 4 / – |

| | |
| - | - |
| Date | 18 December 2026 |
| Build | release binaries built in `rust:1-slim-trixie` (glibc 2.38 or newer); MinIO's static binary |
| Processes | transient systemd units of an unprivileged user; read-only system, private `/tmp`; 2 runtime threads per service (`TOKIO_WORKER_THREADS=2`) |
| Between hosts | every service listens on 127.0.0.1; `asp-link` (`crates/asp-link`) carries connections between hosts: mutual TLS 1.3, certificates from a test CA, tunnel ends accepting only the hosts' and the client's addresses; a service on the same host reached directly |
| Routing | both clients' participants resolve to the receiving access point on A; corner 5 confirms to the sending access point on B; webhooks go to the client; each invoice crosses hosts several times (API on B → database and object store on A; AS4 from the workers to A; Tax Data Documents to corner 5 on B; MLS; webhooks) |
| Data set | baseline: 600 invoices per run; sustained chaos soak: 20 minutes of continuous paced submissions (1 727 invoices, `SOAK_PACE_MS=550`) |
| Concurrency | 16 submissions, each under its own Idempotency-Key and retried under it |
| Resources measured | CPU and resident memory of every unit (systemd accounting) and host CPU busy % |
| Checks after each run | once the retries settle: every invoice delivered and FTA-accepted; one inbound copy each; no lifecycle event twice; one transmission per invoice and per Tax Data Document; one Tax Data Document per document and direction, received by corner 5 once (by SBDH instance id); no dead jobs; after the soak, `/v1/documents/{id}/evidence` verified on 100 % of accepted invoices |
| Sustained chaos soak | six operational faults injected sequentially into one continuous 20-minute run (link jitter and drops, `SIGKILL` of worker host C, `SIGKILL` of application host B, PostgreSQL restart, MinIO 45 s outage, B↔A network partition); corner 5 (standing in for the FTA) is never killed |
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
scripts/hosts/asp-hosts.sh soak                   # 20-minute continuous soak with six injected faults + /evidence verification
scripts/hosts/asp-hosts.sh cleanup && scripts/hosts/asp-hosts.sh snapshot after && scripts/hosts/asp-hosts.sh compare
```

## Results

### Summary

| Result | Value | Setup |
| ------ | ----- | ----- |
| End to end | 1 970–2 690 invoices/min (118 000–161 000/hour), machine 81–88 % busy | one machine |
| Submissions (2 API replicas, 32 clients, both PINT AE versions validated) | 8 260–17 655/min, p50 98–220 ms | one machine |
| 1 000 invoices submitted in | 3–7 s; end-to-end p50 20.6–28.4 s (85–95 % of the run) | one machine |
| Worker scaling at 0.5 CPU each | 2nd worker +97 % (1 227 → 2 412/min); machine saturated at 81 % | one machine |
| Inbound AS4 | 6 904 messages/min (about 3 450 per AP replica) | one machine |
| One invoice on an idle stack | 0.24 s end to end | quick start |
| Hosts 1 → 2 → 3 (1 CPU each, 1 ms delay) | 1 092 → 1 767 → 1 633 invoices/min (5 ms delay: 606 → 1 555, ×2.56) | simulated hosts |
| Separate servers, database 116 ms away | 173–202 invoices/min on about one core | real hosts |
| Sustained 20-minute chaos soak (6 injected faults) | 1 727/1 727 done; lost 0, duplicated 0; 1 727/1 727 signed receipts verified in `/evidence`; flat RSS | real hosts |

### End to end

One machine, 18 December 2026. All 1 000 invoices of every run done; no submission failed.

Every service unrestricted:

| Workers (CPU each) | Invoices | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | Machine CPU busy |
| -----------------: | -------: | --------------------: | ------: | ------: | ------: | ----------------: | ---------------: | ---------------: |
| 1 (unlimited) | 1000/1000 | 2687 | ×1.00 | 20.6 s | 21.7 s | 17655 | 98 ms / 208 ms | 81 % |
| 2 (unlimited) | 1000/1000 | 1980 | ×0.74 | 27.5 s | 29.5 s | 11431 | 157 ms / 317 ms | 88 % |
| 3 (unlimited) | 1000/1000 | 1972 | ×0.73 | 25.9 s | 26.6 s | 10387 | 166 ms / 405 ms | 81 % |

Bound by the machine's CPU: one unrestricted worker already uses what the other tiers and workloads leave.

Each worker limited to half a CPU (`WORKER_CPUS=0.5`):

| Workers (CPU each) | Invoices | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | Machine CPU busy |
| -----------------: | -------: | --------------------: | ------: | ------: | ------: | ----------------: | ---------------: | ---------------: |
| 1 (0.5) | 1000/1000 | 1227 | ×1.00 | 46.5 s | 47.6 s | 13339 | 130 ms / 257 ms | 60 % |
| 2 (0.5) | 1000/1000 | 2412 | ×1.97 | 21.5 s | 24.2 s | 9085 | 199 ms / 397 ms | 78 % |
| 3 (0.5) | 1000/1000 | 2375 | ×1.94 | 21.9 s | 24.2 s | 8262 | 220 ms / 475 ms | 81 % |

Bound by the worker tier until the second worker saturates the machine.

### Latency per stage

One machine, unrestricted runs, 18 December 2026; p50 / p95 / p99.

| Stage | Count | 1 worker | 2 workers | 3 workers |
| ----- | ----: | -------: | --------: | --------: |
| validate (PINT AE, both versions) | 2000 | 1 / 3 / 5 ms | 1 / 4 / 9 ms | 1 / 4 / 7 ms |
| AS4 build: sign, compress, encrypt | 4000 | 5 / 17 / 23 ms | 7 / 23 / 36 ms | 5 / 16 / 23 ms |
| AS4 send: build + HTTP + receipt verified | 4000 | 43 / 171 / 235 ms | 89 / 427 / 490 ms | 50 / 244 / 461 ms |
| AS4 receive: verify, decrypt (receiving AP) | 4000 | 5 / 14 / 23 ms | 7 / 23 / 33 ms | 5 / 18 / 24 ms |
| job: send an invoice | 1000 | 178 / 289 / 465 ms | 408 / 893 / 979 ms | 220 / 765 / 961 ms |
| job: report a TDD to corner 5 | 2000 | 153 / 242 / 250 ms | 248 / 485 / 767 ms | 177 / 431 / 643 ms |
| job: send an MLS | 1000 | 46 / 97 / 194 ms | 113 / 329 / 466 ms | 41 / 207 / 333 ms |
| job: deliver a webhook | 10756 / 11887 / 10886 | 5 / 18 / 24 ms | 14 / 43 / 67 ms | 8 / 37 / 66 ms |

Sends slow down as workers are added: they contend for the same two AP replicas and corner 5 on one machine.

### Inbound AS4

One machine, 18 December 2026: 2 000 messages to 2 AP replicas, 32 at a time.

| Workers | Messages | Messages/min | p50 | p95 | p99 | Failures |
| ------- | -------: | -----------: | --: | --: | --: | -------: |
| unrestricted | 2000/2000 | **6904** | 275 ms | 466 ms | 517 ms | 0 |
| 0.5 CPU each | 2000/2000 | 6207 | 304 ms | 437 ms | 495 ms | 0 |

About 3 450 messages/min per AP replica, each validated against both PINT AE versions and stored before the receipt.

### Micro-benchmarks (one core, criterion, median)

`cargo bench -p peppol`, 18 December 2026, on the shared machine.

| Operation | 5 KB invoice | 1 MB invoice |
| --------- | -----------: | -----------: |
| XML parse (strict parser) | 41 µs (118 MiB/s) | 8.6 ms (116 MiB/s) |
| Exclusive C14N of the document | 56 µs (87 MiB/s) | 12.9 ms (77 MiB/s) |
| AS4 build: SBDH, sign (RSA-2048), gzip, encrypt (AES-128-GCM, RSA-OAEP) | 2.2 ms | 3.7 ms |
| AS4 receive: verify, decrypt, decompress | 2.2 ms | 2.1 ms |
| Signed AS4 receipt | 1.8 ms | – |
| SMP: sign service metadata | 1.9 ms | – |
| SMP: verify signed service metadata | 108 µs | – |

Bound by RSA-2048 (about 1.5–1.8 ms per signature or decryption); the 1 MB invoice repeats one line and compresses well.

### Limits and the queue in PostgreSQL

`cluster::limits_and_claims_throughput`, 18 December 2026: release build, 32 concurrent tasks, PostgreSQL 18 on the one machine.

| Operation | Per second |
| --------- | ---------: |
| Rate-limit decisions, 1 000 keys | 24 900 |
| Rate-limit decisions, one hot key | 16 700 |
| Concurrency slot acquire + release, 100 keys | 7 090 |
| Job claims of 16 with 5 000 jobs of one client queued (one claimer) | 582 (9 310 jobs/s) |

Two orders of magnitude above the end-to-end need (ARCHITECTURE.md, "Limits across replicas").

### Memory per service

One machine, right after the unrestricted runs, 18 December 2026 (resident memory of each container).

| Container | Memory after the run | CPU at that moment |
| --------- | -------------------: | -----------------: |
| asp-bench-ap-1 | 27.77MiB | 15.58% |
| asp-bench-ap-2 | 27.60MiB | 20.82% |
| asp-bench-api-1 | 20.51MiB | 0.00% |
| asp-bench-api-2 | 18.59MiB | 0.00% |
| asp-bench-db-1 | 1.20GiB | 262.59% |
| asp-bench-fake-c5-1 | 117.5MiB | 16.43% |
| asp-bench-minio-1 | 519.5MiB | 0.00% |
| asp-bench-smp-1 | 2.33MiB | 0.00% |
| asp-bench-worker-1 | 30.40MiB | 34.95% |
| asp-bench-worker-2 | 28.98MiB | 33.25% |
| asp-bench-worker-3 | 30.10MiB | 37.66% |

Services 19–30 MiB each under load (the idle SMP 2.3 MiB); the fake corner 5 keeps every message in memory.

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

Setup: [Simulated hosts](#simulated-hosts), 18 December 2026. 1 000 invoices per run, every one done.

1 ms per packet:

| Hosts (1 CPU each) | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit p50 / p95 |
| -----------------: | --------------------: | ------: | ------: | ------: | ---------------: |
| 1 | 1 092 | ×1.00 | 49.9 s | 53.1 s | 296 ms / 491 ms |
| 2 | 1 767 | ×1.62 | 28.5 s | 32.0 s | 304 ms / 589 ms |
| 3 | 1 633 | ×1.50 | 29.8 s | 34.0 s | 362 ms / 569 ms |

Bound by the shared machine and the single 2-CPU database host once two hosts are active.

5 ms per packet:

| Hosts (1 CPU each) | End to end (docs/min) | Scaling | e2e p50 |
| -----------------: | --------------------: | ------: | ------: |
| 1 | 606 | ×1.00 | 87.5 s |
| 3 | 1 555 | ×2.56 | 29.5 s |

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

Setup: [Separate servers](#separate-servers), 18 December 2026.

#### End to end, workers on 1, 2 and 3 hosts

600 invoices per run; all delivered and FTA-accepted, every check passed.

| Workers on | Invoices done | End to end (docs/min) | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | CPU: host busy (cores used by the services) |
| ---------- | ------------: | --------------------: | ------: | ------: | ----------------: | ---------------: | ------------------------------------------- |
| A | 600/600 | 202 | 71.3 s | 104.1 s | 279 | 3.0 s / 4.9 s | A 25 % (0.90), B 8 % (0.34), C 8 % (0.00) |
| A, B | 600/600 | 178 | 38.2 s | 52.9 s | 242 | 3.7 s / 5.6 s | A 25 % (0.97), B 8 % (0.33), C 7 % (0.00) |
| A, B, C | 600/600 | 173 | 43.5 s | 56.8 s | 235 | 3.9 s / 5.4 s | A 24 % (0.95), B 6 % (0.29), C 11 % (0.06) |

Bound by the 116 ms database round trip and host A's service quotas (PostgreSQL 0.6 CPU, receiving AP 0.25 CPU, MinIO 0.25 CPU).

Per stage, workers on all three hosts:

| Stage | Count | p50 | p95 | p99 |
| ----- | ----: | --: | --: | --: |
| validate (PINT AE, both versions) | 1200 | 1 ms | 5 ms | 61 ms |
| AS4 build: sign, compress, encrypt | 2402 | 9 ms | 387 ms | 827 ms |
| AS4 send: build + HTTP + receipt verified | 2400 | 767 ms | 2484 ms | 4518 ms |
| AS4 receive: verify, decrypt (receiving AP) | 2400 | 5 ms | 116 ms | 342 ms |
| job: send an invoice | 602 | 2811 ms | 9574 ms | 23.3 s |
| job: report a TDD to corner 5 | 1200 | 2767 ms | 9945 ms | 25.8 s |
| job: send an MLS | 600 | 2577 ms | 9148 ms | 12.9 s |
| job: deliver a webhook | 7168 | 442 ms | 1447 ms | 2353 ms |

Resident memory right after the three-host runs:

| Host | Services (resident memory) |
| ---- | -------------------------- |
| A | PostgreSQL 1 283 MiB; MinIO 580 MiB; `asp-worker` 23.6 MiB; receiving `asp-ap` 11.2 MiB; tunnels 14.7 MiB |
| B | `asp-api` 11.9 MiB; sending `asp-ap` 11.6 MiB; `asp-worker` 14.6 MiB; `asp-smp` 2.1 MiB; fake corner 5 53.4 MiB; tunnels 13.0 MiB |
| C | `asp-worker` 13.7 MiB; tunnels 6.9 MiB |

#### Sustained soak with injected faults (20 minutes)

One continuous 20-minute paced load stream (`SOAK_DURATION=1200`, `SOAK_PACE_MS=550`, concurrency 16) across all three hosts with six operational faults injected sequentially while traffic flowed: 1 727/1 727 accepted invoices delivered and FTA-accepted (85.4 invoices/min overall across all outages; e2e p50 7.0 s, p95 54.7 s; submit p50 3.3 s, 527 client retries under Idempotency-Key, 0 submit errors; final queue drained in 9.4 s after submission stopped).

| Fault injected (continuous load) | Duration | Client retries (same key) | Leases reclaimed | Leader lease | Backlog recovery | Outcome |
| -------------------------------- | -------: | ------------------------: | ---------------: | ------------ | ---------------: | ------- |
| B↔A link lag, jitter and loss: +150–300 ms each way, 3 % of chunks break their connection | 97 s | 115 | 0 | stayed on A (token 1) | ≤ 20 s | 0 lost, 0 duplicates |
| `SIGKILL` of every service on C (worker) | 32 s | 0 | 12 | stayed on A (token 1) | 11 s | 0 lost, 0 duplicates |
| `SIGKILL` of every service on B (API, sending AP, SMP, worker, tunnels) | 42 s | 64 | 2 | stayed on A (token 1) | 3 s | 0 lost, 0 duplicates |
| PostgreSQL stopped on A, started again | 44 s | 144 | 37 | A renewed (token 1 → 2) | ≤ 42 s | 0 lost, 0 duplicates |
| MinIO stopped on A, started again (2 signed receipts buffered in `peer_acceptances` during outage) | 53 s | 146 | 0 | stayed on A (token 2) | 3 s | 0 lost evidence, 0 lost report rows |
| B and A partitioned (inter-host tunnels stopped) | 48 s | 58 | 10 | stayed on A (token 2) | 73 s | 0 lost, 0 duplicates |

Resident memory across the 20-minute soak stayed flat with no leak (sampled every 60 s): host A `asp-worker` 12.0–16.5 MiB, receiving `asp-ap` 7.0–8.6 MiB; host B `asp-api` 8.1–9.5 MiB, sending `asp-ap` 7.8–10.9 MiB, `asp-smp` 1.9–2.1 MiB, `asp-worker` 9.3–11.2 MiB; host C `asp-worker` 8.5–9.5 MiB. Average CPU used across the 20-minute soak: host A 0.41 cores (22.6 % host busy), host B 0.08 cores (6.3 % host busy), host C 0.02 cores (10.7 % host busy).

#### Totals over every run on the real hosts

| | |
| - | - |
| Invoices (1 800 baseline, 1 727 sustained chaos soak) | 3 527, all delivered and FTA-accepted |
| Inbound copies | 3 527, all distinct, all FTA-accepted |
| Transmissions | 3 527 invoices, 7 054 Tax Data Documents |
| Tax Data Documents kept by corner 5 | 7 054, each once by SBDH instance id; 6 repeats of an AS4 MessageId dropped during soak faults |
| Delivery evidence verified (`/v1/documents/{id}/evidence`, soak) | 1 727/1 727 returned HTTP 200 with signed AS4 receipt (0 missing or invalid) |
| Events recorded twice, jobs failed or dead, bad webhook signatures | 0 |
| Leases reclaimed during soak faults | 61 |
| Five-minute revocation-refresh periods during soak | 5, each run once by the active lease holder |
| Submissions lost or duplicated | 0: all 527 retries carried their Idempotency-Key and returned the same document |

## Test coverage

`cargo llvm-cov --workspace --exclude asp-load` (the load generator is a tool, not part of the product), with
PostgreSQL and MinIO for the integration suites and `CHAOS_FAKETIME_LIB` set.

| | |
| - | - |
| Date | 18 December 2026 |
| Lines | **95.27 %** |
| Regions | 92.48 % |
| Tests | 607 passed, 13 on-demand ones ignored |
| Through PgBouncer (`make test-pgbouncer`) | the same 607 passed |
| Every module | at least 85 % of lines |

The lowest module:

| Module | Lines |
| ------ | ----: |
| `asp/src/cli.rs` | 85.31 % |
