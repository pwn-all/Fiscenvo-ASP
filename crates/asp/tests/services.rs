//! The services as they run in production (`run_until`, what `asp-api`, `asp-worker`… call): each starts only
//! its own listeners, answers readiness until a shutdown signal, then fails readiness while it still serves for
//! the shutdown delay, and stops. And one trace across services: a request's `traceparent` reaches the job it
//! queued and the access point the job sends to, and the spans go to an OpenTelemetry collector (OTLP/HTTP).
//! Needs DATABASE_URL_TEST; skipped otherwise.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use fiscenvo_asp::config::{Secret, Service};
use fiscenvo_asp::{AppState, run_until};
use serde_json::Value;

async fn free_addr() -> std::net::SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

async fn status(url: &str) -> Option<(u16, String)> {
    let r = reqwest::Client::new().get(url).timeout(Duration::from_secs(2)).send().await.ok()?;
    Some((r.status().as_u16(), r.text().await.unwrap_or_default()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_service_runs_its_own_listeners_and_drains_on_a_signal() {
    let env = need_db!(setup("svc_run").await);
    let (api, ops, ap) = (free_addr().await, free_addr().await, free_addr().await);
    let mut cfg = (*env.st.cfg).clone();
    (cfg.api_addr, cfg.ops_addr, cfg.ap_addr) = (api, ops, ap);
    cfg.cluster.shutdown_delay = Duration::from_secs(2);
    cfg.cluster.shutdown_drain = Duration::from_secs(2);
    let st = AppState::build(cfg.clone(), Service::Api, env.st.db.clone(), env.st.db.clone()).unwrap();
    assert!(st.ap.is_some(), "the test configuration has a key; an API pod would not need one");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run_until(st, async move {
        let _ = rx.await;
    }));
    let ready = format!("http://{ops}/readyz");
    for _ in 0..50 {
        if status(&ready).await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status(&ready).await, Some((200, "ready".into())));
    assert_eq!(status(&format!("http://{api}/healthz")).await, Some((200, "ok".into())));
    assert!(status(&format!("http://{ap}/as4")).await.is_none(), "the API service runs no AS4 listener");
    let (_, metrics) = status(&format!("http://{ops}/metrics")).await.unwrap();
    assert!(metrics.contains("asp_service_info{service=\"api\"} 1") && !metrics.contains("asp_jobs_ready"));
    // The signal: readiness fails at once, requests are still served during the delay, then everything stops.
    tx.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(status(&ready).await, Some((503, "draining".into())));
    assert_eq!(status(&format!("http://{api}/healthz")).await.map(|s| s.0), Some(200));
    tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
    assert!(status(&format!("http://{api}/healthz")).await.is_none(), "stopped");

    // A worker: only the ops listener; it reports the queue, takes the leader lease and hands it back.
    let mut wcfg = cfg.clone();
    wcfg.ops_addr = free_addr().await;
    wcfg.cluster.shutdown_delay = Duration::from_secs(30);
    let wops = wcfg.ops_addr;
    let st = AppState::build(wcfg, Service::Worker, env.st.db.clone(), env.st.db.clone()).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run_until(st.clone(), async move {
        let _ = rx.await;
    }));
    let mut leader = false;
    for _ in 0..100 {
        if st.metrics.is_leader.load(std::sync::atomic::Ordering::Relaxed) == 1 {
            leader = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(leader, "a single worker leads");
    let (_, metrics) = status(&format!("http://{wops}/metrics")).await.unwrap();
    assert!(metrics.contains("asp_jobs_ready") && metrics.contains("asp_leader 1"), "{metrics}");
    let started = std::time::Instant::now();
    tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10), "a worker does not wait the listeners' delay");
    let expires: Option<(bool,)> =
        sqlx::query_as("SELECT expires_at <= now() FROM leader_leases WHERE name = 'periodic'")
            .fetch_optional(&env.st.db)
            .await
            .unwrap();
    assert_eq!(expires, Some((true,)), "the lease was handed back");

    // The SMP service needs its address.
    let st = AppState::build(cfg, Service::Smp, env.st.db.clone(), env.st.db.clone()).unwrap();
    assert!(run_until(st, async {}).await.unwrap_err().contains("SMP_ADDR"));
}

type Spans = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

async fn collect(State(s): State<Spans>, headers: HeaderMap, body: Bytes) -> &'static str {
    s.lock().unwrap().push((headers, serde_json::from_slice(&body).unwrap_or(Value::Null)));
    "{}"
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_trace_follows_a_document_through_the_api_the_worker_and_the_access_point() {
    let env = need_db!(setup("svc_trace").await);
    let spans: Spans = Default::default();
    let (l, collector) = bind().await;
    serve(l, Router::new().route("/v1/traces", post(collect)).with_state(spans.clone()));
    fiscenvo_asp::trace::start_exporter(&collector, &[("x-collector-key".into(), "k1".into())], "asp-test");
    let ((_, ka), _) = env.seller_and_buyer().await;
    let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("Content-Type", "application/xml")
        .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
        .body(invoice(1))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 202);
    assert_eq!(res.headers()["x-request-id"], trace, "the answer names the trace");
    let id = res.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_string();
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    // Spans arrive in batches every two seconds.
    let names_in_trace = || {
        let mut out = Vec::new();
        for (_, body) in spans.lock().unwrap().iter() {
            for rs in body["resourceSpans"].as_array().into_iter().flatten() {
                for ss in rs["scopeSpans"].as_array().into_iter().flatten() {
                    for sp in ss["spans"].as_array().into_iter().flatten() {
                        if sp["traceId"] == trace {
                            out.push(sp["name"].as_str().unwrap_or("").to_string());
                        }
                    }
                }
            }
        }
        out
    };
    for _ in 0..60 {
        let n = names_in_trace();
        if n.iter().any(|s| s == "POST /as4") && n.iter().any(|s| s == "job send") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let names = names_in_trace();
    for expected in ["POST /v1/documents", "job send", "POST /as4"] {
        assert!(names.iter().any(|n| n == expected), "{expected} in {names:?}");
    }
    let (headers, body) = spans.lock().unwrap()[0].clone();
    assert_eq!(headers["x-collector-key"], "k1");
    assert!(body.to_string().contains("\"service.name\""));
    assert!(!body.to_string().contains("1001234567"), "no business identifiers in spans");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn services_start_only_on_a_current_schema_and_production_refuses_development_certificates() {
    let env = need_db!(setup("svc_connect").await);
    let (url, _) = url_for("svc_connect").unwrap();
    let mut cfg = (*env.st.cfg).clone();
    cfg.database_url = url.clone();
    // Through PgBouncer (no statement cache) and with a read replica (here the same database): starts.
    cfg.cluster.pgbouncer = true;
    cfg.cluster.database_read_url = Some(Secret(url));
    let st = AppState::connect(cfg.clone(), Service::Api).await.unwrap();
    assert_eq!(st.service, Service::Api);
    sqlx::query("SELECT 1").execute(&st.read_db).await.unwrap();
    // A database the migrations never ran on: the services refuse to start and say what to do.
    let (bare, direct) = fresh("svc_connect_bare").await.unwrap();
    cfg.database_url = bare.clone();
    cfg.cluster.database_read_url = None;
    for s in [Service::Api, Service::Ap, Service::Smp, Service::Worker] {
        let e = AppState::connect(cfg.clone(), s).await.err().unwrap();
        assert!(e.contains("fiscenvo-asp migrate"), "{s:?}: {e}");
    }
    // The operator's tool migrates it: never through PgBouncer (the migration lock is a session lock), so with
    // DATABASE_PGBOUNCER=on it needs the database's own address.
    // The other commands (key-revoke, report-preview) never migrate.
    let e = AppState::connect(cfg.clone(), Service::Cli).await.err().unwrap();
    assert!(e.contains("fiscenvo-asp migrate"), "{e}");
    let e = AppState::connect(cfg.clone(), Service::Migrate).await.err().unwrap();
    assert!(e.contains("DATABASE_DIRECT_URL"), "{e}");
    cfg.cluster.database_direct_url = Some(Secret(direct.unwrap_or(bare)));
    AppState::connect(cfg.clone(), Service::Migrate).await.unwrap();
    AppState::connect(cfg.clone(), Service::Cli).await.unwrap();
    AppState::connect(cfg.clone(), Service::Api).await.unwrap();
    // The next release migrated first (a rolling upgrade), or was rolled back: this release still starts and
    // migrates on the newer schema.
    let migrated = connect(cfg.cluster.database_direct_url.as_ref().unwrap().0.as_str()).await;
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (99999, 'a later release', true, '\\x00', 0)")
        .execute(&migrated)
        .await
        .unwrap();
    for s in [Service::Api, Service::Ap, Service::Smp, Service::Worker, Service::Migrate] {
        AppState::connect(cfg.clone(), s).await.unwrap_or_else(|e| panic!("{s:?}: {e}"));
    }
    // A migration that waits for another process's lock says so and gives up in time.
    let mut other = migrated.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(x'6173705f6d696772'::bigint)").execute(&mut *other).await.unwrap();
    let e = fiscenvo_asp::migrate_with(&migrated, None, std::time::Duration::from_millis(500)).await.unwrap_err();
    assert!(e.contains("migration lock"), "{e}");
    other.close().await.unwrap();
    fiscenvo_asp::migrate(&migrated, None).await.unwrap();
    // Production: our own certificate must chain to the configured Peppol CA (a development certificate does not).
    let mut prod = cfg.clone();
    prod.stage = fiscenvo_asp::config::Stage::Production;
    prod.ap_trust_roots_pem = Some(peppol::testpki::TestCa::new("Peppol AP CA test").pem);
    let e = AppState::build(prod, Service::Api, env.st.db.clone(), env.st.db.clone()).err().unwrap();
    assert!(e.contains("PEPPOL_AP_CERT_PATH does not chain"), "{e}");
    // A service that signs needs the key; one that does not, does not.
    let mut keyless = cfg.clone();
    keyless.ap_key_pem = None;
    assert!(AppState::build(keyless.clone(), Service::Api, env.st.db.clone(), env.st.db.clone()).is_ok());
    let e = AppState::build(keyless.clone(), Service::Worker, env.st.db.clone(), env.st.db.clone()).err().unwrap();
    assert!(e.contains("PEPPOL_AP_KEY_PATH"), "{e}");
    let st = AppState::build(keyless, Service::Smp, env.st.db.clone(), env.st.db.clone()).unwrap();
    assert!(st.ap_creds().unwrap_err().contains("no access point key"));
}

/// A TCP relay to `to` that holds every chunk `ms` milliseconds in each direction: a database on another host.
async fn slow_relay(to: String, ms: u64) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Each chunk is due `ms` after it was read (latency, not a slow reader).
    async fn delayed(mut r: tokio::net::tcp::OwnedReadHalf, mut w: tokio::net::tcp::OwnedWriteHalf, ms: u64) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
        let read = async move {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n @ 1..) = r.read(&mut buf).await {
                let _ = tx.send((tokio::time::Instant::now() + Duration::from_millis(ms), buf[..n].to_vec()));
            }
        };
        let write = async move {
            while let Some((due, chunk)) = rx.recv().await {
                tokio::time::sleep_until(due).await;
                if w.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        };
        tokio::join!(read, write);
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((c, _)) = l.accept().await {
            let to = to.clone();
            tokio::spawn(async move {
                let Ok(u) = tokio::net::TcpStream::connect(&to).await else { return };
                let ((cr, cw), (ur, uw)) = (c.into_split(), u.into_split());
                tokio::join!(delayed(cr, uw, ms), delayed(ur, cw, ms));
            });
        }
    });
    a.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pool_in_use_does_not_ping_before_each_query_and_checks_connections_left_idle() {
    // Backend pids mean one server connection only on PostgreSQL itself: behind PgBouncer they are shared.
    let Ok(url) = std::env::var("DATABASE_URL_TEST_DIRECT").or_else(|_| std::env::var(DB_ENV)) else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    // The test database behind 40 ms each way (80 ms a round trip), as across hosts.
    let mut u = url::Url::parse(&url).unwrap();
    let relay = slow_relay(format!("{}:{}", u.host_str().unwrap(), u.port().unwrap_or(5432)), 40).await;
    let (host, port) = relay.split_once(':').unwrap();
    u.set_host(Some(host)).unwrap();
    u.set_port(Some(port.parse().unwrap())).unwrap();
    // Two connections: sqlx pings each connection when it is released (in the background), so a lone one
    // would be busy for that round trip too.
    let cfg = fiscenvo_asp::config::Cluster { db_max_connections: 2, ..Default::default() };
    let pool = fiscenvo_asp::pool(u.as_str(), &cfg).await.unwrap();
    let pids = async || {
        let (mut a, mut b) = (pool.acquire().await.unwrap(), pool.acquire().await.unwrap());
        let q = "SELECT pg_backend_pid()";
        let pa: i32 = sqlx::query_scalar(q).fetch_one(&mut *a).await.unwrap();
        let pb: i32 = sqlx::query_scalar(q).fetch_one(&mut *b).await.unwrap();
        sqlx::query("SELECT 1").execute(&mut *a).await.unwrap();
        sqlx::query("SELECT 1").execute(&mut *b).await.unwrap();
        (pa, pb)
    };
    let (pa, pb) = pids().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = std::time::Instant::now();
    for _ in 0..10 {
        sqlx::query("SELECT 1").execute(&pool).await.unwrap();
    }
    // One round trip per query (about 0.8 s); a ping before each would double it.
    assert!(t.elapsed() < Duration::from_millis(1300), "10 queries took {:?}", t.elapsed());

    // Left idle, a connection is checked before use: those the server closed meanwhile (a database restart)
    // are replaced and the queries work.
    // Directly, not through PgBouncer: there the terminating query could land on one of the server
    // connections it terminates.
    let admin = sqlx::PgPool::connect(&pgbouncer().unwrap_or(url)).await.unwrap();
    sqlx::query("SELECT pg_terminate_backend(p) FROM unnest($1::int[]) p")
        .bind(vec![pa, pb])
        .execute(&admin)
        .await
        .unwrap();
    tokio::time::sleep(fiscenvo_asp::POOL_IDLE_CHECK + Duration::from_millis(200)).await;
    let (qa, qb) = pids().await;
    assert!(![pa, pb].contains(&qa) && ![pa, pb].contains(&qb), "new connections: {pa} {pb} -> {qa} {qb}");
}
