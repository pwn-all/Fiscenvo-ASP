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

fn free_addr() -> std::net::SocketAddr {
    ([127, 0, 0, 1], free_port()).into()
}

async fn status(url: &str) -> Option<(u16, String)> {
    let r = reqwest::Client::new().get(url).timeout(Duration::from_secs(2)).send().await.ok()?;
    Some((r.status().as_u16(), r.text().await.unwrap_or_default()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_service_runs_its_own_listeners_and_drains_on_a_signal() {
    let env = need_db!(setup("svc_run").await);
    let (api, ops, ap) = (free_addr(), free_addr(), free_addr());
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
    let which = concat!("asp_service_info{service=\"api\",version=\"", env!("CARGO_PKG_VERSION"), "\"} 1\n");
    assert!(metrics.contains(which) && !metrics.contains("asp_jobs_ready"), "{metrics}");
    // The signal: readiness fails at once, requests are still served during the delay, then everything stops.
    tx.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(status(&ready).await, Some((503, "draining".into())));
    assert_eq!(status(&format!("http://{api}/healthz")).await.map(|s| s.0), Some(200));
    tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
    assert!(status(&format!("http://{api}/healthz")).await.is_none(), "stopped");

    // A worker: only the ops listener; it reports the queue, takes the leader lease and hands it back.
    let mut wcfg = cfg.clone();
    wcfg.ops_addr = free_addr();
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

/// `service` on the database of `env` with the settings `cfg`, until the sender is used; it is ready.
async fn started(
    env: &Env,
    service: Service,
    cfg: fiscenvo_asp::config::Config,
) -> (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<Result<(), String>>) {
    let ready = format!("http://{}/readyz", cfg.ops_addr);
    let st = AppState::build(cfg, service, env.st.db.clone(), env.st.db.clone()).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run_until(st, async move {
        let _ = stopped.await;
    }));
    while status(&ready).await != Some((200, "ready".into())) {
        assert!(!task.is_finished(), "{:?}", task.await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (stop, task)
}

/// `cfg` with the buyer's access point behind a line to `there`, on which the next message is held.
async fn held_line(env: &Env, there: std::net::SocketAddr) -> (fiscenvo_asp::config::Config, fault::Proxy) {
    let line = fault::Proxy::start(vec![there]).await;
    line.set(fault::Fault::StallAt(b"POST /as4".to_vec()));
    let mut cfg = (*env.st.cfg).clone();
    let fiscenvo_asp::config::Directory::Static { path } = &mut cfg.directory else { unreachable!() };
    let mut peers: Value = serde_json::from_slice(&std::fs::read(&*path).unwrap()).unwrap();
    peers[BUYER]["url"] = format!("{}/as4", line.url()).into();
    path.push_str(".held.json");
    std::fs::write(path, peers.to_string()).unwrap();
    cfg.cluster.worker_poll = Duration::from_millis(50);
    // (The line has its connection to there while the message is held.)
    cfg.cluster.header_read_timeout = Duration::from_secs(60);
    (cfg, line)
}

async fn post_invoice(api: &str, key: &str, n: u32) -> String {
    let request = reqwest::Client::new().post(format!("{api}/v1/documents")).bearer_auth(key);
    let answer = request.header("Content-Type", "application/xml").body(invoice(n)).send().await.unwrap();
    assert_eq!(answer.status(), 202);
    answer.json::<Value>().await.unwrap()["id"].as_str().unwrap().into()
}

/// One process for everything is away while it is replaced, and not as long as its slowest receiver takes. What its
/// jobs send to its own address (here a document for another client of its own) arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_process_that_stops_answers_everybody_until_its_jobs_are_through() {
    let env = need_db!(setup("svc_drain_all").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (api, ap, smp, ops) = (free_addr(), free_addr(), free_addr(), free_addr());
    let (mut cfg, line) = held_line(&env, ap).await;
    (cfg.api_addr, cfg.ap_addr, cfg.smp_addr, cfg.ops_addr) = (api, ap, Some(smp), ops);
    cfg.smp_public_url = Some(format!("http://{smp}"));
    cfg.cluster.shutdown_drain = Duration::from_secs(60);
    let (stop, task) = started(&env, Service::All, cfg).await;
    let first = post_invoice(&format!("http://{api}"), &key, 1).await;
    line.stalled().await;

    let began = std::time::Instant::now();
    stop.send(()).unwrap();
    let ready = format!("http://{ops}/readyz");
    while status(&ready).await == Some((200, "ready".into())) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = post_invoice(&format!("http://{api}"), &key, 2).await;
    for _ in 0..10 {
        assert_eq!(status(&ready).await, Some((503, "draining".into())));
        let (code, metrics) = status(&format!("http://{ops}/metrics")).await.unwrap();
        assert!(code == 200 && metrics.contains("\nasp_jobs_running "), "{metrics}");
        assert!(!metrics.contains("\nasp_jobs_running 0\n"), "{metrics}");
        assert_eq!(status(&format!("http://{api}/healthz")).await, Some((200, "ok".into())));
        let served = status(&format!("http://{smp}/iso6523-actorid-upis%3A%3A{BUYER}")).await.unwrap();
        assert!(served.0 == 200 && served.1.contains("ServiceGroup"), "{served:?}");
        let (code, refused) = {
            let r = env.http.post(format!("http://{ap}/as4")).body("<x/>").send().await.unwrap();
            (r.status(), r.text().await.unwrap())
        };
        assert!(code == 200 && refused.contains("eb:Error"), "{refused}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!task.is_finished(), "a job still runs");

    line.set(fault::Fault::None);
    tokio::time::timeout(Duration::from_secs(20), task).await.unwrap().unwrap().unwrap();
    assert!(began.elapsed() < Duration::from_secs(30), "it does not wait for the time that jobs may take");
    for listener in [api, ap, smp, ops] {
        assert!(tokio::net::TcpStream::connect(listener).await.is_err(), "{listener} is closed");
    }
    let jobs = async |id: &str| -> Vec<(String, i32, bool, Option<String>)> {
        let of = "SELECT kind, attempts, done_at IS NOT NULL, last_error FROM jobs WHERE ref_id = $1::uuid AND kind = 'send'";
        sqlx::query_as(of).bind(id).fetch_all(&env.st.db).await.unwrap()
    };
    assert_eq!(jobs(&first).await, [("send".into(), 1, true, None)], "it has arrived at the process that sent it");
    assert_eq!(env.doc(&key, &first).await["state"], "sent");
    assert_eq!(jobs(&second).await, [("send".into(), 0, false, None)], "for the next process");
}

/// Its probes and Prometheus see it until then. Nobody sends it anything, so it does not wait for a load balancer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_stops_is_draining_until_its_jobs_are_through() {
    let env = need_db!(setup("svc_drain_worker").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (mut cfg, line) = held_line(&env, fault::addr_of(&env.as4)).await;
    let ops = free_addr();
    cfg.ops_addr = ops;
    (cfg.cluster.shutdown_delay, cfg.cluster.shutdown_drain) = (Duration::from_secs(60), Duration::from_secs(60));
    let (stop, task) = started(&env, Service::Worker, cfg).await;
    let id = post_invoice(&env.api, &key, 1).await;
    line.stalled().await;
    stop.send(()).unwrap();
    let ready = format!("http://{ops}/readyz");
    while status(&ready).await == Some((200, "ready".into())) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for _ in 0..10 {
        assert_eq!(status(&ready).await, Some((503, "draining".into())));
        assert_eq!(status(&format!("http://{ops}/metrics")).await.map(|(code, _)| code), Some(200));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    line.set(fault::Fault::None);
    tokio::time::timeout(Duration::from_secs(20), task).await.unwrap().unwrap().unwrap();
    assert_eq!(env.doc(&key, &id).await["state"], "sent");
}

/// A receiver that never answers: its job is handed back, and a request that is in hand by then still gets its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_in_hand_is_answered_also_when_the_jobs_have_taken_all_the_time() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let env = need_db!(setup("svc_drain_late").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (api, ap, ops) = (free_addr(), free_addr(), free_addr());
    let (mut cfg, line) = held_line(&env, ap).await;
    (cfg.api_addr, cfg.ap_addr, cfg.ops_addr) = (api, ap, ops);
    cfg.cluster.shutdown_drain = Duration::from_secs(4);
    let (stop, task) = started(&env, Service::All, cfg).await;
    post_invoice(&format!("http://{api}"), &key, 1).await;
    line.stalled().await;
    stop.send(()).unwrap();
    let mut upload = tokio::net::TcpStream::connect(api).await.unwrap();
    let body = invoice(2);
    let head = format!(
        "POST /v1/documents HTTP/1.1\r\nHost: a\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        &body[..100]
    );
    upload.write_all(head.as_bytes()).await.unwrap();
    // The jobs have had their time once nobody is let in any more.
    while tokio::net::TcpStream::connect(api).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let handed_back =
        "SELECT count(*) FROM jobs WHERE kind = 'send' AND attempts = 0 AND locked_until IS NULL AND done_at IS NULL";
    assert_eq!(env.count(handed_back).await, 1);
    // (Its end is that of the process, and of every connection.)
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!task.is_finished(), "a request is in hand");
    upload.write_all(&body.as_bytes()[100..]).await.unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(10), upload.read_to_string(&mut answer)).await.unwrap().unwrap();
    assert!(answer.starts_with("HTTP/1.1 202 "), "{answer}");
    tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
}

/// Somebody sends a large document over a slow line, or fetches an archive, while the process is replaced: that is cut off,
/// and all others do not wait for as long as it takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_slow_client_does_not_keep_all_others_out() {
    use tokio::io::AsyncWriteExt;
    let env = need_db!(setup("svc_drain_slow_client").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let api = free_addr();
    let mut cfg = (*env.st.cfg).clone();
    (cfg.api_addr, cfg.ap_addr, cfg.ops_addr) = (api, free_addr(), free_addr());
    (cfg.cluster.shutdown_drain, cfg.cluster.body_min_rate) = (Duration::from_secs(60), 0);
    let (stop, task) = started(&env, Service::All, cfg).await;
    let mut upload = tokio::net::TcpStream::connect(api).await.unwrap();
    let head = format!(
        "POST /v1/documents HTTP/1.1\r\nHost: a\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nContent-Length: 9000\r\n\r\n<"
    );
    upload.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.send(()).unwrap();
    let began = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(30), task).await.expect("cut off").unwrap().unwrap();
    assert!(began.elapsed() > Duration::from_secs(10), "it had some time: {:?}", began.elapsed());
}

/// The database is slow at the moment in which a worker has to stop. The time that its jobs have runs from the signal on: what
/// does not get through is handed back all the same before the process ends, and not left until its lease is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_waits_for_the_database_when_it_has_to_stop_still_hands_its_jobs_back() {
    let env = need_db!(setup("svc_drain_slow_db").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (mut cfg, line) = held_line(&env, fault::addr_of(&env.as4)).await;
    cfg.ops_addr = free_addr();
    cfg.cluster.shutdown_drain = Duration::from_secs(3);
    let (stop, task) = started(&env, Service::Worker, cfg).await;
    post_invoice(&env.api, &key, 1).await;
    line.stalled().await;
    let mut slow = env.st.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE jobs IN ACCESS EXCLUSIVE MODE").execute(&mut *slow).await.unwrap();
    // (It asks for work every 50 ms, and waits for this now.)
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(5500)).await;
    slow.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
    let handed_back =
        "SELECT count(*) FROM jobs WHERE kind = 'send' AND attempts = 0 AND locked_until IS NULL AND done_at IS NULL";
    assert_eq!(env.count(handed_back).await, 1);
}

/// The same with a claim that waits for a lock (here somebody has `clients`) for longer than the running jobs have: they are
/// handed back all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_whose_next_claim_waits_for_a_lock_hands_its_jobs_back_in_time() {
    let env = need_db!(setup("svc_drain_claim").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (mut cfg, line) = held_line(&env, fault::addr_of(&env.as4)).await;
    cfg.ops_addr = free_addr();
    cfg.cluster.shutdown_drain = Duration::from_secs(3);
    let (stop, task) = started(&env, Service::Worker, cfg).await;
    post_invoice(&env.api, &key, 1).await;
    line.stalled().await;
    let mut lock = env.st.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE clients IN ACCESS EXCLUSIVE MODE").execute(&mut *lock).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), task).await.unwrap().unwrap().unwrap();
    lock.rollback().await.unwrap();
    let handed_back =
        "SELECT count(*) FROM jobs WHERE kind = 'send' AND attempts = 0 AND locked_until IS NULL AND done_at IS NULL";
    assert_eq!(env.count(handed_back).await, 1);
}

/// What it claims in the moment of the signal it does not begin: that would take as long as a receiver takes, and may be for this
/// very process, which closes its doors.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_begins_nothing_that_it_has_claimed_after_the_signal() {
    let env = need_db!(setup("svc_drain_late_claim").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    post_invoice(&env.api, &key, 1).await;
    // (Also their places in the queue.)
    let as_new = async || -> Vec<(i64, i32, Option<time::OffsetDateTime>, bool, time::OffsetDateTime)> {
        let jobs = "SELECT id, attempts, first_attempt_at, locked_until IS NULL AND done_at IS NULL, run_at FROM jobs ORDER BY id";
        sqlx::query_as(jobs).fetch_all(&env.st.db).await.unwrap()
    };
    let queued = as_new().await;
    assert!(!queued.is_empty());
    let mut lock = env.st.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE clients IN ACCESS EXCLUSIVE MODE").execute(&mut *lock).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fiscenvo_asp::jobs::worker(env.st.clone(), stopped));
    let waits = "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'clients'::regclass";
    while env.count(waits).await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.send(true).unwrap();
    lock.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), worker).await.unwrap().unwrap();
    assert_eq!(as_new().await, queued);
}

/// The same when the signal comes while its claim is being committed: the database has given it the jobs before it knows. There is
/// little time then to give them back, each of which may take a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_that_is_committed_after_the_signal_is_handed_back() {
    let (env, f) =
        need_db!(setup_faulty("svc_drain_commit", |c| c.cluster.shutdown_drain = Duration::from_millis(2500)).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    for n in 1..=6 {
        post_invoice(&env.api, &key, n).await;
    }
    let last = "UPDATE jobs SET attempts = max_attempts - 1, first_attempt_at = now() - interval '3 days'";
    sqlx::query(last).execute(&f.direct).await.unwrap();
    let slow =
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.5); RETURN NEW; END $$;
                CREATE TRIGGER slow BEFORE UPDATE ON jobs FOR EACH ROW
                    WHEN (OLD.locked_until IS NOT NULL AND NEW.locked_until IS NULL) EXECUTE FUNCTION slow()";
    sqlx::raw_sql(slow).execute(&f.direct).await.unwrap();
    let claimed = "SELECT count(*) FROM jobs WHERE attempts = max_attempts AND locked_until > now()";
    let as_before = "SELECT count(*) FROM jobs WHERE attempts = max_attempts - 1 AND locked_until IS NULL AND first_attempt_at IS NOT NULL";
    let count = async |sql: &'static str| sqlx::query_scalar::<_, i64>(sql).fetch_one(&f.direct).await.unwrap();
    let queued = count(as_before).await;
    assert!(queued >= 6);
    // (Held back at a table first, or it would be another COMMIT.)
    let mut lock = f.direct.begin().await.unwrap();
    sqlx::query("LOCK TABLE clients IN ACCESS EXCLUSIVE MODE").execute(&mut *lock).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fiscenvo_asp::jobs::worker(env.st.clone(), stopped));
    while count("SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'clients'::regclass").await == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f.db.set(fault::Fault::StallAt(b"COMMIT".to_vec()));
    lock.rollback().await.unwrap();
    f.db.stalled().await;
    stop.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!((count(claimed).await, worker.is_finished()), (0, false), "it is not committed yet");
    f.db.set(fault::Fault::None);
    tokio::time::timeout(Duration::from_secs(10), worker).await.unwrap().unwrap();
    assert_eq!(count(as_before).await, queued);
}

/// Nor does it cost a job an attempt when the connection breaks in the moment in which it is given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_is_handed_back_although_the_connection_breaks_in_that_moment() {
    let (env, f) =
        need_db!(setup_faulty("svc_drain_breaks", |c| c.cluster.shutdown_drain = Duration::from_millis(500)).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    post_invoice(&env.api, &key, 1).await;
    f.peer.set(fault::Fault::StallAt(b"POST ".to_vec()));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fiscenvo_asp::jobs::worker(env.st.clone(), stopped));
    let count = async |sql: &'static str| sqlx::query_scalar::<_, i64>(sql).fetch_one(&f.direct).await.unwrap();
    f.peer.stalled().await;
    f.db.set(fault::Fault::Down);
    stop.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!worker.is_finished(), "it tries again");
    f.db.set(fault::Fault::None);
    tokio::time::timeout(Duration::from_secs(10), worker).await.unwrap().unwrap();
    assert_eq!(
        count("SELECT count(*) FROM jobs WHERE kind = 'send' AND attempts = 0 AND locked_until IS NULL").await,
        1
    );
}

/// A load balancer that asks in the very moment of the signal must not go on sending for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readiness_that_was_asked_for_before_the_signal_is_not_answered_with_yes_after_it() {
    let (env, f) = need_db!(setup_faulty("svc_ready_race", |_| ()).await);
    let ready = format!("{}/readyz", f.ops);
    assert_eq!(status(&ready).await, Some((200, "ready".into())));
    f.db.set(fault::Fault::Hang);
    let asked = tokio::spawn(async move { status(&ready).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    env.st.draining.store(true, std::sync::atomic::Ordering::Relaxed);
    f.db.set(fault::Fault::None);
    assert_eq!(asked.await.unwrap(), Some((503, "draining".into())));
}

/// An address that somebody else has: whoever starts the service hears of it at once, and nothing of it is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listener_that_cannot_listen_ends_the_process_at_once() {
    let env = need_db!(setup("svc_taken").await);
    let (taken, _) = bind().await;
    let mut cfg = (*env.st.cfg).clone();
    (cfg.api_addr, cfg.ap_addr, cfg.ops_addr) = (taken.local_addr().unwrap(), free_addr(), free_addr());
    (cfg.cluster.shutdown_delay, cfg.cluster.shutdown_drain) = (Duration::from_secs(60), Duration::from_secs(60));
    let others = [cfg.ap_addr, cfg.ops_addr];
    let st = AppState::build(cfg, Service::All, env.st.db.clone(), env.st.db.clone()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(20), run_until(st, std::future::pending())).await;
    let why = ended.expect("at once").unwrap_err();
    assert!(why.starts_with("client API 127.0.0.1:") && why.contains("in use"), "{why}");
    for listener in others {
        assert!(tokio::net::TcpStream::connect(listener).await.is_err(), "{listener} is closed");
    }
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
    let mut direct = url::Url::parse(&cfg.cluster.database_direct_url.as_ref().unwrap().0).unwrap();
    direct.query_pairs_mut().append_pair("application_name", "svc_migrated");
    let migrated = connect(direct.as_str()).await;
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (99999, 'a later release', true, '\\x00', 0)")
        .execute(&migrated)
        .await
        .unwrap();
    for s in [Service::Api, Service::Ap, Service::Smp, Service::Worker, Service::Migrate] {
        AppState::connect(cfg.clone(), s).await.unwrap_or_else(|e| panic!("{s:?}: {e}"));
    }
    // An unknown newer migration with success = false warns but still allows startup (rollback compatibility).
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (99998, 'failed', false, '\\x00', 0)")
        .execute(&migrated)
        .await
        .unwrap();
    AppState::connect(cfg.clone(), Service::Api)
        .await
        .expect("unknown newer unfinished migration must not block rollback startup");
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 99998").execute(&migrated).await.unwrap();
    // Missing or failed earlier migration stops startup even when a higher version is present.
    let saved: (String, Vec<u8>) =
        sqlx::query_as("DELETE FROM _sqlx_migrations WHERE version = 18 RETURNING description, checksum")
            .fetch_one(&migrated)
            .await
            .unwrap();
    let e = AppState::connect(cfg.clone(), Service::Api).await.err().unwrap();
    assert!(e.contains("18") && e.contains("fiscenvo-asp migrate"), "{e}");
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (18, $1, false, $2, 0)")
        .bind(&saved.0)
        .bind(&saved.1)
        .execute(&migrated)
        .await
        .unwrap();
    let e = AppState::connect(cfg.clone(), Service::Api).await.err().unwrap();
    assert!(e.contains("18") && e.contains("did not finish"), "{e}");
    sqlx::query("UPDATE _sqlx_migrations SET success = true WHERE version = 18").execute(&migrated).await.unwrap();
    AppState::connect(cfg.clone(), Service::Api).await.unwrap();
    // A migration that waits for another process's lock says so and gives up in time.
    // (Taken as `migrate` takes it: a statement that waits for it is waited for by the indexes that another test builds.)
    let mut other = migrated.acquire().await.unwrap();
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(x'6173705f6d696772'::bigint)")
        .fetch_one(&mut *other)
        .await
        .unwrap()
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let wait = Duration::from_millis(500);
    let e = fiscenvo_asp::migrate_with(&migrated, None, wait, true).await.unwrap_err();
    assert!(e.contains("migration lock"), "{e}");
    other.close().await.unwrap();
    fiscenvo_asp::migrate(&migrated, None).await.unwrap();
    // `migrate` has let go of the lock when it returns. (Another test may be migrating: only this pool's sessions count.)
    let held = "SELECT count(*) FROM pg_locks JOIN pg_stat_activity USING (pid) WHERE locktype = 'advisory' AND application_name = 'svc_migrated'";
    let held: i64 = sqlx::query_scalar(held).fetch_one(&migrated).await.unwrap();
    assert_eq!(held, 0, "migration lock still held after migrate returned");
    // Production: our own certificate must chain to the configured Peppol CA (a development certificate does not).
    let mut prod = cfg.clone();
    prod.stage = fiscenvo_asp::config::Stage::Production;
    prod.ap_trust_roots_pem = Some(peppol::testpki::TestCa::new("Peppol AP CA test").pem);
    let e = AppState::build(prod, Service::Api, env.st.db.clone(), env.st.db.clone()).err().unwrap();
    assert!(e.contains("PEPPOL_AP_CERT_PATH does not chain"), "{e}");
    // The SMP's own certificate too.
    let (cert, key) = peppol::testpki::self_signed("SMP-1");
    let mut prod = cfg.clone();
    prod.stage = fiscenvo_asp::config::Stage::Production;
    (prod.ap_trust_roots_pem, prod.smp_cert_pem, prod.smp_key_pem) = (None, Some(cert), Some(key));
    prod.smp_trust_roots_pem = Some(peppol::testpki::TestCa::new("Peppol SMP CA test").pem);
    let e = AppState::build(prod, Service::Smp, env.st.db.clone(), env.st.db.clone()).err().unwrap();
    assert!(e.contains("SMP_CERT_PATH does not chain"), "{e}");
    // The second access point certificate of a renewal: the other one, and of the same CA, unless it has expired by now.
    let ca = peppol::testpki::TestCa::new("Peppol AP CA test");
    let now = fiscenvo_asp::now_secs() as i64;
    let mut prod = cfg.clone();
    prod.stage = fiscenvo_asp::config::Stage::Production;
    prod.ap_trust_roots_pem = Some(ca.pem.clone());
    let current = ca.issue("POP000001", 1);
    (prod.ap_cert_pem, prod.ap_key_pem) = (current.0.clone(), Some(current.1.clone()));
    let started = |second: (String, String)| {
        let mut cfg = prod.clone();
        cfg.ap_second_pem = Some(second);
        AppState::build(cfg, Service::Ap, env.st.db.clone(), env.st.db.clone()).map(|_| ())
    };
    started(ca.issue("POP000001", 2)).unwrap();
    started(ca.issue_with("POP000001", 3, None, Some((now - 2 * 86_400, now - 86_400)))).unwrap();
    assert!(started(current).unwrap_err().contains("holds the certificate of PEPPOL_AP_CERT_PATH"));
    let tomorrow = Some((now + 86_400, now + 9 * 86_400));
    started(ca.issue_with("POP000001", 4, None, tomorrow)).unwrap();
    let stranger = peppol::testpki::TestCa::new("Another CA");
    for other in [stranger.issue("POP000001", 5), stranger.issue_with("POP000001", 6, None, tomorrow)] {
        let e = started(other).unwrap_err();
        assert!(e.contains("PEPPOL_AP_SECOND_CERT_PATH does not chain"), "{e}");
    }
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
    // One round trip per query (about 0.8 s); a ping before each would double it. The best of a few tries: a busy machine
    // makes any of them slow, and none so fast.
    let mut best = Duration::MAX;
    for _ in 0..10 {
        let t = std::time::Instant::now();
        for _ in 0..10 {
            sqlx::query("SELECT 1").execute(&pool).await.unwrap();
        }
        best = best.min(t.elapsed());
        if best < Duration::from_millis(1300) {
            break;
        }
    }
    assert!(best < Duration::from_millis(1300), "10 queries took {best:?}");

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

/// A primary that comes back as a standby, or a name that leads to one for a moment. A database of its own that refuses writes
/// to every new session does the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_failover_no_connection_stays_with_a_server_that_takes_no_writes() {
    let Ok(url) = std::env::var(DIRECT_ENV).or_else(|_| std::env::var(DB_ENV)) else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let mut own = url::Url::parse(&url).unwrap();
    let name = format!("{}_failover", own.path().trim_start_matches('/'));
    own.set_path(&name);
    let run = async |sql: String| sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&admin).await.unwrap();
    run(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await;
    run(format!("CREATE DATABASE {name}")).await;
    let cluster = fiscenvo_asp::config::Cluster { db_max_connections: 4, ..Default::default() };
    let pool = fiscenvo_asp::pool(own.as_str(), &cluster).await.unwrap();
    sqlx::query("CREATE TABLE t (n int)").execute(&pool).await.unwrap();
    let (cert, key) = peppol::testpki::self_signed("POP000001");
    let mut cfg = config(&cert, &key, "http://127.0.0.1:1/as4", "");
    cfg.directory = fiscenvo_asp::config::Directory::Sml { zone: "test.local".into() };
    let st = AppState::with_pool(cfg, pool.clone()).unwrap();
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(st));
    let ready = format!("{ops}/readyz");
    let write = async || sqlx::query("INSERT INTO t VALUES (1)").execute(&pool).await;
    write().await.unwrap();
    assert_eq!(status(&ready).await, Some((200, "ready".into())));

    run(format!("ALTER DATABASE {name} SET default_transaction_read_only = on")).await;
    run(format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{name}'")).await;
    tokio::time::sleep(fiscenvo_asp::POOL_IDLE_CHECK).await;
    // Every connection of the pool is one to that server now, in use while the name moves to the new primary.
    let mut held = vec![];
    for _ in 0..3 {
        held.push(pool.acquire().await.unwrap());
    }
    let refused = write().await.unwrap_err();
    assert!(fiscenvo_asp::error::db_unavailable(&refused) && refused.to_string().contains("read-only"), "{refused}");
    assert_eq!(status(&ready).await, Some((503, "the database takes no writes".into())));
    run(format!("ALTER DATABASE {name} RESET default_transaction_read_only")).await;
    drop(held);
    // They are looked at when they come back to the pool.
    let mut in_a_row = 0;
    for _ in 0..200 {
        in_a_row = if write().await.is_ok() { in_a_row + 1 } else { 0 };
        if in_a_row == 40 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(in_a_row, 40, "writes still meet the old server");
    assert_eq!(status(&ready).await, Some((200, "ready".into())));
    pool.close().await;
    run(format!("DROP DATABASE {name} WITH (FORCE)")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_services_that_read_from_the_replica_depend_on_it_and_it_need_not_take_writes() {
    let env = need_db!(setup("svc_replica").await);
    let mut cfg = (*env.st.cfg).clone();
    cfg.database_url = url_for("svc_replica").unwrap().0;
    cfg.cluster.database_read_url = Some(Secret("postgres://nobody@127.0.0.1:1/none".into()));
    for service in [Service::Ap, Service::Worker, Service::Cli] {
        let st = AppState::connect(cfg.clone(), service).await.unwrap_or_else(|e| panic!("{service:?}: {e}"));
        let (l, ops) = bind().await;
        serve(l, fiscenvo_asp::ops_router(st));
        assert_eq!(status(&format!("{ops}/readyz")).await, Some((200, "ready".into())), "{service:?}");
    }
    if pgbouncer().is_some() {
        return eprintln!("through PgBouncer a session has no options of its own, skipping");
    }
    let standby = format!("{}%20-c%20default_transaction_read_only%3Don", cfg.database_url);
    cfg.cluster.database_read_url = Some(Secret(standby));
    let st = AppState::connect(cfg, Service::Api).await.unwrap();
    let session =
        async || sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()").fetch_one(&st.read_db).await.unwrap();
    let first = session().await;
    tokio::time::sleep(fiscenvo_asp::POOL_IDLE_CHECK + Duration::from_millis(200)).await;
    assert_eq!(session().await, first, "its connections are kept");
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(st));
    assert_eq!(status(&format!("{ops}/readyz")).await, Some((200, "ready".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readiness_waits_for_a_busy_database_and_answers_in_time_whatever_it_does() {
    let env = need_db!(setup("svc_busy").await);
    let cluster =
        fiscenvo_asp::config::Cluster { db_max_connections: 1, pgbouncer: pgbouncer().is_some(), ..Default::default() };
    let pool = fiscenvo_asp::pool(&url_for("svc_busy").unwrap().0, &cluster).await.unwrap();
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(AppState::with_pool((*env.st.cfg).clone(), pool.clone()).unwrap()));
    let ask = || {
        let url = format!("{ops}/readyz");
        tokio::spawn(async move {
            let r = reqwest::get(url).await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        })
    };
    // Longer than the second that a probe waits by default.
    let busy = pool.acquire().await.unwrap();
    let asked = ask();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!asked.is_finished());
    // Somebody else has the only connection next: there is no replica that has to be asked as well.
    let next = pool.clone();
    let next = tokio::spawn(async move { next.acquire().await.unwrap() });
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(busy);
    assert_eq!(asked.await.unwrap(), (200, "ready".into()));
    let _busy = next.await.unwrap();
    let started = std::time::Instant::now();
    assert_eq!(ask().await.unwrap(), (503, "database unavailable".into()), "whose answer it waited for");
    let took = started.elapsed();
    assert!(took < fiscenvo_asp::READY_WITHIN + Duration::from_secs(3), "{took:?}");
    // The probes wait for that answer.
    for service in ["api", "ap", "smp", "worker"] {
        let file = format!("{}/../../deploy/k8s/{service}.yaml", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(file).unwrap();
        let probe = text.split_once("readinessProbe:").unwrap().1.split_once("volumeMounts:").unwrap().0;
        let waits = probe.split_once("timeoutSeconds: ").unwrap().1.lines().next().unwrap();
        assert!(waits.parse::<u64>().unwrap() > fiscenvo_asp::READY_WITHIN.as_secs(), "{service}: {waits}");
    }
}

/// Release 2.0.0 gave a status message three days and a report eight. Those that wait during the upgrade get more too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upgrading_from_2_0_0_gives_what_still_waits_the_time_until_it_arrives() {
    use fiscenvo_asp::pipeline::{JOB_CLEAR, JOB_IRAS, JOB_MLS, JOB_REPORT, JOB_REPORT_WITHDRAW, JOB_SEND};
    let db = need_db!(empty_db("svc_upgrade_2_0_0").await);
    migrate("svc_upgrade_2_0_0", Some(45)).await;
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, max_attempts, done_at, attempts)
         SELECT kind, gen_random_uuid(), attempts, done, CASE kind WHEN 'mls' THEN 3 ELSE 0 END
           FROM (VALUES ('send', 22), ('mls', 22), ('clear', 40), ('iras', 40), ('report', 40), ('report_withdraw', 40))
                k (kind, attempts), (VALUES (now()), (NULL)) d (done)",
    )
    .execute(&db)
    .await
    .unwrap();
    migrate("svc_upgrade_2_0_0", None).await;
    let budgets = async |open: bool| -> Vec<(String, i32)> {
        let sql = "SELECT kind, max_attempts FROM jobs WHERE (done_at IS NULL) = $1 ORDER BY kind";
        sqlx::query_as(sql).bind(open).fetch_all(&db).await.unwrap()
    };
    let now = [JOB_CLEAR, JOB_IRAS, JOB_MLS, JOB_REPORT, JOB_REPORT_WITHDRAW, JOB_SEND];
    assert_eq!(budgets(true).await, now.map(|(kind, attempts)| (kind.to_string(), attempts)));
    assert!(budgets(false).await.iter().all(|(_, attempts)| *attempts <= 40), "what is over stays as it was");
    // One that was tried before is not taken for new: its day is counted from when it was queued.
    let tried = "SELECT array_agg(kind) FROM jobs WHERE first_attempt_at = created_at";
    assert_eq!(sqlx::query_scalar::<_, Vec<String>>(tried).fetch_one(&db).await.unwrap(), ["mls"]);
}

/// An empty database of its own, for a test that holds a transaction open while it migrates: in the one that all share somebody
/// else's `CREATE INDEX CONCURRENTLY` may wait for the end of that transaction, and we for those migrations.
async fn own_database(name: &str) -> Option<String> {
    let url = std::env::var(DIRECT_ENV).or_else(|_| std::env::var(DB_ENV)).ok()?;
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let mut own = url::Url::parse(&url).unwrap();
    let name = format!("{}_{name}", own.path().trim_start_matches('/'));
    own.set_path(&name);
    for sql in [format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"), format!("CREATE DATABASE {name}")] {
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&admin).await.unwrap();
    }
    Some(own.into())
}

/// A backup, or a long report, has the tables when the operator upgrades.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_that_finds_its_table_in_use_says_so_and_goes_through_later() {
    use sqlx::ConnectOptions;
    let url = need_db!(own_database("in_use").await);
    let db = sqlx::PgPool::connect(&url).await.unwrap();
    fiscenvo_asp::migrate(&db, Some(57)).await.unwrap();
    let options: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
    let mut backup = options.clone().application_name("pg_dump").connect().await.unwrap();
    sqlx::raw_sql("BEGIN; LOCK TABLE documents IN ACCESS SHARE MODE").execute(&mut backup).await.unwrap();
    let mut untimed = options.application_name("a report").connect().await.unwrap();
    let hold = "SET track_activities = off; BEGIN; LOCK TABLE documents IN ACCESS SHARE MODE";
    sqlx::raw_sql(hold).execute(&mut untimed).await.unwrap();
    // (Somebody who came while the migration was waiting is not named.)
    let old = "SELECT clock_timestamp() > now() + interval '2 seconds'";
    while !sqlx::query_scalar::<_, bool>(old).fetch_one(&mut backup).await.unwrap() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let applied = async || -> Vec<i64> {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version").fetch_all(&db).await.unwrap()
    };
    let before = applied().await;
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let e = fiscenvo_asp::migrate(&pool, None).await.unwrap_err();
    for says in [
        "migrations: migration 58 needs a table that somebody else is using, as a rule a backup or a long report (at this moment: a report, pg_dump since 20",
        "Z). What came before it is done, this step has changed nothing, and the services that run go on: run `fiscenvo-asp migrate` again once that is over",
    ] {
        assert!(e.contains(says), "{says:?}: {e}");
    }
    assert_eq!(applied().await, before);
    sqlx::raw_sql("COMMIT").execute(&mut backup).await.unwrap();
    sqlx::raw_sql("COMMIT").execute(&mut untimed).await.unwrap();
    let later = fiscenvo_asp::MIGRATOR.iter().filter(|m| m.version > 57).count();
    assert_eq!(fiscenvo_asp::migrate(&pool, None).await, Ok(later));
    assert_eq!(fiscenvo_asp::migrate(&pool, None).await, Ok(0));
}

/// An index whose migration was cut off before it was recorded: only somebody who knows how can help.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_that_finds_its_index_there_already_says_where_to_read_on() {
    let db = need_db!(empty_db("svc_index_left").await);
    migrate("svc_index_left", Some(50)).await;
    sqlx::query("CREATE INDEX documents_report_refused ON documents (created_at)").execute(&db).await.unwrap();
    let (url, direct) = url_for("svc_index_left").unwrap();
    let pool = sqlx::PgPool::connect(&direct.unwrap_or(url)).await.unwrap();
    let e = fiscenvo_asp::migrate(&pool, None).await.unwrap_err();
    let remedy = " (docs/OPERATIONS.md, \"Migrations\", says how to go on)";
    assert!(e.contains("migration 51") && e.contains("already exists") && e.ends_with(remedy), "{e}");
}

/// Looking through all documents at every start would keep the one process away the longer the more there are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_looks_through_what_is_stored_only_when_it_has_applied_a_migration() {
    let url = need_db!(own_database("look_again").await);
    let db = sqlx::PgPool::connect(&url).await.unwrap();
    fiscenvo_asp::migrate(&db, Some(57)).await.unwrap();
    let (cert, key) = peppol::testpki::self_signed("POP000001");
    let mut cfg = config(&cert, &key, "http://127.0.0.1:1/as4", "");
    cfg.directory = fiscenvo_asp::config::Directory::Sml { zone: "test.local".into() };
    (cfg.database_url, cfg.cluster.pgbouncer) = (url, false);
    let start = async |service: Service| AppState::connect(cfg.clone(), service).await.unwrap().migrated;
    // As release 2.0.0 queued it: it is to be tried for longer.
    let old = async || {
        let sql = "INSERT INTO jobs (kind, ref_id, max_attempts) VALUES ('mls', gen_random_uuid(), 22)";
        sqlx::query(sql).execute(&db).await.unwrap();
    };
    let left = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE max_attempts = 22").fetch_one(&db).await.unwrap()
    };
    old().await;
    // Somebody has that row in hand: the process starts all the same, as its next start would have nothing to apply.
    let mut busy = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs FOR UPDATE").execute(&mut *busy).await.unwrap();
    assert!(start(Service::All).await > 0);
    busy.rollback().await.unwrap();
    assert_eq!(left().await, 1);
    assert_eq!((start(Service::Migrate).await, left().await), (0, 0), "`migrate` looks each time");
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 57").execute(&db).await.unwrap();
    sqlx::query("CREATE INDEX jobs_waiting ON jobs (waits_for)").execute(&db).await.unwrap();
    old().await;
    assert_eq!((start(Service::All).await, left().await), (1, 0), "it has applied one");
    old().await;
    assert_eq!((start(Service::All).await, left().await), (0, 1), "it has not");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upgrading_from_0019_carries_over_suspensions_and_peer_refusals() {
    let db = need_db!(empty_db("svc_upgrade_0019").await);
    // Apply only migrations up to 0019 (i.e. through 0018, before 0020/0021).
    migrate("svc_upgrade_0019", Some(19)).await;

    let partner = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO partners (id, name, grantable_scopes) VALUES ($1, 'Legacy ERP', ARRAY['documents:read'])")
        .bind(partner)
        .execute(&db)
        .await
        .unwrap();

    // 1. Non-partner client suspended by the operator before 0020 (stored only in `disabled`).
    let no_partner = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name, disabled) VALUES ($1, 'Direct Co', true)")
        .bind(no_partner)
        .execute(&db)
        .await
        .unwrap();

    // 2. Partner client suspended by the operator before 0020.
    let op_suspended = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name, partner_id, disabled) VALUES ($1, 'Held Co', $2, true)")
        .bind(op_suspended)
        .bind(partner)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO audit_log (actor, partner_id, client_id, action, target) VALUES ('operator', $1, $2, 'client.suspended', $2::text)",
    )
    .bind(partner)
    .bind(op_suspended)
    .execute(&db)
    .await
    .unwrap();

    // 3. Partner client suspended by its partner before 0020.
    let partner_suspended = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name, partner_id, disabled) VALUES ($1, 'Partner Held Co', $2, true)")
        .bind(partner_suspended)
        .bind(partner)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO audit_log (actor, partner_id, client_id, action, target) VALUES ('partner_key:abc123', $1, $2, 'client.suspended', $2::text)",
    )
    .bind(partner)
    .bind(partner_suspended)
    .execute(&db)
    .await
    .unwrap();

    // 4. Partner client disabled without an audit line: treated conservatively as an operator suspension.
    let unaudited = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name, partner_id, disabled) VALUES ($1, 'Legacy Held Co', $2, true)")
        .bind(unaudited)
        .bind(partner)
        .execute(&db)
        .await
        .unwrap();

    // 5. Refusals recorded in `jobs.peer_refused` and `job_history.peer_refused` before 0021.
    let (doc_send, doc_report, doc_mls, rep_ambiguous, rep_eusr, rep_tsr, hist_doc, doc_clean) = (
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
    );
    for (kind, ref_id, refused, err) in [
        ("send", doc_send, true, Some("EBMS:0004")),
        ("report", doc_report, true, Some("EBMS:0004")),
        ("mls", doc_mls, true, Some("EBMS:0004")),
        ("peppol_report", rep_ambiguous, true, Some("receiving AP refused the message: EBMS:0004")),
        ("peppol_report", rep_eusr, true, Some("EndUserStatisticsReport refused: EBMS:0004")),
        ("peppol_report", rep_tsr, true, Some("TSR rejected: EBMS:0004")),
        ("send", doc_clean, false, None),
    ] {
        sqlx::query(
            "INSERT INTO jobs (kind, ref_id, max_attempts, peer_refused, last_error) VALUES ($1, $2, 10, $3, $4)",
        )
        .bind(kind)
        .bind(ref_id)
        .bind(refused)
        .bind(err)
        .execute(&db)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO job_history (id, kind, ref_id, client_id, priority, attempts, max_attempts, reclaims, run_at, created_at, done_at, peer_refused)
         VALUES (9999, 'send', $1, $2, 0, 5, 10, 0, now() - interval '60 days', now() - interval '60 days', now() - interval '60 days', true)",
    )
    .bind(hist_doc)
    .bind(no_partner)
    .execute(&db)
    .await
    .unwrap();

    // Upgrade to latest schema (0020, 0021, 0022...).
    migrate("svc_upgrade_0019", None).await;

    let flags = async |id: uuid::Uuid| -> (bool, bool) {
        sqlx::query_as("SELECT disabled, operator_suspended FROM clients WHERE id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    // `disabled` remains true on carried-over operator suspensions so pre-0020 API replicas (which check only
    // `disabled`) never reactivate them during a rolling upgrade or rollback.
    assert_eq!(
        flags(no_partner).await,
        (true, true),
        "non-partner suspension keeps disabled and sets operator_suspended"
    );
    assert_eq!(
        flags(op_suspended).await,
        (true, true),
        "operator suspension keeps disabled and sets operator_suspended"
    );
    assert_eq!(flags(partner_suspended).await, (true, false), "partner suspension stays partner's");
    assert_eq!(flags(unaudited).await, (true, true), "unaudited suspension keeps disabled and sets operator_suspended");

    // The operator can reactivate pre-0020 non-partner and operator-suspended partner clients via the CLI path,
    // clearing both `operator_suspended` and the carried-over `disabled` flag.
    let (ap_cert, ap_key) = peppol::testpki::self_signed("POP000001");
    let mut cfg = config(&ap_cert, &ap_key, "http://127.0.0.1:1/as4", "");
    cfg.directory = fiscenvo_asp::config::Directory::Sml { zone: "test.local".into() };
    cfg.database_url = url_for("svc_upgrade_0019").unwrap().0;
    let st = AppState::build(cfg, Service::Cli, db.clone(), db.clone()).unwrap();
    for client_id in [no_partner, op_suspended] {
        let mut tx = db.begin().await.unwrap();
        let changed =
            fiscenvo_asp::partner::set_suspended_in(&mut tx, &st, client_id, false, true, "operator").await.unwrap();
        tx.commit().await.unwrap();
        assert!(changed, "operator reactivation must clear the carried-over suspension");
        assert_eq!(flags(client_id).await, (false, false));
    }
    // If a partner explicitly adds its own suspension on a carried-over operator-suspended client, operator
    // reactivation clears `operator_suspended` while the partner's hold stands.
    let mut tx = db.begin().await.unwrap();
    assert!(
        fiscenvo_asp::partner::set_suspended_in(&mut tx, &st, unaudited, true, false, "partner_key:abc123")
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    let mut tx = db.begin().await.unwrap();
    assert!(fiscenvo_asp::partner::set_suspended_in(&mut tx, &st, unaudited, false, true, "operator").await.unwrap());
    tx.commit().await.unwrap();
    assert_eq!(flags(unaudited).await, (true, false), "partner's own suspension stands after operator lifts its hold");

    // Pre-0021 single-transmission refusals (`send`, `report`) are present in `peer_refusals`; multi-transmission
    // jobs (`mls`, `peppol_report`) did not record which part was refused and are not guessed.
    let has_refusal = async |ref_id: uuid::Uuid, tx_name: &str| -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM peer_refusals WHERE ref_id = $1 AND transmission = $2)")
            .bind(ref_id)
            .bind(tx_name)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert!(has_refusal(doc_send, "document").await);
    assert!(has_refusal(doc_report, "tdd").await);
    assert!(!has_refusal(doc_mls, "mls-AB").await);
    assert!(!has_refusal(doc_mls, "mls-AP").await);
    assert!(!has_refusal(doc_mls, "mls-RE").await);
    assert!(!has_refusal(rep_ambiguous, "TransactionStatisticsReport").await);
    assert!(!has_refusal(rep_ambiguous, "EndUserStatisticsReport").await);
    assert!(!has_refusal(rep_eusr, "TransactionStatisticsReport").await);
    assert!(!has_refusal(rep_eusr, "EndUserStatisticsReport").await);
    assert!(!has_refusal(rep_tsr, "TransactionStatisticsReport").await);
    assert!(!has_refusal(rep_tsr, "EndUserStatisticsReport").await);
    assert!(has_refusal(hist_doc, "document").await);
    assert!(!has_refusal(doc_clean, "document").await);
}
