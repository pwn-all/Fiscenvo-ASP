# Benchmark

Throughput, latency, resource profile, capacity economics, production-parity overheads, and fault behaviour of Fiscenvo ASP measured on release builds from commit `3a2d004`. For a head-to-head Peppol AS4 v2.0.3 comparison against Oxalis-NG, phase4 (`phoss-ap`) and Domibus on identical hardware and container caps, see [COMPARISON.md](COMPARISON.md).

* [Build and environment](#build-and-environment)
* [Summary](#summary)
* [Architectural findings and bottlenecks](#architectural-findings-and-bottlenecks)
* [One-machine cluster](#one-machine-cluster)
  * [End-to-end throughput (5× repeated batch drain)](#end-to-end-throughput-5-repeated-batch-drain)
  * [Latency per stage](#latency-per-stage)
  * [Open-loop steady-state latency](#open-loop-steady-state-latency)
  * [Concurrency and overload saturation](#concurrency-and-overload-saturation)
  * [Inbound AS4 (cryptographically verified receipts)](#inbound-as4-cryptographically-verified-receipts)
  * [Mixed realistic dataset and cryptographic evidence verification](#mixed-realistic-dataset-and-cryptographic-evidence-verification)
  * [Multi-tenant noisy-neighbor isolation](#multi-tenant-noisy-neighbor-isolation)
  * [Negative business cases under load](#negative-business-cases-under-load)
  * [Non-empty database stability (300 000 historical rows)](#non-empty-database-stability-300-000-historical-rows)
  * [PostgreSQL profile, PgBouncer, and capacity economics](#postgresql-profile-pgbouncer-and-capacity-economics)
  * [Idle memory per service](#idle-memory-per-service)
* [Production-parity and micro-benchmarks](#production-parity-and-micro-benchmarks)
  * [SMP discovery (250 signed participants) and OCSP/CRL revocation](#smp-discovery-250-signed-participants-and-ocspcrl-revocation)
  * [PostgreSQL limits and queue claims](#postgresql-limits-and-queue-claims)
  * [Criterion micro-benchmarks (single core, 95 % CI)](#criterion-micro-benchmarks-single-core-95--ci)
* [High availability and rolling upgrades](#high-availability-and-rolling-upgrades)
  * [Simulated multi-host scaling (5× repeated, 1 ms and 5 ms delay)](#simulated-multi-host-scaling-5-repeated-1-ms-and-5-ms-delay)
  * [PostgreSQL 18 streaming-replica failover and backup restore](#postgresql-18-streaming-replica-failover-and-backup-restore)
  * [Graceful SIGTERM rolling-upgrade drain](#graceful-sigterm-rolling-upgrade-drain)
* [Real hosts (three-continent deployment)](#real-hosts-three-continent-deployment)
  * [Topology, geolocation, and pairwise RTT matrix](#topology-geolocation-and-pairwise-rtt-matrix)
  * [End-to-end scaling (3× repeated, 1–3 worker hosts)](#end-to-end-scaling-3-repeated-13-worker-hosts)
  * [Sustained 30-minute chaos soak](#sustained-30-minute-chaos-soak)
  * [Uninterrupted memory, file descriptors, and storage growth](#uninterrupted-memory-file-descriptors-and-storage-growth)
  * [Real-host totals and cryptographic evidence verification](#real-host-totals-and-cryptographic-evidence-verification)
* [Scope boundaries and accreditation requirements](#scope-boundaries-and-accreditation-requirements)
* [Reproduce](#reproduce)

---

## Build and environment

| Item | Value |
| ---- | ----- |
| Date | 19 December 2026 |
| Source commit | `3a2d0041962ab8b2dde689544cd3356734864dce` (`3a2d004`) |
| Container image digest | `sha256:927276481e37efea5b322ebf5c7ff04f29481c890d4f7f883c0eac865afbf62d` (distroless Debian 13, non-root, read-only) |
| Compiler and profile | `rustc 1.100.1`, `--release --locked` |
| Local / driver machine | 8 vCPU AMD EPYC 9355P (VM, Düsseldorf, Germany), 31.3 GiB RAM, local SSD, Ubuntu 26.04.1 LTS, Linux 7.0.0-48 |
| Local / HA database | PostgreSQL 18.7 (Alpine), `max_connections=400`, `synchronous_commit=on`; PgBouncer 1.26.1 where noted |
| Real-host database | PostgreSQL 17.12 (Debian 13), `max_connections=300`, `shared_buffers=512MB`, `synchronous_commit=on` |
| Object store | MinIO (Chainguard image locally; static binary on real hosts), sealed XChaCha20-Poly1305 objects |
| Effective benchmark settings | `PEPPOL_STAGE=test`, `PEPPOL_DIRECTORY=static:...`, `PEPPOL_REVOCATION_CHECK=off` in throughput runs (signed SMP discovery and OCSP/CRL revocation measured separately in release mode); `CLIENT_MAX_CONCURRENT=128`, `PEER_MAX_CONCURRENT=128`, `PEER_SEND_MAX_CONCURRENT=64`, `RATE_LIMIT_PER_MINUTE=1000000` (lowered explicitly in overload and noisy-neighbor tests); production with PINT AE enforces `RETENTION_YEARS >= 7`, `MLS_TYPE=ALWAYS_SEND`, and `FTA_C5_CONFIRMATION=mls` (`MLS_GRACE_SECONDS=300` is the default) |
| Active load wall-clock budget | 65.1 minutes total active load across all remote and local suites (39.8 min remote, 25.3 min local) |

### Definitions and measurement notes

* **Seller completion ("done end to end"):** The seller receives signed webhooks confirming both `state=delivered` (invoice validated, signed/compressed/encrypted over AS4 to the receiving AP, stored, acknowledged by the buyer, and MLS `AP` returned over AS4) and `fta_state=accepted` (seller Tax Data Document reported over AS4 to fake corner 5 and confirmed via MLS `AP`). Because `state=delivered` accepts either MLS `AP` (buyer acknowledged) or `AB` (grace-period fallback), every run explicitly reports `AP` vs `AB` vs `RE` counts from `documents.mls_outcome` and `tdd_attempts.mls_code`.
* **Buyer completion:** The receiving AP verifies, decrypts, validates, and stores the inbound invoice, notifies the buyer, sends the buyer's own Tax Data Document to corner 5, and receives corner 5's MLS `AP`. Seller webhooks do not wait for the buyer's TDD; database consistency checks after each run verify 100 % buyer-side `inbound_fta_accepted` completion.
* **Work per completed invoice:** 6 AS4 transmissions total — 4 built and sent by ASP services (1 business invoice, 2 Tax Data Documents [seller + buyer], 1 business MLS) and 2 built and sent by corner 5 (2 TDD MLS confirmations) — plus 12 signed webhooks and 16 background jobs across both directions. Stage counts report **attempts** executed by ASP services (4 AS4 sends/receives per invoice on clean runs).
* **Batch drain vs open-loop latency:** Submitting a fixed batch (`--count N`) at maximum client concurrency saturates the queue in under 1.5 s; `e2e p50` in those runs measures batch queue-drain age rather than steady-state processing time. True steady-state latency is measured separately in 60 s open-loop paced runs at 50 % and 80 % of single-worker peak. No short-burst rate is extrapolated to hourly capacity.
* **Prometheus histogram ceiling:** Stage quantiles (`p50`/`p95`/`p99`) are interpolated from Prometheus histogram buckets spanning `1 ms` to `60 s`. Observations above `60 s` fall into `+Inf` and interpolate at the `60 s` upper finite bound. Client-side e2e and submit latencies are exact empirical percentiles computed over every document.
* **Memory accounting:** Process `VmRSS` (resident set size including shared pages), `VmHWM` (kernel peak RSS), and systemd/Docker cgroup `MemoryCurrent` (anonymous memory plus kernel/page cache charged to the cgroup) are reported separately.

---

## Summary

Every value in this table matches its corresponding detail table below.

| Measurement | Result | Scope / setup |
| ----------- | ------ | ------------- |
| One-machine peak end-to-end (unrestricted, 5× median) | 2 765 / 3 170 / 3 021 docs/min (1 / 2 / 3 workers); host busy 57.6–59.6 %, steal 1.3–2.8 % | 1 machine, 300 inv/run, burst drain |
| One-machine worker scaling (0.5 CPU/worker, 5× median) | 1 338 → 2 800 → 3 317 docs/min (×1.00 → ×2.09 → ×2.48); host busy 33.3–54.0 % | 1 machine, 300 inv/run, burst drain |
| Open-loop steady-state e2e latency (60 s paced, 1 worker) | 50 % load (1 395/min): p50 **64 ms**, p95 **167 ms**, p99 **698 ms**; 80 % load (2 221/min): p50 **65 ms**, p95 **115 ms**, p99 **724 ms** (`max_ready=0`) | 1 machine, 1 396 & 2 223 inv |
| Inbound AS4 (2 AP replicas, 3× 2 000 msgs) | Median **7 591 msgs/min** (range 7 181–7 993; ~3 795/replica); 100 % receipts cryptographically verified | 1 machine, `read_response` verify |
| Overload shedding (`CLIENT_MAX_CONCURRENT=64`, `--retry-for 0`) | Sustained 2 967/min at c=128 and 2 392/min at c=256 while shedding 19 906 and 339 946 excess requests (429/503); immediate recovery to 2 905/min, 0 errors at c=16 | 1 machine, 20 s per step |
| Mixed realistic dataset (5 KB – 1 MB incompressible, 381, 389) | 250/250 done (2 136 docs/min); 250/250 AP + C5 receipts cryptographically verified (1 500 SHA-256 NRI digests) | 1 machine, 5 templates |
| Multi-tenant noisy-neighbor isolation | Unaffected tenant: 60/60 done, 0 errors (p50 233 ms, p99 2.13 s) while noisy tenant hit 48 300 HTTP 429s and failing-webhook tenant triggered 179 slow HTTP 500s | 1 machine, 2 workers |
| Non-empty database stability (300 000 historical rows) | 2 969 docs/min empty vs **2 915 docs/min** with 300k rows (-1.8 %); e2e p50 7.73 s vs 7.59 s | 1 machine, 400 inv |
| Direct PG vs PgBouncer (1 000 invoices) | Direct: 2 966 docs/min, max 66 PG conns, 125.8 CPU-s; PgBouncer: 2 494 docs/min, max 41 PG conns (-38 %), 141.8 CPU-s; both +60.7–60.9 MiB DB, +44.4 MiB MinIO (7 000 objects) | 1 machine, PG 18.7 |
| Simulated multi-host (5× median, 1 → 2 → 3 hosts) | 1 ms/pkt (2 ms DB RTT): 1 165 → 1 630 → 1 380 docs/min; 5 ms/pkt (10 ms DB RTT): 545 → 1 085 → 1 503 docs/min (×2.76) | 1 CPU/host, 2 CPU PG 18 |
| PostgreSQL 18 streaming-replica HA failover + restore | Standby promoted in **0.28 s**, ASP `/readyz` 200 in **0.70 s**; 200/200 done, 0 lost/dup; `pg_basebackup` restore exact match in **4.29 s** | Live load, PG 18.7 |
| Graceful `SIGTERM` rolling-upgrade drain (release) | Worker drained and exited in **0.87 s** under 1 500 ms C5 delay; 40/40 done, 0 lost/dup, 0 lease reclaims | 2 workers, release image |
| Real 3-host scaling (3× median, 116.3 ms cross-continent DB RTT) | 158 / 161 / 156 docs/min (1 / 2 / 3 worker hosts); 1 350/1 350 done, 100 % MLS `AP`, 0 errors | São Paulo ↔ Boston ↔ Frankfurt |
| Real 3-host 30-minute chaos soak (faults injected) | 3 056/3 056 done (0 lost, 0 dup, 421 client retries, 0 final errors); 3 056/3 056 AP + C5 receipts cryptographically verified (18 336 SHA-256 NRI digests); flat RSS on 5 uninterrupted PIDs | São Paulo ↔ Boston ↔ Frankfurt |

---

## Architectural findings and bottlenecks

Comparing single-machine (`3 170 docs/min`, `65 ms` steady-state e2e), simulated multi-host (`1 630 docs/min` at 2 ms DB RTT; `1 503 docs/min` at 10 ms DB RTT), and three-continent real hosts (`156–161 docs/min` at `116.3 ms` DB RTT) isolates four clear architectural bottlenecks:

1. **Database round-trip latency dominates cross-region deployments.** A single invoice submission executes ~26 sequential PostgreSQL round trips (key verification, rate-limit token bucket, concurrency slot, participant lookup, idempotency insert, event/job enqueue, commit). At `< 0.5 ms` local RTT that takes `~10 ms` steady-state; at `10 ms` simulated RTT submit p50 rises to `466–589 ms`; across the `116.3 ms` Boston ↔ São Paulo trans-equatorial link, `26 × 116.3 ms ≈ 3.0 s` sets a hard submission floor (`3.26–3.34 s` observed p50). Adding worker hosts in Frankfurt (`208.4 ms` from São Paulo) cannot bypass this serial DB round-trip floor. **Production rule:** colocate `asp-api`, `asp-ap`, and `asp-worker` in the same availability zone as PostgreSQL (`≤ 1–2 ms` RTT).
2. **Single PostgreSQL primary CPU and WAL throughput set the horizontal ceiling.** In the 1 000-invoice economics profile, PostgreSQL alone consumes `51.5 s` of the `125.8 s` total cluster CPU (`41 %` of all compute) and writes `104.5 MiB` of WAL (`5.17 MiB/s`, `111 152` committed transactions). In the simulated 1 ms multi-host runs with a 2-CPU database, adding a third app host drops throughput from `1 630` to `1 380 docs/min` because the single DB primary saturates on lock/WAL contention. Scaling past ~3 000 docs/min requires larger primary database compute, dedicated high-IOPS WAL storage, and offloading read/archive queries (`GET /v1/documents`, `/usage`, `/archive/export`) to streaming read replicas.
3. **Host-A CPU quotas cap the three-host testbed.** On the real three-host deployment, Host A hosts PostgreSQL (`0.6 CPU` quota), MinIO (`0.25 CPU`), the receiving AP (`0.25 CPU`), and a worker (`0.25 CPU`). During scaling runs, Host A used `0.60–0.65` cores continuously against those per-unit caps while Host B used `0.22–0.25` cores and Host C `0.05` cores. Separating object storage (S3/MinIO) and the receiving AP off the database host removes I/O and CPU contention on the primary.
4. **PgBouncer trades peak single-host throughput for connection economy.** In transaction-pooling mode on one host, PgBouncer cuts peak PostgreSQL backend connections by `38 %` (`66 → 41`, max active `23 → 16`) and lock waits (`6 → 2`), at the cost of `8.89 CPU-s` proxy overhead and `-15.9 %` peak single-machine burst throughput (`2 966 → 2 494 docs/min`). Use PgBouncer when many horizontally scaled API/worker pods would otherwise exceed PostgreSQL `max_connections` (e.g., > 10 replicas); omit it on small single-zone clusters with low pod counts.
5. **Monthly partitioning preserves queue performance under history.** Pre-seeding `300 000` historical rows (`100 000` documents, `100 000` events, `100 000` completed jobs, `148.2 MiB`) changed throughput by only `-1.8 %` (`2 969 → 2 915 docs/min`) because the active queue uses partial indexes (`WHERE done_at IS NULL`) and periodic housekeeping moves completed jobs into monthly `job_history` partitions.

---

## One-machine cluster

Setup: compose profile `cluster` (2× `asp-api`, 2× `asp-ap`, 1× `asp-smp`, 1–3× `asp-worker`, PostgreSQL 18.7, MinIO, fake corner 5) on the 8-vCPU host (`WORKER_CONCURRENCY=32`, `DATABASE_MAX_CONNECTIONS=8` for API/AP/SMP and `32` for workers).

### End-to-end throughput (5× repeated batch drain)

Five consecutive runs per configuration, `300` fresh 5 KB PINT AE 1.0.5 invoices per run (`CONCURRENCY=32`, queue drained before every run). All `9 000/9 000` outbound invoices completed with `0` client errors, `0` retries, `0` requests shed, `0` jobs retried, and `0` failed webhooks across all 30 runs.

**Unrestricted workers (`WORKER_CPUS=8`, 5× 300 invoices):**

| Workers | Docs/min median (min–max, σ) | Scaling | e2e p50 / p95 / p99 / max (med) | Submit/min (med) | Submit p50 / p95 / p99 (med) | Host CPU busy (steal) |
| ------: | ---------------------------: | ------: | ------------------------------: | ---------------: | ---------------------------: | --------------------: |
| 1 | **2 765** (2 468–2 979, σ 198) | ×1.00 | 6.02 / 6.30 / 6.37 / 6.37 s | 20 285 | 92 / 171 / 191 ms | 59.6 % (2.8 %) |
| 2 | **3 170** (2 914–3 438, σ 227) | ×1.15 | 5.14 / 5.57 / 5.58 / 5.58 s | 23 178 | 46 / 179 / 230 ms | 57.6 % (1.4 %) |
| 3 | **3 021** (2 728–3 184, σ 188) | ×1.09 | 5.68 / 5.82 / 5.85 / 5.85 s | 26 050 | 44 / 187 / 225 ms | 58.8 % (1.3 %) |

**CPU-limited workers (`WORKER_CPUS=0.5`, 5× 300 invoices):**

| Workers | Docs/min median (min–max, σ) | Scaling | e2e p50 / p95 / p99 / max (med) | Submit/min (med) | Submit p50 / p95 / p99 (med) | Host CPU busy (steal) |
| ------: | ---------------------------: | ------: | ------------------------------: | ---------------: | ---------------------------: | --------------------: |
| 1 (0.5 CPU) | **1 338** (1 311–1 374, σ 29) | ×1.00 | 13.09 / 13.19 / 13.21 / 13.21 s | 26 999 | 49 / 250 / 264 ms | 33.3 % (1.3 %) |
| 2 (0.5 CPU) | **2 800** (2 743–2 961, σ 87) | ×2.09 | 6.22 / 6.32 / 6.32 / 6.32 s | 35 018 | 40 / 101 / 133 ms | 54.0 % (1.4 %) |
| 3 (0.5 CPU) | **3 317** (2 989–3 576, σ 214) | ×2.48 | 5.22 / 5.29 / 5.30 / 5.30 s | 53 417 | 35 / 50 / 57 ms | 54.0 % (1.0 %) |

*MLS and buyer-side reconciliation (unrestricted series, 15 runs = 4 500 invoices):* `4 500/4 500` outbound delivered & FTA-accepted; `4 500/4 500` inbound received, buyer-acknowledged, and FTA-accepted; business MLS `AP = 4 500`, `AB = 0`, `RE = 0`; TDD MLS `AP = 9 000`, `AB = 0`, `RE = 0`. Prometheus counter deltas summed across each 5-run block (1 500 invoices): `asp_as4_sent_total = 6 000`, `asp_tdd_reported_total = 3 000`, `asp_mls_sent_total = 1 500`, `asp_webhooks_delivered_total = 18 000`, `asp_jobs_retried_total = 0`, `asp_requests_shed_total = 0`, `asp_rate_limited_total = 0`, `asp_quota_refused_total = 0`, `asp_webhooks_failed_total = 0`.

### Latency per stage

Prometheus histogram quantiles (`p50 / p95 / p99`, 1 ms–60 s buckets) for the median-throughput unrestricted run of 300 invoices at 1, 2, and 3 workers:

| Stage (metric) | Attempts (300 inv) | 1 worker | 2 workers | 3 workers |
| -------------- | -----------------: | -------: | --------: | --------: |
| PINT AE validation (`asp_validate_seconds`) | 600 | 0.6 / 2.3 / 4.4 ms | 0.7 / 3.8 / 4.9 ms | 0.7 / 3.6 / 6.2 ms |
| AS4 build: sign, compress, encrypt (`asp_as4_build_seconds`) | 1 200 | 4.3 / 12.1 / 22.4 ms | 4.6 / 16.4 / 23.3 ms | 4.5 / 16.3 / 23.5 ms |
| AS4 send: build + HTTP + receipt verify (`asp_as4_send_seconds`) | 1 200 | 41.8 / 99.9 / 241.0 ms | 78.4 / 331.5 / 466.3 ms | 94.7 / 457.3 / 750.0 ms |
| AS4 receive: verify, decrypt (`asp_as4_receive_seconds`) | 1 200 | 4.1 / 9.7 / 20.5 ms | 4.6 / 17.6 / 23.7 ms | 4.6 / 15.3 / 23.1 ms |
| Job: send invoice (`asp_job_seconds{kind="send"}`) | 300 | 150.0 / 300.0 / 500.0 ms | 334.1 / 489.6 / 750.0 ms | 426.5 / 919.4 / 983.9 ms |
| Job: report TDD to C5 (`asp_job_seconds{kind="report"}`) | 600 | 112.9 / 241.9 / 384.6 ms | 185.7 / 407.4 / 481.5 ms | 235.5 / 482.4 / 750.0 ms |
| Job: send MLS (`asp_job_seconds{kind="mls"}`) | 300 | 38.8 / 86.0 / 193.8 ms | 79.9 / 213.8 / 244.8 ms | 145.5 / 247.7 / 437.5 ms |
| Job: deliver webhook (`asp_job_seconds{kind="webhook"}`) | 3 600 | 3.8 / 10.0 / 22.9 ms | 6.7 / 23.3 / 39.3 ms | 9.6 / 35.3 / 48.1 ms |

Adding unrestricted workers on a single 8-vCPU host increases per-stage contention against the two AP replicas and PostgreSQL even when total throughput improves slightly (`2 765 → 3 170 docs/min` at 2 workers).

### Open-loop steady-state latency

Continuous 60 s open-loop paced streams against 1 unrestricted worker (`CONCURRENCY=32`) at 50 % and 80 % of its measured median peak (`2 765 docs/min`), sampling `asp_jobs_ready` and `asp_jobs_oldest_ready_seconds` every 2 s:

| Target load (pace) | Completed | Achieved rate | Submit p50 / p95 | e2e p50 / p95 / p99 / max | Peak ready jobs | Max queue age | Host CPU (steal) | Retries / shed / failed WH |
| ------------------ | --------: | ------------: | ---------------: | ------------------------: | --------------: | ------------: | ---------------: | -------------------------: |
| 50 % (43 ms, 1 383/min) | 1 396/1 396 | **1 395 docs/min** | 9.8 / 24.8 ms | **64 / 167 / 698 / 1 120 ms** | 0 | 0.00 s | 49.8 % (4.2 %) | 0 / 0 / 0 |
| 80 % (27 ms, 2 212/min) | 2 223/2 223 | **2 221 docs/min** | 10.4 / 17.4 ms | **65 / 115 / 724 / 1 222 ms** | 0 | 0.00 s | 64.6 % (2.2 %) | 0 / 0 / 0 |

Under steady open-loop arrivals up to 80 % of single-worker capacity, queue depth stays at zero and median end-to-end completion (API submit → AS4 → buyer ack → MLS `AP` + C5 TDD `AP` → seller webhooks) is **64–65 ms** (p99 `≤ 724 ms`). This confirms that the `5–13 s` `e2e p50` figures in batch-drain runs reflect queue waiting time during an instantaneous backlog burst rather than processing latency.

### Concurrency and overload saturation

`CLIENT_MAX_CONCURRENT=64`, `--retry-for 0` (client retries disabled to expose raw server shedding), 20 s continuous unpaced submission per concurrency level (15 s recovery step), 1 unrestricted worker:

| Step | Attempted | Accepted & done | End-to-end rate | Submit p50 / p95 | e2e p50 / p95 / p99 | Peak ready jobs | Client-visible 429 / 503 | Prometheus `quota_refused` / `requests_shed` | Host CPU |
| ---- | --------: | --------------: | --------------: | ---------------: | ------------------: | --------------: | -----------------------: | -------------------------------------------: | -------: |
| `c=1` | 1 018 | 1 018 | 2 940 docs/min | 18 / 34 ms | 4.14 / 5.42 / 5.51 s | 1 687 | 0 / 0 | 0 / 0 | 68.8 % |
| `c=8` | 4 252 | 4 252 | 3 171 docs/min | 35 / 66 ms | 68.77 / 76.29 / 76.83 s | 39 434 | 0 / 0 | 0 / 0 | 82.9 % |
| `c=32` | 5 496 | 5 496 | 2 797 docs/min | 94 / 356 ms | 106.78 / 113.77 / 114.24 s | 50 624 | 0 / 0 | 0 / 0 | 78.7 % |
| `c=128` | 25 379 | 5 473 | 2 967 docs/min | 378 / 532 ms | 99.02 / 106.54 / 107.20 s | 50 508 | 2 892 / 17 014 | 2 892 / 17 135 | 82.8 % |
| `c=256` | 341 772 | 1 826 | 2 392 docs/min | 1 197 / 1 624 ms | 35.57 / 43.38 / 44.41 s | 16 816 | 615 / 339 331 | 615 / 339 590 | 81.3 % |
| `recovery (c=16)` | 3 999 | 3 999 | 2 905 docs/min | 57 / 109 ms | 73.85 / 79.77 / 80.38 s | 36 879 | 0 / 0 | 0 / 0 | 82.9 % |

At `c=128` and `c=256` (2× and 4× the per-client concurrency cap), the API cleanly sheds excess load with HTTP `429` (`asp_quota_refused_total`) and HTTP `503` (`asp_requests_shed_total`), maintaining `2 392–2 967 docs/min` of completed work with `0` transport errors, `0` failed jobs, and `100 %` completion of every accepted invoice. Immediately afterward, `recovery (c=16)` completes `3 999/3 999` invoices with `0` errors.

### Inbound AS4 (cryptographically verified receipts)

Three repetitions of `2 000` pre-built signed, gzip-compressed, AES-128-GCM encrypted AS4 user messages posted to the 2 `asp-ap` replicas (`CONCURRENCY=32`, 3 unrestricted workers running in the stack). Unlike simple substring checks, `asp-load --mode inbound` runs `peppol::as4::read_response` on every HTTP 200 response to cryptographically verify the AP's XMLDSig signature, `eb:RefToMessageId`, and SHA-256 `NonRepudiationInformation` digests:

| Run | Verified receipts | Messages/min | Latency p50 / p95 / p99 / max | Host CPU busy (steal) |
| --- | ----------------: | -----------: | ----------------------------: | --------------------: |
| Rep 1 | 2 000/2 000 | 7 591 | 226 / 596 / 694 / 765 ms | 73.9 % (1.6 %) |
| Rep 2 | 2 000/2 000 | 7 993 | 218 / 549 / 658 / 750 ms | 75.4 % (1.0 %) |
| Rep 3 | 2 000/2 000 | 7 181 | 230 / 595 / 692 / 784 ms | 75.4 % (1.2 %) |
| **Median (σ)** | **6 000/6 000** | **7 591 (σ 406)** | **226 / 595 / 692 / 765 ms** | **75.4 % (1.2 %)** |

Per replica: ~**3 795 inbound AS4 messages/min**, each verified, decrypted, PINT AE validated, and durably committed to PostgreSQL and MinIO before returning the signed receipt.

### Mixed realistic dataset and cryptographic evidence verification

`250` documents (`50` per class, interleaved round-robin, `CONCURRENCY=16`, 1 unrestricted worker) covering five realistic UAE payload classes including high-entropy incompressible 1 MB multi-line XML (`gzip` ratio 2.23×):

| Template class | Raw / gzip size | Count | Submit p50 / p95 | e2e p50 / p95 / p99 / max |
| -------------- | --------------: | ----: | ---------------: | ------------------------: |
| `5kb_invoice` (type 380) | 5 154 / 1 362 B | 50 | 41 / 115 ms | 6.64 / 6.85 / 6.92 / 6.92 s |
| `75kb_multiline` (unique lines) | 78 620 / 21 770 B | 50 | 47 / 135 ms | 6.64 / 6.85 / 6.93 / 6.93 s |
| `credit_note_381` (type 381) | 5 426 / 1 430 B | 50 | 42 / 132 ms | 6.63 / 6.84 / 6.86 / 6.86 s |
| `self_billing_389` (type 389) | 5 162 / 1 362 B | 50 | 41 / 118 ms | 6.62 / 6.84 / 6.85 / 6.85 s |
| `1mb_incompressible` (high-entropy) | 1 049 645 / 470 070 B | 50 | 81 / 154 ms | 6.65 / 6.92 / 6.94 / 6.94 s |
| **Overall** | — | **250/250** | — | **2 136 docs/min** (p50 6.63 s, p95 6.85 s, p99 6.93 s; CPU 55.6 %, steal 0.7 %) |

*Reconciliation and cryptographic `/evidence` audit:* `250/250` outbound delivered (`MLS AP = 250`, `AB = 0`) and FTA-accepted (`TDD MLS AP = 500`). Running `asp-load --mode verify-evidence --ap-cert secrets/ap.pem --c5-cert secrets/c5.pem` against the JSONL manifest verified **250/250** business-document receipts **and** **250/250** C5 TDD receipts (`1 500` SHA-256 NRI digests checked, `250` `eb:RefToMessageId` matches, `0` missing or invalid).

### Multi-tenant noisy-neighbor isolation

Two unrestricted workers with `CLIENT_MAX_CONCURRENT=8` and `RATE_LIMIT_PER_MINUTE=300`. A well-behaved tenant (`Normal Tenant 1`, 60 invoices paced at 250 ms = 240/min, `--retry-for 0`) runs first solo and then simultaneously while:
* `Noisy Tenant` hammers `POST /v1/documents` from 24 concurrent threads (`48 421` requests: `121` HTTP 202, `48 300` HTTP 429 rate-limited/quota-refused); and
* `Bad Webhook Tenant` submits 30 invoices whose webhook endpoint stalls for `1.5 s` and returns HTTP `500` (`179` failed webhook attempts during the window).

| Scenario (`Normal Tenant 1`) | Completed | Client errors | e2e p50 | e2e p95 | e2e p99 |
| ---------------------------- | --------: | ------------: | ------: | ------: | ------: |
| Solo baseline | 60/60 | 0 | 274 ms | 520 ms | 576 ms |
| Concurrent with noisy tenant + slow failing webhooks | **60/60** | **0** | **233 ms** | **1 767 ms** | **2 129 ms** |

Per-client rate buckets, concurrency slots, and fair-lane job claiming (`jobs_lanes` by `(priority, client_id, run_at)`) prevent starvation: the unaffected tenant experiences zero errors and an unchanged median latency (`233 ms`), with tail latency elevated to `2.13 s` p99 due to shared worker/DB load.

### Negative business cases under load

Concurrent submission of mixed valid, invalid, duplicate, conflicting, C5-rejected, C3-rejected (with automatic Withdraw TDD `TDT-006=W`), and failing-webhook documents against 2 workers:

| Case | Submitted | HTTP outcome | Reconciled DB state |
| ---- | --------: | ------------ | ------------------- |
| Valid invoices (incl. originals for dup/conflict) | 60 | 60 × `202 Accepted` | 60 outbound `delivered`/`accepted`; 60 inbound `validated`/`accepted` |
| Invalid PINT AE totals (`malformed_invalid.xml`) | 20 | 20 × `422 Unprocessable Entity` | 20 outbound `rejected`, 0 AS4 transmissions, 0 TDDs |
| Exact duplicate (`Idempotency-Key` + same body) | 10 | 10 × `200 OK` (same ID) | 0 duplicate rows or transmissions |
| Conflicting `Idempotency-Key` (different body) | 10 | 10 × `409 Conflict` | 0 mutations to original documents |
| Failing webhook client (HTTP 500 endpoint) | 5 | 5 × `202 Accepted` | 5 outbound `delivered`/`accepted` (webhook failures do not block AS4 or FTA); 25 recorded retry rows in `webhook_events` (`25` HTTP 500 hits) |
| Corner 5 negative MLS `RE` (`verdict=RE`) | 10 | 10 × `202 Accepted` | 10 outbound + 10 inbound reconciled to `fta_state=rejected` |
| C3 negative MLS `RE` → Withdraw `TDD(W)` | 5 | 5 × `202 Accepted` | After initial C5 acceptance, C3 inbound rows triggered signed AS4 MLS `RE` → C2 automatically dispatched Withdraw TDD (`TDT-006=W`) → 5/5 reconciled to `state=failed`, `fta_state=withdrawn`, 5/5 `tdd_attempts (kind='W', mls_code='AP')`, 5/5 `GET /evidence?part=tdd_withdraw` HTTP 200 with signed receipt |
| **Unexpected responses / dead jobs** | — | **0 unexpected** | **0 dead jobs** (`outbound_total=100`, `inbound_total=80`) |

### Non-empty database stability (300 000 historical rows)

400-invoice burst (`CONCURRENCY=32`, 1 unrestricted worker) on an empty database vs the same stack after pre-seeding `300 000` historical rows (`100 000` delivered documents, `100 000` document events, `100 000` completed jobs; `ANALYZE` run; DB size `148.2 MiB`):

| Database state | Total rows (docs / events / jobs) | End-to-end rate | Delta | e2e p50 / p95 |
| -------------- | --------------------------------- | --------------: | ----: | ------------: |
| Empty | 0 / 0 / 0 | 2 969 docs/min | — | 7.73 / 7.86 s |
| Pre-seeded (+300k historical) | 100 800 / 104 400 / 106 403 (`148.2 MiB`) | **2 915 docs/min** | **-1.8 %** | 7.59 / 8.05 s |

### PostgreSQL profile, PgBouncer, and capacity economics

`1 000` fresh 5 KB invoices (`CONCURRENCY=32`, 1 unrestricted worker, 2 API, 2 AP, 1 SMP, MinIO, fake C5), comparing direct PostgreSQL 18.7 against PgBouncer 1.26.1 in transaction-pooling mode (`DATABASE_PGBOUNCER=on`):

| Metric (per 1 000 completed invoices) | Direct PostgreSQL 18.7 | PgBouncer 1.26.1 (tx pooling) |
| ------------------------------------- | ---------------------: | ----------------------------: |
| End-to-end throughput | **2 966 docs/min** | 2 494 docs/min (-15.9 %) |
| Submit p50 / e2e p50 / p95 / p99 | 67 ms / 18.95 / 19.45 / 19.46 s | 105 ms / 22.06 / 23.21 / 23.22 s |
| PG connections (max total / max active / avg active) | 66 / 23 / 8.0 | **41 / 16 / 7.5** (-38 % backends) |
| Peak waiting locks / timed & requested checkpoints | 6 / 0 & 0 | 2 / 0 & 0 |
| Committed transactions / buffer cache hit ratio | 111 152 / 100.00 % | 109 885 / 100.00 % |
| WAL generated (rate) | 104.5 MiB (5.17 MiB/s) | 104.7 MiB (4.35 MiB/s) |
| Database size growth | **+60.7 MiB** (~62.2 KiB/invoice) | **+60.9 MiB** (~62.4 KiB/invoice) |
| MinIO growth (objects) | **+44.4 MiB** (**7 000 objects**, 7/invoice) | **+44.4 MiB** (**7 000 objects**, 7/invoice) |
| Total compute (CPU-seconds / 1 000 invoices) | **125.8 CPU-s** (PG 51.5, worker 22.0, APs 23.7, C5 14.8, MinIO 10.5, APIs 3.3) | **141.8 CPU-s** (PG 55.6, worker 22.4, APs 24.7, C5 15.4, MinIO 11.6, PgBouncer 8.9, APIs 3.2) |
| Container network I/O (RX / TX across stack) | 317.6 / 320.8 MiB | 473.3 / 476.5 MiB |

Storage economics per **1 000 000** standard 5 KB invoices (both directions + TDDs + signed receipts + events, sealed with XChaCha20-Poly1305): ~**61 GiB** PostgreSQL tables/indexes (plus WAL archiving) and ~**44 GiB** (`7 000 000` objects) in S3/MinIO object storage over the mandatory 7-year UAE retention window (`RETENTION_YEARS >= 7`).

### Idle memory per service

Captured after the unrestricted 5× and inbound AS4 series had completely drained (`asp_jobs_ready = 0`, 3 s settle):

| Container | Process `VmRSS` | Peak `VmHWM` | Cgroup `MemoryCurrent` |
| --------- | --------------: | -----------: | ---------------------: |
| `asp-api` (2 replicas) | 33.1–35.7 MiB | 33.3–35.7 MiB | 18.1–20.9 MiB |
| `asp-ap` (2 replicas) | 39.8–44.2 MiB | 42.0–46.5 MiB | 24.8–29.0 MiB |
| `asp-worker` (3 replicas) | 41.7–43.7 MiB | 47.8–48.4 MiB | 27.8–29.5 MiB |
| `asp-smp` (1 replica) | 15.5 MiB | 15.5 MiB | 2.4 MiB |
| `minio` | 379.2 MiB | 379.2 MiB | 586.2 MiB |
| `postgres` (PG 18.7) | 39.1 MiB (postmaster) | 39.1 MiB | 869.1 MiB (incl. shared buffers & page cache) |
| `fake-c5` (in-memory test peer) | 199.9 MiB | 201.3 MiB | 187.7 MiB |

---

## Production-parity and micro-benchmarks

### SMP discovery (250 signed participants) and OCSP/CRL revocation

Release-mode measurements against PostgreSQL 18.7 with locally signed SMP XML metadata (RSA-2048 XMLDSig verification on every cold miss) and a local test-PKI OCSP responder + CRL server:

| Benchmark (`cargo test --release -- --ignored`) | Count | Throughput | p50 | p95 | p99 | max | Notes |
| ----------------------------------------------- | ----: | ---------: | --: | --: | --: | --: | ----- |
| `smp_250_participants_cold_vs_warm` — cold (250 distinct participants) | 250 | 183.0/s | 5.26 ms | 7.23 ms | 8.59 ms | 14.04 ms | HTTP + XMLDSig verify + DB cache write |
| `smp_250_participants_cold_vs_warm` — warm (sequential) | 250 | 5 503/s | 0.175 ms | 0.251 ms | 0.308 ms | 0.467 ms | Shared cache hit |
| `smp_250_participants_cold_vs_warm` — warm (concurrency 16) | 250 | 18 881/s | 0.434 ms | 1.034 ms | 1.196 ms | 1.329 ms | Concurrent cache hits |
| `ocsp_crl_cold_vs_warm_vs_disabled` — disabled | 1 000 | 54 140/s | 0.018 ms | 0.026 ms | 0.033 ms | 0.145 ms | Baseline (`PEPPOL_REVOCATION_CHECK=off`) |
| `ocsp_crl_cold_vs_warm_vs_disabled` — cold OCSP | 100 | 263.7/s | 3.44 ms | 5.27 ms | 12.45 ms | 14.15 ms | 100 OCSP responder calls, 0 CRL |
| `ocsp_crl_cold_vs_warm_vs_disabled` — warm cache | 1 000 | 15 360/s | 0.063 ms | 0.091 ms | 0.105 ms | 0.176 ms | 0 network calls (+45 µs median vs disabled) |

Warm revocation checks add `+45 µs` median latency per check (`+180 µs` across 4 AS4 legs per invoice); cold OCSP misses add `3.44 ms` and cold signed SMP misses add `5.26 ms`, amortized across cache TTLs (`SMP_LOOKUP_CACHE_SECS`, OCSP `nextUpdate`).

### PostgreSQL limits and queue claims

`cluster::limits_and_claims_throughput` (release build, 32 concurrent tasks, PostgreSQL 18.7 on the 8-vCPU host):

| Operation | Measured throughput | Operations per invoice | Effective headroom vs 3 170 docs/min (52.8 inv/s) |
| --------- | ------------------: | ---------------------: | ------------------------------------------------: |
| Rate-limit decisions (1 000 keys) | 24 404/s | 2 (submit + buyer ack) | ~231× |
| Rate-limit decisions (1 hot key) | 17 678/s | 2 | ~167× |
| Concurrency slot acquire + release (100 keys) | 6 389/s | ~6 (API + AP + outbound send) | ~20× |
| Job claims of 16 (5 000 queued jobs, 1 claimer) | 272 claims/s (**4 352 jobs/s**) | 16 jobs | ~5.2× (single claimer) |

Accounting for per-invoice operation multiplicity (rather than raw 1:1 comparisons), PostgreSQL rate-limit and quota tables provide 20×–231× headroom above single-host throughput without requiring Redis, while single-claimer batch job claiming (`4 352 jobs/s`) provides ~5× headroom and scales across multiple workers via `FOR UPDATE SKIP LOCKED`.

### Criterion micro-benchmarks (single core, 95 % CI)

`cargo bench -p peppol --bench peppol` and `cargo bench -p fiscenvo-asp --bench pint` on the quiet 8-vCPU host (30 samples per benchmark; `[low median high]` 95 % bootstrap confidence intervals):

**Peppol XML / C14N / AS4 / SMP (`crates/peppol/benches/peppol.rs`):**

| Operation | 5 KB (`5 154 B` → `11 099 B` AS4 wire) | 1 MB repetitive (`1 049 154 B` → `16 883 B` wire) | 1 MB incompressible (`1 049 853 B` → `484 823 B` wire) |
| --------- | -------------------------------------: | ------------------------------------------------: | -----------------------------------------------------: |
| XML parse (strict parser) | 37.2 µs `[36.1–38.6 µs]` (132 MiB/s) | 8.55 ms `[8.29–8.85 ms]` (117 MiB/s) | 4.68 ms `[4.39–5.00 ms]` (214 MiB/s) |
| Exclusive C14N | 56.7 µs `[55.3–58.6 µs]` (87 MiB/s) | 12.31 ms `[12.02–12.65 ms]` (81 MiB/s) | 6.48 ms `[6.31–6.67 ms]` (154 MiB/s) |
| AS4 build (SBDH, RSA-2048 sign, gzip, AES-128-GCM, RSA-OAEP) | 2.11 ms `[2.07–2.15 ms]` | 3.60 ms `[3.51–3.69 ms]` | **23.06 ms** `[22.76–23.38 ms]` (43.4 MiB/s) |
| AS4 receive (verify, RSA-OAEP + AES-GCM decrypt, gunzip) | 2.00 ms `[1.95–2.05 ms]` | 2.19 ms `[2.13–2.26 ms]` | **5.06 ms** `[4.96–5.16 ms]` (198 MiB/s) |
| Signed AS4 receipt (`build_receipt`) | 1.84 ms `[1.81–1.88 ms]` | — | — |
| SMP sign metadata / SMP verify metadata | 1.96 ms `[1.90–2.02 ms]` / 102.4 µs `[100.8–104.0 µs]` | — | — |

The repetitive 1 MB fixture collapses 62× under gzip (`16.9 KB` wire) so its AS4 receive (`2.19 ms`) is nearly identical to 5 KB (`2.00 ms`). The realistic high-entropy 1 MB incompressible fixture (`484.8 KB` wire, 2.17× ratio) exposes true compression and encryption cost (`23.06 ms` build, `5.06 ms` receive).

**PINT AE parse + Schematron-equivalent rule validation (`crates/asp/benches/pint.rs`):**

| Fixture | Median `[95 % CI]` | Throughput | Path exercised |
| ------- | -----------------: | ---------: | -------------- |
| `5KB_105` | **79.2 µs** `[76.1–82.6 µs]` | 62.1 MiB/s | Passes PINT AE 1.0.5 directly |
| `5KB_104_fallback` | **113.0 µs** `[110.1–116.4 µs]` | 45.9 MiB/s | Fails 1.0.5 (`ibr-sr-67`), falls back and passes 1.0.4 |
| `100KB_multiline` | **1.30 ms** `[1.25–1.34 ms]` | 76.1 MiB/s | Unique multi-line commercial invoice |
| `1MB_incompressible` | **9.24 ms** `[8.77–9.85 ms]` | 108.2 MiB/s | High-entropy 1 MB multi-line invoice |

---

## High availability and rolling upgrades

### Simulated multi-host scaling (5× repeated, 1 ms and 5 ms delay)

`scripts/bench-hosts.sh`: 1–3 all-in-one host containers (`fiscenvo-asp serve`, `1 CPU` / `1 GiB` each), a separate 2-CPU PostgreSQL 18.7 container (`BLOB_STORE=db`, no MinIO), and fake corner 5 on a shared Docker network with `tc netem` adding `1 ms` (2 ms DB RTT, neighboring AZs) or `5 ms` (10 ms DB RTT, cross-region/remote managed DB) per egress packet. Five repetitions of `150` invoices (`CONCURRENCY=32`) for every host count (30 runs total, all `150/150` completed):

**1 ms per packet (2 ms host ↔ database RTT):**

| Hosts (1 CPU each) | Docs/min median (min–max, σ) | Scaling | e2e p50 / p95 / p99 (med) | Submit p50 / p95 (med) |
| -----------------: | ---------------------------: | ------: | ------------------------: | ---------------------: |
| 1 | **1 165** (1 039–1 185, σ 60) | ×1.00 | 6.97 / 7.60 / 7.61 s | 279 / 397 ms |
| 2 | **1 630** (1 534–1 681, σ 59) | ×1.40 | 4.91 / 5.40 / 5.40 s | 364 / 534 ms |
| 3 | **1 380** (1 310–1 387, σ 33) | ×1.18 | 5.68 / 6.33 / 6.37 s | 497 / 744 ms |

**5 ms per packet (10 ms host ↔ database RTT):**

| Hosts (1 CPU each) | Docs/min median (min–max, σ) | Scaling | e2e p50 / p95 / p99 (med) | Submit p50 / p95 (med) |
| -----------------: | ---------------------------: | ------: | ------------------------: | ---------------------: |
| 1 | **545** (525–549, σ 9) | ×1.00 | 15.14 / 15.98 / 16.02 s | 589 / 760 ms |
| 2 | **1 085** (1 076–1 102, σ 11) | ×1.99 | 7.33 / 8.00 / 8.05 s | 497 / 671 ms |
| 3 | **1 503** (1 311–1 515, σ 87) | ×2.76 | 5.14 / 5.75 / 5.79 s | 466 / 696 ms |

At 1 ms delay, 2 hosts already saturate the 2-CPU database container, so a 3rd host increases contention (`1 630 → 1 380 docs/min`). At 5 ms delay (10 ms DB RTT), each host is network-latency-bound rather than DB-CPU-bound, so scaling 1 → 2 → 3 hosts is nearly linear (`×1.00 → ×1.99 → ×2.76`).

### PostgreSQL 18 streaming-replica failover and backup restore

Live failover test with PostgreSQL 18.7 streaming replication (`wal_level=replica`, `hot_standby=on`, replication state verified `streaming`) behind a TCP router, `fiscenvo-asp:dev serve` (`JOB_LEASE_SECS=15`), under continuous 5 docs/s paced traffic (`40 s`, `CONCURRENCY=8`, `--retry-for 120`):

| Metric | Measured result |
| ------ | --------------- |
| Fault injected at `t = +12 s` | `SIGKILL` primary PG container, cut active connections, run `pg_ctl promote -W` on standby |
| Standby read-write promotion time | **0.28 s** |
| ASP `/readyz` returning HTTP 200 after primary kill | **0.70 s** |
| Invoices accepted & completed end to end | **200/200** (`exit_code=0`, 5 automatic client retries under `Idempotency-Key`) |
| Post-failover DB consistency | 200 outbound done, 200 distinct inbound, **0** lost, **0** duplicates, **0** double events, **0** lease reclaims |
| `pg_basebackup -Fp -Xs -c fast` + restore to fresh PG 18 instance | **4.29 s**, **100 % exact row-count match** across `documents`, `transmissions`, and `document_events` |

### Graceful SIGTERM rolling-upgrade drain

Release image (`fiscenvo-asp:dev`), 2 workers, `40` invoices (`CONCURRENCY=8`) with fake corner 5 injecting `1 500 ms` delay so jobs are guaranteed mid-flight when `SIGTERM` is sent to `worker-1` at `t = +3 s`:

| Metric | Measured result |
| ------ | --------------- |
| `worker-1` graceful drain & exit time | **0.87 s** |
| Invoices completed end to end | **40/40** (`exit_code=0`) |
| Lost / duplicated / double events / lease reclaims | **0 / 0 / 0 / 0** (leases released cleanly on shutdown) |

---

## Real hosts (three-continent deployment)

### Topology, geolocation, and pairwise RTT matrix

Three shared cloud VMs spanning three continents plus the load driver host in Europe, deployed in `/opt/asp-test` as unprivileged transient `systemd` units (`TOKIO_WORKER_THREADS=2`, `GOMAXPROCS=2`) with mutual-TLS 1.3 `asp-link` tunnels on ports `18000–18999`. No packages, firewalls, sysctls, or existing host services were modified.

| Role | Approximate location | Hardware & OS | Services & CPU/RAM quotas | Total CPU quota |
| ---- | -------------------- | ------------- | ------------------------- | --------------: |
| **Host A** (DB + S3 + Rx AP) | São Paulo, Brazil | 8 vCPU EPYC 9354P, 31.3 GiB, Debian 13 (Linux 6.12) | PostgreSQL 17.12 `0.6 / 3 GiB`; MinIO `0.25 / 1 GiB`; receiving `asp-ap` `0.25 / 512 MiB`; `asp-worker` `0.25 / 1 GiB`; tunnels `0.55` | 1.90 CPU |
| **Host B** (API + Tx AP + C5) | Boston, United States | 8 vCPU EPYC 9354P, 31.3 GiB, Debian 13 (Linux 6.12) | `asp-api` `0.8 / 1 GiB`; sending `asp-ap` `0.6 / 1 GiB`; `asp-smp` `0.1 / 256 MiB`; `asp-worker` `0.8 / 1 GiB`; fake C5 `0.3 / 512 MiB`; tunnels `0.70` | 3.30 CPU |
| **Host C** (worker, outbound-only) | Frankfurt, Germany | 2 vCPU EPYC 9354P, 7.7 GiB, Ubuntu 26.04 (Linux 7.0) | `asp-worker` `0.7 / 1 GiB`; tunnels `0.30` | 1.00 CPU |
| **Load driver** | Düsseldorf, Germany | 8 vCPU EPYC 9355P, 31.3 GiB, Ubuntu 26.04 (Linux 7.0) | `asp-load` + signed webhook receiver | — |

**Measured pairwise ICMP RTT matrix (`ping -c 10`, ms):**

| Link | Geographic span | min | avg | max | mdev |
| ---- | --------------- | --: | --: | --: | ---: |
| **Host A ↔ Host B** (DB ↔ API/C5) | São Paulo ↔ Boston | 116.05 ms | **116.26 ms** | 116.59 ms | 0.20 ms |
| **Host A ↔ Host C** (DB ↔ Worker C) | São Paulo ↔ Frankfurt | 207.93 ms | **208.37 ms** | 209.30 ms | 0.40 ms |
| **Host B ↔ Host C** (API/C5 ↔ Worker C) | Boston ↔ Frankfurt | 91.83 ms | **92.15 ms** | 92.76 ms | 0.30 ms |
| **Driver ↔ Host A** (webhooks from A) | Düsseldorf ↔ São Paulo | 208.93 ms | **209.14 ms** | 209.65 ms | 0.23 ms |
| **Driver ↔ Host B** (API submissions) | Düsseldorf ↔ Boston | 85.35 ms | **85.59 ms** | 86.31 ms | 0.27 ms |
| **Driver ↔ Host C** (webhooks from C) | Düsseldorf ↔ Frankfurt | 3.84 ms | **4.31 ms** | 5.28 ms | 0.50 ms |

**Why real-host throughput is ~160 docs/min vs ~3 170 docs/min on one host:** Because Host B (API, Boston) sits **116.3 ms** across the Americas from Host A (PostgreSQL + MinIO, São Paulo), every submission incurs ~26 sequential database round trips (`~3.0 s` network propagation time alone before local processing, giving the observed `3.26–3.34 s` submit p50), and every job claim, AS4 receipt write, and MinIO upload from Host B or Host C (`208.4 ms` from São Paulo) pays trans-oceanic latency in addition to Host A's `0.6 CPU` PostgreSQL cap. On the same architecture in a single region (`≤ 1–2 ms` RTT), the simulated multi-host runs show `1 165–1 630 docs/min` on 1–2 CPU hosts and `2 765–3 170 docs/min` on an unrestricted 8-vCPU host.

### End-to-end scaling (3× repeated, 1–3 worker hosts)

Three repetitions of `150` invoices (`CONCURRENCY=16`) per worker configuration (`1 350` invoices total across 9 runs; `1 350/1 350` outbound delivered & FTA-accepted, `1 350/1 350` inbound acknowledged & FTA-accepted, `MLS AP = 1 350`, `AB = 0`, `TDD MLS AP = 2 700`, `0` errors, `0` retries):

| Workers on | Docs/min median (min–max, σ) | e2e p50 / p95 / p99 (med) | Submit/min (med) | Submit p50 / p95 (med) | ASP cores (host busy %) — A / B / C |
| ---------- | ---------------------------: | ------------------------: | ---------------: | ---------------------: | ----------------------------------: |
| A | **158** (129–170, σ 21.1) | 19.3 / 29.6 / 30.8 s | 223 | 3.33 / 7.18 s | 0.65 (12.4 %) / 0.22 (5.5 %) / 0.00 (8.0 %) |
| A, B | **161** (149–167, σ 9.1) | 16.4 / 25.0 / 26.2 s | 267 | 3.26 / 4.63 s | 0.61 (12.0 %) / 0.25 (6.0 %) / 0.00 (6.2 %) |
| A, B, C | **156** (151–160, σ 4.2) | 18.6 / 25.7 / 27.5 s | 222 | 3.34 / 4.72 s | 0.60 (13.2 %) / 0.25 (5.5 %) / 0.05 (10.2 %) |

Per-stage latency on the median 3-host run (`150` invoices, `156.4 docs/min`, `0` job retries, `0` webhook failures):

| Stage | Attempts | p50 | p95 | p99 |
| ----- | -------: | --: | --: | --: |
| PINT AE validation | 300 | 0.6 ms | 2.4 ms | 70.0 ms |
| AS4 build | 600 | 6.6 ms | 131.6 ms | 226.3 ms |
| AS4 send (build + WAN HTTP + receipt verify) | 600 | 494.6 ms | 3 911.3 ms | 4 879.0 ms |
| AS4 receive | 600 | 4.1 ms | 10.0 ms | 100.0 ms |
| Job: send invoice | 150 | 945.7 ms | 15.0 s | 27.0 s |
| Job: report TDD to C5 | 300 | 1.30 s | 18.5 s | 27.7 s |
| Job: send MLS | 150 | 735.3 ms | 9.20 s | 22.5 s |
| Job: deliver webhook (to Düsseldorf) | 1 800 | 337.4 ms | 903.8 ms | 2 033.3 ms |

### Sustained 30-minute chaos soak

Continuous paced submission stream (`SOAK_DURATION=1800`, `SOAK_PACE_MS=550`, `CONCURRENCY=16`) over `1 844.8 s` (`3 056/3 056` accepted and completed; `421` automatic client retries under `Idempotency-Key`; `0` client errors; overall `~99.4 docs/min` across outages; overall DB-recorded e2e `p50 5.70 s`, `p95 12.71 s`, `p99 23.03 s`, `max 113.89 s`). Host A `worker` + `ap` and Host B `api` + `ap` + `smp` were **never restarted** across the entire run.

During active submission, the host CPU busy / steal averages (sampled across `0–1 910 s`) were: Host A `15.9 %` busy (`8.35 %` VM steal), Host B `6.1 %` busy (`2.53 %` steal), Host C `9.3 %` busy (`5.37 %` steal).

**Healthy vs per-fault window breakdown** (documents grouped by submission timestamp into `[fault_start - 5 s, fault_end + 30 s]`; recovery check threshold `due_jobs <= 5 AND inflight <= 20`):

| Window / fault | Window (`t` s) | Docs (`n`) | DB e2e p50 / p95 / p99 / max | Client retries (same key) | Leases reclaimed | Leader lease (`holder`, token) | Notes & recovery |
| -------------- | -------------- | ---------: | ---------------------------: | ------------------------: | ---------------: | ------------------------------ | ---------------- |
| **Healthy windows (combined)** | non-fault | 2 187 | **5.88 / 12.90 / 19.65 / 70.60 s** | 0 | 0 | stable | Normal steady-state across 116 ms DB RTT |
| **Fault 1:** B↔A lag 150–300 ms + 3 % drop (`67 s`) | 122–189 s | 90 | 5.82 / 50.54 / 68.97 / 72.25 s | 80 | 2 | stayed A (1) | In-flight returned to 6 within 21 s (`due_jobs` stayed 10 under 109/min steady load) |
| **Fault 2:** `SIGKILL` worker + tunnels on C (`99 s`) | 495–594 s | 243 | 4.38 / 7.64 / 10.96 / 13.01 s | 0 | 4 | stayed A (1) | Zero client-visible errors; A & B workers absorbed load seamlessly |
| **Fault 3:** `SIGTERM` rolling drain worker on B (`149 s`; API untouched) | 908–1 057 s | 334 | 4.30 / 9.11 / 10.22 / 11.24 s | 0 | **0** | stayed A (1) | Clean graceful drain — zero reclaims, zero client errors |
| **Fault 4:** PostgreSQL stop & restart on A (`107 s`) | 1 363–1 470 s | 174 | 6.60 / 15.61 / 59.69 / 62.03 s | 159 | 27 | **A → B (1 → 2)** | Leader failed over cleanly; all 159 retries idempotent |
| **Fault 5:** MinIO outage on A (`119 s` incl. restart; `45 s` stopped) | 1 777–1 896 s | 28 | 4.91 / 113.78 / 113.89 / 113.89 s | 182 | 0 | stayed B (2) | **3 signed receipts** buffered in `peer_acceptances` during outage; caught up in **3 s** after MinIO return |
| **Fault 6:** B↔A network partition (`116 s`; `40 s` cut) | 1 904–2 020 s | post-submit | — | — | 0 | **B → C (2 → 3)** | Landed after `1 844.8 s` submission end (due to strict `due_jobs<=5` wait timers on Faults 1–4); triggered live leader failover B → C during evidence-read traffic |
| **Fault 7:** Fake C5 45 s HTTP 503 + 30 s 2 000 ms delay | 2 028–2 106 s | post-submit | — | — | 0 | stayed C (3) | Landed post-submit; live C5 slowness (`1 500 ms` delay) under active load was separately verified in the release `SIGTERM` rolling-drain test |

*Note on Faults 6–7 timing:* Because steady-state 109 docs/min traffic naturally holds `10–36` due webhook/report jobs in flight, the `due_jobs <= 5` catch-up gate on Faults 1–4 waited its full 180 s poll budget before advancing, pushing Faults 6 and 7 past the `1 800 s` submission cutoff. Fault 6 still exercised live cross-host leader failover (`b-worker` token 2 → `c-worker` token 3) and `/evidence` 503 recovery; live write-path resilience during C5 slowness is additionally covered in [Graceful SIGTERM rolling-upgrade drain](#graceful-sigterm-rolling-upgrade-drain).

### Uninterrupted memory, file descriptors, and storage growth

Sampled every 60 s across `0–3 006 s` (`45` samples) on the **five services that were never restarted** (single PID verified across all 45 samples):

| Uninterrupted service | Single PID verified | `VmRSS` range (end) | Peak `VmHWM` | Cgroup `MemoryCurrent` | Open FDs |
| --------------------- | ------------------- | ------------------: | -----------: | ---------------------: | -------: |
| Host A `asp-worker` | yes (1 PID) | 17.9–34.0 MiB (32.9 MiB) | 35.2 MiB | 2.5–18.8 MiB | 15–108 |
| Host A `asp-ap` (receiving) | yes (1 PID) | 16.6–24.9 MiB (24.2 MiB) | 24.9 MiB | 2.2–9.9 MiB | 11–44 |
| Host B `asp-api` | yes (1 PID) | 17.8–24.7 MiB (24.6 MiB) | 24.7 MiB | 2.9–10.8 MiB | 17–77 |
| Host B `asp-ap` (sending) | yes (1 PID) | 16.6–25.2 MiB (24.5 MiB) | 25.2 MiB | 2.2–10.4 MiB | 11–43 |
| Host B `asp-smp` | yes (1 PID) | 16.6–16.8 MiB (16.8 MiB) | 16.8 MiB | 2.1–2.1 MiB | 11–14 |

Storage growth across `3 056` soak invoices on Host A: PostgreSQL `9.7 → 177.5 MiB` (`+167.8 MiB`, `54.9 MiB / 1 000 inv`); MinIO `59.9 → 195.2 MiB` (`+135.3 MiB`, `44.3 MiB / 1 000 inv`).

### Real-host totals and cryptographic evidence verification

| Check | Scaling (3×3 runs) | 30-min chaos soak | Combined |
| ----- | -----------------: | ----------------: | -------: |
| Outbound invoices delivered & FTA-accepted | 1 350/1 350 | 3 056/3 056 | **4 406/4 406** |
| Inbound copies (distinct, buyer-acked, FTA-accepted) | 1 350/1 350 | 3 056/3 056 | **4 406/4 406** |
| Business MLS `AP` / `AB` / `RE` | 1 350 / 0 / 0 | 3 056 / 0 / 0 | **4 406 / 0 / 0** |
| TDD MLS `AP` / `AB` / `RE` | 2 700 / 0 / 0 | 6 112 / 0 / 0 | **8 812 / 0 / 0** |
| Unique TDDs received by corner 5 (repeats under new ID) | 2 700 (0) | 6 112 (0; 3 dup MessageIds dropped) | **8 812 (0)** |
| Double lifecycle events / dead jobs / bad webhook signatures | 0 / 0 / 0 | 0 / 0 / 0 | **0 / 0 / 0** |
| Leases reclaimed / revocation-refresh periods run once | 0 / 3 | 33 / 16 | 33 / 19 |
| Cryptographic `/v1/documents/{id}/evidence?part=all` verify (AP + C5 certs) | — | **3 056/3 056** (3 055 first pass + 1 after driver-tunnel restart; **3 056** AP XMLDSig receipts, **3 056** C5 TDD XMLDSig receipts, **3 056** `RefToMessageId` matches, **18 336** SHA-256 NRI digests, **0** crypto failures) | **100 % verified** |
| Post-run host cleanup comparison (`snapshot before` vs `after`) | — | All `asptest-*` units, `/opt/asp-test`, `asptest` user removed; **16/16** existing owner services verified `same` across Hosts A, B, and C | **100 % clean** |

*Note on Prometheus counters after soak:* Because `b-worker` and `c-worker` were restarted during Faults 2–3, their in-process Prometheus counters reset at restart; all totals above come from authoritative PostgreSQL queries (`asp-hosts.sh check`) and corner 5's `/stats`.

---

## Scope boundaries and accreditation requirements

What these benchmarks verify vs what requires external accreditation infrastructure:

* **Verified here (release builds, real PostgreSQL 17/18 & MinIO, cryptographic verification):** PINT AE 1.0.5/1.0.4 parsing and rule validation; full AS4 XMLDSig + gzip + AES-128-GCM + RSA-OAEP build/receive; non-repudiation receipt verification (both receiving AP and corner 5 TDD receipts); MLS `AP`/`RE` and automatic Withdraw TDD (`TDT-006=W`); multi-tenant rate/concurrency isolation; PgBouncer transaction pooling; PostgreSQL 18 streaming-replica failover and `pg_basebackup` restore; graceful `SIGTERM` drain; local signed SMP discovery (250 participants) and local test-PKI OCSP/CRL revocation; and three-continent fault injection.
* **Excluded from default `cargo test` (34 `#[ignore]` tests, run on demand):**
  * **Interop in Docker (5 tests):** `peppol::interop_oxalis`, `asp::interop_oxalis_inbound` (Oxalis-NG, `make interop`), `asp::interop_phoss` (phoss AP, `make interop-phoss`), `asp::interop_domibus`, `asp::interop_phase4` (`make interop-edelivery`).
  * **Official artefacts with Java/Saxon (14 tests):** `official`, `official_real_world`, `pint_differential`, `json_documents` (PINT AE), `official_rules` (10, the other specifications, five of them on JSON documents) (requires Java/Saxon/xmllint; `make official`, `make pint-diff`).
  * **Official rules on an invoice of 10 MB (1 test):** `testbed` (requires the network; `make official`).
  * **Live public Peppol SML / DigiCert OCSP network checks (2 tests):** `discovery_live`, `ocsp_live` (requires outbound internet to production SML/SMP/OCSP).
  * **Docker container chaos tests (8 tests):** `chaos_docker` (requires `scripts/chaos.sh`).
  * **On-demand release micro/parity measurements (4 tests):** `pint::measure_fixture_validation`, `discovery::smp_250_participants_cold_vs_warm`, `revocation::ocsp_crl_cold_vs_warm_vs_disabled`, `cluster::limits_and_claims_throughput` (the last three are measured above).
* **Requires real UAE FTA / OpenPeppol accreditation (cannot be benchmarked locally):**
  * Live UAE FTA Corner 5 endpoint throughput, queuing, and MLS turnaround SLAs.
  * Production OpenPeppol AP/SMP PKI certificates, live SML DNS/BDXL resolution, and external CA OCSP/CRL latency.
  * EmaraTax accreditation APIs and live multi-ASP production routing across distinct third-party Peppol Access Points.
  * External TLS/mTLS termination proxy latency (handled by ingress/nginx/Envoy in production).

---

## Reproduce

```sh
# 1. Build release image and load generator
docker build --build-arg JOBS=3 -t fiscenvo-asp:dev .
cargo build --release --locked -j 3 -p asp-load

# 2. Micro-benchmarks (single core, criterion)
cargo bench --locked -j 3 -p peppol --bench peppol
cargo bench --locked -j 3 -p fiscenvo-asp --bench pint

# 3. Production-parity release measurements (against throw-away PostgreSQL 18)
DATABASE_URL_TEST=postgres://asp:pw@127.0.0.1:15449/asp_test_bench \
  cargo test --release --locked -p fiscenvo-asp --test discovery smp_250_participants_cold_vs_warm -- --ignored --nocapture
DATABASE_URL_TEST=postgres://asp:pw@127.0.0.1:15449/asp_test_bench \
  cargo test --release --locked -p fiscenvo-asp --test revocation ocsp_crl_cold_vs_warm_vs_disabled -- --ignored --nocapture
DATABASE_URL_TEST=postgres://asp:pw@127.0.0.1:15449/asp_test_bench \
  cargo test --release --locked -p fiscenvo-asp --test cluster limits_and_claims_throughput -- --ignored --nocapture

# 4. One-machine cluster, inbound AS4, and simulated multi-host scaling
INBOUND=2000 OUT=results.jsonl scripts/bench-cluster.sh
WORKER_CPUS=0.5 INBOUND=2000 OUT=limited.jsonl scripts/bench-cluster.sh
HOSTS="1 2 3" COUNT=150 LATENCY_MS=1 OUT=sim1.jsonl scripts/bench-hosts.sh
HOSTS="1 2 3" COUNT=150 LATENCY_MS=5 OUT=sim5.jsonl scripts/bench-hosts.sh

# 5. Real separate hosts (host addresses supplied via HOSTS_ENV)
scripts/hosts/asp-hosts.sh snapshot before && scripts/hosts/asp-hosts.sh setup
scripts/hosts/asp-hosts.sh up && scripts/hosts/asp-hosts.sh init
COUNT=150 CONCURRENCY=16 scripts/hosts/asp-hosts.sh bench
SOAK_DURATION=1800 SOAK_PACE_MS=550 scripts/hosts/asp-hosts.sh soak
scripts/hosts/asp-hosts.sh cleanup && scripts/hosts/asp-hosts.sh snapshot after && scripts/hosts/asp-hosts.sh compare
```
