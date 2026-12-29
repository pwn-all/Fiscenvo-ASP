//! Outages and failover, with every dependency behind a fault proxy (`common::fault`, toxiproxy in process):
//! PostgreSQL down, restarted mid-transaction or partitioned from a worker; the receiving access point down,
//! hung, slow, answering 5xx, resetting or sending half an answer; corner 5 down, slow, refusing, confirming
//! twice; the object store down, slow, failing or full; a certificate expiring during the run. After each
//! fault ends: no document lost or doubled (one stored copy, one `sent`, one transmission record and one
//! corner-5 receipt each), no job stuck, the right statuses, retries with growing backoff, metrics and
//! readiness that show the fault, and everything delivered once the fault is gone.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); the object store cases also S3_TEST_ENDPOINT,
//! S3_TEST_ACCESS_KEY, S3_TEST_SECRET (MinIO). Skipped otherwise.

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::fault::{Fault, Proxy, Weather, http};
use common::*;
use fiscenvo_asp::{AppState, jobs};
use serde_json::{Value, json};
use uuid::Uuid;

/// Short network timeouts so hung dependencies cost seconds, not minutes.
fn quick(c: &mut fiscenvo_asp::config::Config) {
    c.http_timeout = Duration::from_secs(2);
}

/// One worker round as production runs it (no fast-forwarding of retry delays).
async fn round(st: &AppState) {
    let _ = jobs::run_due(st).await;
}

/// (attempts, seconds until the next attempt, last error, done) of a document's job of `kind`.
async fn job(db: &sqlx::PgPool, kind: &str, doc: &str) -> (i32, f64, String, bool) {
    sqlx::query_as(
        "SELECT attempts, extract(epoch FROM run_at - now())::float8, coalesce(last_error, ''), done_at IS NOT NULL
         FROM jobs WHERE kind = $1 AND ref_id = $2::uuid ORDER BY id DESC LIMIT 1",
    )
    .bind(kind)
    .bind(doc)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn count(db: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(db).await.unwrap()
}

/// Runs jobs (retry delays fast-forwarded) until every outbound document is sent and FTA-accepted, every inbound
/// copy is accepted too, and no send or report job is open.
async fn settle(env: &Env, db: &sqlx::PgPool, n: i64) {
    env.until("every document sent and reported", async || {
        count(db, "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state = 'accepted'").await == n
            && count(db, "SELECT count(*) FROM documents WHERE direction = 'inbound' AND fta_state = 'accepted'").await == n
            && count(db, "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0
    })
    .await;
}

/// Lifecycle steps recorded twice for one document.
const TWICE: &str = "SELECT count(*) FROM (SELECT document_id, state FROM document_events WHERE state IN ('sent', 'fta_reported', 'fta_accepted', 'validated', 'received') GROUP BY 1, 2 HAVING count(*) > 1) t";

/// Nothing lost, nothing doubled: `n` invoices, each stored once on both sides, sent once, reported once per side,
/// one transmission record per invoice, every job finished without a dead letter.
async fn exactly_once(env: &Env, db: &sqlx::PgPool, n: i64) {
    assert_eq!(count(db, "SELECT count(*) FROM documents WHERE direction = 'outbound'").await, n, "outbound documents");
    assert_eq!(
        count(db, "SELECT count(*) FROM documents WHERE direction = 'inbound'").await,
        n,
        "one inbound copy each"
    );
    assert_eq!(count(db, TWICE).await, 0, "no lifecycle step twice");
    assert_eq!(count(db, "SELECT count(*) FROM document_events WHERE state = 'sent'").await, n);
    assert_eq!(count(db, "SELECT count(*) FROM document_events WHERE state = 'fta_accepted'").await, 2 * n);
    assert_eq!(
        count(db, "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice-2%'").await,
        n,
        "one transmission record per invoice"
    );
    assert_eq!(
        count(db, "SELECT count(*) FROM documents WHERE tdd_receipt IS NULL OR tdd_instance_id IS NULL").await,
        0
    );
    assert_eq!(
        count(db, "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND (done_at IS NULL OR last_error IS NOT NULL AND attempts >= max_attempts)").await,
        0,
        "no open or dead send/report job"
    );
    // Corner 5 kept each Tax Data Document once (repeats on the wire carry the same MessageId and are dropped).
    let tdds = env.c5.received.lock().unwrap().iter().filter(|s| s.contains("TaxData")).count();
    assert_eq!(tdds as i64, 2 * n, "corner 5 has each report once");
}

async fn ready(ops: &str) -> (u16, String) {
    match reqwest::Client::new().get(format!("{ops}/readyz")).timeout(Duration::from_secs(10)).send().await {
        Ok(r) => (r.status().as_u16(), r.text().await.unwrap_or_default()),
        Err(e) => (0, e.to_string()),
    }
}

async fn metric(ops: &str, name: &str) -> f64 {
    let text = reqwest::get(format!("{ops}/metrics")).await.unwrap().text().await.unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(' ')).map(|v| v.trim().parse().unwrap()))
        .unwrap_or_else(|| panic!("{name} not in /metrics"))
}

async fn submit_n(env: &Env, key: &str, from: u32, n: u32) -> Vec<String> {
    let mut ids = vec![];
    for i in from..from + n {
        let (code, v) = env.submit(key, &invoice(i), None).await;
        assert_eq!(code, 202, "{v}");
        ids.push(v["id"].as_str().unwrap().to_string());
    }
    ids
}

// ---------------------------------------------------------------------------------------------------------------
// The receiving access point

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiving_access_point_that_is_down_hung_slow_failing_or_cut_off_gets_each_invoice_once() {
    let (env, f) = need_db!(setup_faulty("ch_peer", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let five_hundred = http("500 Internal Server Error", "text/html", "<html><body>Internal error</body></html>");
    let bad_gateway = http("502 Bad Gateway", "text/html", "<html><body>nginx</body></html>");
    let busy = http("503 Service Unavailable", "text/plain", "busy");
    let faults = [
        ("down", Fault::Down),
        ("hung", Fault::Hang),
        ("slower than the timeout", Fault::Latency(Duration::from_millis(2500))),
        ("500 page", five_hundred),
        ("502 from its proxy", bad_gateway),
        ("503", busy),
        ("half an answer", Fault::Truncate(300)),
    ];
    let mut n = 0;
    for (i, (what, fault)) in faults.into_iter().enumerate() {
        let ids = submit_n(&env, &a, 100 * (i as u32 + 1), 2).await;
        n += 2;
        f.peer.set(fault);
        let retried = env.st.metrics.jobs_retried.load(Ordering::Relaxed);
        let failed = env.st.metrics.as4_send_failed.load(Ordering::Relaxed);
        round(&env.st).await;
        for id in &ids {
            let (attempts, next, err, done) = job(&f.direct, "send", id).await;
            assert!(!done, "{what}: the send job is not given up");
            assert_eq!(attempts, 1, "{what}");
            assert!(next > 25.0, "{what}: retried after a backoff, not at once ({next} s)");
            assert!(!err.is_empty(), "{what}: the reason is recorded");
            let d = env.doc(&a, id).await;
            assert_eq!(d["state"], "validated", "{what}: {d}");
            assert_ne!(d["status"], "failed", "{what}");
        }
        assert!(env.st.metrics.jobs_retried.load(Ordering::Relaxed) >= retried + 2, "{what}: retries are counted");
        assert!(
            env.st.metrics.as4_send_failed.load(Ordering::Relaxed) >= failed + 2,
            "{what}: failed sending attempts are counted (the alert on asp_as4_send_failed_total)"
        );
        // A second failure waits longer (exponential backoff).
        sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'send' AND done_at IS NULL")
            .execute(&f.direct)
            .await
            .unwrap();
        round(&env.st).await;
        let (attempts, next, _, _) = job(&f.direct, "send", &ids[0]).await;
        assert_eq!(attempts, 2, "{what}");
        assert!(next > 55.0, "{what}: the second delay is longer ({next} s)");
        f.peer.set(Fault::None);
        settle(&env, &f.direct, n).await;
    }
    exactly_once(&env, &f.direct, n).await;
    // What the alerts read (docs/OPERATIONS.md, deploy/prometheus/alerts.yml).
    assert!(metric(&f.ops, "asp_as4_send_failed_total").await >= 28.0);
    assert!(metric(&f.ops, "asp_jobs_retried_total").await >= 28.0);
    assert_eq!(metric(&f.ops, "asp_jobs_dead").await, 0.0);
}

/// A thin line: the message needs more than HTTP_TIMEOUT_SECS, and its bytes keep moving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_invoice_gets_the_time_that_its_size_needs() {
    let (env, f) = need_db!(
        setup_faulty("ch_large", |c| {
            c.http_timeout = Duration::from_secs(1);
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    // 2 MB that do not compress, 32 KB at most each 50 ms: 2.4 s at least.
    f.peer.set(Fault::Latency(Duration::from_millis(50)));
    let (code, v) = env.submit(&a, &large_invoice(1, 2_100_000), None).await;
    assert_eq!(code, 202, "{v}");
    round(&env.st).await;
    let (attempts, _, err, done) = job(&env.st.db, "send", v["id"].as_str().unwrap()).await;
    assert!(done && attempts == 1 && err.is_empty(), "sent at the first attempt: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_receiving_access_point_within_the_timeout_just_takes_longer() {
    let (env, f) = need_db!(setup_faulty("ch_peer_slow", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    f.peer.set(Fault::Latency(Duration::from_millis(150)));
    let ids = submit_n(&env, &a, 1, 3).await;
    round(&env.st).await;
    for id in &ids {
        assert_eq!(env.doc(&a, id).await["state"], "sent", "delivered on the first attempt");
    }
    settle(&env, &f.direct, 3).await;
    exactly_once(&env, &f.direct, 3).await;
    assert_eq!(env.st.metrics.jobs_retried.load(Ordering::Relaxed), 0);
}

// ---------------------------------------------------------------------------------------------------------------
// Every line at once

/// A bad day on the internet: delays, lost packets and broken connections at random between the clients and us, us and the
/// buyer's access point, corner 5 (both ways) and the client's webhook. The clients repeat what got no answer, as docs/API.md
/// says; whatever arrived twice or answered nobody counts once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_bad_lines_everywhere_each_invoice_is_accepted_sent_reported_and_told_once() {
    const N: u32 = 32;
    let (env, f) = need_db!(setup_faulty("ch_weather", |c| c.http_timeout = Duration::from_secs(8)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, w) = env.call(&a, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    assert_eq!(code, 200, "{w}");
    let client = Proxy::to(&env.api).await;
    // CHAOS_SEED: another day.
    let day: u64 = std::env::var("CHAOS_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for (n, line) in [&client, &f.peer, &f.c5, &f.hooks].into_iter().enumerate() {
        let seed = day.wrapping_mul(1000) + n as u64;
        line.set(Fault::Weather(Weather { seed, delay: Duration::from_millis(40), loss: 8, breaks: 35 }));
    }
    let api = client.front(&env.api);
    let submit = async |i: u32| {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().unwrap();
        let (xml, idem) = (invoice(i), Uuid::new_v4().to_string());
        for tries in 1..=30 {
            let request = http.post(format!("{api}/v1/documents")).bearer_auth(&a).header("Idempotency-Key", &idem);
            let answer = match request.header("Content-Type", "application/xml").body(xml.clone()).send().await {
                Ok(r) => (r.status().as_u16(), r.json::<Value>().await),
                Err(_) => continue,
            };
            match answer {
                (200 | 202, Ok(v)) => return (v["id"].as_str().unwrap().to_string(), tries),
                (200 | 202 | 503, _) => {}
                (code, v) => panic!("invoice {i}: {code} {v:?}"),
            }
        }
        panic!("invoice {i} got no answer 30 times");
    };
    let mut answers = vec![];
    for from in (1..=N).step_by(8) {
        answers.extend(futures_util::future::join_all((from..from + 8).map(&submit)).await);
    }
    let ids: std::collections::BTreeSet<&String> = answers.iter().map(|(id, _)| id).collect();
    assert_eq!(ids.len(), N as usize, "an id each");
    assert!(answers.iter().any(|(_, tries)| *tries > 1), "the line was bad");
    settle(&env, &f.direct, N.into()).await;
    exactly_once(&env, &f.direct, N.into()).await;
    assert!(env.st.metrics.jobs_retried.load(Ordering::Relaxed) > 0, "to the access points too");
    env.until("every event told", async || {
        count(&f.direct, "SELECT count(*) FROM jobs WHERE kind = 'webhook' AND done_at IS NULL").await == 0
    })
    .await;
    // An event whose answer got lost comes again, under the same id: each one arrived.
    let told: std::collections::BTreeSet<String> = (env.hooks.lock().unwrap().iter())
        .map(|(_, body)| serde_json::from_slice::<Value>(body).unwrap()["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(told.len() as i64, count(&f.direct, "SELECT count(*) FROM webhook_events").await);
    eprintln!(
        "day {day}: {} submissions for {N} invoices, {} jobs repeated, {} messages twice at corner 5, {} webhooks for {} events",
        answers.iter().map(|(_, tries)| tries).sum::<usize>(),
        env.st.metrics.jobs_retried.load(Ordering::Relaxed),
        env.c5.duplicates.load(Ordering::Relaxed),
        env.hooks.lock().unwrap().len(),
        told.len()
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Corner 5 (the FTA)

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_down_slow_or_failing_delays_reporting_but_never_sending() {
    let (env, f) = need_db!(setup_faulty("ch_c5", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let mut n = 0;
    for (i, (what, fault)) in [
        ("down", Fault::Down),
        ("hung", Fault::Hang),
        ("503 maintenance page", http("503 Service Unavailable", "text/html", "<h1>Scheduled maintenance</h1>")),
        ("half an answer", Fault::Truncate(120)),
    ]
    .into_iter()
    .enumerate()
    {
        f.c5.set(fault);
        let ids = submit_n(&env, &a, 10 * (i as u32 + 1), 2).await;
        n += 2;
        // Sending does not wait for the FTA.
        env.until("sent while corner 5 is unreachable", async || {
            let mut all = true;
            for id in &ids {
                all &= env.doc(&a, id).await["state"] == "sent";
            }
            all
        })
        .await;
        for id in &ids {
            let d = env.doc(&a, id).await;
            // Half an answer: corner 5 has the report (and may confirm it at once), we lack its receipt: the
            // report is sent again until the receipt is recorded.
            let fta = d["fta_state"].as_str().unwrap();
            assert!(fta == "pending" || (what == "half an answer" && fta == "accepted"), "{what}: {d}");
            let (attempts, _, err, done) = job(&f.direct, "report", id).await;
            assert!(!done && attempts >= 1 && !err.is_empty(), "{what}: report retried ({attempts}, {err})");
        }
        assert_eq!(count(&f.direct, "SELECT count(*) FROM documents WHERE fta_state = 'failed'").await, 0);
        f.c5.set(Fault::None);
        settle(&env, &f.direct, n).await;
    }
    exactly_once(&env, &f.direct, n).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_confirming_twice_or_late_records_one_acceptance() {
    let env = need_db!(setup("ch_c5_dup").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let ids = submit_n(&env, &a, 1, 2).await;
    env.until("reported and accepted", async || {
        let mut all = true;
        for id in &ids {
            all &= env.doc(&a, id).await["fta_state"] == "accepted";
        }
        all
    })
    .await;
    let c5 = (*env.c5.creds).clone();
    // Corner 5 repeats its confirmation of the first invoice's report three times, under new MessageIds.
    let tdd: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&ids[0])
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    for _ in 0..3 {
        let (h, mls) = mls_message("000773", &tdd, peppol::mls::Code::Accepted);
        let (code, body) = env.as4_send(&c5, &h, &mls, &new_message_id()).await;
        assert_eq!(code, 200);
        assert!(body.contains("Receipt"), "a repeated confirmation still gets a receipt: {body}");
    }
    // ... and a late contradicting one changes nothing: accepted is final.
    let (h, mls) = mls_message("000773", &tdd, peppol::mls::Code::Rejected);
    env.as4_send(&c5, &h, &mls, &new_message_id()).await;
    assert_eq!(env.doc(&a, &ids[0]).await["fta_state"], "accepted");
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM document_events WHERE document_id = '{}' AND state = 'fta_accepted'",
            ids[0]
        ))
        .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_rejecting_reports_is_shown_to_the_client() {
    let env = need_db!(setup("ch_c5_rej").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    // Corner 5 answers every report with MLS RE.
    *env.c5.verdict.lock().unwrap() = Some(peppol::mls::Code::Rejected);
    let ids = submit_n(&env, &a, 1, 2).await;
    env.until("rejected by the FTA", async || {
        let mut all = true;
        for id in &ids {
            all &= env.doc(&a, id).await["fta_state"] == "rejected";
        }
        all
    })
    .await;
    // The invoice itself still went to the buyer; the FTA's verdict is the client's to act on.
    for id in &ids {
        let d = env.doc(&a, id).await;
        assert!(matches!(d["state"].as_str(), Some("sent" | "delivered")), "{d}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// PostgreSQL

/// Submits with an Idempotency-Key until the API takes it, as a client following docs/API.md does; returns the
/// answers seen on the way.
async fn submit_until_accepted(env: &Env, key: &str, xml: &str, idem: &str) -> (String, Vec<u16>) {
    let mut seen = vec![];
    for _ in 0..200 {
        let res = env
            .http
            .post(format!("{}/v1/documents", env.api))
            .bearer_auth(key)
            .header("Content-Type", "application/xml")
            .header("Idempotency-Key", idem)
            .body(xml.to_string())
            .timeout(Duration::from_secs(20))
            .send()
            .await;
        let Ok(res) = res else {
            seen.push(0);
            continue;
        };
        let code = res.status().as_u16();
        let retry_after = res.headers().get("retry-after").is_some();
        let v: Value = res.json().await.unwrap_or(Value::Null);
        seen.push(code);
        match code {
            200 | 202 => return (v["id"].as_str().unwrap().to_string(), seen),
            503 => {
                assert!(retry_after, "a 503 says when to retry: {v}");
                assert!(v["error"].is_string(), "{v}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // It took longer than REQUEST_TIMEOUT_SECS: its connection led to a database host that is gone.
            408 => {}
            other => panic!("unexpected answer {other} during a database outage: {v}"),
        }
    }
    panic!("never accepted: {seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submissions_during_a_database_outage_get_503_and_retries_store_each_invoice_once() {
    let (env, f) = need_db!(setup_faulty("ch_db_submit", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    // Warm: the pool has connections when the outage starts.
    env.get(&a, "/v1/me").await;
    let invoices: Vec<(String, String)> = (1..=12).map(|i| (invoice(i), Uuid::new_v4().to_string())).collect();
    let outage = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        f.db.set(Fault::Down);
        let (code, body) = ready(&f.ops).await;
        assert_eq!(code, 503, "readiness shows the outage: {body}");
        assert!(body.contains("database"), "{body}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        f.db.set(Fault::None);
    };
    let clients =
        futures_util::future::join_all(invoices.iter().map(|(xml, idem)| submit_until_accepted(&env, &a, xml, idem)));
    let (results, ()) = tokio::join!(clients, outage);
    let saw_503 = results.iter().any(|(_, seen)| seen.contains(&503));
    assert!(saw_503, "the outage was seen by some submissions: {:?}", results.iter().map(|r| &r.1).collect::<Vec<_>>());
    assert_eq!(ready(&f.ops).await.0, 200, "ready again");
    // Each invoice once, whatever the client had to repeat.
    let mut ids: Vec<&String> = results.iter().map(|(id, _)| id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 12);
    settle(&env, &f.direct, 12).await;
    exactly_once(&env, &f.direct, 12).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_restart_in_the_middle_of_recording_results_loses_and_doubles_nothing() {
    let (env, f) = need_db!(
        setup_faulty("ch_db_restart", |c| {
            quick(c);
            c.cluster.job_lease = Duration::from_secs(3);
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let ids = submit_n(&env, &a, 1, 6).await;
    // The receiver and corner 5 take a while: the database restarts while the workers wait for their answers,
    // before they record them.
    env.c5.delay_ms.store(800, Ordering::Relaxed);
    f.peer.set(Fault::Latency(Duration::from_millis(400)));
    let worker = tokio::spawn({
        let st = env.st.clone();
        async move { round(&st).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    f.db.set(Fault::Down);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    f.db.set(Fault::None);
    worker.await.unwrap();
    f.peer.set(Fault::None);
    env.c5.delay_ms.store(0, Ordering::Relaxed);
    // Whatever happened on the wire, the leases expire or the retries come and everything is recorded once.
    tokio::time::sleep(Duration::from_secs(3)).await;
    settle(&env, &f.direct, ids.len() as i64).await;
    exactly_once(&env, &f.direct, ids.len() as i64).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_cut_off_from_the_database_is_replaced_and_its_late_results_are_fenced() {
    let env = need_db!(
        setup_with("ch_partition", |c| {
            quick(c);
            c.cluster.job_lease = Duration::from_secs(2);
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let n = 4;
    submit_n(&env, &a, 1, n as u32).await;
    // Worker A reaches the database through a link that is about to drop every packet; worker B (env.st) does not.
    let link = common::fault::Proxy::start(vec![db_addr()]).await;
    let a_st =
        AppState::with_pool((*env.st.cfg).clone(), pool_through("ch_partition", &link, &env.st.cfg.cluster).await)
            .unwrap();
    // A claims everything and waits on a slow corner 5 ...
    env.c5.delay_ms.store(2500, Ordering::Relaxed);
    let a_worker = tokio::spawn({
        let st = a_st.clone();
        async move { round(&st).await }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while count(&env.st.db, "SELECT count(*) FROM jobs WHERE kind = 'report' AND locked_until > now()").await < n {
        assert!(std::time::Instant::now() < deadline, "worker A never claimed the reports");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // ... then the partition.
    link.set(Fault::Hang);
    env.c5.delay_ms.store(0, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(3)).await;
    settle(&env, &env.st.db, n).await;
    assert!(
        env.st.metrics.lease_expiries.load(Ordering::Relaxed) > 0,
        "B took over expired leases (asp_job_lease_expiries_total shows it)"
    );
    // The partition heals: A's late results find their leases gone and record nothing.
    link.set(Fault::None);
    tokio::time::timeout(Duration::from_secs(60), a_worker)
        .await
        .expect("worker A finishes after the partition")
        .unwrap();
    assert!(a_st.metrics.leases_lost.load(Ordering::Relaxed) + a_st.metrics.jobs_retried.load(Ordering::Relaxed) > 0);
    settle(&env, &env.st.db, n).await;
    exactly_once(&env, &env.st.db, n).await;
}

/// The database's host freezes, is switched off, and a standby takes over its address: no reset tells the services that nobody
/// will answer the statements they wait for. They go on with new connections, without a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_host_that_vanishes_leaves_no_service_waiting_for_it() {
    let (env, f) = need_db!(
        setup_faulty("ch_db_host", |c| {
            quick(c);
            c.cluster.job_lease = Duration::from_secs(3);
            c.cluster.leader_lease = Duration::from_secs(3);
            c.request_timeout = Duration::from_secs(5);
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let service = tokio::spawn({
        let (st, stopped) = (env.st.clone(), stopped.clone());
        async move { tokio::join!(jobs::worker(st.clone(), stopped.clone()), fiscenvo_asp::periodic::leader(st, stopped)) }
    });
    let mut n = 0;
    for busy in [true, false] {
        for i in 0..6 {
            submit_until_accepted(&env, &a, &invoice(n + i + 1), &Uuid::new_v4().to_string()).await;
        }
        n += 6;
        if !busy {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        f.db.set(Fault::Hang);
        tokio::time::sleep(Duration::from_secs(1)).await;
        f.db.strand();
        f.db.set(Fault::None);
        for i in 0..2 {
            submit_until_accepted(&env, &a, &invoice(n + i + 1), &Uuid::new_v4().to_string()).await;
        }
        n += 2;
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while count(&f.direct, "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await
            > 0
        {
            assert!(std::time::Instant::now() < until, "the worker still waits for the host that vanished");
            // (What failed in the meantime is due: the test does not wait for the backoff.)
            sqlx::query("UPDATE jobs SET run_at = now() WHERE done_at IS NULL AND kind <> 'mls'")
                .execute(&f.direct)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let leads = "SELECT count(*) FROM leader_leases WHERE name = 'periodic' AND expires_at > now()";
        while count(&f.direct, leads).await == 0 {
            assert!(std::time::Instant::now() < until, "no leader any more");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(20), service).await.expect("it stops").unwrap();
    // (Corner 5 repeats a confirmation that met the host that vanished, some seconds later.)
    settle(&env, &f.direct, n.into()).await;
    exactly_once(&env, &f.direct, n.into()).await;
}

/// The worker's host loses its power in the middle of a transaction. Its locks on the job and the document would stay as long
/// as the database believes in the connection (two hours, by the kernel's default).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_vanishes_in_the_middle_of_a_transaction_locks_nobody_out() {
    let env = need_db!(
        setup_with("ch_worker_host", |c| {
            quick(c);
            c.cluster.job_lease = Duration::from_secs(3);
        })
        .await
    );
    if pgbouncer().is_some() {
        return eprintln!("PgBouncer ends such transactions itself (idle_transaction_timeout)");
    }
    let ((_, a), _) = env.seller_and_buyer().await;
    let ids = submit_n(&env, &a, 1, 1).await;
    let link = Proxy::start(vec![db_addr()]).await;
    let lost =
        AppState::with_pool((*env.st.cfg).clone(), pool_through("ch_worker_host", &link, &env.st.cfg.cluster).await)
            .unwrap();
    link.set(Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let worker = tokio::spawn(async move { round(&lost).await });
    link.stalled().await;
    link.set(Fault::Hang);
    worker.abort();
    tokio::time::sleep(Duration::from_secs(4)).await;
    // The client can still ask about it, and another worker does the work.
    let asked = tokio::time::timeout(Duration::from_secs(5), env.doc(&a, &ids[0])).await.expect("an answer");
    assert_eq!(asked["state"], "validated");
    settle(&env, &env.st.db, 1).await;
    exactly_once(&env, &env.st.db, 1).await;
}

// ---------------------------------------------------------------------------------------------------------------
// Certificates expiring during a run

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_certificate_expiring_during_a_run_delays_sending_instead_of_failing_documents() {
    use peppol::testpki::TestCa;
    let ca = TestCa::new("Peppol test AP CA");
    let now = fiscenvo_asp::now_secs() as i64;
    // Valid for a few more seconds.
    let (cert, key) = ca.issue_with("POP000001", 7, None, Some((now - 3600, now + 4)));
    let env = need_db!(
        setup_with("ch_cert_expiry", |c| {
            c.ap_cert_pem = cert.clone();
            c.ap_key_pem = Some(key.clone());
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let ids = submit_n(&env, &a, 1, 1).await;
    round(&env.st).await;
    let (attempts, next, err, done) = job(&env.st.db, "send", &ids[0]).await;
    assert!(!done, "not given up: {err}");
    assert_eq!(attempts, 1);
    assert!(next > 25.0);
    assert!(err.contains("certificate") && err.contains("expired"), "{err}");
    assert_eq!(env.doc(&a, &ids[0]).await["state"], "validated");
    assert!(
        fiscenvo_asp::metrics::certificate_expiry(&env.st.ap_cert) < 0.0,
        "the expiry gauge for the alert is negative once expired"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The object store

/// A test environment whose documents go to MinIO through a fault proxy (bucket created as `migrate` would);
/// None without S3_TEST_ENDPOINT.
async fn env_s3(schema: &str, patience: u64) -> Option<(Env, Faults, common::fault::Proxy)> {
    let endpoint = std::env::var("S3_TEST_ENDPOINT").ok()?;
    let store = common::fault::Proxy::to(&endpoint).await;
    let cfg = fiscenvo_asp::config::S3Config {
        endpoint: store.url(),
        region: "me-central-1".into(),
        bucket: format!("asp-{}", schema.replace('_', "-")),
        access_key_id: std::env::var("S3_TEST_ACCESS_KEY").ok()?,
        secret_access_key: std::env::var("S3_TEST_SECRET").ok()?,
        session_token: None,
        path_style: true,
        prefix: "chaos/".into(),
    };
    let (env, f) = setup_faulty(schema, move |c| {
        c.http_timeout = Duration::from_secs(patience);
        c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(cfg);
    })
    .await?;
    env.st.blobs.ensure().await.unwrap();
    Some((env, f, store))
}

/// What MinIO and S3 answer when they cannot take a write.
fn s3_error(status: &str, code: &str, message: &str) -> Fault {
    http(
        status,
        "application/xml",
        &format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{message}</Message><RequestId>17E2B1</RequestId></Error>"
        ),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_store_that_is_down_failing_or_full_stores_nothing_and_submissions_are_retried() {
    let Some((env, f, store)) = env_s3("ch_s3_down", 2).await else {
        eprintln!("S3_TEST_ENDPOINT not set, skipping");
        return;
    };
    let ((_, a), _) = env.seller_and_buyer().await;
    let peer = peppol::testpki::self_signed_credentials("POP000222");
    let mut n = 0;
    for (i, (what, fault)) in [
        ("down", Fault::Down),
        ("hung", Fault::Hang),
        (
            "500 InternalError",
            s3_error(
                "500 Internal Server Error",
                "InternalError",
                "We encountered an internal error. Please try again.",
            ),
        ),
        ("503 SlowDown", s3_error("503 Slow Down", "SlowDown", "Please reduce your request rate.")),
        (
            "507 full",
            s3_error(
                "507 Insufficient Storage",
                "XMinioStorageFull",
                "Storage backend has reached its minimum free drive threshold. Please delete a few objects to proceed.",
            ),
        ),
        ("half an answer", Fault::Truncate(40)),
    ]
    .into_iter()
    .enumerate()
    {
        store.set(fault);
        let before = count(&f.direct, "SELECT count(*) FROM documents").await;
        let xml = invoice(500 + i as u32);
        let res = env
            .http
            .post(format!("{}/v1/documents", env.api))
            .bearer_auth(&a)
            .header("Content-Type", "application/xml")
            .header("Idempotency-Key", format!("s3-{i}"))
            .body(xml.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 503, "{what}");
        assert!(res.headers().get("retry-after").is_some(), "{what}");
        let v: Value = res.json().await.unwrap();
        assert_eq!(v["error"], "storage_unavailable", "{what}: {v}");
        let (code, body) = ready(&f.ops).await;
        assert_eq!(code, 503, "{what}: readiness shows it: {body}");
        // A peer's invoice for our client is not taken either: the sender is asked to retry (HTTP 503).
        let h = invoice_header("0235:1009999999", BUYER, &Uuid::new_v4().to_string());
        let (code, _) = env
            .as4_send(&peer, &h, &invoice(900 + i as u32).replace(SELLER, "0235:1009999999"), &new_message_id())
            .await;
        assert_eq!(code, 503, "{what}: inbound");
        assert_eq!(count(&f.direct, "SELECT count(*) FROM documents").await, before, "{what}: nothing half-stored");
        store.set(Fault::None);
        let (code, v) = env.submit(&a, &xml, Some(&format!("s3-{i}"))).await;
        assert_eq!(code, 202, "{what}: the retry is accepted: {v}");
        n += 1;
    }
    assert_eq!(ready(&f.ops).await.0, 200);
    settle(&env, &f.direct, n).await;
    exactly_once(&env, &f.direct, n).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_store_failing_while_documents_are_sent_delays_them_and_never_fails_them() {
    let Some((env, f, store)) = env_s3("ch_s3_jobs", 2).await else {
        eprintln!("S3_TEST_ENDPOINT not set, skipping");
        return;
    };
    let ((_, a), _) = env.seller_and_buyer().await;
    let mut n = 0;
    for (what, fault) in [
        ("down", Fault::Down),
        ("slow down", s3_error("503 Slow Down", "SlowDown", "Please reduce your request rate.")),
        // The bucket is gone or the store is misconfigured (another region, a renamed bucket): not "the object
        // is missing", which would fail the documents for good.
        ("no such bucket", s3_error("404 Not Found", "NoSuchBucket", "The specified bucket does not exist")),
        ("a proxy's 404 page", http("404 Not Found", "text/html", "<html>Not Found</html>")),
    ] {
        let ids = submit_n(&env, &a, 700 + n as u32, 2).await;
        n += 2;
        store.set(fault);
        round(&env.st).await;
        for id in &ids {
            for kind in ["send", "report"] {
                let (attempts, next, err, done) = job(&f.direct, kind, id).await;
                assert!(!done, "{what}: {kind} not given up: {err}");
                assert_eq!(attempts, 1, "{what}: {kind}");
                assert!(next > 25.0, "{what}: {kind} backs off");
            }
            assert_eq!(env.doc(&a, id).await["state"], "validated", "{what}");
        }
        store.set(Fault::None);
        settle(&env, &f.direct, n).await;
    }
    exactly_once(&env, &f.direct, n).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_object_store_only_slows_things_down() {
    // (Longer than it takes on a busy machine.)
    let Some((env, f, store)) = env_s3("ch_s3_slow", 30).await else {
        eprintln!("S3_TEST_ENDPOINT not set, skipping");
        return;
    };
    let ((_, a), _) = env.seller_and_buyer().await;
    store.set(Fault::Latency(Duration::from_millis(120)));
    submit_n(&env, &a, 1, 3).await;
    settle(&env, &f.direct, 3).await;
    exactly_once(&env, &f.direct, 3).await;
    assert_eq!(env.st.metrics.jobs_retried.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receivers_expired_certificate_delays_sending_instead_of_failing_the_invoice() {
    use peppol::testpki::TestCa;
    let ca = TestCa::new("Peppol test AP CA");
    let now = fiscenvo_asp::now_secs() as i64;
    let (ours, our_key) = ca.issue("POP000001", 1);
    // The buyer's access point let its certificate run out an hour ago (its SMP still publishes it).
    let (theirs, _) = ca.issue_with("POP000222", 2, None, Some((now - 400 * 86400, now - 3600)));
    let dir = std::env::temp_dir().join(format!("asp-chaos-dir-{}.json", Uuid::new_v4()));
    std::fs::write(
        &dir,
        serde_json::json!({ BUYER: { "url": "http://127.0.0.1:9/as4", "cert_pem": theirs } }).to_string(),
    )
    .unwrap();
    let env = need_db!(
        setup_with("ch_peer_cert", |c| {
            c.ap_cert_pem = ours.clone();
            c.ap_key_pem = Some(our_key.clone());
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.trust_any = false;
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let ids = submit_n(&env, &a, 1, 1).await;
    round(&env.st).await;
    let (attempts, next, err, done) = job(&env.st.db, "send", &ids[0]).await;
    assert!(!done, "retried until the receiver renews its certificate, not failed: {err}");
    assert_eq!(attempts, 1);
    assert!(next > 25.0);
    assert!(err.contains("POP000222") && err.contains("expired"), "{err}");
    assert_eq!(env.doc(&a, &ids[0]).await["state"], "validated");
}
