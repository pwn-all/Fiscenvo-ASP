//! Whole nodes as real processes (`fiscenvo-asp serve`: client API, access point, worker and leader in one
//! process) sharing one database behind load balancers (`common::fault::Proxy` with several upstreams): under
//! a steady load of submissions one node is killed with SIGKILL and a new one joins. Another node writes its
//! logs to a full disk (`/dev/full`) and has no usable temporary directory; with CHAOS_FAKETIME_LIB pointing at
//! libfaketime, the joining node's clock runs two hours ahead (clock skew between replicas). Every invoice is
//! accepted once, sent once, reported once per side; the dead node's jobs and leadership are taken over.
//! And nodes replaced one by one under the same load: from the last release to this build and back, when
//! ASP_OLD_BIN names the release's `fiscenvo-asp` (scripts/upgrade-test.sh), else a rolling restart.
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

struct Node {
    child: Child,
    api: std::net::SocketAddr,
    ap: std::net::SocketAddr,
    ops: String,
    log: std::path::PathBuf,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Quirks {
    /// Another program than this build's.
    bin: Option<String>,
    logs_to_full_disk: bool,
    clock_ahead: Option<String>,
}

/// One node with the test environment's keys (so the test's own helpers can create clients for it).
fn node(db_url: &str, dir: &std::path::Path, ap_lb: &str, q: Quirks) -> Node {
    let (api, ap, ops) = (free_port(), free_port(), free_port());
    let mut c = command(q.bin.as_deref().unwrap_or(BIN), db_url, dir, ap_lb, [api, ap, ops]);
    let log = dir.join(format!("node-{api}.log"));
    if q.logs_to_full_disk {
        // Every log write fails with ENOSPC; temporary files have nowhere to go.
        c.stderr(std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap());
        c.env("TMPDIR", "/nonexistent/asp-tmp");
    } else {
        c.stderr(std::fs::File::create(&log).unwrap());
    }
    if let Some(lib) = q.clock_ahead {
        c.env("LD_PRELOAD", lib).env("FAKETIME", "+2h").env("FAKETIME_DONT_FAKE_MONOTONIC", "1");
    }
    let child = c.stdout(Stdio::null()).arg("serve").spawn().unwrap();
    Node {
        child,
        api: format!("127.0.0.1:{api}").parse().unwrap(),
        ap: format!("127.0.0.1:{ap}").parse().unwrap(),
        ops: format!("http://127.0.0.1:{ops}"),
        log,
    }
}

/// The program `bin` with a node's settings; its listeners on `ports` (client API, access point, operations).
fn command(bin: &str, db_url: &str, dir: &std::path::Path, ap_lb: &str, [api, ap, ops]: [u16; 3]) -> Command {
    let b64 = |b: [u8; 32]| base64::engine::general_purpose::STANDARD.encode(b);
    let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
    let mut c = Command::new(bin);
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
    c
}

async fn wait_ready(n: &mut Node) {
    for _ in 0..600 {
        if let Ok(r) = reqwest::get(format!("{}/readyz", n.ops)).await
            && r.status() == 200
        {
            return;
        }
        if let Some(status) = n.child.try_wait().unwrap() {
            let log = std::fs::read_to_string(&n.log).unwrap_or_default();
            panic!("node exited before it was ready: {status}: {:#?}", log.lines().rev().take(5).collect::<Vec<_>>());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("node never became ready");
}

async fn metric(n: &Node, name: &str) -> f64 {
    let text = reqwest::get(format!("{}/metrics", n.ops)).await.unwrap().text().await.unwrap();
    text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok()).unwrap_or(0.0)
}

/// What the nodes share: their files, the load balancers in front of them, and corner 5.
struct Site {
    dir: std::path::PathBuf,
    api_lb: Proxy,
    ap_lb: Proxy,
    c5: FakePeer,
}

async fn site() -> Site {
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
    Site { dir, api_lb, ap_lb, c5 }
}

impl Site {
    /// Sends the clients' and the access points' connections to `n` from now on.
    fn add(&self, n: &Node) {
        self.api_lb.upstreams.lock().unwrap().push(n.api);
        self.ap_lb.upstreams.lock().unwrap().push(n.ap);
    }

    /// Takes `n` out of service as an orchestrator does: no new connections, then SIGTERM, then its end.
    async fn retire(&self, mut n: Node) {
        self.api_lb.upstreams.lock().unwrap().retain(|a| *a != n.api);
        self.ap_lb.upstreams.lock().unwrap().retain(|a| *a != n.ap);
        assert!(Command::new("kill").arg(n.child.id().to_string()).status().unwrap().success());
        for _ in 0..200 {
            if let Some(status) = n.child.try_wait().unwrap() {
                assert!(status.success(), "the node ended with {status}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the node did not end after SIGTERM");
    }
}

/// Clients submitting the invoices `numbers`, six at a time, through the load balancer; a request is repeated with the same
/// Idempotency-Key when the connection breaks or the answer is 5xx (docs/API.md).
async fn submit_all(api: &str, key: &str, numbers: std::ops::RangeInclusive<usize>, accepted: &AtomicUsize) {
    let (next, last, count) = (AtomicUsize::new(*numbers.start()), *numbers.end(), numbers.clone().count());
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let client = async |_: usize| {
        let mut ids = vec![];
        loop {
            let i = next.fetch_add(1, Ordering::SeqCst);
            if i > last {
                return ids;
            }
            let (xml, idem) = (invoice(i as u32), Uuid::new_v4().to_string());
            let mut tries = 0;
            loop {
                tries += 1;
                assert!(tries < 300, "invoice {i} never accepted");
                let r = http
                    .post(format!("{api}/v1/documents"))
                    .bearer_auth(key)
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
    let mut ids = futures_util::future::join_all((0..6).map(client)).await.concat();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), count, "every invoice accepted, each once");
}

async fn count(db: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(db).await.unwrap()
}

/// Until `n` invoices are sent and reported; then that each was so exactly once, whatever ran twice on the wire.
async fn settled(db: &sqlx::PgPool, n: i64, c5: &FakePeer) {
    let until = std::time::Instant::now() + Duration::from_secs(240);
    loop {
        let done = count(db, "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state IN ('sent', 'delivered') AND fta_state = 'accepted'").await == n
            && count(db, "SELECT count(*) FROM documents WHERE direction = 'inbound' AND fta_state = 'accepted'").await == n
            && count(db, "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0;
        if done {
            break;
        }
        assert!(std::time::Instant::now() < until, "the nodes did not finish the work");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(count(db, "SELECT count(*) FROM documents WHERE direction = 'outbound'").await, n);
    assert_eq!(count(db, "SELECT count(*) FROM documents WHERE direction = 'inbound'").await, n);
    assert_eq!(count(db, "SELECT count(*) FROM document_events WHERE state = 'sent'").await, n);
    // (Corner 5's status messages aside.) Whoever repeats one says so: it has the same MessageId.
    assert_eq!(count(db, "SELECT count(*) FROM as4_received WHERE peer_ap <> 'POP000773'").await, n);
    assert_eq!(count(db, "SELECT count(*) FROM (SELECT document_id, state FROM document_events WHERE state IN ('sent', 'fta_reported', 'fta_accepted', 'validated', 'received') GROUP BY 1, 2 HAVING count(*) > 1) t").await, 0);
    assert_eq!(
        count(db, "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice-2%'").await,
        n
    );
    let tdds = c5.received.lock().unwrap().iter().filter(|s| s.contains("TaxData")).count();
    assert_eq!(tdds as i64, 2 * n, "corner 5 has each report once");
    assert_eq!(
        count(db, "SELECT count(*) FROM jobs WHERE last_error IS NOT NULL AND attempts >= max_attempts").await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_killed_under_load_loses_and_doubles_nothing_while_others_log_to_a_full_disk_or_run_ahead() {
    let schema = "chn_kill";
    // The test's own view of the database (clients, keys, checks) with the nodes' keys.
    let env = need_db!(setup(schema).await);
    let db_url = url_for(schema).unwrap().0;
    let site = site().await;
    let Site { dir, api_lb, ap_lb, .. } = &site;
    let mut nodes = vec![
        node(&db_url, dir, &ap_lb.url(), Quirks::default()),
        node(&db_url, dir, &ap_lb.url(), Quirks { logs_to_full_disk: true, ..Default::default() }),
    ];
    for n in &mut nodes {
        wait_ready(n).await;
        site.add(n);
    }
    let ((_, a), _) = env.seller_and_buyer().await;

    const N: usize = 60;
    let started = std::time::Instant::now();
    let accepted = AtomicUsize::new(0);
    let chaos = async {
        while accepted.load(Ordering::SeqCst) < N / 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // SIGKILL: no drain, no lease handed back, requests cut mid-way.
        nodes[0].child.kill().unwrap();
        nodes[0].child.wait().unwrap();
        let lib = std::env::var("CHAOS_FAKETIME_LIB").ok().filter(|p| std::path::Path::new(p).exists());
        let skewed = lib.is_some();
        let mut joined = node(&db_url, dir, &ap_lb.url(), Quirks { clock_ahead: lib, ..Default::default() });
        wait_ready(&mut joined).await;
        site.add(&joined);
        (joined, skewed)
    };
    let api = api_lb.url();
    let ((), (joined, skewed)) = tokio::join!(submit_all(&api, &a, 1..=N, &accepted), chaos);
    nodes.push(joined);

    let accepted_all = started.elapsed();
    let db = &env.st.db;
    settled(db, N as i64, &site.c5).await;
    eprintln!(
        "{N} invoices with a node killed: all accepted after {accepted_all:?}, all sent and FTA-accepted after {:?}, \
         {} jobs taken over from the dead node",
        started.elapsed(),
        env.count("SELECT coalesce(sum(reclaims), 0)::bigint FROM jobs").await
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

/// An operator's upgrade as docs/DEPLOYMENT.md describes it, and the way back, each under load: the old nodes serve while the
/// new release migrates the database, then one node after the other is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nodes_replaced_one_by_one_under_load_lose_and_double_nothing() {
    let schema = "chn_upgrade";
    let (db_url, _) = need_db!(fresh(schema).await);
    let site = site().await;
    let old = std::env::var("ASP_OLD_BIN").ok().filter(|b| !b.is_empty()).unwrap_or(BIN.into());
    let start =
        |bin: &str| node(&db_url, &site.dir, &site.ap_lb.url(), Quirks { bin: Some(bin.into()), ..Default::default() });
    let run = |bin: &str, args: &[&str]| {
        let out = command(bin, &db_url, &site.dir, &site.ap_lb.url(), [free_port(), free_port(), free_port()])
            .args(args)
            .output();
        let out = out.unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().lines().last().unwrap_or_default().to_string()
    };
    run(&old, &["migrate"]);
    let mut nodes = vec![start(&old), start(&old)];
    for n in &mut nodes {
        wait_ready(n).await;
        site.add(n);
    }
    let api = site.api_lb.url();
    let http = reqwest::Client::new();
    let mut keys = vec![];
    for (client, identifier) in [("Falcon Trading", SELLER), ("Oasis Retail", BUYER)] {
        let id = run(&old, &["client-create", client]);
        let key = run(&old, &["key-create", &id]);
        let body = json!({ "identifier": identifier, "name": client });
        let v = http.post(format!("{api}/v1/participants")).bearer_auth(&key).json(&body).send().await.unwrap();
        let v: serde_json::Value = v.json().await.unwrap();
        run(&old, &["participant-verify", v["id"].as_str().unwrap()]);
        keys.push(key);
    }
    let db = connect(&db_url).await;
    while count(&db, "SELECT count(*) FROM participants WHERE status = 'registered'").await < 2 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    const N: usize = 60;
    let mut submitted = 0;
    // There, and back again: the old release on the new one's database.
    for bin in [BIN, &old] {
        let accepted = AtomicUsize::new(0);
        let replacing = async {
            while accepted.load(Ordering::SeqCst) < 5 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            run(BIN, &["migrate"]);
            for n in std::mem::take(&mut nodes) {
                let mut next = start(bin);
                wait_ready(&mut next).await;
                site.add(&next);
                nodes.push(next);
                site.retire(n).await;
            }
        };
        tokio::join!(submit_all(&api, &keys[0], submitted + 1..=submitted + N, &accepted), replacing);
        submitted += N;
        settled(&db, submitted as i64, &site.c5).await;
    }
    // What either release stored, the other reads.
    let list = http.get(format!("{api}/v1/documents?limit=200")).bearer_auth(&keys[0]).send().await.unwrap();
    let list: serde_json::Value = list.json().await.unwrap();
    assert_eq!(list["items"].as_array().map(Vec::len), Some(submitted));
}
