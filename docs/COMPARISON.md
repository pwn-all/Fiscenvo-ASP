# Peppol AS4 Inbound Access Point Comparative Benchmark

![Peppol AS4 v2.0.3 Inbound Access Point Comparison](assets/as4-comparison.svg)

**Stacks evaluated:**
- **Fiscenvo-ASP** `v0.1.1-beta` (Rust, single `asp-ap` container + PostgreSQL 18 + MinIO S3)
- **Oxalis-NG** `1.5.1` (`norstella/oxalis-ng:1.5.1`, Java / Guice / Apache CXF, local filesystem)
- **phase4 / phoss-ap** `0.15.1` (`phelger/phoss-ap:0.15.1`, Java 25 / Spring Boot 4 / phase4 `4.9.3`, PostgreSQL 18 + local filesystem)
- **Domibus** `5.2.2.1-JEE10` (`code.europa.eu:4567/edelivery/docker/domibus-tomcat10:5.2.2.1-JEE10`, Java 21 / Tomcat 10 / Apache CXF / ActiveMQ, embedded H2)

---

## 1. Executive Summary

All four open-source Access Points were benchmarked on the same Linux x86_64 host under identical per-AP container resource caps (`--cpus=2 --memory=2g --memory-swap=2g`), receiving real **signed and encrypted Peppol AS4 v2.0.3** messages (RSA-2048/SHA-256 XMLDSig, RSA-OAEP + AES-128-GCM encryption, gzip-compressed SBDH payload) with **100% client-side cryptographic verification** of every returned ebMS3 Receipt (XMLDSig signature, `eb:RefToMessageId`, and SHA-256 `NonRepudiationInformation` digests).

| Metric (AP capped at 2 vCPU / 2 GiB RAM) | Fiscenvo-ASP `v0.1.1-beta` | Oxalis-NG `1.5.1` | phase4 / phoss-ap `0.15.1` | Domibus `5.2.2.1-JEE10` |
|---|---:|---:|---:|---:|
| **AP Image Size (unpacked / compressed)** | **207 MB / 58.3 MB** | 515 MB / 186 MB | 604 MB / 197 MB | 2,390 MB / 860 MB |
| **Cold Start to 1st Verified Receipt** | **0.26 s** (255.6 ms) | 3.27 s | 6.84 s | 31.64 s *(27.54 s initial unpack)* |
| **Idle AP Memory (cgroup / VmRSS)** | **9.6 MiB / 22.9 MiB** | 230.0 MiB / 245.6 MiB | 338.5 MiB / 356.9 MiB | 1,305.8 MiB / 1,280.5 MiB |
| **Peak AP Memory — 5 KB Load (`c=32`)** | **29.7 MiB** | 558.0 MiB | 661.3 MiB | 2,048.1 MiB *(at 2 GiB cap)* |
| **Peak AP Memory — 1 MB Load (`c=8`)** | **421.9 MiB** | 855.3 MiB | 1,218.3 MiB | 2,048.4 MiB *(at 2 GiB cap)* |
| **5 KB Throughput @ `c=8` (median)** | **19,309 msg/min** | 8,729 msg/min | 6,347 msg/min | 4,074 msg/min |
| **5 KB Throughput @ `c=32` (median)** | **20,155 msg/min** | 10,082 msg/min | 6,617 msg/min | 3,933 msg/min |
| **5 KB Latency `p99` @ `c=8` / `c=32`** | **57.0 ms / 166.7 ms** | 101.3 ms / 495.3 ms | 106.2 ms / 569.0 ms | 211.9 ms / 1,000.4 ms |
| **1 MB Throughput @ `c=8` (100 msgs)** | **3,154 msg/min** | 1,426 msg/min | 1,966 msg/min | 900 msg/min |
| **AP CPU Cost @ 5 KB `c=32` (per 1k msgs)** | **6.07 CPU-s** *(10.30 total)* | 12.32 CPU-s | 18.33 CPU-s *(21.84 total)* | 31.97 CPU-s |
| **Overload `c=64` (200 msgs) `p99` / Errors** | **338.9 ms / 0** | 906.8 ms / 0 | 987.3 ms / 0 | 1,704.2 ms / 0 |
| **`SIGKILL` Recovery to 1st Verified Receipt** | **0.45 s** (446 ms) | 4.78 s | 7.85 s | 35.74 s |
| **Tight Cap `256 MiB` (5 KB + 1 MB bursts)** | **Pass (0 OOM)** | Pass (GC-throttled) | **OOMKilled on 1 MB (exit 137)** | **OOMKilled on boot** |
| **Tight Cap `512 MiB` (5 KB + 1 MB bursts)** | **Pass (0 OOM)** | Pass | Pass | **OOMKilled on boot** |

At `c=32` on 5 KB PINT AE invoices (under an identical 2 vCPU / 2 GiB cap), **Fiscenvo-ASP** delivers **2.00×** the throughput of Oxalis-NG, **3.05×** that of phoss-ap, and **5.12×** that of Domibus—while performing XChaCha20-Poly1305 archive encryption, S3 object storage writes, and PostgreSQL durable transaction + job-queue persistence on every message.

---

## 2. Test Environment & Methodology

### Hardware & OS
- **CPU:** AMD EPYC 9355P (8 vCPUs allocated to host, 1 thread/core)
- **RAM:** 31 GiB host memory
- **OS / Kernel:** Ubuntu Linux `7.0.0-48-generic` (`x86_64`)
- **Container Runtime:** Docker with cgroup v2 (`cpu.stat`, `memory.current`, `memory.peak`, `cgroup.procs` `VmRSS`/`VmHWM`)

### Common Benchmark Protocol
- **Wire Protocol:** Peppol AS4 Profile v2.0.3 (ebMS 3.0 One-Way Push, SOAP 1.2 + MIME multipart, RSA-2048/SHA-256 XMLDSig with Exclusive C14N over SOAP Body, `eb:Messaging`, and MIME attachment, RSA-OAEP + AES-128-GCM attachment encryption, gzip compression, BinarySecurityToken direct references).
- **Payloads:**
  - **5 KB PINT AE Invoice:** 5,154-byte UAE PINT AE UBL 2.1 Invoice wrapped in a Peppol SBDH (`0235:1001234567` → `0235:1007654321`, `CountryC1=AE`), with unique `<cbc:UUID>`, `<cbc:ID>`, SBDH `InstanceIdentifier`, and AS4 `MessageId` per message.
  - **1 MB Incompressible Payload:** 1,049,645-byte UBL Invoice containing high-entropy incompressible content wrapped in Peppol SBDH (so gzip cannot collapse the attachment size).
- **Pre-build & Verification:** The Rust load driver (`asp-load --mode inbound`) pre-builds, signs, and encrypts all AS4 envelopes before starting the measurement clock, then sends them over localhost HTTP at concurrency `c` and cryptographically verifies every response using `peppol::as4::read_response` (verifying XMLDSig against the receiver AP's certificate, matching `eb:RefToMessageId`, and checking every SHA-256 digest in `NonRepudiationInformation`). Every reported throughput figure reflects **100% cryptographically verified receipts**.
- **Resource Caps:** Every AP container ran with `--cpus=2 --memory=2g --memory-swap=2g` (swap disabled so memory limits are strictly enforced). Companion services (PostgreSQL 18 for Fiscenvo-ASP and phoss-ap; MinIO for Fiscenvo-ASP) ran in separate containers on the same Docker bridge network; both AP-only and full-stack CPU/memory figures are reported below.
- **Warm-up:** Before timed runs, each stack received 150 signed+encrypted 5 KB messages at `c=8`, followed by a 2-second settle period to record idle post-warmup memory.
- **Test PKI Adjustments (honest setup notes):**
  - **Fiscenvo-ASP:** Configured in `PEPPOL_STAGE=test` with `PEPPOL_AP_TRUST_ROOTS_PATH` pointing to the local test CA and `PEPPOL_REVOCATION_CHECK=off`.
  - **Oxalis-NG:** `ModeDetector` only activates `LOCAL` mode when the AP certificate is self-signed; Oxalis-NG therefore used equivalent self-signed RSA-2048 certificates (`CN=POP000001`, `CN=POP000002`) with a local truststore JAR mounted in `/oxalis-ng/ext`, `access.point.isReceiverCheckEnabled=false`.
  - **phase4 / phoss-ap:** Stock `phoss-ap:0.15.1` hardcodes the live Peppol Test/Production CA in `APServletInit`. To test against the same local test CA without modifying the image, the container was started with `-Dphossap.internal.skip-peppol-certificate-check=true`, `peppol.receiver-check.mode=none`, `forwarding.mode=filesystem`, `mls.sending.enabled=false`, `phossap.jdbc.pooling.max-connections=32`, and a 2 KB Spring `AutoConfiguration` JAR mounted in `/ext` that injects the local test CA into `Phase4PeppolDefaultReceiverConfiguration.setAPCAChecker` with `ERevocationCheckMode.NONE`. All WSS4J signature verification, decryption, SBDH parsing, PostgreSQL persistence, and filesystem forwarding remained fully active.
  - **Domibus:** Deployed from the official European Commission `domibus-tomcat10:5.2.2.1-JEE10` image with `DB_TYPE=H2` (official single-container test profile). A Peppol AS4 v2.0.3 PMode (`POP000001` → `POP000002`, `eDeliveryAS4Policy` RSA profile, `duplicateDetection="true"`, `nonRepudiation="true"`) and the shared PKCS12 keystore/truststore were uploaded via `/domibus/ext/*`, with `domibus.security.signature.keyIdentifier=DirectReference` and `domibus.security.profile.rsa.out.signature.keyIdentifier=DirectReference` enabled so Domibus emits BinarySecurityToken receipts compliant with Peppol AS4 v2.0.3 (Domibus defaults to `IssuerSerial`), plus `domibus.certificate.revocation.check.onError=ACCEPT`.

---

## 3. Image Size & Cold-Start Time

Cold start is measured as wall-clock time from `docker run` (or `docker start` on a pre-initialized Domibus container) until the AS4 endpoint accepts and returns a cryptographically verified signed ebMS3 Receipt for the first message.

| Stack | AP Container Image | Unpacked Disk Size | Compressed Content Size | Companion Images (Unpacked) | Cold Start to 1st Verified Receipt |
|---|---|---:|---:|---|---:|
| **Fiscenvo-ASP** | `fiscenvo-asp` (`v0.1.1-beta`, distroless) | **207 MB** | **58.3 MB** | `postgres:18-alpine` (449 MB), `chainguard/minio` (236 MB) | **255.6 ms** |
| **Oxalis-NG** | `norstella/oxalis-ng:1.5.1` | 515 MB | 186.0 MB | None (local filesystem) | 3,273.2 ms |
| **phase4 / phoss-ap** | `phelger/phoss-ap:0.15.1` | 604 MB | 197.0 MB | `postgres:18-alpine` (449 MB) | 6,838.3 ms |
| **Domibus** | `edelivery/docker/domibus-tomcat10:5.2.2.1-JEE10` | 2,390 MB | 860.0 MB | None (embedded H2 + ActiveMQ) | 31,642.9 ms *(27,541.2 ms initial WAR unpack to HTTP)* |

Fiscenvo-ASP reaches first verified AS4 receipt **12.8× faster** than Oxalis-NG, **26.8× faster** than phoss-ap, and **123.8× faster** than Domibus.

---

## 4. Throughput & Latency

### 4.1 5 KB PINT AE SBDH (3 × 500 messages per concurrency level)

All runs below achieved **1,500 / 1,500 (100%) cryptographically verified receipts** and **0 errors** across all four stacks.

#### Concurrency `c = 1` (single-stream latency floor)

| Stack | Median (msg/min) | Min–Max (msg/min) | Stddev | `p50` (ms) | `p95` (ms) | `p99` (ms) | Max (ms) | AP CPU-s / 1k | Total Stack CPU-s / 1k |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|
| **Fiscenvo-ASP** | 4,691.9 | 4,613.8 – 4,865.6 | 128.9 | 12.52 | 16.54 | **17.89** | **22.06** | **6.60 s** | **11.62 s** |
| **Oxalis-NG** | **4,837.3** | 3,763.9 – 4,997.5 | 670.7 | **11.71** | **16.51** | 23.82 | 54.33 | 21.13 s | 21.13 s |
| **phase4 / phoss-ap** | 2,391.9 | 2,232.2 – 2,681.0 | 227.5 | 23.08 | 40.70 | 52.26 | 70.72 | 24.77 s | 28.28 s |
| **Domibus** | 1,551.0 | 1,374.2 – 2,402.1 | 549.6 | 28.43 | 82.57 | 121.20 | 228.32 | 76.87 s | 76.87 s |

*Note:* At `c=1`, Oxalis-NG edges out Fiscenvo-ASP on raw median wall latency by 0.8 ms because Oxalis-NG writes directly to the local filesystem with zero network I/O, whereas Fiscenvo-ASP performs two network round-trips per message (MinIO S3 encrypted blob upload + PostgreSQL transactional insert) while still consuming **3.2× less AP CPU** (and **1.8× less total stack CPU**) and showing much tighter `p99` / `max` latency (22.1 ms vs 54.3 ms).

#### Concurrency `c = 8`

| Stack | Median (msg/min) | Min–Max (msg/min) | Stddev | `p50` (ms) | `p95` (ms) | `p99` (ms) | Max (ms) | AP CPU-s / 1k | Total Stack CPU-s / 1k |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|
| **Fiscenvo-ASP** | **19,309.3** | 18,775.6 – 19,376.9 | 329.4 | **17.06** | **54.04** | **56.98** | **67.07** | **6.28 s** | **10.63 s** |
| **Oxalis-NG** | 8,729.2 | 7,100.9 – 8,734.7 | 941.7 | 81.42 | 95.36 | 101.32 | 184.29 | 14.08 s | 14.08 s |
| **phase4 / phoss-ap** | 6,347.2 | 6,062.8 – 7,043.7 | 504.7 | 88.24 | 99.34 | 106.19 | 178.25 | 18.93 s | 22.07 s |
| **Domibus** | 4,073.6 | 3,866.8 – 4,266.6 | 200.0 | 104.13 | 194.61 | 211.92 | 291.94 | 30.00 s | 30.00 s |

#### Concurrency `c = 32`

| Stack | Median (msg/min) | Min–Max (msg/min) | Stddev | `p50` (ms) | `p95` (ms) | `p99` (ms) | Max (ms) | AP CPU-s / 1k | Total Stack CPU-s / 1k |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|
| **Fiscenvo-ASP** | **20,155.2** | 20,119.7 – 20,394.4 | 149.4 | **96.66** | **133.03** | **166.68** | **224.30** | **6.07 s** | **10.30 s** |
| **Oxalis-NG** | 10,081.8 | 9,136.0 – 10,166.4 | 572.0 | 187.40 | 389.27 | 495.32 | 695.57 | 12.32 s | 12.32 s |
| **phase4 / phoss-ap** | 6,617.1 | 6,304.2 – 6,742.2 | 225.6 | 291.05 | 476.95 | 568.99 | 696.19 | 18.33 s | 21.84 s |
| **Domibus** | 3,932.8 | 3,616.2 – 3,999.4 | 204.8 | 481.08 | 811.76 | 1,000.38 | 1,419.36 | 31.97 s | 31.97 s |

### 4.2 1 MB Incompressible Payload (100 messages @ `c = 8`)

All four stacks verified **100 / 100 receipts** with **0 errors**.

| Stack | Throughput (msg/min) | `p50` (ms) | `p95` (ms) | `p99` (ms) | Max (ms) | AP CPU-s / 1k | Total Stack CPU-s / 1k | Peak AP Cgroup Mem | Peak AP `VmHWM` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Fiscenvo-ASP** | **3,154.0** | **134.3** | **193.9** | **199.4** | **200.6** | **38.24 s** | **46.67 s** | **421.9 MiB** | **431.4 MiB** |
| **phase4 / phoss-ap** | 1,965.7 | 193.9 | 620.9 | 717.9 | 718.1 | 64.06 s | 67.69 s | 1,218.3 MiB | 910.3 MiB |
| **Oxalis-NG** | 1,425.8 | 308.4 | 403.1 | 485.0 | 498.8 | 86.12 s | 86.12 s | 855.3 MiB | 677.1 MiB |
| **Domibus** | 899.6 | 313.6 | 2,301.0 | 2,323.6 | 2,382.3 | 118.55 s | 118.55 s | 2,048.4 MiB | 1,533.0 MiB |

---

## 5. Memory Footprint, CPU Efficiency & Tight-Memory OOM Behavior

### 5.1 Memory Profile Under `--cpus=2 --memory=2g`

| Stack | Idle AP Cgroup / `VmRSS` | 5 KB `c=8` Peak Cgroup | 5 KB `c=32` Peak Cgroup | 1 MB `c=8` Peak Cgroup / `VmHWM` | Companion Idle Cgroup (DB / S3) | Companion Peak Cgroup (DB / S3) |
|---|---:|---:|---:|---:|---:|---:|
| **Fiscenvo-ASP** | **9.6 / 22.9 MiB** | **12.2 MiB** | **29.7 MiB** | **421.9 / 431.4 MiB** | 126.8 MiB (PG) + 66.4 MiB (MinIO) | 259.3 MiB (PG) + 452.8 MiB (MinIO) |
| **Oxalis-NG** | 230.0 / 245.6 MiB | 354.8 MiB | 558.0 MiB | 855.3 / 677.1 MiB | N/A | N/A |
| **phase4 / phoss-ap** | 338.5 / 356.9 MiB | 553.7 MiB | 661.3 MiB | 1,218.3 / 910.3 MiB | 104.3 MiB (PG) | 212.5 MiB (PG) |
| **Domibus** | 1,305.8 / 1,280.5 MiB | 2,041.8 MiB | 2,048.1 MiB | 2,048.4 / 1,533.0 MiB | N/A *(embedded H2 + ActiveMQ)* | N/A |

*Observation on Fiscenvo-ASP 1 MB memory:* Under 5 KB traffic at `c=32`, Fiscenvo-ASP stays below 30 MiB cgroup memory (19×–69× lower than the JVM stacks). During the 8-way concurrent 1 MB burst under a 2 GiB cap, glibc malloc arenas retain ~422 MiB across concurrent XML/DOM + decompression + XChaCha20-Poly1305 buffers; under a tighter 256 MiB cap (`c=4`), peak memory stays at 104.4 MiB with zero errors.

### 5.2 Tight Memory Limit Stress Test (`--memory=256m` & `--memory=512m`, swap disabled)

Each AP container was launched cleanly under strict no-swap cgroup memory caps (`--memory=256m --memory-swap=256m` and `--memory=512m --memory-swap=512m`, `--cpus=2`) using each image's stock entrypoint/JVM flags, and subjected to a 100-message 5 KB burst (`c=8`) followed by a 10-message 1 MB burst (`c=4`):

| Stack | Stock Memory Tuning | `256 MiB` Cap Outcome | `512 MiB` Cap Outcome |
|---|---|---|---|
| **Fiscenvo-ASP** | Native Rust (no GC / heap cap) | **PASS** — Boot OK; 5 KB `100/100` (18,818 msg/min, 9.5 MiB peak); 1 MB `10/10` (3,444 msg/min, 104.4 MiB peak); **0 OOMs** | **PASS** — Boot OK; 5 KB `100/100` (21,263 msg/min, 9.3 MiB peak); 1 MB `10/10` (4,725 msg/min, 100.3 MiB peak); **0 OOMs** |
| **Oxalis-NG** | JVM default ergonomics (~25% RAM heap) | **PASS (GC-throttled)** — Boot OK; 5 KB `100/100` (2,429 msg/min, 200.9 MiB peak); 1 MB `10/10` (621 msg/min, 238.8 MiB peak) | **PASS** — Boot OK; 5 KB `100/100` (2,531 msg/min, 198.0 MiB peak); 1 MB `10/10` (727 msg/min, 236.3 MiB peak) |
| **phase4 / phoss-ap** | `-XX:MaxRAMPercentage=80` | **FAIL (OOMKilled, exit 137)** — Boot OK; 5 KB `100/100` (1,873 msg/min, 253.9 MiB peak); **killed by kernel OOM on 1 MB burst (`0/10`)** | **PASS** — Boot OK; 5 KB `100/100` (1,972 msg/min, 266.9 MiB peak); 1 MB `10/10` (370 msg/min, 343.0 MiB peak) |
| **Domibus** | `-Xms128m -Xmx1024m` (fixed) | **FAIL (OOMKilled on boot)** — Kernel OOM killed container before `/msh` started | **FAIL (OOMKilled on boot)** — Kernel OOM killed container before `/msh` started |

---

## 6. Overload, `SIGKILL` Crash Recovery & Replay Deduplication

### 6.1 Overload Probe (`c = 64`, 200 × 5 KB messages)

| Stack | Verified / Total | Errors | OOMKilled | Throughput (msg/min) | `p50` (ms) | `p95` (ms) | `p99` (ms) | Max (ms) |
|---|---:|---:|---|---:|---:|---:|---:|---:|
| **Fiscenvo-ASP** | 200 / 200 | 0 | No | **17,320.4** | **200.0** | **315.4** | **338.9** | **388.9** |
| **Oxalis-NG** | 200 / 200 | 0 | No | 10,550.4 | 312.6 | 618.9 | 906.8 | 1,002.8 |
| **phase4 / phoss-ap** | 200 / 200 | 0 | No | 6,946.0 | 502.6 | 918.3 | 987.3 | 1,116.6 |
| **Domibus** | 200 / 200 | 0 | No | 4,126.8 | 814.2 | 1,510.9 | 1,704.2 | 1,998.5 |

### 6.2 `SIGKILL` Crash Under Active Load & Post-Crash Replay

For each stack, a verified message (`M_pre`) was delivered cleanly first, followed by a continuous `c=8` paced AS4 stream (50 ms worker pacing, 5 s request timeout). After 3.0 seconds of active verified traffic, the AP container received `docker kill -s SIGKILL` and was immediately restarted with `docker start`. After recovery stabilized, `M_pre` was replayed identically (same AS4 `MessageId` and SBDH `InstanceIdentifier`), followed by a 100-message `c=8` clean verification burst.

| Stack | Pre-Kill Verified | Time from `SIGKILL` to 1st Verified Receipt | Failed Requests During Downtime | Post-Recovery Stream Errors | Post-Crash Replay of `M_pre` | Post-Recovery 100-Msg Burst |
|---|---:|---:|---:|---:|---|---|
| **Fiscenvo-ASP** | 368 | **446 ms (0.45 s)** | **56** | **0** | Idempotent signed Receipt (`200 OK`, **1 DB row** — no duplicate) | 100 / 100 verified (18,045 msg/min, `p95` 57.3 ms) |
| **Oxalis-NG** | 161 | 4,777 ms (4.78 s) | 376 | 0 | Fresh signed Receipt (`200 OK`, no DB dedup — overwrites file on disk) | 100 / 100 verified (7,539 msg/min, `p95` 104.0 ms) |
| **phase4 / phoss-ap** | 104 | 7,850 ms (7.85 s) | 844 | 0 | Duplicate rejected with `EBMS:4001` (`200 OK`, **1 DB row**) | 100 / 100 verified (4,848 msg/min, `p95` 178.4 ms) |
| **Domibus** | 221 | 35,743 ms (35.74 s) | 96 *(stalled 5 s timeouts)* | 0 | Signed Receipt (`200 OK`, H2 DB persisted across crash) | 100 / 100 verified (1,711 msg/min, `p95` 416.6 ms) |

*Note on failed request counts during downtime:* During `SIGKILL` downtime, workers attempting new connections fail fast (`ECONNREFUSED`) and retry every 50 ms, so longer downtime generally causes proportionally more failed attempts (`56` for Fiscenvo-ASP's 0.45 s outage vs `376` for Oxalis-NG's 4.78 s outage vs `844` for phoss-ap's 7.85 s outage). On Domibus, Tomcat opens its listening socket early during Spring/WAR initialization and stalls incoming HTTP requests until the 5 s client timeout expires, resulting in fewer total loop iterations (`96` failed requests) across its 35.74 s outage.

### 6.3 Steady-State Replay Deduplication (the same message sent twice)

| Stack | 1st Delivery | 2nd Delivery (identical `MessageId`) | Storage Impact |
|---|---|---|---|
| **Fiscenvo-ASP** | HTTP 200, verified Receipt | HTTP 200, verified, newly signed Receipt | **+1 row** in `documents` (crash-durable PostgreSQL unique constraint; idempotent replay) |
| **Oxalis-NG** | HTTP 200, verified Receipt | HTTP 200, newly signed Receipt | **+1 file** on disk (no DB state; overwrites `<transmissionId>.xml` in place) |
| **phase4 / phoss-ap** | HTTP 200, verified Receipt | HTTP 200, `EBMS:4001` duplicate error | **+1 row** in `ap.inbound_transaction` (crash-durable PostgreSQL dedup) |
| **Domibus** | HTTP 200, verified Receipt | HTTP 200, verified Receipt | PMode `duplicateDetection="true"` active; both deliveries succeeded without corruption *(log counter observed 4 `BUS-106` lines = 2 paired log entries during the window)* |

---

## 7. Honest Architectural Scope Comparison

Throughput and memory numbers must be read alongside what each stack actually validates, encrypts, and persists before returning the AS4 Receipt:

| Capability / Inbound Work Done Before Receipt | Fiscenvo-ASP `v0.1.1-beta` | Oxalis-NG `1.5.1` | phase4 / phoss-ap `0.15.1` | Domibus `5.2.2.1-JEE10` |
|---|---|---|---|---|
| **Runtime / Language** | Native Rust (`tokio` / `axum`) | Java (Guice + Jetty + CXF) | Java 25 (Spring Boot 4 + Tomcat + phase4) | Java 21 (Tomcat 10 + Spring + CXF + ActiveMQ) |
| **Peppol AS4 v2.0.3 Crypto (XMLDSig + RSA-OAEP/AES-128-GCM + gzip + signed NRI Receipt)** | Yes | Yes | Yes | Yes *(requires Peppol PMode + `DirectReference` config)* |
| **SBDH Parsing & Header Validation** | Yes | Yes | Yes | Transport-level (ebMS3 headers; SBDH opaque unless plugin added) |
| **Payload Encryption at Rest** | **Yes (XChaCha20-Poly1305 AEAD)** | No (plaintext XML on local disk) | No (plaintext XML on local disk / S3) | No (plaintext BLOB in H2/MySQL unless FS/DB encryption configured) |
| **Durable Storage Backend on Inbound Receipt** | **PostgreSQL 18 (`documents` + `jobs` transactional row) + MinIO S3 encrypted archive** | Local filesystem only (no DB) | **PostgreSQL 18 (`ap.inbound_transaction` + Flyway) + local filesystem** | **Embedded H2 DB (or MySQL/Oracle) + ActiveMQ async plugin notification** |
| **Crash-Durable `MessageId` Deduplication** | Yes (PostgreSQL unique index; returns a newly signed Receipt) | No (stateless filesystem write) | Yes (PostgreSQL; rejects duplicate with `EBMS:4001`) | Yes (DB PMode duplicate detection) |
| **Built-in UAE 5-Corner PINT AE Validation** | **Yes (built-in)** | No | No (optional external `phorm` HTTP service) | No |
| **Built-in Corner 5 Tax Data Document (TDD) Reporting** | **Yes (built-in)** | No | No | No |
| **Built-in Peppol MLS 1.1.0 Generation & Correlation** | **Yes (built-in)** | No | Yes (built-in; disabled in inbound-only bench) | No |
| **Built-in Peppol SMP Server** | **Yes (built-in `asp-smp`)** | No (separate component) | No (separate `phoss-smp`) | No (separate `DomiSMP`) |
| **Built-in Peppol Reporting (TSR / EUSR)** | **Yes (built-in)** | Optional extension | Yes (built-in) | No |

### Key Takeaways & Caveats
1. **Apples-to-apples scope advantage:** Even though Fiscenvo-ASP does *more* durable work per inbound message than Oxalis-NG (at-rest XChaCha20-Poly1305 encryption, S3 object upload, and PostgreSQL transactional persistence + job enqueueing) and comparable DB persistence to phoss-ap and Domibus, it still achieves **2.0×–5.1× higher concurrent throughput**, **2.0×–5.3× lower AP CPU cost per 1,000 messages**, and **19×–69× lower 5 KB memory usage** than the JVM stacks.
2. **Operational resilience under tight budgets:** Native Rust eliminates JVM heap sizing cliffs. At `256 MiB` RAM (no swap), Fiscenvo-ASP passes both 5 KB (18,818 msg/min) and 1 MB bursts cleanly with 104 MiB peak RSS; phoss-ap is OOM-killed on the 1 MB burst due to its `-XX:MaxRAMPercentage=80` default; Domibus cannot boot under either `256 MiB` or `512 MiB` due to its `-Xmx1024m` default and Tomcat/ActiveMQ/Spring baseline footprint.
3. **Crash recovery speed:** Under `SIGKILL`, Fiscenvo-ASP returns to verified AS4 receipt serving in **446 ms**, compared to **4.78 s** (Oxalis-NG), **7.85 s** (phoss-ap), and **35.74 s** (Domibus).
4. **Companion service overhead:** Fiscenvo-ASP's durability relies on external PostgreSQL + S3 (MinIO in this test, ~193 MiB idle / ~712 MiB peak combined across both companions) just as phoss-ap relies on PostgreSQL (~104 MiB idle / ~213 MiB peak). Oxalis-NG avoids companion overhead only by omitting a database and deduplication state altogether.
5. **Reproducibility:** Every inbound throughput and latency run uses `asp-load --mode inbound` from this repository against stock upstream container images (`norstella/oxalis-ng:1.5.1`, `phelger/phoss-ap:0.15.1`, `code.europa.eu:4567/edelivery/docker/domibus-tomcat10:5.2.2.1-JEE10`) under identical `--cpus=2 --memory=2g --memory-swap=2g` Docker cgroup v2 caps, verifying 100% of returned ebMS3 Receipts cryptographically. For full 5-corner end-to-end, HA, and three-host soak numbers on Fiscenvo ASP, see [BENCHMARK.md](BENCHMARK.md).
