//! Faults that need the real thing, run by `scripts/chaos.sh` (Docker): PostgreSQL killed and started again
//! under load (a crash, not a clean shutdown); PostgreSQL frozen (`docker pause`: every connection hangs, as in
//! a network partition) for longer than a job lease; MinIO on a small tmpfs filling up until it refuses writes
//! (`XMinioStorageFull`) and then freed. Each: no document lost or doubled, the client is told to retry, and
//! everything recovers once the fault ends. Ignored unless run by the script (it names the containers).

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use fiscenvo_asp::{AppState, jobs, periodic};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

fn docker(args: &[&str]) {
    let out = std::process::Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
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
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap();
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
        assert!(std::time::Instant::now() < until, "not settled: {r:?}");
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
