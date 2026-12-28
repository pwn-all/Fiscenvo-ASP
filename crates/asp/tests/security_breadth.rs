//! Security breadth beyond the original suites: what scaling added (object store, shared queue, leases,
//! PgBouncer, revocation) checked against OWASP API Top 10 (2023) and MITRE ATT&CK, and OWASP ASVS 4.0.3
//! requirements that apply to an API-key service without sessions (V2/V3 authentication and sessions, V6
//! stored cryptography, V7 logging, V13 API, V14 configuration). Test names start with the reference.
//!
//! Needs DATABASE_URL_TEST for the service cases (skipped otherwise); the source scans need nothing.

mod common;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use common::fault::Fault;
use common::*;
use fiscenvo_asp::crypto::Vault;

/// Everything the service logs in this test binary (JSON lines, debug and up).
fn logs() -> Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf: Arc<Mutex<Vec<u8>>> = Default::default();
        let sink = buf.clone();
        let _ = tracing_subscriber::fmt()
            .json()
            .with_env_filter("debug,sqlx=warn,hyper=warn,reqwest=warn")
            .with_writer(move || Sink(sink.clone()))
            .try_init();
        buf
    })
    .clone()
}

struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The Rust sources of the service (not the tests).
fn sources() -> Vec<(String, String)> {
    let dir = format!("{}/src", env!("CARGO_MANIFEST_DIR"));
    let mut out = vec![];
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "rs") {
            out.push((p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap()));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// OWASP API Top 10 and MITRE ATT&CK: what scaling added

/// API8 / T1499: PgBouncer in transaction mode hands each transaction any server connection, so nothing may
/// rely on session state: no LISTEN/NOTIFY, advisory locks, session SET, named PREPARE, temporary tables or
/// cursors held across statements. (The migrator's own lock runs against the database directly.)
#[test]
fn api8_no_session_state_so_pgbouncer_transaction_pooling_stays_correct() {
    let banned = [
        "LISTEN ",
        "NOTIFY ",
        "pg_advisory",
        "SET SESSION",
        "PREPARE ",
        "CREATE TEMP",
        "DECLARE ",
        "WITH HOLD",
        "SET search_path",
        "SET statement_timeout",
    ];
    for (file, mut src) in sources() {
        // The migration lock alone: migrations always reach PostgreSQL itself, never PgBouncer (`asp::migrate_with`).
        if file == "lib.rs" {
            let start = src.find("pub async fn migrate_with(").expect("asp::migrate_with");
            let end = start + src[start..].find("\n}\n").unwrap();
            src.replace_range(start..end, "");
        }
        for b in banned {
            assert!(!src.contains(b), "{file} uses session state ({b:?}): breaks PgBouncer transaction pooling");
        }
    }
}

/// API10 / T1530: an object store (or a proxy in front of it) answering 200 with bytes that do not open is
/// not trusted, and is treated as the outage it most likely is: the document is retried, never sent with the
/// wrong content and never failed for good on the first attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api10_an_object_store_answering_with_wrong_bytes_is_never_trusted_and_is_retried() {
    let Ok(endpoint) = std::env::var("S3_TEST_ENDPOINT") else {
        eprintln!("S3_TEST_ENDPOINT not set, skipping");
        return;
    };
    let store = common::fault::Proxy::to(&endpoint).await;
    let s3 = fiscenvo_asp::config::S3Config {
        endpoint: store.url(),
        region: "me-central-1".into(),
        bucket: "asp-sec-garbage".into(),
        access_key_id: std::env::var("S3_TEST_ACCESS_KEY").unwrap(),
        secret_access_key: std::env::var("S3_TEST_SECRET").unwrap(),
        session_token: None,
        path_style: true,
        prefix: "sec/".into(),
    };
    let env = need_db!(
        setup_with("sec_s3_garbage", |c| c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3)).await
    );
    env.st.blobs.ensure().await.unwrap();
    let ((_, a), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&a, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    // Every GET now gets a well-formed 200 with somebody else's bytes.
    store.set(common::fault::http("200 OK", "application/octet-stream", "\u{1}t1 not our sealed document"));
    let _ = fiscenvo_asp::jobs::run_due(&env.st).await;
    let (done, err): (bool, String) = sqlx::query_as(
        "SELECT done_at IS NOT NULL, coalesce(last_error, '') FROM jobs WHERE kind = 'send' AND ref_id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert!(!done, "retried, not failed: {err}");
    assert_eq!(env.doc(&a, &id).await["state"], "validated");
    // The API does not serve the wrong bytes either.
    let r = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_ne!(r.status(), 200);
    assert!(!r.text().await.unwrap().contains("not our sealed document"));
    store.set(Fault::None);
    env.until("sent once the store answers properly", async || env.doc(&a, &id).await["state"] == "sent").await;
}

/// T1499 (endpoint DoS through a dependency): a receiving access point that hangs ties up only its own
/// transmissions for the HTTP timeout; reports to corner 5 and other work go on in the same worker round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_a_hung_receiver_does_not_hold_up_other_work() {
    let (env, f) = need_db!(setup_faulty("sec_hung_peer", |c| c.http_timeout = Duration::from_secs(2)).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    f.peer.set(Fault::Hang);
    let mut ids = vec![];
    for i in 1..=4 {
        ids.push(env.submit(&a, &invoice(i), None).await.1["id"].as_str().unwrap().to_string());
    }
    let started = std::time::Instant::now();
    let _ = fiscenvo_asp::jobs::run_due(&env.st).await;
    assert!(started.elapsed() < Duration::from_secs(10), "bounded by the timeout: {:?}", started.elapsed());
    for id in &ids {
        let d = env.doc(&a, id).await;
        assert_eq!(d["state"], "validated", "{d}");
        assert_ne!(d["fta_state"], "pending", "the report went to corner 5 meanwhile: {d}");
    }
}

/// T1499 / alerting: a backlog with no worker running shows in the queue gauges autoscaling and alerts read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1499_a_backlog_shows_in_the_queue_gauges_and_drains() {
    let env = need_db!(setup("sec_backlog").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    for i in 1..=5 {
        env.submit(&a, &invoice(i), None).await;
    }
    sqlx::query("UPDATE jobs SET run_at = now() - interval '10 minutes'").execute(&env.st.db).await.unwrap();
    let q = fiscenvo_asp::metrics::queue(
        &env.st.db,
        env.st.cfg.cluster.fta_reporting_deadline,
        env.st.cfg.cluster.mls_deadline,
    )
    .await
    .unwrap();
    assert!(q.ready >= 10, "send and report jobs waiting: {}", q.ready);
    assert!(q.oldest_ready_secs > 500.0, "the alert on asp_jobs_oldest_ready_seconds > 300 fires");
    let text = env.st.metrics.render("worker", Some(q));
    assert!(text.contains("asp_jobs_ready ") && text.contains("asp_jobs_oldest_ready_seconds "));
    // Work that only waits, for a partner that is no longer configured or an authority that says "not yet", is not ready; its
    // age shows all the same.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour', created_at = now() - interval '2 days'")
        .execute(&env.st.db)
        .await
        .unwrap();
    let q = fiscenvo_asp::metrics::queue(&env.st.db, Duration::ZERO, Duration::ZERO).await.unwrap();
    assert_eq!((q.ready, q.oldest_ready_secs, q.oldest_document_secs > 86400.0), (0, 0.0, true));
    env.until("drained", async || {
        env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0
    })
    .await;
    let q = fiscenvo_asp::metrics::queue(
        &env.st.db,
        env.st.cfg.cluster.fta_reporting_deadline,
        env.st.cfg.cluster.mls_deadline,
    )
    .await
    .unwrap();
    assert_eq!((q.dead_7d, q.oldest_ready_secs < 60.0, q.oldest_document_secs), (0, true, 0.0));
}

/// A status message (MLS) is tried until it arrives: again after three minutes at the earliest, and longer than a
/// document. The log says of each attempt what both operators need to find it, also of one that is refused for good,
/// and after a day an alert and the log say that they have to talk (Service Provider Operational Guideline on MLS
/// 1.0.0, 5.5 and 8).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_is_tried_until_it_arrives_and_its_operator_hears_when_that_takes_a_day() {
    let logs = logs();
    let (env, f) = need_db!(setup_faulty("sec_mls_down", |c| c.fta_reporting = false).await);
    let (_, (_, key)) = env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, &uuid::Uuid::new_v4().to_string());
    let (code, answer) = env.as4_send(&env.c5.creds, &h, &invoice(1), &new_message_id()).await;
    assert!(code == 200 && answer.contains("Receipt"), "{answer}");
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM documents").fetch_one(&f.direct).await.unwrap();
    env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
    // Its sender's access point is down.
    f.c5.set(Fault::Down);
    let older = "UPDATE jobs SET attempts = 40, created_at = created_at - interval '1 day',
                        first_attempt_at = first_attempt_at - interval '1 day'";
    for (before, attempts, minutes) in [("SELECT 1", 1, 3.0), ("SELECT 1", 2, 6.0), (older, 41, 360.0)] {
        sqlx::query(before).execute(&f.direct).await.unwrap();
        sqlx::query("UPDATE jobs SET run_at = now()").execute(&f.direct).await.unwrap();
        fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
        let job = "SELECT attempts, (extract(epoch FROM run_at - now()) / 60)::float8,
                          (extract(epoch FROM wake_from - now()) / 60)::float8 FROM jobs WHERE done_at IS NULL";
        let (made, next, woken): (i32, f64, f64) = sqlx::query_as(job).fetch_one(&f.direct).await.unwrap();
        assert!(made == attempts && next > minutes - 0.2, "attempt {made}, the next one in {next} minutes");
        // Nor sooner when that access point answers something else (`jobs::answers`).
        assert!(woken > 2.8, "in {woken} minutes at the earliest");
    }
    let q = fiscenvo_asp::metrics::queue(&f.direct, Duration::ZERO, Duration::ZERO).await.unwrap();
    let (mls, documents) = (q.oldest_mls_secs, q.oldest_document_secs);
    assert!(mls > 86400.0 && documents == 0.0, "the alert on asp_mls_oldest_open_seconds fires, and no other");
    // It is back, and refuses the message.
    f.c5.set(Fault::None);
    env.c5.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    sqlx::query("UPDATE jobs SET run_at = now()").execute(&f.direct).await.unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let mls: String = sqlx::query_scalar("SELECT mls_instance_id FROM documents").fetch_one(&f.direct).await.unwrap();
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    let records: Vec<serde_json::Value> =
        (text.lines().filter(|l| l.contains(&h.instance_id) && l.contains("not delivered")))
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["fields"].clone())
            .collect();
    let expected = [
        (1, 0, "AS4 POST", "not delivered yet"),
        (2, 0, "AS4 POST", "not delivered yet"),
        (41, 1, "AS4 POST", "not delivered for more than a day"),
        (42, 1, "refused the message", "not delivered, and not tried again"),
    ];
    assert_eq!(records.len(), expected.len(), "{records:#?}");
    for (r, (attempts, days, why, message)) in records.iter().zip(expected) {
        let said = [&r["document_instance"], &r["message_instance"], &r["access_point"]];
        assert_eq!(said, [h.instance_id.as_str(), &mls, "POP000773"], "{r}");
        let has = |name: &str, text: &str| r[name].as_str().is_some_and(|v| v.contains(text));
        assert!(r["attempts"] == attempts && has("error", why) && has("message", message), "{r}");
        let at = |name: &str| {
            use time::format_description::well_known::Rfc3339;
            time::OffsetDateTime::parse(r[name].as_str().unwrap(), &Rfc3339).unwrap()
        };
        assert_eq!((at("last_attempt") - at("first_attempt")).whole_days(), days, "{r}");
    }
    // Its operators have talked.
    env.c5.refuse.store(false, std::sync::atomic::Ordering::Relaxed);
    fiscenvo_asp::cli::command(&env.st, "document-retry", &[id.to_string()]).await.unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE mls_sent_at IS NOT NULL").await, 1);
}

// ---------------------------------------------------------------------------------------------------------------
// OWASP ASVS 4.0.3

/// V2.1 / V3.1 / V13.1: the API key is accepted in the Authorization header only: never from the query string
/// (it would end up in access logs and Referer headers), a cookie or HTTP Basic.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asvs_v2_api_keys_only_in_the_authorization_header() {
    let env = need_db!(setup("sec_key_places").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let url = format!("{}/v1/me", env.api);
    assert_eq!(env.http.get(&url).bearer_auth(&a).send().await.unwrap().status(), 200, "the documented way works");
    use base64::Engine;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{a}:"));
    for r in [
        env.http.get(format!("{url}?api_key={a}")),
        env.http.get(format!("{url}?access_token={a}")),
        env.http.get(&url).header("Cookie", format!("session={a}; api_key={a}")),
        env.http.get(&url).header("Authorization", format!("Basic {basic}")),
        env.http.get(&url).header("Authorization", a.clone()),
        env.http.get(&url).header("X-API-Key", a.clone()),
        env.http.get(&url).header("Authorization", format!("bearer {a}")),
    ] {
        assert_eq!(r.send().await.unwrap().status(), 401);
    }
}

/// V3.1-V3.4: no sessions: no answer ever sets a cookie.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asvs_v3_no_answer_sets_a_cookie() {
    let env = need_db!(setup("sec_cookies").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&a, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap();
    for (key, path) in [
        (Some(&a), "/v1/me".to_string()),
        (Some(&a), format!("/v1/documents/{id}")),
        (Some(&a), "/v1/documents".into()),
        (None, "/v1/me".into()),
        (Some(&a), "/v1/nothing".into()),
        (None, "/healthz".into()),
    ] {
        let mut r = env.http.get(format!("{}{path}", env.api));
        if let Some(k) = key {
            r = r.bearer_auth(k);
        }
        let res = r.send().await.unwrap();
        assert!(res.headers().get("set-cookie").is_none(), "{path}");
    }
}

/// V6.2 / V6.4: archive keys rotate: documents sealed under the previous key still open once a new key is
/// first in ARCHIVE_KEYS, new data is sealed under the new key, and a value sealed under a key that was
/// removed does not open.
#[test]
fn asvs_v6_archive_keys_rotate_without_losing_old_documents() {
    let old = Vault::new(vec![("k1".into(), [1u8; 32])]);
    let sealed_old = old.seal("doc:1:payload", b"<Invoice/>");
    let rotated = Vault::new(vec![("k2".into(), [2u8; 32]), ("k1".into(), [1u8; 32])]);
    assert_eq!(rotated.current_key_id(), "k2");
    assert_eq!(rotated.open("doc:1:payload", &sealed_old).unwrap(), b"<Invoice/>");
    let sealed_new = rotated.seal("doc:2:payload", b"<Invoice/>");
    assert_eq!(&sealed_new[1..3], b"k2", "new data under the new key");
    let retired = Vault::new(vec![("k2".into(), [2u8; 32])]);
    assert!(retired.open("doc:1:payload", &sealed_old).is_err(), "a removed key opens nothing");
    assert!(retired.open("doc:2:payload", &sealed_new).is_ok());
}

/// V7.1 / V7.2.1: authentication failures are logged (with the public key id, to find the caller), never with
/// the secret; the answer itself says nothing more than 401.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asvs_v7_authentication_failures_are_logged_without_the_secret() {
    let logs = logs();
    let env = need_db!(setup("sec_auth_log").await);
    let ((client, a), _) = env.seller_and_buyer().await;
    let key_id = a.split('_').nth(1).unwrap().to_string();
    let wrong = format!("fasp_{key_id}_{}", "A".repeat(43));
    assert_eq!(env.call(&wrong, reqwest::Method::GET, "/v1/me", None).await.0, 401);
    sqlx::query("UPDATE clients SET disabled = true WHERE id = $1").bind(client).execute(&env.st.db).await.unwrap();
    assert_eq!(env.call(&a, reqwest::Method::GET, "/v1/me", None).await.0, 401);
    assert_eq!(env.call("not-a-key", reqwest::Method::GET, "/v1/me", None).await.0, 401);
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("authentication failed")).collect();
    assert!(lines.len() >= 3, "every refusal is logged: {lines:?}");
    assert!(lines.iter().any(|l| l.contains(&key_id)), "with the key id");
    let secret = a.rsplit('_').next().unwrap();
    assert!(!text.contains(secret) && !text.contains(&"A".repeat(43)), "never with a secret");
}

/// V13.1.3 / V14.5: only the documented methods; no CORS preflight answers, no TRACE.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asvs_v13_only_documented_methods_are_served() {
    let env = need_db!(setup("sec_methods").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    for (m, path) in [
        ("TRACE", "/v1/me"),
        ("OPTIONS", "/v1/documents"),
        ("PUT", "/v1/documents"),
        ("DELETE", "/v1/documents"),
        ("PATCH", "/v1/me"),
    ] {
        let res = env
            .http
            .request(reqwest::Method::from_bytes(m.as_bytes()).unwrap(), format!("{}{path}", env.api))
            .bearer_auth(&a)
            .header("Origin", "https://evil.example")
            .header("Access-Control-Request-Method", "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 405, "{m} {path}");
        assert!(res.headers().get("access-control-allow-origin").is_none());
    }
}

/// V14.2: the dependency audit configuration exists and is the one CI runs (cargo audit, cargo deny).
#[test]
fn asvs_v14_dependencies_are_audited() {
    let root = format!("{}/../..", env!("CARGO_MANIFEST_DIR"));
    let deny = std::fs::read_to_string(format!("{root}/deny.toml")).expect("deny.toml");
    for section in ["[advisories]", "[licenses]", "[bans]", "[sources]"] {
        assert!(deny.contains(section), "deny.toml has {section}");
    }
    let ci = std::fs::read_to_string(format!("{root}/.github/workflows/ci.yml")).expect("a CI workflow");
    for step in ["cargo audit", "cargo deny", "clippy", "scripts/test.sh", "scripts/fuzz.sh short"] {
        assert!(ci.contains(step), "CI runs {step}");
    }
}

/// The alerting rules (deploy/prometheus/alerts.yml) read only metrics the services export, so an alert can
/// never be silently dead because a metric was renamed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_metric_an_alert_reads_is_exported() {
    let (smp_cert, smp_key) = peppol::testpki::self_signed("PAE000009");
    let env = need_db!(
        setup_with("sec_alerts", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
        })
        .await
    );
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(env.st.clone()));
    let exported = reqwest::get(format!("{ops}/metrics")).await.unwrap().text().await.unwrap();
    let rules =
        std::fs::read_to_string(format!("{}/../../deploy/prometheus/alerts.yml", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut names: Vec<&str> = rules
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| w.starts_with("asp_") && w.len() > 4)
        .collect();
    names.sort();
    names.dedup();
    assert!(names.len() >= 10, "{names:?}");
    assert!(exported.contains("asp_certificate_expiry_seconds{certificate=\"smp\"}"), "both certificates");
    for n in names {
        assert!(exported.contains(&format!("\n{n} ")) || exported.contains(&format!("\n{n}{{")), "{n} is not exported");
    }
}
