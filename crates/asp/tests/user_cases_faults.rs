//! Client flows under faults, end to end: a client's webhook endpoint down for hours and then back; a
//! receiving access point and corner 5 down for hours and then back (the backlog drains as soon as they
//! answer again, not hours later on the backoff schedule); one access point flooding us while other senders and
//! other clients go on as usual. (Submitting during a database outage: `chaos.rs`.)
//!
//! "Hours" are simulated by moving the jobs' next attempt forward one backoff step at a time, exactly as the
//! worker would meet them, without waiting. Needs DATABASE_URL_TEST; skipped otherwise.

mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::fault::{Fault, http};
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
    env.waited_for_hours().await;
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
    // (Corner 5 for two weeks.)
    sqlx::query("UPDATE jobs SET attempts = 60 WHERE kind = 'report'").execute(&f.direct).await.unwrap();
    f.peer.set(Fault::None);
    f.c5.set(Fault::None);
    env.waited_for_hours().await;
    // No retry falls due: the next invoice and its report get through at their first attempt, and the others to the same
    // access point follow at once.
    let n = n + 1;
    assert_eq!(env.submit(&a, &invoice(n), None).await.0, 202);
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

/// An endpoint that takes every fifth request only, until `healthy`, and the ids of the events it took.
#[derive(Default)]
struct Weak {
    requests: AtomicUsize,
    healthy: AtomicBool,
    taken: Mutex<Vec<String>>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_endpoint_that_comes_back_weak_costs_the_waiting_events_none_of_their_attempts() {
    let env = need_db!(setup("ucf_weak").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let weak = Arc::new(Weak::default());
    let hook = async |State(w): State<Arc<Weak>>, headers: HeaderMap| {
        let takes = w.requests.fetch_add(1, Ordering::SeqCst).is_multiple_of(5);
        if !takes && !w.healthy.load(Ordering::SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        w.taken.lock().unwrap().push(headers["x-asp-delivery"].to_str().unwrap().into());
        StatusCode::OK
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/hook", post(hook)).with_state(weak.clone()));
    let body = Some(json!({ "url": format!("{url}/hook") }));
    assert_eq!(env.call(&a, reqwest::Method::PUT, "/v1/webhook", body).await.0, 200);
    // The endpoint was down for hours: 40 events have used 8 of their 15 attempts and wait on the backoff.
    let client: Uuid = sqlx::query_scalar("SELECT client_id FROM participants WHERE value = $1")
        .bind(SELLER)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let mut conn = env.st.db.acquire().await.unwrap();
    for n in 0..45 {
        fiscenvo_asp::webhooks::emit_in(&mut conn, &env.st, client, "document.updated", json!({ "n": n }))
            .await
            .unwrap();
    }
    drop(conn);
    let wait = "UPDATE jobs SET attempts = 8, waits_for = 'client:' || client_id || ':webhook', wake_from = now(), run_at = now() + interval '2 hours'
                 WHERE id IN (SELECT id FROM jobs WHERE kind = 'webhook' ORDER BY id LIMIT 40)";
    sqlx::query(wait).execute(&env.st.db).await.unwrap();
    // It is back, takes the first of five new events and refuses most of what follows.
    let taken = || weak.taken.lock().unwrap().len();
    for _ in 0..30 {
        jobs::run_due(&env.st).await.unwrap();
    }
    assert!((1..20).contains(&taken()), "it took {} events", taken());
    let left = "SELECT min(max_attempts - attempts)::int8 FROM jobs WHERE done_at IS NULL AND attempts >= 8";
    assert_eq!(count(&env.st.db, left).await, 7, "being woken costs no attempt of its own");
    assert!(weak.requests.load(Ordering::SeqCst) < 45, "and the endpoint is not flooded");
    // Healthy again: the next success brings the rest, two by two.
    weak.healthy.store(true, Ordering::SeqCst);
    env.waited_for_hours().await;
    sqlx::query("UPDATE jobs SET run_at = now() WHERE id = (SELECT max(id) FROM jobs WHERE done_at IS NULL)")
        .execute(&env.st.db)
        .await
        .unwrap();
    assert!(rounds_without_fast_forward(&env, 20, async || taken() == 45).await, "{} of 45", taken());
    let once: HashSet<String> = weak.taken.lock().unwrap().iter().cloned().collect();
    assert_eq!(once.len(), 45);
}

/// A receiver may refuse one document for a reason of that document's own while it takes all others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_others_get_through_costs_a_waiting_document_none_of_its_days() {
    // The same access point's address for this receiver is dead.
    let elsewhere = "0235:1009999999";
    let env = need_db!(
        setup_with("ucf_own_trouble", |c| {
            let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
            let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            peers[elsewhere] = json!({ "url": "http://127.0.0.1:9/as4", "cert_pem": peers[BUYER]["cert_pem"] });
            std::fs::write(path, peers.to_string()).unwrap();
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &invoice_to(1, elsewhere), None).await;
    assert_eq!(code, 202, "{d}");
    let id = Uuid::parse_str(d["id"].as_str().unwrap()).unwrap();
    let begun = std::time::Instant::now();
    jobs::run_due(&env.st).await.unwrap();
    // Its attempts, and the seconds until the next one.
    let of = async || -> (i32, f64) {
        sqlx::query_as(
            "SELECT attempts, extract(epoch FROM run_at - now())::float8 FROM jobs WHERE kind = 'send' AND ref_id = $1",
        )
        .bind(id)
        .fetch_one(&env.st.db)
        .await
        .unwrap()
    };
    let others = async |from: u32| {
        for n in from..from + 15 {
            assert_eq!(env.submit(&a, &invoice(n), None).await.0, 202);
            jobs::run_due(&env.st).await.unwrap();
        }
        let left = "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state <> 'sent'";
        assert!(rounds_without_fast_forward(&env, 20, async || count(&env.st.db, left).await == 1).await);
    };
    // (On a machine so slow that its time has come meanwhile there is nothing to see.)
    let not_before = |secs: f64, since: std::time::Instant| secs - 1.0 - since.elapsed().as_secs_f64();
    others(100).await;
    let ((attempts, next), least) = (of().await, not_before(30.0, begun));
    assert!(least < 0.0 || attempts < 2 && next > least, "it failed a moment ago: {attempts}, {next} s");
    // Hours later their successes bring it forward: one attempt, which is none of its own, and the next not soon after.
    sqlx::query("UPDATE jobs SET attempts = 9, woken = 0, waits_for = 'ap:POP000001', wake_from = now(), run_at = now() + interval '5 hours' WHERE ref_id = $1 AND kind = 'send'")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();
    let failed = || env.st.metrics.as4_send_failed.load(Ordering::Relaxed);
    let (before, begun) = (failed(), std::time::Instant::now());
    others(200).await;
    let (tried, (attempts, next), least) = (failed() - before, of().await, not_before(60.0, begun));
    assert!(least < 0.0 || tried == 1 && matches!(attempts, 8 | 9) && next > least, "{tried}, {attempts}, {next} s");
}

/// The buyer's access point, or what stands in front of it, answers HTTP 413. That is no refusal of the document: it
/// arrives once they take more. Meanwhile its client reads what would help, and what is small enough for them does not
/// have it sent each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_that_is_too_large_for_its_receiver_says_so_and_waits_for_larger_limits() {
    let (env, f) = need_db!(setup_faulty("ucf_too_large", |_| ()).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let too_large = || {
        let page = "<html><head><title>413 Request Entity Too Large</title></head></html>";
        f.peer.set(http("413 Request Entity Too Large", "text/html", page));
    };
    let submitted = async |n: u32| -> Uuid {
        let (code, d) = env.submit(&a, &invoice(n), None).await;
        assert_eq!(code, 202, "{d}");
        d["id"].as_str().unwrap().parse().unwrap()
    };
    let job = async |id: Uuid| -> (i32, Option<String>, String) {
        let sql = "SELECT attempts, waits_for, coalesce(last_error, '') FROM jobs WHERE kind = 'send' AND ref_id = $1";
        sqlx::query_as(sql).bind(id).fetch_one(&f.direct).await.unwrap()
    };
    // The first time they hang up before their page is through.
    let page = "HTTP/1.1 413 Request Entity Too Large\r\nContent-Type: text/html\r\nContent-Length: 500\r\n\r\n<html>";
    f.peer.set(Fault::Respond(page.into()));
    let id = submitted(1).await;
    jobs::run_due(&env.st).await.unwrap();
    let (attempts, waits_for, error) = job(id).await;
    assert_eq!((attempts, waits_for.as_deref()), (1, Some("ap:POP000001 (HTTP 413)")), "{error}");
    let says = "the receiving access point takes no message of this size (HTTP 413 for ";
    let bytes = error.strip_prefix(says).and_then(|e| e.strip_suffix(" bytes)")).map(|n| n.parse::<usize>().unwrap());
    assert!(bytes > Some(1000), "{error}");
    // Its client is told in the tenth minute, and reads it as long as it lasts.
    let ten_minutes_ago = "UPDATE jobs SET created_at = created_at - interval '10 minutes', run_at = CASE kind WHEN 'delay' THEN now() ELSE run_at END
                            WHERE kind IN ('send', 'delay')";
    sqlx::query(ten_minutes_ago).execute(&f.direct).await.unwrap();
    jobs::run_due(&env.st).await.unwrap();
    let reason = "the receiver's access point POP000001 takes no message of this size";
    let d = env.doc(&a, &id.to_string()).await;
    assert_eq!((&d["state"], &d["delay"]["reason"]), (&json!("validated"), &json!(reason)), "{d}");
    let told = d["events"].as_array().unwrap().iter().find(|e| e["event"] == "delayed").unwrap()["detail"].to_string();
    assert!(told.contains(&format!("not delivered yet: {reason}; the next attempt is at ")), "{told}");

    // Hours later smaller ones get through.
    f.peer.set(Fault::None);
    env.waited_for_hours().await;
    for n in 2..5 {
        let small = submitted(n).await;
        jobs::run_due(&env.st).await.unwrap();
        assert_eq!(env.doc(&a, &small.to_string()).await["state"], "sent");
    }
    jobs::run_due(&env.st).await.unwrap();
    assert_eq!(job(id).await.0, 1, "it has its own time");

    // After three days it is given up, and goes out again by the name that `status` shows.
    too_large();
    let last = "UPDATE jobs SET attempts = max_attempts - 1, run_at = now() WHERE kind = 'send' AND done_at IS NULL";
    sqlx::query(last).execute(&f.direct).await.unwrap();
    jobs::run_due(&env.st).await.unwrap();
    let failure = &env.doc(&a, &id.to_string()).await["failure"];
    assert_eq!(failure["message"], format!("It could not be delivered in three days: {reason}"), "{failure}");
    assert_eq!((&failure["code"], &failure["repair"]), (&json!("not_delivered"), &json!("retry")));
    let (status, _) = fiscenvo_asp::ops::status(&env.st, true).await.unwrap();
    let status: Value = serde_json::from_str(&status).unwrap();
    let who = status["given_up"]["rows"][0]["who"].as_str().unwrap();
    assert_eq!(who, "ap:POP000001 (HTTP 413)");
    f.peer.set(Fault::None);
    let since = (time::OffsetDateTime::now_utc() - time::Duration::days(1)).date().to_string();
    let args = ["--failed-since", &since, "--receiver", who, "--yes", "--by", "Jane Doe"].map(String::from);
    fiscenvo_asp::cli::command(&env.st, "document-retry", &args).await.unwrap();
    env.until("sent", async || env.doc(&a, &id.to_string()).await["state"] == "sent").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_endpoint_is_not_asked_again_before_the_time_it_names() {
    let (env, f) = need_db!(setup_faulty("ucf_retry_after", |_| ()).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, w) = env.call(&a, reqwest::Method::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    assert_eq!(code, 200, "{w}");
    let client: Uuid = sqlx::query_scalar("SELECT client_id FROM participants WHERE value = $1")
        .bind(SELLER)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let event = async || {
        let mut conn = f.direct.acquire().await.unwrap();
        fiscenvo_asp::webhooks::emit_in(&mut conn, &env.st, client, "document.updated", json!({})).await.unwrap();
    };
    let busy = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 1800\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    f.hooks.set(Fault::Respond(busy.into()));
    event().await;
    jobs::run_due(&env.st).await.unwrap();
    let waits = "SELECT count(*) FROM jobs WHERE kind = 'webhook' AND done_at IS NULL AND attempts = 1
                    AND run_at > now() + interval '28 minutes' AND last_error = 'HTTP 429 Too Many Requests'";
    assert_eq!(count(&f.direct, waits).await, 1);
    // Another event gets through; that does not shorten the time it asked for.
    f.hooks.set(Fault::None);
    event().await;
    jobs::run_due(&env.st).await.unwrap();
    let delivered = || env.hooks.lock().unwrap().len();
    assert_eq!((delivered(), count(&f.direct, waits).await), (1, 1));
    // After that time (and hours of the same answer) it goes with the next one that gets through, not on its own backoff.
    env.waited_for_hours().await;
    event().await;
    for _ in 0..2 {
        jobs::run_due(&env.st).await.unwrap();
    }
    assert_eq!(delivered(), 3);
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
