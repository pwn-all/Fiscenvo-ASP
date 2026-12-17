#!/usr/bin/env python3
"""Turns the JSON lines of scripts/bench-cluster.sh into the Markdown tables of docs/BENCHMARK.md.
   python3 scripts/bench-report.py bench-results.jsonl"""
import json
import sys

runs, inbound, containers = [], [], []
for line in open(sys.argv[1], encoding="utf-8"):
    d = json.loads(line)
    if "workers" in d:
        runs.append(d)
    elif d.get("mode") == "inbound":
        inbound.append(d)
    elif "container" in d:
        containers.append(d)

ms = lambda s: f"{s * 1000:.0f} ms" if s < 10 else f"{s:.1f} s"
print("| Workers (CPU each) | Invoices | End to end (docs/min) | Scaling | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | Machine CPU busy |")
print("| -----------------: | -------: | --------------------: | ------: | ------: | ------: | ----------------: | ---------------: | ---------------: |")
base = runs[0]["documents_per_minute_end_to_end"] if runs else 1
for r in runs:
    print(f"| {r['workers']} ({r.get('worker_cpus', 'unlimited')}) | {r['completed_end_to_end']}/{r['count']} | {r['documents_per_minute_end_to_end']:.0f} | "
          f"×{r['documents_per_minute_end_to_end'] / base:.2f} | {ms(r['e2e_latency_p50'])} | {ms(r['e2e_latency_p95'])} | "
          f"{r['submit_per_minute']:.0f} | {ms(r['submit_latency_p50'])} / {ms(r['submit_latency_p95'])} | "
          f"{r.get('cpu_busy_percent', '–')} % |")
print()
names = {
    "asp_validate_seconds{}": "validate (PINT AE, both versions)",
    "asp_as4_build_seconds{}": "AS4 build: sign, compress, encrypt",
    "asp_as4_send_seconds{}": "AS4 send: build + HTTP + receipt verified",
    "asp_as4_receive_seconds{}": "AS4 receive: verify, decrypt (receiving AP)",
    'asp_job_seconds{kind="send"}': "job: send an invoice",
    'asp_job_seconds{kind="report"}': "job: report a TDD to corner 5",
    'asp_job_seconds{kind="mls"}': "job: send an MLS",
    'asp_job_seconds{kind="webhook"}': "job: deliver a webhook",
}
for r in runs:
    print(f"Stages with {r['workers']} worker(s) ({r['count']} invoices):\n")
    print("| Stage | Count | p50 | p95 | p99 |")
    print("| ----- | ----: | --: | --: | --: |")
    for k, label in names.items():
        s = r.get("stages", {}).get(k)
        if s:
            print(f"| {label} | {s['count']:.0f} | {ms(s['p50'])} | {ms(s['p95'])} | {ms(s['p99'])} |")
    print()
for i in inbound:
    print(f"Inbound AS4: {i['receipts']}/{i['count']} messages to {i['ap_replicas']} AP replicas, {i['concurrency']} at a "
          f"time: **{i['messages_per_minute']:.0f} messages/min**, latency p50 {ms(i['latency_p50'])}, p95 "
          f"{ms(i['latency_p95'])}, p99 {ms(i['latency_p99'])}; failures {i['failures']}.\n")
if containers:
    print("| Container | Memory after the run | CPU at that moment |")
    print("| --------- | -------------------: | -----------------: |")
    for c in containers:
        print(f"| {c['container']} | {c['mem'].split(' / ')[0]} | {c['cpu']} |")
