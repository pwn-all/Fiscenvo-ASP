//! Client flows under faults, end to end: a client's webhook endpoint down for hours and then back; a
//! receiving access point and corner 5 down for hours and then back (the backlog drains as soon as they
//! answer again, not hours later on the backoff schedule); one access point flooding us while other senders and
//! other clients go on as usual. (Submitting during a database outage: `chaos.rs`.)
//!
//! "Hours" are simulated by moving the jobs' next attempt forward one backoff step at a time, exactly as the
//! worker would meet them, without waiting. Needs DATABASE_URL_TEST; skipped otherwise.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::fault::Fault;
use common::*;
use fiscenvo_asp::{crypto, jobs};
use serde_json::{Value, json};
use uuid::Uuid;

async fn count(db: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(db).await.unwrap()
}

/// One backoff step of an outage: every waiting job of `kind` becomes due (as if its delay had passed) and the
/// worker meets the fault again.
async fn one_backoff_step(env: &Env, db: &sqlx::PgPool, kind: &str) {
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = $1 AND done_at IS NULL AND run_at > now()")
        .bind(kind)
        .execute(db)
        .await
        .unwrap();
    jobs::run_due(&env.st).await.unwrap();
}

/// Worker rounds as production runs them (no fast-forwarding), for at most `secs`.
async fn rounds_without_fast_forward(env: &Env, secs: u64, done: impl AsyncFn() -> bool) -> bool {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        if done().await {
            return true;
        }
        jobs::run_due(&env.st).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    done().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_webhook_endpoint_down_for_hours_gets_every_event_once_soon_after_it_is_back() {
    let (env, f) = need_db!(setup_faulty("ucf_webhook", |c| c.http_timeout = Duration::from_secs(2)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, w) = env.call(&a, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    assert_eq!(code, 200, "{w}");
    let secret = w["secret"].as_str().unwrap().to_string();
    // The client's endpoint goes down (an ERP maintenance window) ...
    f.hooks.set(Fault::Down);
    for i in 1..=4 {
        assert_eq!(env.submit(&a, &invoice(i), None).await.0, 202);
    }
    // ... while documents go on: sent, reported, accepted.
    env.until("documents done", async || {
        count(
            &f.direct,
            "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'sent' AND fta_state = 'accepted'",
        )
        .await
            == 4
    })
    .await;
    // Eight backoff steps (30 s doubling: about two hours of outage).
    for _ in 0..8 {
        one_backoff_step(&env, &f.direct, "webhook").await;
    }
    let pending = count(&f.direct, "SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL").await;
    assert!(pending >= 12, "every event waits for the endpoint ({pending})");
    assert_eq!(
        count(&f.direct, "SELECT count(*) FROM jobs WHERE kind = 'webhook' AND done_at IS NOT NULL").await,
        0,
        "nothing given up after hours"
    );
    assert!(env.hooks.lock().unwrap().is_empty());
    // The endpoint is back. The first retry that falls due finds it up ...
    f.hooks.set(Fault::None);
    sqlx::query("UPDATE jobs SET run_at = now() WHERE id = (SELECT min(id) FROM jobs WHERE kind = 'webhook' AND done_at IS NULL)")
        .execute(&f.direct)
        .await
        .unwrap();
    // ... and the rest follow at once, not on their own schedules up to hours later.
    let all = rounds_without_fast_forward(&env, 20, async || {
        count(&f.direct, "SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL").await == 0
    })
    .await;
    assert!(all, "the backlog drains as soon as the endpoint answers again");
    // Each event once, each signature valid.
    let got = env.hooks.lock().unwrap().clone();
    assert_eq!(got.len() as i64, pending);
    let mut ids = HashSet::new();
    for (sig, body) in &got {
        let v: Value = serde_json::from_slice(body).unwrap();
        assert!(ids.insert(v["id"].as_str().unwrap().to_string()), "an event delivered twice");
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        assert!(crypto::verify_webhook(secret.as_bytes(), sig, body, now, 300), "a valid signature");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiving_access_point_and_corner_5_down_for_hours_get_the_backlog_soon_after_they_are_back() {
    let (env, f) = need_db!(setup_faulty("ucf_backlog", |c| c.http_timeout = Duration::from_secs(2)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    f.peer.set(Fault::Down);
    f.c5.set(Fault::Down);
    let n = 6;
    for i in 1..=n {
        assert_eq!(env.submit(&a, &invoice(i), None).await.0, 202);
    }
    for _ in 0..8 {
        one_backoff_step(&env, &f.direct, "send").await;
        one_backoff_step(&env, &f.direct, "report").await;
    }
    assert_eq!(
        count(
            &f.direct,
            "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL AND attempts >= 8"
        )
        .await,
        2 * i64::from(n),
        "still trying after hours, nothing given up"
    );
    assert_eq!(
        count(&f.direct, "SELECT count(*) FROM documents WHERE state = 'failed' OR fta_state = 'failed'").await,
        0
    );
    f.peer.set(Fault::None);
    f.c5.set(Fault::None);
    // One retry of each falls due and succeeds: the others to the same access point follow at once.
    for kind in ["send", "report"] {
        sqlx::query(
            "UPDATE jobs SET run_at = now() WHERE id = (SELECT min(id) FROM jobs WHERE kind = $1 AND done_at IS NULL)",
        )
        .bind(kind)
        .execute(&f.direct)
        .await
        .unwrap();
    }
    let t = std::time::Instant::now();
    let drained = rounds_without_fast_forward(&env, 30, async || {
        count(&f.direct, "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state IN ('reported', 'accepted')").await
            == i64::from(n)
    })
    .await;
    assert!(drained, "the backlog is sent and reported as soon as the receivers answer again");
    eprintln!("backlog of {n} invoices sent and reported {:?} after the receivers answered again", t.elapsed());
    assert_eq!(count(&f.direct, "SELECT count(*) FROM document_events WHERE state = 'sent'").await, i64::from(n));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_access_point_flooding_us_does_not_stop_other_senders_or_other_clients() {
    let env = need_db!(
        setup_with("ucf_flood", |c| {
            c.cluster.peer_max_concurrent = 3;
            c.fta_reporting = true;
        })
        .await
    );
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    // A third client, receiving from a well-behaved access point.
    let (c, kc) = env.client("Desert Foods", ALL).await;
    env.registered(c, "0235:1005550001").await;
    let flooder = peppol::testpki::self_signed_credentials("POP000666");
    let polite = peppol::testpki::self_signed_credentials("POP000777");
    // 120 invoices at once from one access point to client B.
    let flood: Vec<_> = (0..120)
        .map(|i| {
            let (env, flooder) = (&env, &flooder);
            async move {
                let seller = "0235:1008880001";
                let h = invoice_header(seller, BUYER, &Uuid::new_v4().to_string());
                let xml = invoice(1000 + i).replace(SELLER, seller);
                env.as4_send(flooder, &h, &xml, &new_message_id()).await.0
            }
        })
        .collect();
    // Meanwhile another access point sends five invoices to client C, one after the other.
    let others = async {
        let mut codes = vec![];
        for i in 0..5 {
            let seller = "0235:1009990001";
            let h = invoice_header(seller, "0235:1005550001", &Uuid::new_v4().to_string());
            let xml = invoice(2000 + i).replace(SELLER, seller).replace(BUYER, "0235:1005550001");
            // An access point retries a 503 or a closed connection (the listener sheds everyone while the flood
            // holds its slots or its body budget; the per-peer quota applies after the signature is checked).
            let id = new_message_id();
            let mut code = 0;
            for attempt in 0..8 {
                code = env.as4_send(&polite, &h, &xml, &id).await.0;
                if code != 503 && code != 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200 * (attempt + 1))).await;
            }
            codes.push(code);
        }
        codes
    };
    let (flood_codes, other_codes) = tokio::join!(futures_util::future::join_all(flood), others);
    assert_eq!(other_codes, vec![200; 5], "the other sender is served while the flood is shed");
    // The flooder is shed: a 503, or its connection refused or closed (0); it retries later.
    let shed = flood_codes.iter().filter(|c| **c == 503 || **c == 0).count();
    assert!(shed > 0, "the flood is shed: {flood_codes:?}");
    assert!(flood_codes.iter().all(|c| [200, 503, 0].contains(c)), "{flood_codes:?}");
    // Client C's documents are processed in the first worker rounds although B's lane holds far more jobs.
    let c_docs = async || {
        count(&env.st.db, &format!("SELECT count(*) FROM documents WHERE client_id = '{c}' AND fta_state = 'accepted'"))
            .await
    };
    let fair = rounds_without_fast_forward(&env, 10, async || c_docs().await == 5).await;
    assert!(fair, "client C is not starved by client B's backlog");
    let (_, inbox) = env.get(&kc, "/v1/documents?direction=inbound").await;
    assert_eq!(inbox["items"].as_array().unwrap().len(), 5);
    // Client A, sending meanwhile, is not held up either.
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    let sent = rounds_without_fast_forward(&env, 10, async || env.doc(&ka, &id).await["state"] == "sent").await;
    assert!(sent);
    let _ = kb;
}
