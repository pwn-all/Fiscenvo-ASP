//! Whole nodes as real processes (`fiscenvo-asp serve`: client API, access point, worker and leader in one
//! process) sharing one database behind load balancers (`common::fault::Proxy` with several upstreams): under
//! a steady load of submissions one node is killed with SIGKILL and a new one joins. Another node writes its
//! logs to a full disk (`/dev/full`) and has no usable temporary directory; with CHAOS_FAKETIME_LIB pointing at
//! libfaketime, the joining node's clock runs two hours ahead (clock skew between replicas). Every invoice is
//! accepted once, sent once, reported once per side; the dead node's jobs and leadership are taken over.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped otherwise.

mod common;

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use common::fault::Proxy;
use common::*;
use fiscenvo_asp::fake_peer::FakePeer;
use peppol::cert::{Cert, Credentials};
use serde_json::json;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_fiscenvo-asp");

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Node {
    child: Child,
    api: std::net::SocketAddr,
    ap: std::net::SocketAddr,
    ops: String,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Quirks {
    logs_to_full_disk: bool,
    clock_ahead: Option<String>,
}

/// One node with the test environment's keys (so the test's own helpers can create clients for it).
fn node(db_url: &str, dir: &std::path::Path, ap_lb: &str, q: Quirks) -> Node {
    let b64 = |b: [u8; 32]| base64::engine::general_purpose::STANDARD.encode(b);
    let (api, ap, ops) = (free_port(), free_port(), free_port());
    let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
    let mut c = Command::new(BIN);
    c.env_clear();
    for (k, v) in std::env::vars() {
        if k == "PATH" || k.starts_with("LLVM_") || k.starts_with("CARGO_LLVM_COV") {
            c.env(k, v);
        }
    }
    c.envs([
        ("PEPPOL_STAGE", "test".to_string()),
        ("DATABASE_URL", db_url.into()),
        ("ARCHIVE_KEYS", format!("t1:{}", b64([9u8; 32]))),
        ("API_KEY_PEPPER", b64([7u8; 32])),
        ("AP_PUBLIC_URL", format!("{ap_lb}/as4")),
        ("PEPPOL_AP_CERT_PATH", path("ap.pem")),
        ("PEPPOL_AP_KEY_PATH", path("ap.key")),
        ("PEPPOL_TRUST_ANY", "true".into()),
        ("PEPPOL_DIRECTORY", format!("static:{}", path("directory.json"))),
        ("PEPPOL_REVOCATION_CHECK", "off".into()),
        ("FTA_C5_PARTICIPANT", "0242:000773".into()),
        ("ALLOW_PRIVATE_NETWORK", "true".into()),
        ("API_ADDR", format!("127.0.0.1:{api}")),
        ("AP_ADDR", format!("127.0.0.1:{ap}")),
        ("OPS_ADDR", format!("127.0.0.1:{ops}")),
        ("JOB_LEASE_SECS", "3".into()),
        ("LEADER_LEASE_SECS", "3".into()),
        ("WORKER_POLL_MS", "100".into()),
        ("SHUTDOWN_DELAY_SECS", "0".into()),
        ("SHUTDOWN_DRAIN_SECS", "2".into()),
        ("HTTP_TIMEOUT_SECS", "5".into()),
        ("RATE_LIMIT_PER_MINUTE", "100000".into()),
        ("RUST_LOG", "info,sqlx=warn".into()),
    ]);
    if let Some(direct) = direct_for(db_url) {
        // Through PgBouncer: migrations reach the database itself.
        c.envs([("DATABASE_PGBOUNCER", "on".to_string()), ("DATABASE_DIRECT_URL", direct)]);
    }
    c.stdout(Stdio::null());
    if q.logs_to_full_disk {
        // Every log write fails with ENOSPC; temporary files have nowhere to go.
        c.stderr(std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap());
        c.env("TMPDIR", "/nonexistent/asp-tmp");
    } else {
        c.stderr(Stdio::null());
    }
    if let Some(lib) = q.clock_ahead {
        c.env("LD_PRELOAD", lib).env("FAKETIME", "+2h").env("FAKETIME_DONT_FAKE_MONOTONIC", "1");
    }
    let child = c.arg("serve").spawn().unwrap();
    Node {
        child,
        api: format!("127.0.0.1:{api}").parse().unwrap(),
        ap: format!("127.0.0.1:{ap}").parse().unwrap(),
        ops: format!("http://127.0.0.1:{ops}"),
    }
}

async fn wait_ready(n: &mut Node) {
    for _ in 0..600 {
        if let Ok(r) = reqwest::get(format!("{}/readyz", n.ops)).await
            && r.status() == 200
        {
            return;
        }
        if let Some(status) = n.child.try_wait().unwrap() {
            panic!("node exited before it was ready: {status}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("node never became ready");
}

async fn metric(n: &Node, name: &str) -> f64 {
    let text = reqwest::get(format!("{}/metrics", n.ops)).await.unwrap().text().await.unwrap();
    text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok()).unwrap_or(0.0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_killed_under_load_loses_and_doubles_nothing_while_others_log_to_a_full_disk_or_run_ahead() {
    let schema = "chn_kill";
    // The test's own view of the database (clients, keys, checks) with the nodes' keys.
    let env = need_db!(setup(schema).await);
    let db_url = url_for(schema).unwrap().0;
    let dir = std::env::temp_dir().join(format!("asp-nodes-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = peppol::testpki::self_signed("POP000001");
    for (name, body) in [("ap.pem", &cert), ("ap.key", &key)] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(dir.join(name), body).unwrap();
        std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // Load balancers in front of the nodes' client APIs and access points.
    let api_lb = Proxy::start(vec![]).await;
    let ap_lb = Proxy::start(vec![]).await;
    let (c5_cert, c5_key) = peppol::testpki::self_signed("POP000773");
    let c5 = FakePeer::new(
        Credentials::from_pem(&c5_cert, &c5_key).unwrap(),
        Some((format!("{}/as4", ap_lb.url()), Cert::from_pem(&cert).unwrap())),
    );
    let (c5_l, c5_url) = bind().await;
    serve(c5_l, c5.clone().router());
    let directory = json!({
        BUYER: { "url": format!("{}/as4", ap_lb.url()), "cert_pem": cert },
        "0242:000001": { "url": format!("{}/as4", ap_lb.url()), "cert_pem": cert },
        "0242:000773": { "url": format!("{c5_url}/as4"), "cert_pem": c5_cert },
    });
    std::fs::write(dir.join("directory.json"), directory.to_string()).unwrap();
    let mut nodes = vec![
        node(&db_url, &dir, &ap_lb.url(), Quirks::default()),
        node(&db_url, &dir, &ap_lb.url(), Quirks { logs_to_full_disk: true, ..Default::default() }),
    ];
    for n in &mut nodes {
        wait_ready(n).await;
        api_lb.upstreams.lock().unwrap().push(n.api);
        ap_lb.upstreams.lock().unwrap().push(n.ap);
    }
    let ((_, a), _) = env.seller_and_buyer().await;

    // A client submitting 60 invoices, six at a time, through the load balancer; it repeats a request with
    // the same Idempotency-Key when the connection breaks or the answer is 5xx (docs/API.md).
    const N: usize = 60;
    let started = std::time::Instant::now();
    let accepted = AtomicUsize::new(0);
    let next = AtomicUsize::new(0);
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let client = async |_: usize| {
        let mut ids = vec![];
        loop {
            let i = next.fetch_add(1, Ordering::SeqCst);
            if i >= N {
                return ids;
            }
            let (xml, idem) = (invoice(i as u32 + 1), Uuid::new_v4().to_string());
            let mut tries = 0;
            loop {
                tries += 1;
                assert!(tries < 300, "invoice {i} never accepted");
                let r = http
                    .post(format!("{}/v1/documents", api_lb.url()))
                    .bearer_auth(&a)
                    .header("Content-Type", "application/xml")
                    .header("Idempotency-Key", &idem)
                    .body(xml.clone())
                    .send()
                    .await;
                match r {
                    Ok(r) if r.status() == 200 || r.status() == 202 => {
                        let v: serde_json::Value = r.json().await.unwrap();
                        ids.push(v["id"].as_str().unwrap().to_string());
                        accepted.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    Ok(r) if r.status().is_server_error() => {}
                    Ok(r) => panic!("unexpected answer {}: {}", r.status(), r.text().await.unwrap_or_default()),
                    Err(_) => {}
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    let chaos = async {
        while accepted.load(Ordering::SeqCst) < N / 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // SIGKILL: no drain, no lease handed back, requests cut mid-way.
        nodes[0].child.kill().unwrap();
        nodes[0].child.wait().unwrap();
        let lib = std::env::var("CHAOS_FAKETIME_LIB").ok().filter(|p| std::path::Path::new(p).exists());
        let skewed = lib.is_some();
        let mut joined = node(&db_url, &dir, &ap_lb.url(), Quirks { clock_ahead: lib, ..Default::default() });
        wait_ready(&mut joined).await;
        api_lb.upstreams.lock().unwrap().push(joined.api);
        ap_lb.upstreams.lock().unwrap().push(joined.ap);
        (joined, skewed)
    };
    let (results, (joined, skewed)) = tokio::join!(futures_util::future::join_all((0..6).map(client)), chaos);
    let mut ids: Vec<String> = results.into_iter().flatten().collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), N, "every invoice accepted, each once");
    nodes.push(joined);

    let n = N as i64;
    let accepted_all = started.elapsed();
    let until = std::time::Instant::now() + Duration::from_secs(240);
    loop {
        let done = env.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state = 'accepted'").await == n
            && env.count("SELECT count(*) FROM documents WHERE direction = 'inbound' AND fta_state = 'accepted'").await == n
            && env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0;
        if done {
            break;
        }
        assert!(std::time::Instant::now() < until, "the surviving nodes did not finish the work");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!(
        "{N} invoices with a node killed: all accepted after {accepted_all:?}, all sent and FTA-accepted after {:?}, \
         {} jobs taken over from the dead node",
        started.elapsed(),
        env.count("SELECT coalesce(sum(reclaims), 0)::bigint FROM jobs").await
    );
    // Exactly once, whatever ran twice on the wire.
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'outbound'").await, n);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, n);
    assert_eq!(env.count("SELECT count(*) FROM document_events WHERE state = 'sent'").await, n);
    assert_eq!(env.count("SELECT count(*) FROM (SELECT document_id, state FROM document_events WHERE state IN ('sent', 'fta_reported', 'fta_accepted', 'validated', 'received') GROUP BY 1, 2 HAVING count(*) > 1) t").await, 0);
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice-2%'").await,
        n
    );
    let tdds = c5.received.lock().unwrap().iter().filter(|s| s.contains("TaxData")).count();
    assert_eq!(tdds as i64, 2 * n, "corner 5 has each report once");
    assert_eq!(
        env.count("SELECT count(*) FROM jobs WHERE last_error IS NOT NULL AND attempts >= max_attempts").await,
        0
    );
    // A live leader among the survivors.
    assert_eq!(env.count("SELECT count(*) FROM leader_leases WHERE name = 'periodic' AND expires_at > now()").await, 1);
    // The node logging to a full disk kept working.
    assert!(nodes[1].child.try_wait().unwrap().is_none(), "the node with a full log disk is alive");
    assert!(metric(&nodes[1], "asp_jobs_done_total").await > 0.0, "and did work");
    assert!(metric(&nodes[1], "asp_log_lines_dropped_total").await > 0.0, "its lost log lines are counted");
    if skewed {
        // Its clock really runs ahead: our certificate expires two hours sooner by its reckoning.
        let expiry = "asp_certificate_expiry_seconds{certificate=\"ap\"}";
        let (normal, ahead) = (metric(&nodes[1], expiry).await, metric(&nodes[2], expiry).await);
        assert!(normal - ahead > 7000.0, "skewed by two hours: {normal} vs {ahead}");
        assert!(metric(&nodes[2], "asp_jobs_done_total").await > 0.0, "the node two hours ahead did work too");
    } else {
        eprintln!("CHAOS_FAKETIME_LIB not set: the joining node's clock was not skewed");
    }
}
