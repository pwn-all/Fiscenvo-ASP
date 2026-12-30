//! Integrity under faults: a lost COMMIT answer (the server committed, the service heard an error), a worker
//! that stalls or dies between steps, a lease taken over, a database error in the middle of a step. Each test
//! injects its fault with `common::fault` (a proxy in front of PostgreSQL, the object store, a receiving access
//! point) or a failing trigger, and checks that no document, report, MLS or webhook is lost or recorded twice.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); the object store cases also S3_TEST_ENDPOINT,
//! S3_TEST_ACCESS_KEY, S3_TEST_SECRET (MinIO). Skipped otherwise.

mod common;

use std::time::Duration;

use common::fault::Fault;
use common::*;
use fiscenvo_asp::{AppState, jobs};
use peppol::mls::Code;
use serde_json::Value;
use uuid::Uuid;

fn quick(c: &mut fiscenvo_asp::config::Config) {
    c.http_timeout = Duration::from_secs(2);
}

async fn count(db: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(db).await.unwrap()
}

/// Another replica of the service on fresh connections through the database proxy: its statements' text goes over
/// the wire again (a connection prepares each statement once), so a fault can wait for a given statement.
async fn fresh_replica(env: &Env, schema: &str, f: &Faults) -> AppState {
    AppState::with_pool((*env.st.cfg).clone(), pool_through(schema, &f.db, &env.st.cfg.cluster).await).unwrap()
}

/// A test environment whose documents go to MinIO (bucket created as `migrate` would); None without
/// S3_TEST_ENDPOINT.
async fn env_s3(schema: &str) -> Option<(Env, Faults)> {
    let endpoint = std::env::var("S3_TEST_ENDPOINT").ok()?;
    let cfg = fiscenvo_asp::config::S3Config {
        endpoint,
        region: "me-central-1".into(),
        bucket: format!("asp-{}", schema.replace('_', "-")),
        access_key_id: std::env::var("S3_TEST_ACCESS_KEY").ok()?,
        secret_access_key: std::env::var("S3_TEST_SECRET").ok()?,
        session_token: None,
        path_style: true,
        prefix: "integrity/".into(),
    };
    let (env, f) = setup_faulty(schema, move |c| {
        quick(c);
        c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(cfg);
    })
    .await?;
    env.st.blobs.ensure().await.unwrap();
    Some((env, f))
}

/// A document column as stored (a sealed value or a pointer to its object).
async fn column(db: &sqlx::PgPool, id: Uuid, col: &str) -> Option<Vec<u8>> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {col} FROM documents WHERE id = $1")))
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The stored value behind a document column opens (its object is still there).
async fn readable(env: &Env, db: &sqlx::PgPool, id: Uuid, col: &str) -> Result<Vec<u8>, String> {
    let c = column(db, id, col).await.ok_or(format!("{col} is empty"))?;
    env.st.blobs.get(&env.st.vault, &format!("doc:{id}:{col}"), &c).await.map_err(|e| e.to_string())
}

async fn submitted(env: &Env, key: &str, n: u32) -> Uuid {
    let (code, v) = env.submit(key, &invoice(n), None).await;
    assert_eq!(code, 202, "{v}");
    Uuid::parse_str(v["id"].as_str().unwrap()).unwrap()
}

/// Only the jobs of `kind` are due now; the others wait an hour.
async fn only_due(db: &sqlx::PgPool, kind: &str) {
    sqlx::query("UPDATE jobs SET run_at = CASE WHEN kind = $1 THEN now() ELSE now() + interval '1 hour' END WHERE done_at IS NULL")
        .bind(kind)
        .execute(db)
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------------------------------------------
// A job's effects and its completion

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_commit_answer_on_the_last_send_attempt_leaves_the_document_sent() {
    let (env, f) = need_db!(setup_faulty("in_last_send", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &a, 1).await;
    only_due(&f.direct, "send").await;
    sqlx::query("UPDATE jobs SET max_attempts = 1 WHERE kind = 'send'").execute(&f.direct).await.unwrap();
    let worker = fresh_replica(&env, "in_last_send", &f).await;
    f.db.set(Fault::LoseCommitAfter(b"UPDATE documents SET as4_message_id".to_vec()));
    let _ = jobs::run_due(&worker).await;
    assert_eq!(f.db.fault(), Fault::None, "the answer to the COMMIT that recorded the receipt was lost");
    // The receipt is recorded and the job with it: the worker's error is not a failed last attempt.
    let (state, receipt): (String, bool) =
        sqlx::query_as("SELECT state, receipt IS NOT NULL FROM documents WHERE id = $1")
            .bind(id)
            .fetch_one(&f.direct)
            .await
            .unwrap();
    assert_eq!((state.as_str(), receipt), ("sent", true));
    let (done, err): (bool, Option<String>) =
        sqlx::query_as("SELECT done_at IS NOT NULL, last_error FROM jobs WHERE kind = 'send' AND ref_id = $1")
            .bind(id)
            .fetch_one(&f.direct)
            .await
            .unwrap();
    assert!(done && err.is_none(), "done, no dead letter: {err:?}");
    let sent = format!("SELECT count(*) FROM document_events WHERE document_id = '{id}' AND state = 'sent'");
    assert_eq!(count(&f.direct, &sent).await, 1);
    // Nothing left to run for it: no repeat, no give-up later.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 minute' WHERE kind = 'send'")
        .execute(&f.direct)
        .await
        .unwrap();
    let _ = jobs::run_due(&env.st).await;
    assert_eq!(env.doc(&a, &id.to_string()).await["state"], "sent");
    assert_eq!(count(&f.direct, &sent).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_commit_answer_after_an_mls_was_recorded_sends_and_counts_it_once() {
    let (env, f) = need_db!(setup_faulty("in_mls_once", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    submitted(&env, &a, 1).await;
    env.until("the buyer has the invoice", async || {
        count(&f.direct, "SELECT count(*) FROM documents WHERE direction = 'inbound'").await == 1
            && count(&f.direct, "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await
                == 0
    })
    .await;
    only_due(&f.direct, "mls").await;
    let worker = fresh_replica(&env, "in_mls_once", &f).await;
    // The statement that records an outgoing transmission (our access point records the incoming MLS too).
    f.db.set(Fault::LoseCommitAfter(b"VALUES ('tx'".to_vec()));
    let _ = jobs::run_due(&worker).await;
    assert_eq!(f.db.fault(), Fault::None, "the answer to the COMMIT that recorded the MLS was lost");
    for _ in 0..3 {
        only_due(&f.direct, "mls").await;
        let _ = jobs::run_due(&env.st).await;
    }
    let mls = "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%ApplicationResponse%'";
    assert_eq!(count(&f.direct, mls).await, 1, "one MLS on the wire, counted once in the Peppol statistics");
    assert_eq!(
        count(&f.direct, "SELECT count(*) FROM jobs WHERE kind = 'mls' AND (done_at IS NULL OR attempts > 1)").await,
        0
    );
    let notes = "SELECT count(*) FROM documents d JOIN document_events e ON e.document_id = d.id WHERE d.direction = 'inbound' AND e.state = 'note'";
    assert_eq!(count(&f.direct, notes).await, 1, "one 'MLS sent' event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_mls_sent_again_after_its_receipt_was_lost_is_the_same_message() {
    let env = need_db!(setup_with("in_mls_same", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    submitted(&env, &a, 1).await;
    env.until("the buyer has the invoice", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await == 1
            && env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0
    })
    .await;
    // The MLS goes to the sender's access point (ours, here) through a link that loses the first answer.
    let link = common::fault::Proxy::to(&env.as4).await;
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    let entry = serde_json::json!({ "url": format!("{}/as4", link.url()), "cert_pem": env.ap_cert_pem });
    std::fs::write(&dir, serde_json::json!({ "0242:000001": entry }).to_string()).unwrap();
    let mut cfg = (*env.st.cfg).clone();
    cfg.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
    let worker = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    only_due(&env.st.db, "mls").await;
    link.set(Fault::Truncate(0));
    let _ = jobs::run_due(&worker).await;
    let received = "SELECT count(*) FROM transmissions WHERE direction = 'rx' AND other_ap = 'POP000001' AND doctype LIKE '%ApplicationResponse%'";
    assert_eq!(env.count(received).await, 1, "the receiver has the MLS; its receipt was lost");
    // The retry comes later (the MLS's time is to the second): the receiver must see the same message again.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    link.set(Fault::None);
    only_due(&env.st.db, "mls").await;
    let _ = jobs::run_due(&worker).await;
    let (done, err): (bool, Option<String>) =
        sqlx::query_as("SELECT done_at IS NOT NULL, last_error FROM jobs WHERE kind = 'mls'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(done && err.is_none(), "sent, not refused as another message under the same MessageId: {err:?}");
    assert_eq!(env.count(received).await, 1, "one MLS at the receiver");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_given_up_by_another_worker_gets_its_final_state_with_its_end_or_not_at_all() {
    let env = need_db!(setup("in_abandoned").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &a, 1).await;
    // The worker of the report's last attempt died; the database fails while another worker gives it up.
    sqlx::query("UPDATE jobs SET attempts = max_attempts, locked_until = now() - interval '1 minute' WHERE kind = 'report' AND ref_id = $1")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("CREATE FUNCTION refuse() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'simulated outage'; END $$ LANGUAGE plpgsql")
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse BEFORE INSERT ON document_events FOR EACH ROW EXECUTE FUNCTION refuse()")
        .execute(&env.st.db)
        .await
        .unwrap();
    assert!(jobs::run_due(&env.st).await.is_err());
    let open = format!("SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{id}' AND done_at IS NULL");
    assert_eq!(env.count(&open).await, 1, "the job is not ended without its final state");
    sqlx::query("DROP TRIGGER refuse ON document_events").execute(&env.st.db).await.unwrap();
    let _ = jobs::run_due(&env.st).await;
    assert_eq!(env.count(&open).await, 0);
    assert_eq!(env.doc(&a, &id.to_string()).await["fta_state"], "failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_registered_while_the_database_goes_away_is_told_to_its_partner_once() {
    let (env, f) = need_db!(setup_faulty("in_smp_event", quick).await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    env.pcall(&pkey, reqwest::Method::PUT, "/v1/partner/webhook", serde_json::json!({ "url": env.hook_url })).await;
    let (code, c) = env
        .pcall(
            &pkey,
            reqwest::Method::POST,
            "/v1/partner/clients",
            serde_json::json!({ "name": "Falcon", "sandbox": false }),
        )
        .await;
    assert_eq!(code, 201, "{c}");
    let client = c["id"].as_str().unwrap();
    let (code, p) = env
        .pcall(
            &pkey,
            reqwest::Method::POST,
            &format!("/v1/partner/clients/{client}/participants"),
            serde_json::json!({ "identifier": SELLER, "name": "Falcon" }),
        )
        .await;
    assert_eq!(code, 201, "{p}");
    let participant = p["id"].as_str().unwrap().to_string();
    fiscenvo_asp::cli::command(&env.st, "participant-verify", std::slice::from_ref(&participant)).await.unwrap();
    only_due(&f.direct, "smp_register").await;
    // The SML has the participant; the database goes away while the outcome is being recorded.
    let worker = fresh_replica(&env, "in_smp_event", &f).await;
    f.db.set(Fault::StallAt(b"participant.registered".to_vec()));
    let run = tokio::spawn(async move { jobs::run_due(&worker).await });
    f.db.stalled().await;
    f.db.set(Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("the worker gives up on the database");
    f.db.set(Fault::None);
    // The job is taken over (its worker died, as far as the queue knows): registered, and the partner told once.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    let told = "SELECT count(*) FROM webhook_events WHERE event = 'participant.registered'";
    let status = format!("SELECT status FROM participants WHERE id = '{participant}'");
    env.until("registered", async || {
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(status.clone())).fetch_one(&f.direct).await.unwrap()
            == "registered"
            && count(&f.direct, "SELECT count(*) FROM jobs WHERE kind = 'smp_register' AND done_at IS NULL").await == 0
    })
    .await;
    assert_eq!(count(&f.direct, told).await, 1, "participant.registered queued for the partner exactly once");
}

// ---------------------------------------------------------------------------------------------------------------
// Objects in the store after a lost COMMIT answer

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_commit_answer_never_deletes_the_stored_document_or_its_evidence() {
    let Some((env, f)) = env_s3("in_s3_commit").await else {
        eprintln!("S3_TEST_ENDPOINT not set, skipping");
        return;
    };
    let ((ca, a), _) = env.seller_and_buyer().await;
    let lose = async |pattern: &[u8], run: &dyn Fn(AppState) -> futures_util::future::BoxFuture<'static, ()>| {
        let replica = fresh_replica(&env, "in_s3_commit", &f).await;
        f.db.set(Fault::LoseCommitAfter(pattern.to_vec()));
        run(replica).await;
        assert_eq!(f.db.fault(), Fault::None, "the COMMIT answer after {} was lost", String::from_utf8_lossy(pattern));
    };
    // A submission: the client sees an error, the document is stored all the same.
    let xml = invoice(1);
    let (x2, idem) = (xml.clone(), "lost-commit-1".to_string());
    lose(b"INSERT INTO documents", &move |r| {
        let (x, k) = (x2.clone(), idem.clone());
        Box::pin(async move {
            assert!(fiscenvo_asp::pipeline::submit(&r, ca, false, &x, Some(&k), &Default::default()).await.is_err());
        })
    })
    .await;
    let out: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE idempotency_key = 'lost-commit-1'")
        .fetch_one(&f.direct)
        .await
        .unwrap();
    readable(&env, &f.direct, out, "payload").await.expect("the submitted document's object is kept");
    let (code, v) = env.submit(&a, &xml, Some("lost-commit-1")).await;
    assert_eq!((code, v["id"].as_str()), (200, Some(out.to_string().as_str())), "the client's retry finds it");
    // An inbound document: the sender gets a 503, the document is stored all the same, its retry a receipt.
    let peer = peppol::testpki::self_signed_credentials("POP000222");
    let h = invoice_header("0235:1009999999", BUYER, &Uuid::new_v4().to_string());
    let payload = invoice(2).replace(SELLER, "0235:1009999999");
    let mid = new_message_id();
    // The document as the access point hands it on: taken out of the SBD the sender wraps it in (the duplicate
    // digest covers it, so the sender's retry must find the same).
    let carried = peppol::sbdh::parse(&peppol::sbdh::wrap(&h, &payload)).unwrap().1;
    let (h2, p2, m2) = (h.clone(), carried, mid.clone());
    lose(b"INSERT INTO documents", &move |r| {
        let (h, p, m) = (h2.clone(), p2.clone(), m2.clone());
        Box::pin(async move {
            let refs = fiscenvo_asp::pipeline::envelope_digest(&h, &p);
            let msg = fiscenvo_asp::pipeline::As4Message {
                message_id: &m,
                peer: "POP000222",
                refs_sha256: &refs,
                sent: None,
                bytes: p.len(),
            };
            assert!(fiscenvo_asp::pipeline::receive(&r, &h, &p, &msg).await.is_err());
        })
    })
    .await;
    let inbound: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE sbdh_instance_id = $1")
        .bind(&h.instance_id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    readable(&env, &f.direct, inbound, "payload").await.expect("the received document's object is kept");
    let (code, answer) = env.as4_send(&peer, &h, &payload, &mid).await;
    assert!(code == 200 && answer.contains("Receipt"), "{code} {answer}");
    // The receiving access point's receipt and corner 5's receipt, recorded with their answers lost.
    for (kind, pattern, col) in [
        ("send", &b"UPDATE documents SET as4_message_id"[..], "receipt"),
        ("report", &b"UPDATE documents SET tdd_receipt"[..], "tdd_receipt"),
    ] {
        only_due(&f.direct, kind).await;
        sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE ref_id <> $1 AND done_at IS NULL")
            .bind(out)
            .execute(&f.direct)
            .await
            .unwrap();
        lose(pattern, &|r| {
            Box::pin(async move {
                let _ = jobs::run_due(&r).await;
            })
        })
        .await;
        readable(&env, &f.direct, out, col).await.unwrap_or_else(|e| panic!("{col} kept: {e}"));
    }
    // Everything else goes through, and every stored object is still there.
    env.until("both invoices handled", async || {
        count(&f.direct, "SELECT count(*) FROM jobs WHERE kind IN ('send', 'report') AND done_at IS NULL").await == 0
    })
    .await;
    let v = env.doc(&a, &out.to_string()).await;
    assert_eq!((v["state"].as_str(), v["fta_state"].as_str()), (Some("sent"), Some("accepted")), "{v}");
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM documents").fetch_all(&f.direct).await.unwrap();
    for id in ids {
        readable(&env, &f.direct, id, "payload").await.unwrap_or_else(|e| panic!("{id}: {e}"));
    }
}

/// Evidence and the archive read a large report after the row that has its receipt, and the operator may have had
/// another one sent in between: what they hand out together belongs together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receipt_is_handed_out_with_the_report_that_it_is_for() {
    let (env, f) = need_db!(setup_faulty("in_pairs", quick).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let verdict = |code| *env.c5.verdict.lock().unwrap() = Some(code);
    let until = async |what: &str, holds: &str| {
        let sql = format!("SELECT count(*) FROM documents WHERE direction = 'outbound' AND {holds}");
        env.until(what, async || count(&f.direct, &sql).await == 1).await;
    };
    // The answer to a request that has read the row, and reads the reports only once there is another one.
    let overtaken = async |path: &str, id: &str, end: &str| -> Value {
        let (l, api) = bind().await;
        serve(l, fiscenvo_asp::api_app(fresh_replica(&env, "in_pairs", &f).await));
        f.db.set(Fault::StallAt(b"SELECT attempt_no, kind, transmission_key".to_vec()));
        let read = tokio::spawn(env.http.get(format!("{api}{path}")).bearer_auth(&key).send());
        f.db.stalled().await;
        // (A report says when it was made, to the second: the next one is not the same.)
        tokio::time::sleep(Duration::from_secs(1)).await;
        verdict(Code::Accepted);
        fiscenvo_asp::cli::command(&env.st, "document-retry", &[id.to_string()]).await.unwrap();
        until("another one", &format!("fta_state = '{end}'")).await;
        f.db.set(Fault::None);
        serde_json::from_str(&read.await.unwrap().unwrap().text().await.unwrap()).unwrap()
    };
    let belong_together = |answer: &Value, receipt: &str, report: &str| {
        let attempts = answer["tdd_attempts"].as_array().unwrap();
        let of = attempts.iter().position(|a| a["receipt_base64"] == answer[receipt]).unwrap();
        assert!(attempts.get(of + 1).is_some_and(|a| a["xml_base64"] != attempts[of]["xml_base64"]), "no other one");
        assert!(answer[report] == attempts[of]["xml_base64"], "{receipt} is not for {report}");
    };
    verdict(Code::Rejected);
    let (code, d) = env.submit(&key, &large_invoice(1, 100 << 10), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    until("a report refused", "state = 'sent' AND fta_state = 'rejected' AND tdd_receipt IS NOT NULL").await;
    let line = overtaken(&format!("/v1/archive/export?{}", around_now()), id, "accepted").await;
    belong_together(&line, "tdd_receipt_base64", "tdd_base64");
    // The same with a withdrawal: the buyer refuses the invoice.
    until("its correction taken", "tdd_receipt IS NOT NULL").await;
    verdict(Code::Rejected);
    let sbdh: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let (h, refusal) = mls_message("000001", &sbdh, Code::Rejected);
    assert_eq!(env.as4_send(env.st.ap.as_deref().unwrap(), &h, &refusal, &new_message_id()).await.0, 200);
    until("a withdrawal refused", "tdd_withdraw_mls_rejected AND tdd_withdraw_receipt IS NOT NULL").await;
    let evidence = overtaken(&format!("/v1/documents/{id}/evidence?part=all"), id, "withdrawn").await;
    belong_together(&evidence, "tdd_withdraw_receipt_base64", "tdd_withdraw_base64");
}

// ---------------------------------------------------------------------------------------------------------------
// Workers that lost their lease

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_lost_its_lease_never_overwrites_where_the_document_went() {
    let env = need_db!(
        setup_with("in_peer_ap", |c| {
            quick(c);
            c.fta_reporting = false;
            c.cluster.job_lease = Duration::from_secs(2);
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &a, 1).await;
    // Worker A still sees the buyer at its old access point (POP000009, before the buyer moved); it reaches the
    // database through a link that will stall.
    let (old_pem, old_key) = peppol::testpki::self_signed("POP000009");
    let old_ap =
        fiscenvo_asp::fake_peer::FakePeer::new(peppol::cert::Credentials::from_pem(&old_pem, &old_key).unwrap(), None);
    let (l, old_url) = bind().await;
    serve(l, old_ap.clone().router());
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    std::fs::write(
        &dir,
        serde_json::json!({ BUYER: { "url": format!("{old_url}/as4"), "cert_pem": old_pem } }).to_string(),
    )
    .unwrap();
    let mut cfg = (*env.st.cfg).clone();
    cfg.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
    let link = common::fault::Proxy::start(vec![db_addr()]).await;
    let a_st = AppState::with_pool(cfg, pool_through("in_peer_ap", &link, &env.st.cfg.cluster).await).unwrap();
    // A stalls (a pause, a partition) as it records where it is sending, and stops renewing its lease.
    link.set(Fault::StallAt(b"SET peer_ap".to_vec()));
    let a_worker = tokio::spawn({
        let st = a_st.clone();
        async move { jobs::run_due(&st).await }
    });
    link.stalled().await;
    link.set(Fault::Hang);
    // Worker B, meanwhile, sends the invoice to where the buyer is now and records the receipt (if it can take
    // the job over).
    tokio::time::sleep(Duration::from_secs(3)).await;
    for _ in 0..3 {
        let _ = jobs::run_due(&env.st).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // A wakes up.
    link.set(Fault::None);
    let _ = tokio::time::timeout(Duration::from_secs(30), a_worker).await.expect("worker A finishes");
    env.until("sent", async || env.doc(&a, &id.to_string()).await["state"] == "sent").await;
    let (peer_ap, receipt_from): (Option<String>, String) = sqlx::query_as(
        "SELECT d.peer_ap, t.other_ap FROM documents d, transmissions t
         WHERE d.id = $1 AND t.direction = 'tx' AND t.doctype LIKE '%Invoice-2%'",
    )
    .bind(id)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert_eq!(
        peer_ap.as_deref(),
        Some(receipt_from.as_str()),
        "the access point that has the invoice is the one its MLS may come from"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// After the attempts ran out

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_whose_attempts_ran_out_is_sent_and_reported_once_the_operator_retries_it() {
    let (env, f) = need_db!(setup_faulty("in_retry", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &a, 1).await;
    // The buyer's access point and corner 5 are down for longer than the attempts last.
    f.peer.set(Fault::Down);
    f.c5.set(Fault::Down);
    sqlx::query("UPDATE jobs SET max_attempts = 1").execute(&f.direct).await.unwrap();
    let _ = jobs::run_due(&env.st).await;
    let v = env.doc(&a, &id.to_string()).await;
    // (No report is tried, or a built one stays here, when the document is given up first.)
    let reported = v["fta_state"].as_str().unwrap();
    assert!(v["state"] == "failed" && ["failed", "not_required", "pending"].contains(&reported), "{v}");
    f.peer.set(Fault::None);
    f.c5.set(Fault::None);
    fiscenvo_asp::cli::command(&env.st, "document-retry", &[id.to_string()]).await.expect("retried");
    let v = env.doc(&a, &id.to_string()).await;
    assert_eq!((v["state"].as_str(), v["fta_state"].as_str()), (Some("validated"), Some("pending")), "{v}");
    env.until("sent and confirmed", async || {
        let v = env.doc(&a, &id.to_string()).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    // Once is enough: nothing failed is left to retry.
    assert!(fiscenvo_asp::cli::command(&env.st, "document-retry", &[id.to_string()]).await.is_err());
    // A mistyped id is no good news.
    for json in [&[][..], &["--json".to_string()]] {
        let args = [&[Uuid::new_v4().to_string()], json].concat();
        let said = fiscenvo_asp::cli::command(&env.st, "document-retry", &args).await.unwrap_err();
        assert_eq!(said, "no document with this id");
    }
    // The flag may stand on either side of the id; two ids are no command.
    for (args, says) in [
        (["--confirm-c5-missing".to_string(), id.to_string()], "nothing to retry"),
        ([id.to_string(), "--confirm-c5-missing".to_string()], "nothing to retry"),
        ([id.to_string(), id.to_string()], "usage:"),
        (["x".to_string(), "--confirm-c5-missing".to_string()], "is a UUID"),
    ] {
        let e = fiscenvo_asp::cli::command(&env.st, "document-retry", &args).await.unwrap_err();
        assert!(e.contains(says), "{args:?}: {e}");
    }
    // A report corner 5 gave its receipt for is never retried, whatever its state says (its job would end at once
    // and leave it pending).
    sqlx::query("UPDATE documents SET fta_state = 'failed' WHERE id = $1").bind(id).execute(&f.direct).await.unwrap();
    assert!(fiscenvo_asp::cli::command(&env.st, "document-retry", &[id.to_string()]).await.is_err());
    let sent = format!("SELECT count(*) FROM document_events WHERE document_id = '{id}' AND state = 'sent'");
    assert_eq!(count(&f.direct, &sent).await, 1);
    assert_eq!(count(&f.direct, "SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
}

// ---------------------------------------------------------------------------------------------------------------
// Corner 5's verdict

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_rejecting_a_report_its_receipt_already_confirmed_is_never_lost() {
    let env = need_db!(
        setup_with("in_c5_receipt_re", |c| c.cluster.c5_confirmation = fiscenvo_asp::config::C5Confirmation::Receipt)
            .await
    );
    *env.c5.verdict.lock().unwrap() = Some(peppol::mls::Code::Rejected);
    let ((_, a), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &a, 1).await;
    env.until("corner 5's rejection shown", async || env.doc(&a, &id.to_string()).await["fta_state"] == "rejected")
        .await;
    let v = env.doc(&a, &id.to_string()).await;
    assert_eq!(v["status"], "failed", "{v}");
    let events = v["events"].as_array().unwrap();
    assert!(
        events.iter().any(|e| e["event"] == "fta_rejected" && e["detail"].as_str().unwrap().contains("MLS RE")),
        "{v}"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Peppol Reporting

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_error_while_sending_the_monthly_reports_is_retried_not_taken_as_sent() {
    // The reports' receiver is routed to the fake corner 5, which records what it gets.
    let env = need_db!(setup_with("in_peppol_report", |c| c.peppol_reporting_receiver = "0242:000773".into()).await);
    let rid = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-11')")
        .bind(rid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid, 0).await.unwrap();
    // The worker's read of the period fails (a failover, a pool timeout: here the table is briefly unreachable).
    sqlx::query("ALTER TABLE peppol_reports RENAME TO peppol_reports_away").execute(&env.st.db).await.unwrap();
    let _ = jobs::run_due(&env.st).await;
    sqlx::query("ALTER TABLE peppol_reports_away RENAME TO peppol_reports").execute(&env.st.db).await.unwrap();
    let open = "SELECT count(*) FROM jobs WHERE kind = 'peppol_report' AND done_at IS NULL";
    assert_eq!(env.count(open).await, 1, "still to be sent");
    env.until("the reports sent", async || {
        env.count("SELECT count(*) FROM peppol_reports WHERE sent_at IS NOT NULL").await == 1
    })
    .await;
    assert_eq!(env.count(open).await, 0);
    let got = env.c5.received.lock().unwrap().clone();
    assert_eq!(got.iter().filter(|s| s.contains("TransactionStatisticsReport")).count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_monthly_reports_wait_for_the_months_last_transmissions_and_count_every_one() {
    let env = need_db!(setup("in_peppol_month").await);
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    let (period, wait): (String, f64) = sqlx::query_as(
        "SELECT r.period, extract(epoch FROM j.run_at - now())::float8 FROM peppol_reports r JOIN jobs j ON j.ref_id = r.id",
    )
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    let last_month: String =
        sqlx::query_scalar("SELECT to_char((now() AT TIME ZONE 'UTC') - interval '1 month', 'YYYY-MM')")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(period, last_month, "the month before the database's today");
    assert!(wait > 3600.0, "built hours into the month, not at midnight: {wait}");
    // Rows grouped in the database count as many transmissions as they stand for.
    let inv = "peppol-doctype-wildcard::urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1";
    for (dir, user, n) in [("tx", "0235:1001234567", 3), ("tx", "0235:1001234568", 1), ("rx", "0235:1001234567", 2)] {
        for _ in 0..n {
            sqlx::query("INSERT INTO transmissions (at, direction, other_ap, doctype, process, c1_country, c4_country, end_user, end_user_country)
                         VALUES ('2026-11-15T10:00:00Z', $1, 'PAE000002', $2, 'cenbii-procid-ubl::urn:peppol:bis:billing', 'AE', 'AE', $3, 'AE')")
                .bind(dir)
                .bind(inv)
                .bind(user)
                .execute(&env.st.db)
                .await
                .unwrap();
        }
    }
    let (tsr, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, "2026-11").await.unwrap();
    assert!(tsr.contains("<Total><Incoming>2</Incoming><Outgoing>4</Outgoing></Total>"), "{tsr}");
    assert!(
        eusr.contains("<FullSet><SendingEndUsers>2</SendingEndUsers><ReceivingEndUsers>1</ReceivingEndUsers><SendingOrReceivingEndUsers>2</SendingOrReceivingEndUsers></FullSet>"),
        "{eusr}"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Webhooks

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slower_attempt_that_fails_never_undoes_a_delivered_webhook() {
    let (env, f) = need_db!(setup_faulty("in_webhook", quick).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, w) =
        env.call(&a, reqwest::Method::PUT, "/v1/webhook", Some(serde_json::json!({ "url": env.hook_url }))).await;
    assert_eq!(code, 200, "{w}");
    submitted(&env, &a, 1).await;
    let event: Uuid = sqlx::query_scalar("SELECT id FROM webhook_events ORDER BY created_at LIMIT 1")
        .fetch_one(&f.direct)
        .await
        .unwrap();
    // Attempt 1 hangs on the client's endpoint (its worker's lease runs out) ...
    f.hooks.set(Fault::Hang);
    let before = f.hooks.accepted.load(std::sync::atomic::Ordering::Relaxed);
    let first = tokio::spawn({
        let st = env.st.clone();
        async move { fiscenvo_asp::webhooks::deliver(&st, event).await }
    });
    while f.hooks.accepted.load(std::sync::atomic::Ordering::Relaxed) == before {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // ... attempt 2, by the worker that took the job over, is delivered ...
    sqlx::query(
        "UPDATE webhook_events SET attempts = attempts + 1, delivered_at = now(), last_error = NULL WHERE id = $1",
    )
    .bind(event)
    .execute(&f.direct)
    .await
    .unwrap();
    // ... then attempt 1 fails.
    f.hooks.set(Fault::Down);
    assert!(first.await.unwrap().is_err());
    let (delivered, err): (bool, Option<String>) =
        sqlx::query_as("SELECT delivered_at IS NOT NULL, last_error FROM webhook_events WHERE id = $1")
            .bind(event)
            .fetch_one(&f.direct)
            .await
            .unwrap();
    assert!(delivered && err.is_none(), "still delivered: {err:?}");
}

// ---------------------------------------------------------------------------------------------------------------
// The leader

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leader_busy_with_a_long_task_keeps_its_lease_and_stops_the_task_once_it_loses_it() {
    let env = need_db!(setup_with("in_leader", |c| c.cluster.leader_lease = Duration::from_secs(2)).await);
    // Partition maintenance waits for a lock longer than the lease (a long transaction elsewhere).
    let mut blocker = env.st.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE document_events IN ACCESS EXCLUSIVE MODE").execute(&mut *blocker).await.unwrap();
    let partitions = "SELECT count(*) FROM asp_partitions WHERE parent = 'document_events'";
    let before = env.count(partitions).await;
    let replica = AppState::with_pool((*env.st.cfg).clone(), pool("in_leader").await).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let states = [env.st.clone(), replica];
    let leaders: Vec<_> =
        states.iter().map(|st| tokio::spawn(fiscenvo_asp::periodic::leader(st.clone(), stopped.clone()))).collect();
    let term = "SELECT token FROM leader_leases WHERE name = 'periodic'";
    let mut first = None;
    while first.is_none() {
        tokio::time::sleep(Duration::from_millis(50)).await;
        first = sqlx::query_scalar::<_, i64>(term).fetch_optional(&env.st.db).await.unwrap();
    }
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now: Option<i64> = sqlx::query_scalar(term).fetch_optional(&env.st.db).await.unwrap();
        assert_eq!(now, first, "no second leader while the first is busy");
    }
    // The lease goes elsewhere (an operator, a clock jump): the busy leader stops its task instead of going on.
    sqlx::query(
        "UPDATE leader_leases SET holder = 'elsewhere', token = token + 1, expires_at = now() + interval '1 hour'",
    )
    .execute(&env.st.db)
    .await
    .unwrap();
    let leading = || states.iter().map(|s| s.metrics.is_leader.load(std::sync::atomic::Ordering::Relaxed)).sum::<u64>();
    for _ in 0..30 {
        if leading() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(leading(), 0, "nobody of ours leads, the lock is still held");
    // The lock goes and the lease is free again: the months ahead are created.
    blocker.rollback().await.unwrap();
    sqlx::query("UPDATE leader_leases SET expires_at = now()").execute(&env.st.db).await.unwrap();
    for _ in 0..100 {
        if env.count(partitions).await > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(env.count(partitions).await > before, "the months ahead are created");
    let _ = stop.send(true);
    for l in leaders {
        let _ = tokio::time::timeout(Duration::from_secs(10), l).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_tasks_one_after_another_never_let_the_leader_lease_lapse() {
    let env = need_db!(setup_with("in_leader_short", |c| c.cluster.leader_lease = Duration::from_secs(3)).await);
    // Each task takes just under a third of the lease (a slow database): all of them together far longer.
    sqlx::raw_sql(
        "CREATE FUNCTION slow_run() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.9); RETURN NEW; END $$;
         CREATE TRIGGER slow_run BEFORE INSERT ON singleton_runs FOR EACH ROW EXECUTE FUNCTION slow_run();",
    )
    .execute(&env.st.db)
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(env.st.clone(), stopped));
    let all = fiscenvo_asp::periodic::TASKS.len() as i64;
    for _ in 0..150 {
        if env.count("SELECT count(*) FROM singleton_runs").await == all {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(env.count("SELECT count(*) FROM singleton_runs").await, all);
    // One term from start to end: the lease was renewed across the tasks, never lost and taken again.
    assert_eq!(env.count("SELECT count(DISTINCT token) FROM singleton_runs").await, 1);
    assert_eq!(env.count("SELECT token FROM leader_leases WHERE name = 'periodic'").await, 1);
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(10), leader).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leader_told_to_stop_during_a_long_task_hands_the_lease_back_at_once() {
    let env = need_db!(setup_with("in_leader_stop", |c| c.cluster.leader_lease = Duration::from_secs(30)).await);
    // Partition maintenance waits for a lock (a long transaction elsewhere).
    let mut blocker = env.st.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE document_events IN ACCESS EXCLUSIVE MODE").execute(&mut *blocker).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(env.st.clone(), stopped));
    for _ in 0..100 {
        if env.count("SELECT count(*) FROM singleton_runs WHERE task = 'partitions'").await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t0 = std::time::Instant::now();
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(2), leader).await.expect("stopped without waiting for the task").unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    let free: bool = sqlx::query_scalar("SELECT expires_at <= now() FROM leader_leases WHERE name = 'periodic'")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(free, "the lease is handed back, another worker takes over at once");
    assert_eq!(env.count("SELECT count(*) FROM singleton_runs WHERE task = 'partitions'").await, 0, "runs again");
    blocker.rollback().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_periodic_task_that_fails_runs_again_at_the_next_tick() {
    let env = need_db!(setup_with("in_leader_retry", |c| c.cluster.leader_lease = Duration::from_secs(2)).await);
    // The job history cannot be maintained for a moment (here: the table is briefly unreachable).
    sqlx::query("ALTER TABLE job_history RENAME TO job_history_away").execute(&env.st.db).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(env.st.clone(), stopped));
    let ran = "SELECT count(*) FROM singleton_runs WHERE task = 'partitions'";
    for _ in 0..50 {
        if env.count("SELECT count(*) FROM singleton_runs WHERE task = 'housekeeping'").await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    sqlx::query("ALTER TABLE job_history_away RENAME TO job_history").execute(&env.st.db).await.unwrap();
    let months = "SELECT count(*) FROM asp_partitions WHERE parent = 'job_history'";
    for _ in 0..50 {
        if env.count(months).await > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(env.count(months).await > 1, "the failed period ran again, without waiting for the next hour");
    assert_eq!(env.count(ran).await, 1);
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(10), leader).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_a_leader_on_a_later_tick_keeps_already_completed_singleton_runs() {
    let env = need_db!(setup_with("in_leader_keep_done", |c| c.cluster.leader_lease = Duration::from_secs(2)).await);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(env.st.clone(), stopped));
    let all = fiscenvo_asp::periodic::TASKS.len() as i64;
    env.until("all periodic tasks completed", async || env.count("SELECT count(*) FROM singleton_runs").await == all)
        .await;
    // On the next tick (same leader term/token), stall inside `begin_run` before it returns Ok(false).
    sqlx::raw_sql(
        "CREATE FUNCTION stall_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(1.5); RETURN NEW; END $$;
         CREATE TRIGGER stall_insert BEFORE INSERT ON singleton_runs FOR EACH ROW EXECUTE FUNCTION stall_insert();",
    )
    .execute(&env.st.db)
    .await
    .unwrap();
    // (In the table of this test: the one before it holds the same statement up.)
    let entered = "SELECT count(*) FROM pg_stat_activity a JOIN pg_locks l USING (pid)
                    WHERE l.relation = 'singleton_runs'::regclass AND a.state = 'active' AND a.query LIKE '%INSERT INTO singleton_runs%'";
    env.until("next tick entered begin_run", async || env.count(entered).await > 0).await;
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(5), leader).await.expect("leader stopped promptly").unwrap();
    sqlx::raw_sql("DROP TRIGGER stall_insert ON singleton_runs; DROP FUNCTION stall_insert();")
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(
        env.count("SELECT count(*) FROM singleton_runs").await,
        all,
        "stopping during a later tick must not delete already-completed runs"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hung_lease_renewal_cancels_the_running_task_at_the_lease_ttl() {
    let env = need_db!(setup_with("in_leader_hung_renew", |c| c.cluster.leader_lease = Duration::from_secs(2)).await);
    let mut blocker = env.st.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE document_events IN ACCESS EXCLUSIVE MODE").execute(&mut *blocker).await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(env.st.clone(), stopped));
    env.until("partitions started", async || {
        env.count("SELECT count(*) FROM singleton_runs WHERE task = 'partitions'").await == 1
    })
    .await;
    // Block leader::acquire on the lease row so renewal hangs indefinitely past TTL.
    let mut lease_hold = env.st.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM leader_leases WHERE name = 'periodic' FOR UPDATE")
        .execute(&mut *lease_hold)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2800)).await;
    assert_eq!(
        env.st.metrics.is_leader.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "hung renewal past TTL must cancel the running task and clear is_leader"
    );
    let _ = stop.send(true);
    lease_hold.rollback().await.unwrap();
    blocker.rollback().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), leader).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leader_clears_is_leader_when_outer_loop_renewals_fail_past_the_ttl() {
    let env = need_db!(setup_with("in_leader_outer_err", |c| c.cluster.leader_lease = Duration::from_secs(1)).await);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(env.st.clone(), stopped));
    let all = fiscenvo_asp::periodic::TASKS.len() as i64;
    env.until("leader took lease and ran tasks", async || {
        env.st.metrics.is_leader.load(std::sync::atomic::Ordering::Relaxed) == 1
            && env.count("SELECT count(*) FROM singleton_runs").await == all
    })
    .await;
    // Break outer-loop leader::acquire with DB errors for longer than the lease TTL.
    sqlx::query("ALTER TABLE leader_leases RENAME TO leader_leases_away").execute(&env.st.db).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let flag = env.st.metrics.is_leader.load(std::sync::atomic::Ordering::Relaxed);
    sqlx::query("ALTER TABLE leader_leases_away RENAME TO leader_leases").execute(&env.st.db).await.unwrap();
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), leader).await;
    assert_eq!(flag, 0, "outer-loop DB errors past TTL must clear is_leader");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_during_commit_unrecords_an_unfinished_singleton_run() {
    let (env, f) =
        need_db!(setup_faulty("in_leader_cancel_commit", |c| c.cluster.leader_lease = Duration::from_secs(10)).await);
    // Pre-mark `peppol_reporting` (transactional) done so `retention_purge` (nontransactional) runs first.
    let now = fiscenvo_asp::now_secs();
    let rep_period = fiscenvo_asp::periodic::period(&fiscenvo_asp::periodic::TASKS[0], now);
    sqlx::query("INSERT INTO singleton_runs (task, period, holder, token) VALUES ('peppol_reporting', $1, 'other', 0)")
        .bind(&rep_period)
        .execute(&f.direct)
        .await
        .unwrap();

    // Open the proxied pool before enabling latency so connection setup succeeds cleanly.
    let proxied = pool_through("in_leader_cancel_commit", &f.db, &env.st.cfg.cluster).await;
    sqlx::query("SELECT 1").execute(&proxied).await.unwrap();
    f.db.set(common::fault::Fault::Latency(Duration::from_millis(120)));
    let leader_st = fiscenvo_asp::AppState::with_pool((*env.st.cfg).clone(), proxied).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let leader = tokio::spawn(fiscenvo_asp::periodic::leader(leader_st, stopped));

    // Wait until PostgreSQL has committed the `retention_purge` row (seen on direct connection), while the
    // leader's `tx.commit().await` is still waiting on the delayed COMMIT acknowledgement.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if count(&f.direct, "SELECT count(*) FROM singleton_runs WHERE task = 'retention_purge'").await == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for retention_purge COMMIT in DB");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Cancel immediately while COMMIT acknowledgement is still in flight, then clear latency so cleanup runs.
    let _ = stop.send(true);
    f.db.set(common::fault::Fault::None);
    tokio::time::timeout(Duration::from_secs(5), leader).await.expect("leader stopped").unwrap();

    assert_eq!(
        count(&f.direct, "SELECT count(*) FROM singleton_runs WHERE task = 'retention_purge'").await,
        0,
        "cancellation while awaiting COMMIT must unrecord the unfinished singleton run"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Partitions and retention

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_jobs_older_than_the_kept_history_never_stop_the_queue_from_draining() {
    let env = need_db!(setup("in_job_history").await);
    common::monthly_partitions(&env.st.db, 6).await;
    let job = |days: i32| {
        sqlx::query(
            "INSERT INTO jobs (kind, ref_id, max_attempts, done_at) VALUES ('webhook', gen_random_uuid(), 1, now() - make_interval(days => $1))",
        )
        .bind(days)
        .execute(&env.st.db)
    };
    // A job finished just before its month went past retention, still in the queue when the month is dropped.
    job(130).await.unwrap();
    job(10).await.unwrap();
    assert!(!fiscenvo_asp::partitions::drop_expired(&env.st.db, 5, 90, true).await.unwrap().is_empty());
    assert_eq!(fiscenvo_asp::partitions::move_finished_jobs(&env.st.db).await.unwrap(), 1);
    assert_eq!(env.count("SELECT count(*) FROM jobs").await, 0, "the queue drained");
    assert_eq!(env.count("SELECT count(*) FROM job_history").await, 1, "the recent one is history");
    job(9).await.unwrap();
    assert_eq!(fiscenvo_asp::partitions::move_finished_jobs(&env.st.db).await.unwrap(), 1, "and keeps draining");
    // More of them than one batch holds, before recent ones: one run drains them all.
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, max_attempts, done_at) SELECT 'webhook', gen_random_uuid(), 1, now() - interval '130 days'
           FROM generate_series(1, 5001)",
    )
    .execute(&env.st.db)
    .await
    .unwrap();
    job(9).await.unwrap();
    assert_eq!(fiscenvo_asp::partitions::move_finished_jobs(&env.st.db).await.unwrap(), 1);
    assert_eq!(env.count("SELECT count(*) FROM jobs").await, 0, "every batch, not the first only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operational_records_go_after_their_retention_even_when_documents_are_kept() {
    let env = need_db!(setup("in_operational").await);
    common::monthly_partitions(&env.st.db, 6).await;
    let (a, ka) = env.client("A", ALL).await;
    env.registered(a, SELLER).await;
    let id = submitted(&env, &ka, 1).await;
    sqlx::query("UPDATE documents SET retain_until = now() - interval '1 day' WHERE id = $1")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO webhook_events (id, client_id, event, payload, created_at) VALUES (gen_random_uuid(), $1, 'x', '\\x00', now() - interval '130 days')")
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO jobs (kind, ref_id, max_attempts, done_at) VALUES ('webhook', gen_random_uuid(), 1, now() - interval '130 days')")
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(fiscenvo_asp::partitions::move_finished_jobs(&env.st.db).await.unwrap(), 1);
    sqlx::query("INSERT INTO as4_received (peer_ap, message_id, received_at) VALUES ('POP000222', 'old@peer', now() - interval '401 days')")
        .execute(&env.st.db)
        .await
        .unwrap();
    // PURGE_EXPIRED is off: the expired document stays, with its records; the operational ones go.
    assert_eq!(fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap(), 0);
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    assert!(env.count("SELECT count(*) FROM document_events").await > 0);
    for gone in ["webhook_events WHERE event = 'x'", "job_history", "as4_received WHERE message_id = 'old@peer'"] {
        assert_eq!(env.count(&format!("SELECT count(*) FROM {gone}")).await, 0, "{gone}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documents_whose_objects_cannot_be_deleted_yet_do_not_hold_up_the_purge_of_the_others() {
    let env = need_db!(setup_with("in_purge_keyset", |c| c.purge_expired = true).await);
    let (a, _) = env.client("A", ALL).await;
    // 500 expired documents whose objects cannot be deleted now (a pointer into an object store not configured),
    // then one that can go.
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until)
         SELECT gen_random_uuid(), $1, 'outbound', 'rejected', 'not_required', 'unknown', 's', 'r', 'd', 'p', '\\x00', '\\x0073333a6f2f78',
                gen_random_uuid()::text, now() - interval '2 days' - make_interval(secs => g)
         FROM generate_series(1, 500) g",
    )
    .bind(a)
    .execute(&env.st.db)
    .await
    .unwrap();
    let last = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until)
         VALUES ($1, $2, 'outbound', 'rejected', 'not_required', 'unknown', 's', 'r', 'd', 'p', '\\x00', '\\x01', gen_random_uuid()::text, now() - interval '1 day')",
    )
    .bind(last)
    .bind(a)
    .execute(&env.st.db)
    .await
    .unwrap();
    assert_eq!(fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap(), 1);
    assert_eq!(env.count(&format!("SELECT count(*) FROM documents WHERE id = '{last}'")).await, 0);
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 500, "the others wait for their objects");
}

// ---------------------------------------------------------------------------------------------------------------
// Participants

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_participant_queues_its_deregistration_with_it_or_changes_nothing() {
    let env = need_db!(setup("in_participant_rm").await);
    let ((a, ka), _) = env.seller_and_buyer().await;
    let p: Uuid = sqlx::query_scalar("SELECT id FROM participants WHERE client_id = $1")
        .bind(a)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    // The database refuses the job (a failure between the two steps, in effect).
    sqlx::query("CREATE FUNCTION refuse() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'simulated outage'; END $$ LANGUAGE plpgsql")
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse BEFORE INSERT ON jobs FOR EACH ROW EXECUTE FUNCTION refuse()")
        .execute(&env.st.db)
        .await
        .unwrap();
    let (code, _) = env.call(&ka, reqwest::Method::DELETE, &format!("/v1/participants/{p}"), None).await;
    assert!(code >= 500, "{code}");
    sqlx::query("DROP TRIGGER refuse ON jobs").execute(&env.st.db).await.unwrap();
    let (code, v) = env.call(&ka, reqwest::Method::DELETE, &format!("/v1/participants/{p}"), None).await;
    assert_eq!(code, 202, "the client can try again: {v}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_delete'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_number_used_under_a_previous_owner_of_the_identifier_does_not_name_its_document() {
    let env = need_db!(setup("in_number_owner").await);
    let ((a, ka), _) = env.seller_and_buyer().await;
    let theirs = submitted(&env, &ka, 7).await;
    // The seller's identifier moves to another client of ours, which uses the same invoice number.
    sqlx::query("UPDATE participants SET status = 'deleted' WHERE client_id = $1")
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    let (c, kc) = env.client("Next owner", ALL).await;
    env.registered(c, SELLER).await;
    let (code, v) = env.submit(&kc, &invoice(7), None).await;
    assert_eq!(code, 409, "{v}");
    assert!(!v.to_string().contains(&theirs.to_string()), "another client's document id: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_error_while_reading_the_senders_country_is_a_retry_not_a_guess() {
    // The buyer's access point is a stand-in that takes anything.
    let (pem, key) = peppol::testpki::self_signed("POP000009");
    let ap = fiscenvo_asp::fake_peer::FakePeer::new(peppol::cert::Credentials::from_pem(&pem, &key).unwrap(), None);
    let (l, url) = bind().await;
    serve(l, ap.clone().router());
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&dir, serde_json::json!({ BUYER: { "url": format!("{url}/as4"), "cert_pem": pem } }).to_string())
        .unwrap();
    let path = dir.to_string_lossy().into_owned();
    let env = need_db!(
        setup_with("in_country", |c| {
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path };
        })
        .await
    );
    let ((a, ka), _) = env.seller_and_buyer().await;
    sqlx::query("UPDATE participants SET country = 'DE' WHERE client_id = $1")
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    submitted(&env, &ka, 1).await;
    sqlx::query("ALTER TABLE participants RENAME TO participants_away").execute(&env.st.db).await.unwrap();
    let _ = jobs::run_due(&env.st).await;
    sqlx::query("ALTER TABLE participants_away RENAME TO participants").execute(&env.st.db).await.unwrap();
    env.until("sent", async || {
        env.count("SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL").await == 0
    })
    .await;
    let countries: Vec<Option<String>> =
        sqlx::query_scalar("SELECT c1_country FROM transmissions WHERE direction = 'tx'")
            .fetch_all(&env.st.db)
            .await
            .unwrap();
    assert_eq!(countries, vec![Some("DE".to_string())], "the seller's country, once");
}

// ---------------------------------------------------------------------------------------------------------------
// The sandbox's simulated network

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_commit_answer_in_the_sandbox_records_each_simulated_step_once() {
    let (env, f) = need_db!(
        setup_faulty("in_sandbox", |c| {
            quick(c);
            c.cluster.sandbox_step = Duration::ZERO;
        })
        .await
    );
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let id = submitted(&env, &key, 1).await;
    // The simulated receiving access point takes it on the job's last attempt; the answer to that COMMIT is lost.
    only_due(&f.direct, "send").await;
    sqlx::query("UPDATE jobs SET max_attempts = 1 WHERE kind = 'send'").execute(&f.direct).await.unwrap();
    let worker = fresh_replica(&env, "in_sandbox", &f).await;
    f.db.set(Fault::LoseCommitAfter(b"UPDATE documents SET state".to_vec()));
    let _ = jobs::run_due(&worker).await;
    assert_eq!(f.db.fault(), Fault::None, "the answer to the COMMIT that recorded the step was lost");
    let state = format!("SELECT state FROM documents WHERE id = '{id}'");
    let state = async || -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(state.clone())).fetch_one(&f.direct).await.unwrap()
    };
    assert_eq!(state().await, "sent", "recorded once, not given up");
    // The rest of the simulated network goes on; every step is in the history once.
    for _ in 0..10 {
        sqlx::query("UPDATE jobs SET run_at = now() WHERE done_at IS NULL AND kind <> 'mls'")
            .execute(&f.direct)
            .await
            .unwrap();
        let _ = jobs::run_due(&env.st).await;
    }
    assert_eq!(state().await, "delivered");
    let twice = format!(
        "SELECT count(*) FROM (SELECT state FROM document_events WHERE document_id = '{id}' GROUP BY state HAVING count(*) > 1) t"
    );
    assert_eq!(count(&f.direct, &twice).await, 0, "no step recorded twice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retried_simulated_inbound_document_is_stored_once() {
    let env = need_db!(setup_with("in_sandbox_inbound", |c| c.cluster.sandbox_step = Duration::ZERO).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    // An invoice from a counterparty to our sandbox participant (the fixture's parties swapped).
    let xml = invoice(2)
        .replace(">1001234567</cbc:EndpointID>", ">TMP</cbc:EndpointID>")
        .replace(">1007654321</cbc:EndpointID>", ">1001234567</cbc:EndpointID>")
        .replace(">TMP</cbc:EndpointID>", ">1007654321</cbc:EndpointID>");
    let post = async |body: &str, idem: &str| {
        let res = env
            .http
            .post(format!("{}/v1/sandbox/inbound", env.api))
            .bearer_auth(&key)
            .header("Content-Type", "application/xml")
            .header("Idempotency-Key", idem)
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let code = res.status().as_u16();
        (code, serde_json::from_str::<serde_json::Value>(&res.text().await.unwrap()).unwrap())
    };
    let (code, first) = post(&xml, "in-1").await;
    assert_eq!(code, 202, "{first}");
    // The client did not see the answer (a timeout, a 503 after the COMMIT went through) and sends it again.
    let (code, again) = post(&xml, "in-1").await;
    assert_eq!((code, &again["id"]), (200, &first["id"]), "{again}");
    let (code, other) =
        post(&invoice(3).replace(">1007654321</cbc:EndpointID>", ">1001234567</cbc:EndpointID>"), "in-1").await;
    assert_eq!(code, 409, "the same key for another document: {other}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandbox_documents_whose_objects_cannot_be_deleted_yet_do_not_hold_up_the_cleanup() {
    let env = need_db!(setup("in_sandbox_cleanup").await);
    let (a, _) = env.client("A", ALL).await;
    let insert = |retain: &str, payload: &str, n: i32| {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until, sandbox)
             SELECT gen_random_uuid(), $1, 'outbound', 'rejected', 'not_required', 'unknown', 's', 'r', 'd', 'p', '\\x00', '{payload}',
                    gen_random_uuid()::text, now() - interval '{retain}' - make_interval(secs => g), true
             FROM generate_series(1, {n}) g"
        )))
        .bind(a)
        .execute(&env.st.db)
    };
    // 500 whose objects cannot be deleted now (a pointer into an object store not configured), then one that can go.
    insert("2 days", "\\x0073333a6f2f78", 500).await.unwrap();
    insert("1 day", "\\x01", 1).await.unwrap();
    assert_eq!(fiscenvo_asp::sandbox::cleanup(&env.st).await.unwrap(), 1);
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 500, "the others wait for their objects");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_json_submission_whose_commit_answer_is_lost_is_stored_once_and_kept() {
    let Some((env, f)) = env_s3("in_json_commit").await else {
        eprintln!("S3_TEST_ENDPOINT not set, skipping");
        return;
    };
    let ((_, a), _) = env.seller_and_buyer().await;
    let json = fixture("../json/standard-invoice.json");
    // A replica of the client API on fresh connections; the answer to its COMMIT is lost.
    let (l, replica_api) = bind().await;
    serve(l, fiscenvo_asp::api_app(fresh_replica(&env, "in_json_commit", &f).await));
    let post = async |api: &str| {
        let res = env
            .http
            .post(format!("{api}/v1/documents"))
            .bearer_auth(&a)
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", "json-lost-commit")
            .body(json.clone())
            .send()
            .await
            .unwrap();
        let code = res.status().as_u16();
        (code, res.json::<serde_json::Value>().await.unwrap())
    };
    f.db.set(Fault::LoseCommitAfter(b"INSERT INTO documents".to_vec()));
    let (code, v) = post(&replica_api).await;
    assert_eq!(f.db.fault(), Fault::None, "the answer to the submission's COMMIT was lost");
    assert!(code >= 500, "the client hears an error: {code} {v}");
    // Stored all the same, with its object; the client's retry with the same key finds it.
    let id: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE idempotency_key = 'json-lost-commit'")
        .fetch_one(&f.direct)
        .await
        .unwrap();
    readable(&env, &f.direct, id, "payload").await.expect("the stored document's object is kept");
    let (code, v) = post(&env.api).await;
    assert_eq!((code, v["id"].as_str()), (200, Some(id.to_string().as_str())), "{v}");
    env.until("sent and confirmed", async || {
        let d = env.doc(&a, &id.to_string()).await;
        d["state"] == "sent" && d["fta_state"] == "accepted"
    })
    .await;
    assert_eq!(count(&f.direct, "SELECT count(*) FROM documents WHERE direction = 'outbound'").await, 1);
}
