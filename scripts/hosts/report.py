#!/usr/bin/env python3
"""Markdown tables from scripts/hosts/asp-hosts.sh results (docs/BENCHMARK.md, "Real hosts").

    python3 scripts/hosts/report.py scripts/hosts/run/bench.jsonl [drain.jsonl] [faults.jsonl]   (any order)
"""
import json
import sys

STAGES = [
    ("asp_validate_seconds{}", "validate (PINT AE, both versions)"),
    ("asp_as4_build_seconds{}", "AS4 build: sign, compress, encrypt"),
    ("asp_as4_send_seconds{}", "AS4 send: build + HTTP + receipt verified"),
    ("asp_as4_receive_seconds{}", "AS4 receive: verify, decrypt (receiving AP)"),
    ('asp_job_seconds{kind="send"}', "job: send an invoice"),
    ('asp_job_seconds{kind="report"}', "job: report a TDD to corner 5"),
    ('asp_job_seconds{kind="mls"}', "job: send an MLS"),
    ('asp_job_seconds{kind="webhook"}', "job: deliver a webhook"),
]


def ms(s):
    return f"{s * 1000:.0f} ms" if s < 10 else f"{s:.1f} s"


def lines(path):
    return [json.loads(l) for l in open(path) if l.strip().startswith("{")]


def cpu(c):
    return "; ".join(f"{h} {v['host_busy_percent']:.0f} % ({v['ours_cores']:.2f} ours)" for h, v in c.items())


def bench(rows):
    print("| Workers on | Invoices done | End to end (docs/min) | e2e p50 | e2e p95 | Submit (docs/min) | Submit p50 / p95 | Host CPU busy (cores of ours) | Checks |")
    print("| ---------- | ------------: | --------------------: | ------: | ------: | ----------------: | ---------------: | ----------------------------- | ------ |")
    for r in rows:
        l, c = r["load"], r["check"]
        print(f"| {r['label'].replace('workers on ', '')} | {l['completed_end_to_end']}/{l['count']} | "
              f"{l['documents_per_minute_end_to_end']:.0f} | {l['e2e_latency_p50']:.1f} s | {l['e2e_latency_p95']:.1f} s | "
              f"{l['submit_per_minute']:.0f} | {ms(l['submit_latency_p50'])} / {ms(l['submit_latency_p95'])} | {cpu(r['cpu'])} | "
              f"{'ok' if c['ok'] else ', '.join(c['problems'])} |")
    for r in rows:
        print(f"\nStages, workers on {r['label'].replace('workers on ', '')}:\n")
        print("| Stage | Count | p50 | p95 | p99 |\n| ----- | ----: | --: | --: | --: |")
        st = r["load"].get("stages", {})
        for k, name in STAGES:
            if k in st:
                s = st[k]
                print(f"| {name} | {s['count']:.0f} | {ms(s['p50'])} | {ms(s['p95'])} | {ms(s['p99'])} |")


def faults(rows):
    print("| Fault | Invoices done | Submit retries | Distinct documents | Reclaimed leases | Catch-up after recovery | e2e (docs/min) | Checks |")
    print("| ----- | ------------: | -------------: | -----------------: | ---------------: | ----------------------: | -------------: | ------ |")
    for r in rows:
        l, c, t = r["load"], r["check"], r["times"]
        print(f"| {r['label'].replace('fault ', '')} | {l.get('completed_end_to_end')}/{l.get('count')} | {l.get('submit_retries')} | "
              f"{l.get('distinct_documents')} | {r.get('during', {}).get('reclaims', c['db']['reclaims'])} | {t['catch_up_after_recovery']:.0f} s | "
              f"{l.get('documents_per_minute_end_to_end', 0):.0f} | {'ok' if c['ok'] else ', '.join(c['problems'])} |")


def drains(rows):
    print("| Workers on | Invoices | Queue drained in | Drained (docs/min) | Scaling | Cores of ours (A / B / C) | Checks |")
    print("| ---------- | -------: | ---------------: | -----------------: | ------: | ------------------------- | ------ |")
    first = rows[0]["drained_per_minute"] or 1
    for r in rows:
        l, c = r["load"], r["check"]
        cores = " / ".join(f"{v['ours_cores']:.2f}" for v in r["cpu"].values())
        print(f"| {r['label'].replace('drain, workers on ', '')} | {l.get('completed_end_to_end')}/{l.get('count')} | "
              f"{r['drain_seconds']:.0f} s | {r['drained_per_minute']:.0f} | x{r['drained_per_minute'] / first:.2f} | {cores} | "
              f"{'ok' if c['ok'] else ', '.join(c['problems'])} |")


if __name__ == "__main__":
    for path in sys.argv[1:]:
        rows = lines(path)
        if rows:
            (drains if "drain_seconds" in rows[0] else faults if "times" in rows[0] else bench)(rows)
            print()
