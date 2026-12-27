//! Several replicas of every service in one test process, sharing one database (as separate processes share
//! it): two client API replicas, two AS4 access point replicas, three workers (each with its own pool, caches,
//! limiter, metrics), a slow fake corner 5. Proves: no document is recorded as sent or reported twice with
//! concurrent workers and a worker killed mid-lease (its leases expire and are taken over; the receivers drop
//! the repeats by MessageId); graceful shutdown hands leases back; leader failover without a periodic task
//! running twice, a stale leader fenced; rate limits and concurrency quotas hold across replicas; any API
//! replica serves any request; inbound duplicates are detected across AP replicas.
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped otherwise.

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use fiscenvo_asp::config::Config;
use fiscenvo_asp::fake_peer::FakePeer;
use fiscenvo_asp::{AppState, jobs, leader, limits, periodic};
use peppol::as4::Response;
use peppol::cert::{Cert, Credentials};
use peppol::testpki::self_signed;
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

struct Worker {
    st: AppState,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

struct Cluster {
    schema: String,
    cfg: Config,
    /// One Env per API replica (its `st` is that replica's state, its `api` that replica's URL).
    apis: Vec<Env>,
    /// The AS4 URLs of the two AP replicas.
    aps: Vec<String>,
    c5: FakePeer,
    workers: Vec<Worker>,
}

impl Cluster {
    async fn replica(&self) -> AppState {
        AppState::with_pool(self.cfg.clone(), pool(&self.schema).await).unwrap()
    }

    /// A worker process: the job worker and the leader loop on its own replica state.
    async fn start_worker(&mut self) -> usize {
        let st = self.replica().await;
        let (stop, stopped) = watch::channel(false);
        let s2 = st.clone();
        let task = tokio::spawn(async move {
            tokio::join!(jobs::worker(s2.clone(), stopped.clone()), periodic::leader(s2, stopped));
        });
        self.workers.push(Worker { st, stop, task });
        self.workers.len() - 1
    }

    /// Kills a worker as a crash would: no drain, no lease handed back.
    fn crash(&self, i: usize) {
        self.workers[i].task.abort();
    }

    async fn stop_all(&mut self) {
        for w in &self.workers {
            let _ = w.stop.send(true);
        }
        for w in self.workers.drain(..) {
            let _ = tokio::time::timeout(Duration::from_secs(10), w.task).await;
        }
    }

    fn db(&self) -> &sqlx::PgPool {
        &self.apis[0].st.db
    }

    async fn count(&self, sql: &str) -> i64 {
        self.apis[0].count(sql).await
    }
}

async fn cluster(schema: &str, workers: usize, tweak: impl FnOnce(&mut Config)) -> Option<Cluster> {
    let first = db(schema).await?;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = std::env::temp_dir().join(format!("asp-cluster-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (ap_cert, ap_key) = self_signed("POP000001");
    let (c5_cert, c5_key) = self_signed("POP000773");
    let (ap1_l, ap1) = bind().await;
    let (ap2_l, ap2) = bind().await;
    let (c5_l, c5_url) = bind().await;
    let (aps, ap1, ap2) =
        (vec![format!("{ap1}/as4"), format!("{ap2}/as4")], format!("{ap1}/as4"), format!("{ap2}/as4"));
    // Business documents reach AP replica 1, MLS messages replica 2: both serve the same access point.
    let directory = json!({
        BUYER: { "url": ap1, "cert_pem": ap_cert },
        "0242:000001": { "url": ap2, "cert_pem": ap_cert },
        "0242:000773": { "url": format!("{c5_url}/as4"), "cert_pem": c5_cert },
    });
    let dir_path = dir.join("directory.json");
    std::fs::write(&dir_path, directory.to_string()).unwrap();
    let mut cfg = config(&ap_cert, &ap_key, &ap1, &dir_path.to_string_lossy());
    cfg.cluster.job_lease = Duration::from_secs(3);
    cfg.cluster.leader_lease = Duration::from_secs(3);
    cfg.cluster.worker_poll = Duration::from_millis(100);
    cfg.cluster.worker_concurrency = 8;
    cfg.cluster.worker_batch = 8;
    cfg.cluster.shutdown_drain = Duration::from_secs(1);
    tweak(&mut cfg);
    let c5 = FakePeer::new(
        Credentials::from_pem(&c5_cert, &c5_key).unwrap(),
        Some((ap2.clone(), Cert::from_pem(&ap_cert).unwrap())),
    );
    serve(c5_l, c5.clone().router());
    let mut cl =
        Cluster { schema: schema.into(), cfg: cfg.clone(), apis: vec![], aps, c5: c5.clone(), workers: vec![] };
    let api_states = [AppState::with_pool(cfg.clone(), first).unwrap(), cl.replica().await];
    for (l, st) in [ap1_l, ap2_l].into_iter().zip([cl.replica().await, cl.replica().await]) {
        serve(l, fiscenvo_asp::ap::as4_router(st));
    }
    for st in api_states {
        let (l, url) = bind().await;
        serve(l, fiscenvo_asp::api_app(st.clone()));
        cl.apis.push(Env {
            st,
            api: url,
            as4: ap1.clone(),
            hook_url: String::new(),
            hooks: Default::default(),
            http: reqwest::Client::new(),
            c5: c5.clone(),
            ap_cert_pem: ap_cert.clone(),
        });
    }
    for _ in 0..workers {
        cl.start_worker().await;
    }
    Some(cl)
}

/// Documents with the same event more than once (a lifecycle step recorded twice).
const TWICE: &str = "SELECT count(*) FROM (SELECT document_id, state FROM document_events WHERE state IN ('sent', 'fta_reported', 'fta_accepted', 'validated') GROUP BY 1, 2 HAVING count(*) > 1) t";

async fn wait_for(what: &str, secs: u64, mut done: impl AsyncFnMut() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_document_is_sent_and_reported_once_with_concurrent_workers_and_a_crash() {
    let mut cl = need_db!(cluster("cl_once", 3, |_| {}).await);
    let ((_, a), (_, _b)) = cl.apis[0].seller_and_buyer().await;
    // Corner 5 takes 1.5 s to answer: reports are in flight when a worker dies.
    cl.c5.delay_ms.store(1500, Ordering::Relaxed);
    const N: u32 = 24;
    for i in 0..N {
        let api = &cl.apis[(i % 2) as usize];
        let (code, v) = api.submit(&a, &invoice(i + 1), None).await;
        assert_eq!(code, 202, "{v}");
    }
    // Wait until worker 0 holds leases on jobs it is running, then kill it.
    wait_for("worker 0 running jobs", 20, async || {
        cl.workers[0].st.metrics.jobs_done.load(Ordering::Relaxed) > 0
            && cl.count("SELECT count(*) FROM jobs WHERE done_at IS NULL AND locked_until > now()").await > 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    cl.crash(0);
    // ... and start it again (a restarted pod: a new process, the old leases still held until they expire).
    cl.start_worker().await;
    wait_for("all documents sent and accepted by the FTA", 120, async || {
        cl.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state = 'accepted'").await
            == i64::from(N)
            && cl.count("SELECT count(*) FROM documents WHERE direction = 'inbound' AND fta_state = 'accepted'").await
                == i64::from(N)
            && cl.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0
    })
    .await;
    let n = i64::from(N);
    // Recorded exactly once each, whatever ran twice on the wire.
    assert_eq!(cl.count("SELECT count(*) FROM document_events WHERE state = 'sent'").await, n);
    // Corner 5 may confirm (MLS) before the sender recorded the receipt; then "reported" is skipped, never doubled.
    assert_eq!(cl.count(TWICE).await, 0, "no document has an event twice");
    assert_eq!(cl.count("SELECT count(*) FROM document_events WHERE state = 'fta_accepted'").await, 2 * n);
    assert_eq!(
        cl.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await,
        n,
        "one inbound copy each"
    );
    assert_eq!(
        cl.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice-2%'").await,
        n,
        "one recorded transmission per invoice (Peppol Reporting counts are right)"
    );
    assert_eq!(
        cl.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%TaxData%'").await,
        2 * n
    );
    assert_eq!(cl.count("SELECT count(DISTINCT tdd_instance_id) FROM documents").await, 2 * n, "one TDD per document");
    assert_eq!(
        cl.count("SELECT count(*) FROM documents WHERE tdd_receipt IS NOT NULL").await,
        2 * n,
        "every report's evidence"
    );
    assert_eq!(
        cl.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND receipt IS NOT NULL").await,
        n
    );
    // Corner 5 kept every report once; what it got again was a repeat of the same MessageId.
    assert_eq!(cl.c5.received.lock().unwrap().len() as i64, 2 * n);
    let reclaimed = cl.count("SELECT coalesce(sum(reclaims), 0) FROM jobs").await;
    assert!(reclaimed > 0, "the killed worker's leases expired and were taken over");
    let expiries: u64 = cl.workers[1..].iter().map(|w| w.st.metrics.lease_expiries.load(Ordering::Relaxed)).sum();
    assert!(expiries > 0);
    assert!(
        cl.c5.duplicates.load(Ordering::Relaxed) > 0,
        "a report was sent again after the crash and dropped by MessageId"
    );
    // What the multi-host runs read from corner 5 (scripts/hosts/): every report once by SBDH instance id.
    let stats = {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let req = axum::http::Request::get("/stats").body(axum::body::Body::empty()).unwrap();
        let body = cl.c5.clone().router().oneshot(req).await.unwrap().into_body().collect().await.unwrap();
        serde_json::from_slice::<serde_json::Value>(&body.to_bytes()).unwrap()
    };
    assert_eq!(stats["tdd_unique"], 2 * n, "{stats}");
    assert_eq!(stats["tdd_repeats"], 0, "{stats}");
    assert_eq!(stats["received"], 2 * n, "{stats}");
    assert!(stats["duplicate_message_ids"].as_u64() > Some(0), "{stats}");
    // (The monthly Peppol Reporting job the leader queued has no OpenPeppol receiver in this test directory.)
    assert_eq!(
        cl.count(
            "SELECT count(*) FROM jobs WHERE done_at IS NOT NULL AND last_error IS NOT NULL AND kind <> 'peppol_report'"
        )
        .await,
        0
    );
    cl.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopping_worker_hands_its_leases_back_and_another_finishes_the_work() {
    let mut cl = need_db!(cluster("cl_drain", 1, |c| c.cluster.job_lease = Duration::from_secs(60)).await);
    let ((_, a), _) = cl.apis[0].seller_and_buyer().await;
    cl.c5.delay_ms.store(4000, Ordering::Relaxed);
    for i in 0..3 {
        assert_eq!(cl.apis[0].submit(&a, &invoice(i + 1), None).await.0, 202);
    }
    wait_for("reports in flight", 20, async || {
        cl.count("SELECT count(*) FROM jobs WHERE kind = 'report' AND locked_until > now()").await > 0
    })
    .await;
    let _ = cl.workers[0].stop.send(true);
    // Handed back after the drain time (1 s), the attempt not counted: no waiting for the 60 s lease.
    wait_for("leases handed back", 10, async || {
        cl.count("SELECT count(*) FROM jobs WHERE done_at IS NULL AND locked_until IS NOT NULL").await == 0
    })
    .await;
    assert_eq!(
        cl.count("SELECT count(*) FROM jobs WHERE kind = 'report' AND done_at IS NULL AND attempts > 0").await,
        0
    );
    assert!(cl.workers[0].st.metrics.leases_released.load(Ordering::Relaxed) > 0);
    cl.c5.delay_ms.store(0, Ordering::Relaxed);
    cl.start_worker().await;
    wait_for("reports done by the next worker", 30, async || {
        cl.count("SELECT count(*) FROM documents WHERE fta_state = 'accepted'").await == 6
    })
    .await;
    assert_eq!(cl.count(TWICE).await, 0, "no document has an event twice");
    assert_eq!(cl.count("SELECT count(*) FROM document_events WHERE state = 'fta_accepted'").await, 6);
    cl.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_failover_never_runs_a_periodic_task_twice_and_fences_a_stale_leader() {
    let mut cl = need_db!(cluster("cl_leader", 3, |_| {}).await);
    let lease = |cl: &Cluster| {
        let db = cl.db().clone();
        async move {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT holder, token FROM leader_leases WHERE name = 'periodic' AND expires_at > now()",
            )
            .fetch_optional(&db)
            .await
            .unwrap()
        }
    };
    wait_for("a leader and its first runs", 20, async || {
        cl.count("SELECT count(DISTINCT task) FROM singleton_runs").await == periodic::TASKS.len() as i64
    })
    .await;
    let (first, token) = lease(&cl).await.unwrap();
    let leader = cl.workers.iter().position(|w| *w.st.instance == first).unwrap();
    assert_eq!(cl.workers.iter().map(|w| w.st.metrics.is_leader.load(Ordering::Relaxed)).sum::<u64>(), 1);
    // The leader dies without handing the lease back: another worker takes over once it expires.
    cl.crash(leader);
    let before_runs: Vec<(String, String, String, i64)> =
        sqlx::query_as("SELECT task, period, holder, token FROM singleton_runs ORDER BY task, period")
            .fetch_all(cl.db())
            .await
            .unwrap();
    let t0 = std::time::Instant::now();
    wait_for("a new leader", 15, async || lease(&cl).await.is_some_and(|(h, _)| h != first)).await;
    assert!(t0.elapsed() <= periodic::failover_bound(cl.cfg.cluster.leader_lease) + Duration::from_secs(2));
    let (second, token2) = lease(&cl).await.unwrap();
    assert!(token2 > token, "a new term has a new fencing token");
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Every period recorded before the crash kept its original holder and token; if a wall-clock period boundary
    // (such as the 5-minute revocation_refresh bucket) rolled over during failover, the new leader may run at
    // most one strictly newer period per task under token2.
    let after_runs: Vec<(String, String, String, i64)> =
        sqlx::query_as("SELECT task, period, holder, token FROM singleton_runs ORDER BY task, period")
            .fetch_all(cl.db())
            .await
            .unwrap();
    let after_map: std::collections::HashMap<(String, String), (String, i64)> =
        after_runs.iter().map(|(t, p, h, tok)| ((t.clone(), p.clone()), (h.clone(), *tok))).collect();
    let mut latest_before: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let period_gt = |a: &str, b: &str| match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x > y,
        _ => a > b,
    };
    for (task, period, holder, tok) in &before_runs {
        assert_eq!(
            after_map.get(&(task.clone(), period.clone())),
            Some(&(holder.clone(), *tok)),
            "leader 2 must not overwrite or re-run ({task}, {period})"
        );
        latest_before
            .entry(task.clone())
            .and_modify(|cur| {
                if period_gt(period, cur) {
                    *cur = period.clone();
                }
            })
            .or_insert_with(|| period.clone());
    }
    let before_keys: std::collections::HashSet<(String, String)> =
        before_runs.iter().map(|(t, p, _, _)| (t.clone(), p.clone())).collect();
    let mut extra_per_task: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (task, period, holder, tok) in &after_runs {
        if !before_keys.contains(&(task.clone(), period.clone())) {
            assert_eq!(*tok, token2, "new period ({task}, {period}) must belong to leader 2");
            assert_eq!(*holder, second, "new period ({task}, {period}) must be held by leader 2");
            let prev = latest_before.get(task).expect("task ran under leader 1");
            assert!(period_gt(period, prev), "extra period {period} for {task} must be newer than {prev}");
            *extra_per_task.entry(task.clone()).or_default() += 1;
            assert!(extra_per_task[task] <= 1, "at most one extra period per task ({task})");
        }
    }
    // peppol_reporting runs daily but schedule_in deduplicates by target month (YYYY-MM).
    // Crossing UTC midnight within the same month produces 2 daily runs and 1 monthly report.
    let reporting_months: std::collections::HashSet<&str> = after_runs
        .iter()
        .filter(|(t, _, _, _)| t == "peppol_reporting")
        .map(|(_, p, _, _)| p.get(..7).unwrap_or(p.as_str()))
        .collect();
    let expected_reports = reporting_months.len() as i64;
    assert!(expected_reports >= 1);
    assert_eq!(cl.count("SELECT count(*) FROM peppol_reports").await, expected_reports);
    assert_eq!(cl.count("SELECT count(*) FROM jobs WHERE kind = 'peppol_report'").await, expected_reports);
    // The stale leader wakes up: with its old token it can run nothing, not even a period nobody ran yet.
    let stale = &cl.workers[leader].st;
    let later = fiscenvo_asp::now_secs() + 3600;
    for task in &periodic::TASKS {
        assert!(!periodic::run_task(stale, task, token, later).await.unwrap(), "{}", task.name);
    }
    let mut tx = cl.db().begin().await.unwrap();
    assert!(
        !leader::begin_run(&mut tx, periodic::LEASE, &first, token, "peppol_reporting", "2099-01-01").await.unwrap()
    );
    drop(tx);
    // A graceful stop hands the lease over at once (no waiting for it to expire).
    let current = cl.workers.iter().position(|w| *w.st.instance == second).unwrap();
    let _ = cl.workers[current].stop.send(true);
    let t1 = std::time::Instant::now();
    wait_for("a third leader", 10, async || lease(&cl).await.is_some_and(|(h, _)| h != second && h != first)).await;
    assert!(t1.elapsed() < cl.cfg.cluster.leader_lease, "taken over before the lease would have expired");
    cl.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rate_limits_and_concurrency_quotas_hold_across_replicas() {
    let cl = need_db!(
        cluster("cl_limits", 0, |c| {
            c.rate_limit_per_minute = 10;
            c.cluster.client_max_concurrent = 2;
        })
        .await
    );
    let (client, key) = cl.apis[0].client("Falcon Trading", ALL).await;
    let mut ok = 0;
    let mut limited = 0;
    for i in 0..20 {
        let (code, v) = cl.apis[i % 2].get(&key, "/v1/me").await;
        match code {
            200 => ok += 1,
            429 => {
                assert_eq!(v["error"], "rate_limited", "{v}");
                limited += 1;
            }
            other => panic!("{other} {v}"),
        }
    }
    // Ten per minute in total, not ten per replica (a token may have refilled during the test).
    assert!((10..=11).contains(&ok), "{ok} allowed");
    assert_eq!(ok + limited, 20);
    // Concurrency: two slots for the client across replicas; a third waits until one is released.
    let (a, b) = (&cl.apis[0].st, &cl.apis[1].st);
    let ttl = Duration::from_secs(30);
    let key = format!("client:{client}");
    let s1 = limits::acquire(a, &key, 2, ttl).await.unwrap().expect("slot 1");
    let s2 = limits::acquire(b, &key, 2, ttl).await.unwrap().expect("slot 2");
    assert!(limits::acquire(a, &key, 2, ttl).await.unwrap().is_none());
    assert!(limits::acquire(b, &key, 2, ttl).await.unwrap().is_none());
    // While both slots are held, the API refuses the client with 429 on either replica.
    let (code, v) = cl.apis[1].get(&cl.apis[1].key(client, ALL).await, "/v1/me").await;
    assert_eq!(code, 429, "{v}");
    drop(s1);
    wait_for("a released slot", 5, async || {
        limits::acquire(b, &key, 2, ttl).await.unwrap().map(std::mem::forget).is_some()
    })
    .await;
    // A replica that dies holding a slot frees it when the slot expires.
    std::mem::forget(s2);
    let short = Duration::from_secs(1);
    let other = "peer:POP999999".to_string();
    std::mem::forget(limits::acquire(a, &other, 1, short).await.unwrap().unwrap());
    assert!(limits::acquire(b, &other, 1, short).await.unwrap().is_none());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(limits::acquire(b, &other, 1, short).await.unwrap().is_some(), "expired slot taken");
}

/// The client's concurrency slot is given back before the answer leaves: a client that sends request after
/// request never finds its own previous one still counted. A release in the background after the answer would
/// lag on a slow machine (coverage instrumentation shows it) and usually win the race on a fast one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_with_one_slot_can_send_requests_back_to_back_on_any_replica() {
    let cl = need_db!(cluster("cl_one_slot", 0, |c| c.cluster.client_max_concurrent = 1).await);
    let (_, key) = cl.apis[0].client("Falcon Trading", ALL).await;
    for i in 0..40 {
        let (code, v) = cl.apis[i % 2].get(&key, "/v1/me").await;
        assert_eq!(code, 200, "request {i}: {v}");
    }
    assert_eq!(cl.count("SELECT count(*) FROM quota_slots").await, 0, "nothing left held");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_api_replica_serves_any_request_and_idempotency_holds_across_them() {
    let cl = need_db!(cluster("cl_any", 0, |_| {}).await);
    let ((_, a), _) = cl.apis[0].seller_and_buyer().await;
    let x = invoice(1);
    let (code, v) = cl.apis[0].submit(&a, &x, Some("key-1")).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(cl.apis[1].doc(&a, &id).await["id"], id.as_str());
    let (code, again) = cl.apis[1].submit(&a, &x, Some("key-1")).await;
    assert_eq!((code, again["id"].as_str()), (200, Some(id.as_str())), "the other replica knows the key");
    // The same new key on both replicas at the same moment: one document.
    let y = invoice(2);
    let (r1, r2) = tokio::join!(cl.apis[0].submit(&a, &y, Some("key-2")), cl.apis[1].submit(&a, &y, Some("key-2")));
    assert_eq!(r1.1["id"], r2.1["id"], "{r1:?} {r2:?}");
    assert!([r1.0, r2.0].contains(&202) && [r1.0, r2.0].iter().all(|c| [200, 202].contains(c)));
    assert_eq!(cl.count("SELECT count(*) FROM documents").await, 2);
    // The XML and the list from either replica.
    let res =
        cl.apis[1].http.get(format!("{}/v1/documents/{id}/xml", cl.apis[1].api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers().get("x-request-id").is_some(), "every answer names its trace");
    assert_eq!(cl.apis[0].get(&a, "/v1/documents").await.1["items"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_inbound_message_on_two_ap_replicas_is_stored_once() {
    let cl = need_db!(cluster("cl_inbound", 0, |_| {}).await);
    let (_, (b_client, b)) = cl.apis[0].seller_and_buyer().await;
    let _ = b_client;
    let peer = peppol::testpki::self_signed_credentials("POP000555");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let meta = peppol::as4::UserMessage {
        message_id: new_message_id(),
        timestamp: peppol::as4::now(),
        conversation_id: Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    let sbd = peppol::sbdh::wrap(&h, &invoice(7));
    let sent =
        peppol::as4::build_user_message(&peer, &cl.apis[0].st.ap_cert, &meta, sbd.as_bytes(), "peer.test").unwrap();
    let post = |url: String, body: Vec<u8>| {
        let http = reqwest::Client::new();
        let ct = sent.content_type.clone();
        async move {
            let r = http.post(url).header("Content-Type", ct).body(body).send().await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    let (r1, r2) = tokio::join!(post(cl.aps[0].clone(), sent.body.clone()), post(cl.aps[1].clone(), sent.body.clone()));
    for (code, body) in [&r1, &r2] {
        assert_eq!(*code, 200, "{body}");
        assert!(body.contains("eb:Receipt"), "both replicas receipt it: {body}");
    }
    assert_eq!(cl.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
    assert_eq!(cl.count("SELECT count(*) FROM as4_received").await, 1);
    // The same document again under a new MessageId on the other replica (the sender lost the receipt).
    let meta2 = peppol::as4::UserMessage { message_id: new_message_id(), ..meta };
    let again =
        peppol::as4::build_user_message(&peer, &cl.apis[0].st.ap_cert, &meta2, sbd.as_bytes(), "peer.test").unwrap();
    let res = reqwest::Client::new()
        .post(&cl.aps[1])
        .header("Content-Type", &again.content_type)
        .body(again.body)
        .send()
        .await
        .unwrap();
    assert!(res.text().await.unwrap().contains("eb:Receipt"));
    assert_eq!(cl.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
    assert_eq!(cl.apis[0].get(&b, "/v1/documents?direction=inbound").await.1["items"].as_array().unwrap().len(), 1);
}

/// ARCHIVE_KEYS gets a new first key, and the replicas restart one after the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_without_the_new_archive_key_leaves_the_documents_to_the_others() {
    let old = ("t1".to_string(), [9u8; 32]);
    let keys = vec![("t2".to_string(), [8u8; 32]), old.clone()];
    let env = need_db!(setup_with("cl_keys", |c| c.archive_keys = keys).await);
    let mut cfg = (*env.st.cfg).clone();
    cfg.archive_keys = vec![old];
    let not_restarted = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    let ((_, key), _) = env.seller_and_buyer().await;
    let id = env.submit(&key, &invoice(1), None).await.1["id"].as_str().unwrap().to_string();
    jobs::run_due(&not_restarted).await.unwrap();
    let doc = env.doc(&key, &id).await;
    assert_eq!((doc["state"].as_str(), doc["fta_state"].as_str()), (Some("validated"), Some("pending")), "{doc}");
    let waiting =
        "SELECT count(*) FROM jobs WHERE done_at IS NULL AND attempts = 1 AND last_error LIKE '%ARCHIVE_KEYS%'";
    assert_eq!(env.count(waiting).await, 2, "its delivery and its report");
    env.until("sent and reported", async || {
        let doc = env.doc(&key, &id).await;
        doc["state"] == "sent" && doc["fta_state"] == "accepted"
    })
    .await;
}

/// The access point's certificate is renewed step by step (docs/OPERATIONS.md, "Certificate rotation"). A sender knows the
/// old one or the new one, depending on when it asked our SMP, and believes only an answer signed with that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn while_the_access_point_certificate_is_renewed_no_step_refuses_a_sender() {
    let ca = peppol::testpki::TestCa::new("Test Peppol AP CA");
    let (old, new) = (ca.issue("POP000001", 1), ca.issue("POP000001", 2));
    let env = need_db!(
        setup_with("cl_renewal", |c| {
            (c.ap_cert_pem, c.ap_key_pem) = (old.0.clone(), Some(old.1.clone()));
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.trust_any = false;
        })
        .await
    );
    env.seller_and_buyer().await;
    let replica = async |current: &(String, String), second: Option<&(String, String)>| {
        let mut cfg = (*env.st.cfg).clone();
        (cfg.ap_cert_pem, cfg.ap_key_pem) = (current.0.clone(), Some(current.1.clone()));
        cfg.ap_second_pem = second.cloned();
        let st = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
        let (l, url) = bind().await;
        serve(l, fiscenvo_asp::ap::as4_router(st.clone()));
        (format!("{url}/as4"), st)
    };
    // An invoice for `receiver` from an access point that knows us by `cert`: our answer as it reads it.
    let send = async |url: &str, from: &Credentials, cert: &str, receiver: &str| {
        let h = invoice_header("0235:1008880001", receiver, &Uuid::new_v4().to_string());
        let meta = peppol::as4::UserMessage {
            message_id: new_message_id(),
            timestamp: peppol::as4::now(),
            conversation_id: Uuid::new_v4().to_string(),
            from_party: String::new(),
            to_party: String::new(),
            service: h.process.value.clone(),
            service_type: h.process.scheme.clone(),
            action: h.document_type.uri(),
            original_sender: h.sender.clone(),
            final_recipient: h.receiver.clone(),
        };
        let sbd = peppol::sbdh::wrap(&h, &invoice_to(1, receiver).replace(SELLER, "0235:1008880001"));
        let cert = Cert::from_pem(cert).unwrap();
        let sent = peppol::as4::build_user_message(from, &cert, &meta, sbd.as_bytes(), "peer.test").unwrap();
        let req = env.http.post(url).header("Content-Type", &sent.content_type).body(sent.body.clone());
        let answer = req.send().await.unwrap().bytes().await.unwrap();
        peppol::as4::read_response(peppol::as4::SOAP_CT, &answer, &sent, &cert).unwrap()
    };
    let refusal = |got: Response| match got {
        Response::Error { code, detail, signed } => (code, detail, signed),
        receipt => panic!("{receipt:?}"),
    };
    let (cert, key) = ca.issue("POP000555", 3);
    let peer = Credentials::from_pem(&cert, &key).unwrap();
    for (step, current, second, opens, counted) in [
        ("before", &old, None, [true, false], 0),
        ("the new pair is the second", &old, Some(&new), [true, true], 2),
        ("the old pair is the second", &new, Some(&old), [true, true], 2),
        ("after", &new, None, [false, true], 0),
    ] {
        let (url, st) = replica(current, second).await;
        for ((cert, _), opened) in [&old, &new].into_iter().zip(opens) {
            let got = send(&url, &peer, cert, BUYER).await;
            // Nobody's participant here: a final refusal, which counts only when it is signed.
            let nobodys = refusal(send(&url, &peer, cert, "0235:1000000077").await);
            if opened {
                assert!(matches!(got, Response::Receipt { .. }), "{step}: {got:?}");
                assert_eq!(nobodys, ("EBMS:0004".into(), "PEPPOL:NOT_SERVICED".into(), true), "{step}");
            } else {
                let (code, _, signed) = refusal(got);
                assert_eq!((code.as_str(), signed, nobodys.0.as_str()), ("EBMS:0102", false, "EBMS:0102"), "{step}");
            }
        }
        // Somebody who is no access point keeps nobody from taking the old pair away.
        let stranger = peppol::testpki::self_signed_credentials("POP000666");
        assert_eq!(refusal(send(&url, &stranger, &old.0, BUYER).await).0, "EBMS:0101", "{step}");
        assert_eq!(st.metrics.as4_inbound_second.load(Ordering::Relaxed), counted, "{step}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 6);

    // Forgotten until it expired: as if it had been taken away, and no alarm.
    let now = fiscenvo_asp::now_secs() as i64;
    let expired = ca.issue_with("POP000001", 4, None, Some((now - 2 * 86_400, now - 86_400)));
    let (url, st) = replica(&new, Some(&expired)).await;
    assert_eq!(refusal(send(&url, &peer, &expired.0, BUYER).await).0, "EBMS:0102");
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(st));
    let metrics = env.http.get(format!("{ops}/metrics")).send().await.unwrap().text().await.unwrap();
    assert!(metrics.contains("\nasp_as4_inbound_second_certificate_total 0\n"), "{metrics}");
    let ends: Vec<_> = metrics.lines().filter(|l| l.starts_with("asp_certificate_expiry_seconds")).collect();
    assert!(ends.len() == 1 && ends[0].contains("{certificate=\"ap\"} ") && !ends[0].contains(" -"), "{ends:?}");
}

/// Measurement, not a check (docs/BENCHMARK.md): cluster-wide rate-limit decisions and concurrency slots per
/// second against PostgreSQL from 32 concurrent tasks, and job claims with 5 000 jobs of one client queued.
/// `cargo test -p fiscenvo-asp --release --test cluster -- --ignored --nocapture limits_and_claims_throughput`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run explicitly"]
async fn limits_and_claims_throughput() {
    let cl = need_db!(cluster("cl_measure", 0, |c| c.cluster.db_max_connections = 32).await);
    let st = cl.apis[0].st.clone();
    let run =
        |label: &'static str,
         n: usize,
         f: std::sync::Arc<dyn Fn(usize) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>| async move {
            let t = std::time::Instant::now();
            let mut set = tokio::task::JoinSet::new();
            for w in 0..32 {
                let f = f.clone();
                set.spawn(async move {
                    for i in (w..n).step_by(32) {
                        f(i).await;
                    }
                });
            }
            while set.join_next().await.is_some() {}
            let secs = t.elapsed().as_secs_f64();
            println!("{label}: {n} in {secs:.2} s = {:.0}/s", n as f64 / secs);
        };
    let s1 = st.clone();
    run(
        "rate-limit decisions, 1000 keys",
        20_000,
        std::sync::Arc::new(move |i| {
            let st = s1.clone();
            Box::pin(async move {
                limits::allow(&st, &format!("k{}", i % 1000), 1_000_000).await.unwrap();
            })
        }),
    )
    .await;
    let s2 = st.clone();
    run(
        "rate-limit decisions, one hot key",
        20_000,
        std::sync::Arc::new(move |_| {
            let st = s2.clone();
            Box::pin(async move {
                limits::allow(&st, "hot", 1_000_000).await.unwrap();
            })
        }),
    )
    .await;
    let s3 = st.clone();
    run(
        "quota slot acquire+release, 100 keys",
        10_000,
        std::sync::Arc::new(move |i| {
            let st = s3.clone();
            Box::pin(async move {
                let slot = limits::acquire(&st, &format!("q{}", i % 100), 64, Duration::from_secs(30)).await.unwrap();
                drop(slot);
            })
        }),
    )
    .await;
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, max_attempts, client_id, priority)
         SELECT 'webhook', gen_random_uuid(), 3, 'aaaaaaaa-0000-0000-0000-000000000000', 3 FROM generate_series(1, 5000)",
    )
    .execute(&st.db)
    .await
    .unwrap();
    let t = std::time::Instant::now();
    let mut claimed = 0;
    while claimed < 5000 {
        let got = fiscenvo_asp::jobs::claim(&st, 16).await.unwrap();
        if got.is_empty() {
            break;
        }
        claimed += got.len();
    }
    let secs = t.elapsed().as_secs_f64();
    println!(
        "job claims of 16 with 5000 queued: {claimed} jobs in {secs:.2} s = {:.0} claims/s",
        claimed as f64 / 16.0 / secs
    );
}
