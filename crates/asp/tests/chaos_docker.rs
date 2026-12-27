//! Faults that need the real thing, run by `scripts/chaos.sh` (Docker): PostgreSQL killed and started again
//! under load (a crash, not a clean shutdown); PostgreSQL frozen (`docker pause`: every connection hangs, as in
//! a network partition) for longer than a job lease; PostgreSQL's disk full; MinIO on a small tmpfs filling up until it refuses writes
//! (`XMinioStorageFull`) and then freed; and lines on which the kernel itself loses, delays, doubles and reorders
//! packets, or lets nothing through at all (`tc netem`). Each: no document lost or doubled, the client is told to
//! retry, and everything recovers once the fault ends. Ignored unless run by the script (it names the containers).

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use fiscenvo_asp::{AppState, jobs, periodic};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

fn docker(args: &[&str]) -> String {
    let out = std::process::Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// A worker process on its own pool (the service's pool settings: bounded waits).
async fn worker(env: &Env) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>, AppState) {
    let st = AppState::with_pool((*env.st.cfg).clone(), env.st.db.clone()).unwrap();
    let (stop, stopped) = watch::channel(false);
    let s2 = st.clone();
    let task = tokio::spawn(async move {
        tokio::join!(jobs::worker(s2.clone(), stopped.clone()), periodic::leader(s2, stopped));
    });
    (stop, task, st)
}

/// Submits `n` invoices as a client following docs/API.md: with an Idempotency-Key, again after a 5xx or a
/// broken connection. Returns the accepted document ids (each once).
async fn client(env: &Env, key: &str, from: u32, n: u32) -> Vec<String> {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
    let mut ids = vec![];
    for i in from..from + n {
        let (xml, idem) = (invoice(i), Uuid::new_v4().to_string());
        for attempt in 0.. {
            assert!(attempt < 600, "invoice {i} never accepted");
            let r = http
                .post(format!("{}/v1/documents", env.api))
                .bearer_auth(key)
                .header("Content-Type", "application/xml")
                .header("Idempotency-Key", &idem)
                .body(xml.clone())
                .send()
                .await;
            match r {
                Ok(r) if r.status() == 200 || r.status() == 202 => {
                    let v: Value = r.json().await.unwrap();
                    ids.push(v["id"].as_str().unwrap().to_string());
                    break;
                }
                Ok(r) if r.status() == 503 => assert!(r.headers().get("retry-after").is_some()),
                Ok(r) if r.status().is_server_error() => {
                    panic!("{} during the outage: {}", r.status(), r.text().await.unwrap())
                }
                Ok(r) => panic!("unexpected {}: {}", r.status(), r.text().await.unwrap()),
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    ids
}

async fn settled(env: &Env, n: i64, secs: u64) {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let r: Result<(i64, i64, i64), _> = sqlx::query_as(
            "SELECT (SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state = 'accepted'),
                    (SELECT count(*) FROM documents WHERE direction = 'inbound' AND fta_state = 'accepted'),
                    (SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL)",
        )
        .fetch_one(&env.st.db)
        .await;
        if let Ok((out, inb, open)) = r
            && out == n
            && inb == n
            && open == 0
        {
            break;
        }
        if std::time::Instant::now() > until {
            let open: Vec<(String, i32, Option<String>)> =
                sqlx::query_as("SELECT kind, attempts, last_error FROM jobs WHERE done_at IS NULL")
                    .fetch_all(&env.st.db)
                    .await
                    .unwrap();
            panic!("not settled: {r:?}, {open:?}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'outbound'").await, n);
    assert_eq!(env.count("SELECT count(*) FROM document_events WHERE state = 'sent'").await, n);
    assert_eq!(env.count("SELECT count(*) FROM (SELECT document_id, state FROM document_events WHERE state IN ('sent', 'fta_reported', 'fta_accepted', 'validated', 'received') GROUP BY 1, 2 HAVING count(*) > 1) t").await, 0);
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice-2%'").await,
        n
    );
    let tdds = env.c5.received.lock().unwrap().iter().filter(|s| s.contains("TaxData")).count();
    assert_eq!(tdds as i64, 2 * n, "corner 5 has each report once");
}

/// A line on which the kernel does to the packets what [`Line::weather`] says: a container that forwards what it gets on a
/// port to the same port of the host's loopback.
struct Line {
    container: String,
    relay: String,
    ip: String,
    host: String,
}

impl Line {
    fn new() -> Line {
        let container = container("CHAOS_LINE_CONTAINER").expect("CHAOS_LINE_CONTAINER");
        let of = |what: &str| {
            docker(&[
                "inspect",
                "-f",
                &format!("{{{{range .NetworkSettings.Networks}}}}{{{{.{what}}}}}{{{{end}}}}"),
                &container,
            ])
        };
        let line = Line {
            ip: of("IPAddress"),
            host: of("Gateway"),
            relay: self::container("CHAOS_RELAY_CONTAINER").unwrap(),
            container: container.clone(),
        };
        line.weather("delay 0ms");
        line
    }

    /// The address of `url`, a listener on our loopback, at the other end of the line.
    fn to(&self, url: &str) -> String {
        let port = fault::addr_of(url).port();
        let (host, listen) = (&self.host, format!("TCP-LISTEN:{port},reuseaddr,fork,nodelay"));
        docker(&[
            "exec",
            "-d",
            &self.relay,
            "socat",
            &format!("{listen},bind={host}"),
            &format!("TCP:127.0.0.1:{port},nodelay"),
        ]);
        docker(&["exec", "-d", &self.container, "socat", &listen, &format!("TCP:{host}:{port},nodelay")]);
        url.replacen("127.0.0.1", &self.ip, 1)
    }

    fn weather(&self, netem: &str) {
        let set = format!("exec tc qdisc replace dev eth0 root netem {netem} limit 20000");
        docker(&["exec", &self.container, "sh", "-c", &set]);
    }
}

/// An environment whose buyer's access point and corner 5 are at the other end of a line, and so is the client.
async fn far_away(schema: &str, timeout: Duration) -> Option<(Env, Line)> {
    let line = Line::new();
    let mut env = setup_with(schema, |c| {
        c.http_timeout = timeout;
        c.cluster.job_lease = Duration::from_secs(5);
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for peer in [BUYER, "0242:000773"] {
            peers[peer]["url"] = line.to(peers[peer]["url"].as_str().unwrap()).into();
        }
        std::fs::write(path, peers.to_string()).unwrap();
    })
    .await?;
    env.api = line.to(&env.api);
    Some((env, line))
}

/// `env` with a worker under `weather`, until `n` invoices of four clients at once are accepted, sent and reported.
async fn exchanged_under(env: &Env, n: u32, weather: impl Future<Output = ()>) -> AppState {
    let ((_, a), _) = env.seller_and_buyer().await;
    let (stop, task, w) = worker(env).await;
    let clients = futures_util::future::join_all((0..4).map(|c| client(env, &a, 1 + c * n / 4, n / 4)));
    let (ids, ()) = tokio::join!(clients, weather);
    assert_eq!(ids.concat().len(), n as usize);
    settled(env, n.into(), 240).await;
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
    w
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn three_hundred_and_fifty_milliseconds_there_and_back_cost_time_and_no_repeats() {
    let (env, line) = need_db!(far_away("dk_far", Duration::from_secs(20)).await);
    // The same for every packet: data that overtakes the end of the handshake is answered with a reset, a failure indeed.
    line.weather("delay 175ms");
    let w = exchanged_under(&env, 24, async {}).await;
    assert_eq!(w.metrics.jobs_retried.load(Ordering::Relaxed), 0, "nothing takes the distance for a failure");
}

/// 4 Mbit/s, shared by an invoice of 4 MB and its two reports: each is some 20 s on its way, four times as long as a small one
/// may take (and faster than the 100 KB/s that `transport::allowed` counts on).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn a_large_invoice_crosses_a_thin_line_at_the_first_attempt() {
    let (env, line) = need_db!(far_away("dk_thin", Duration::from_secs(5)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    line.weather("rate 4mbit delay 40ms");
    let sent = std::time::Instant::now();
    let (code, v) = env.submit(&a, &large_invoice(1, 4_000_000), None).await;
    assert_eq!(code, 202, "{v}");
    eprintln!("submitted over the same line in {:?}", sent.elapsed());
    let (stop, task, w) = worker(&env).await;
    settled(&env, 1, 120).await;
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
    assert!(sent.elapsed() > Duration::from_secs(20), "the line was as thin as that: {:?}", sent.elapsed());
    assert_eq!(w.metrics.jobs_retried.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn packets_lost_late_doubled_and_out_of_order_lose_and_double_no_document() {
    let (env, line) = need_db!(far_away("dk_loss", Duration::from_secs(5)).await);
    // One packet in eight, in bursts: far more than any provider would call a working line.
    line.weather("delay 60ms 40ms 25% loss 12% 25% duplicate 2% reorder 10% 50%");
    let w = exchanged_under(&env, 32, async {}).await;
    eprintln!("retried jobs: {}", w.metrics.jobs_retried.load(Ordering::Relaxed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn an_unplugged_cable_is_waited_for() {
    let (env, line) = need_db!(far_away("dk_cable", Duration::from_secs(5)).await);
    line.weather("delay 20ms");
    let unplugged = async {
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            line.weather("loss 100%");
            tokio::time::sleep(Duration::from_secs(12)).await;
            line.weather("delay 20ms");
        }
    };
    let w = exchanged_under(&env, 40, unplugged).await;
    assert!(w.metrics.jobs_retried.load(Ordering::Relaxed) > 0, "the cable was out in the middle of it");
}

fn container(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn postgres_killed_and_restarted_under_load_loses_and_doubles_nothing() {
    let pg = container("CHAOS_PG_CONTAINER").expect("CHAOS_PG_CONTAINER");
    let env = need_db!(setup_with("dk_pg_kill", |c| c.cluster.job_lease = Duration::from_secs(5)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (stop, task, w) = worker(&env).await;
    let crash = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        // A crash: SIGKILL, then the container starts again (crash recovery from the WAL).
        docker(&["kill", "-s", "KILL", &pg]);
        tokio::time::sleep(Duration::from_secs(3)).await;
        docker(&["start", &pg]);
    };
    let (ids, ()) = tokio::join!(client(&env, &a, 1, 40), crash);
    assert_eq!(ids.len(), 40);
    settled(&env, 40, 240).await;
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
    eprintln!("retried jobs: {}", w.metrics.jobs_retried.load(Ordering::Relaxed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn postgres_frozen_longer_than_a_lease_loses_and_doubles_nothing() {
    let pg = container("CHAOS_PG_CONTAINER").expect("CHAOS_PG_CONTAINER");
    let env = need_db!(setup_with("dk_pg_pause", |c| c.cluster.job_lease = Duration::from_secs(3)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (stop, task, _) = worker(&env).await;
    let freeze = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        docker(&["pause", &pg]);
        tokio::time::sleep(Duration::from_secs(8)).await;
        docker(&["unpause", &pg]);
    };
    let (ids, ()) = tokio::join!(client(&env, &a, 1, 30), freeze);
    assert_eq!(ids.len(), 30);
    settled(&env, 30, 240).await;
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// Something else fills PostgreSQL's disk: it refuses what needs room (53100), and stops when its journal finds none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn a_database_whose_disk_fills_up_loses_and_doubles_nothing() {
    let pg = container("CHAOS_PG_CONTAINER").expect("CHAOS_PG_CONTAINER");
    let disk = container("CHAOS_LINE_CONTAINER").expect("CHAOS_LINE_CONTAINER");
    let env = need_db!(setup_with("dk_pg_full", |c| c.cluster.job_lease = Duration::from_secs(5)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (stop, task, w) = worker(&env).await;
    let full = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        docker(&["exec", &disk, "sh", "-c", "dd if=/dev/zero of=/disk/filler bs=1M 2>/dev/null; true"]);
        // Until a client is refused, and some time with the workers' own writes refused.
        let mut accepted = vec![];
        while let (code, v) = env.submit(&a, &invoice(1000 + accepted.len() as u32), None).await
            && code != 503
        {
            assert_eq!(code, 202, "{v}");
            accepted.push(v["id"].as_str().unwrap().to_string());
        }
        tokio::time::sleep(Duration::from_secs(12)).await;
        let up = docker(&["inspect", "-f", "{{.State.Running}}", &pg]);
        docker(&["exec", &disk, "rm", "/disk/filler"]);
        docker(&["start", &pg]);
        (up, accepted)
    };
    let (mut ids, (up, accepted)) = tokio::join!(client(&env, &a, 1, 40), full);
    assert_eq!(ids.len(), 40);
    ids.extend(accepted);
    let there = "SELECT (SELECT count(*) FROM documents WHERE id::text = ANY($1)), (SELECT count(*) FROM documents WHERE direction = 'outbound')";
    let (kept, n): (i64, i64) = sqlx::query_as(there).bind(&ids).fetch_one(&env.st.db).await.unwrap();
    // The one refused last may be there all the same, when only the answer to its COMMIT was lost.
    let told = ids.len() as i64;
    assert!(kept == told && (n == told || n == told + 1), "{kept} of {told} acknowledged, {n} in all");
    settled(&env, n, 240).await;
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
    eprintln!(
        "{n} invoices, PostgreSQL still up: {up}, retried jobs: {}",
        w.metrics.jobs_retried.load(Ordering::Relaxed)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs scripts/chaos.sh (Docker)"]
async fn an_object_store_whose_disk_fills_up_refuses_with_503_and_recovers_when_freed() {
    let volume = container("CHAOS_S3_VOLUME").expect("CHAOS_S3_VOLUME");
    let s3 = fiscenvo_asp::config::S3Config {
        endpoint: std::env::var("S3_TEST_ENDPOINT").unwrap(),
        region: "me-central-1".into(),
        bucket: "asp-full".into(),
        access_key_id: std::env::var("S3_TEST_ACCESS_KEY").unwrap(),
        secret_access_key: std::env::var("S3_TEST_SECRET").unwrap(),
        session_token: None,
        path_style: true,
        prefix: String::new(),
    };
    let env =
        need_db!(setup_with("dk_s3_full", |c| c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3)).await);
    env.st.blobs.ensure().await.unwrap();
    let ((_, a), _) = env.seller_and_buyer().await;
    // Something else fills the disk under the object store (logs, another bucket, a backup).
    let fill = std::process::Command::new("docker")
        .args(["run", "--rm", "-v", &format!("{volume}:/data"), "alpine:3", "sh", "-c"])
        .arg("dd if=/dev/zero of=/data/filler bs=1M count=200 2>/dev/null; true")
        .status()
        .unwrap();
    assert!(fill.success());
    let before = env.count("SELECT count(*) FROM documents").await;
    let (code, v) = env.submit(&a, &invoice(1), Some("full-1")).await;
    assert_eq!((code, v["error"].as_str()), (503, Some("storage_unavailable")), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, before, "nothing half-stored");
    // The operator frees the disk; the client's retry goes through.
    docker(&["run", "--rm", "-v", &format!("{volume}:/data"), "alpine:3", "rm", "-f", "/data/filler"]);
    let mut answers = vec![];
    for _ in 0..120 {
        let (code, _) = env.submit(&a, &invoice(1), Some("full-1")).await;
        answers.push(code);
        if code == 202 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(answers.last(), Some(&202), "accepted once the disk has room: {answers:?}");
    env.until("sent", async || env.count("SELECT count(*) FROM documents WHERE state = 'sent'").await == 1).await;
}
