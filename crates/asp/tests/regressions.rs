//! Integrity, authorisation and resource-limit tests across the pipeline, the access point and the client API
//! (mapped in docs/SECURITY-TESTS.md).
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::routing::{get, post};
use common::*;
use fiscenvo_asp::config::{Config, Stage};
use fiscenvo_asp::{AppState, jobs};
use peppol::mls::Code;
use peppol::testpki::{TestCa, self_signed, self_signed_credentials};
use serde_json::json;
use uuid::Uuid;

async fn ids(env: &Env, id: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT sbdh_instance_id, tdd_instance_id FROM documents WHERE id = $1")
        .bind(Uuid::parse_str(id).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap()
}

/// A failing trigger on `table`: the database refuses every insert there (a crash mid-way, in effect).
async fn break_inserts(env: &Env, table: &str) {
    sqlx::query("CREATE OR REPLACE FUNCTION refuse() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'simulated outage'; END $$ LANGUAGE plpgsql")
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER refuse BEFORE INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION refuse()"
    )))
    .execute(&env.st.db)
    .await
    .unwrap();
}

async fn repair_inserts(env: &Env, table: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER refuse ON {table}"))).execute(&env.st.db).await.unwrap();
}

// ---- MLS sender authorisation -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_mls_from_another_access_point_changes_nothing() {
    let env = need_db!(setup("reg_mls_spoof").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent, reported and confirmed", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let (sbdh, tdd) = ids(&env, &id).await;
    let evil = self_signed_credentials("POP000999");
    // A delivery failure for the invoice, from an access point the invoice never went to.
    let (h, x) = mls_message("000999", &sbdh, Code::Rejected);
    env.as4_send(&evil, &h, &x, &new_message_id()).await;
    assert_eq!(env.doc(&ka, &id).await["state"], "sent");
    // An FTA rejection of the Tax Data Document from someone who is not corner 5.
    sqlx::query("UPDATE documents SET fta_state = 'reported' WHERE id = $1")
        .bind(Uuid::parse_str(&id).unwrap())
        .execute(&env.st.db)
        .await
        .unwrap();
    let (h, x) = mls_message("000999", tdd.as_deref().unwrap(), Code::Rejected);
    env.as4_send(&evil, &h, &x, &new_message_id()).await;
    assert_eq!(env.doc(&ka, &id).await["fta_state"], "reported");
    // Corner 5 itself still can.
    let (h, x) = mls_message("000773", tdd.as_deref().unwrap(), Code::Accepted);
    let (_, body) = env.as4_send(&env.c5.creds, &h, &x, &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    assert_eq!(env.doc(&ka, &id).await["fta_state"], "accepted");
}

// ---- a test installation without the UAE's corner 5 ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_no_corner_5_is_set_for_fails_at_once() {
    let env = need_db!(setup_with("reg_no_c5", |c| drop(c.c5.remove("AE"))).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    env.until("sent, not reported", async || {
        let v = env.doc(&ka, id).await;
        v["state"] == "sent" && v["fta_state"] == "failed"
    })
    .await;
    let d = env.doc(&ka, id).await;
    assert!(d["events"].to_string().contains("FTA_C5_PARTICIPANT is not configured"), "{d}");
    let attempts = format!("SELECT attempts::int8 FROM jobs WHERE kind = 'report' AND ref_id = '{id}'");
    assert_eq!(env.count(&attempts).await, 1);
    // In production such a worker serves another country alone, while the settings are rolled out: it leaves the report to
    // the others, as those of the other countries.
    let (code, d) = env.submit(&ka, &invoice(2), None).await;
    assert_eq!(code, 202, "{d}");
    let cfg = Config { stage: Stage::Production, ..(*env.st.cfg).clone() };
    jobs::run_due(&AppState::with_pool(cfg, env.st.db.clone()).unwrap()).await.unwrap();
    let left: bool = sqlx::query_scalar(
        "SELECT done_at IS NULL AND attempts = 0 AND run_at > now() FROM jobs WHERE kind = 'report' AND ref_id = $1::uuid",
    )
    .bind(d["id"].as_str().unwrap())
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert!(left);
}

// ---- AS4 duplicates and atomic storage -----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leftover_duplicate_marker_never_earns_a_receipt_without_a_stored_document() {
    let env = need_db!(setup("reg_rx_marker").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let msg = new_message_id();
    // A duplicate marker without its document, as a handler stopped between the two would leave behind.
    sqlx::query("INSERT INTO as4_received (message_id) VALUES ($1)").bind(&msg).execute(&env.st.db).await.unwrap();
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (_, body) = env.as4_send(&peer, &h, &invoice(1), &msg).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1, "receipt = stored");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_message_id_with_other_content_is_refused() {
    let env = need_db!(setup("reg_rx_reuse").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let msg = new_message_id();
    let h1 = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (_, body) = env.as4_send(&peer, &h1, &invoice(1), &msg).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    // A second, different invoice under the same MessageId is not "the same message again".
    let h2 = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (_, body) = env.as4_send(&peer, &h2, &invoice(2), &msg).await;
    assert_eq!(ebms_code(&body).as_deref(), Some("EBMS:0003"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
}

/// The ebMS header is what a sender's access point signs for routing: one that says something else than the
/// envelope it carries is refused, whatever it says it about.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ebms_header_that_contradicts_its_envelope_is_refused() {
    use peppol::as4::{self, UserMessage};
    let env = need_db!(setup("reg_rx_header").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let truthful = UserMessage {
        message_id: new_message_id(),
        timestamp: as4::now(),
        conversation_id: "c".into(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    let sbd = peppol::sbdh::wrap(&h, &invoice(1));
    let post = async |m: &UserMessage, sbd: &[u8]| {
        let sent = as4::build_user_message(&peer, &env.st.ap_cert, m, sbd, "peer.test").unwrap();
        env.as4_post(&sent.content_type, sent.body).await.1
    };
    type Lie = fn(&mut UserMessage);
    let lies: [Lie; 5] = [
        |m| m.original_sender.value = "0235:1009999999".into(),
        |m| m.final_recipient.value = SELLER.into(),
        |m| m.service.push('x'),
        |m| m.service_type.push('x'),
        |m| m.action.push('x'),
    ];
    for (i, lie) in lies.into_iter().enumerate() {
        let mut m = truthful.clone();
        lie(&mut m);
        let body = post(&m, sbd.as_bytes()).await;
        assert_eq!(ebms_code(&body).as_deref(), Some("EBMS:0003"), "{i}: {body}");
    }
    assert!(post(&truthful, b"\xff\xfe").await.contains("not UTF-8"));
    assert_eq!(env.count("SELECT (SELECT count(*) FROM documents) + (SELECT count(*) FROM as4_received)").await, 0);
    assert!(post(&truthful, sbd.as_bytes()).await.contains("eb:Receipt"));
}

/// What a document does not have yet, and a part that is none, are the caller's to see: no 500, no empty file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evidence_that_does_not_exist_is_named() {
    let env = need_db!(setup("reg_evidence").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (_, v) = env.submit(&key, &invoice(1), None).await;
    let id = v["id"].as_str().unwrap();
    for (path, code, says) in [
        ("evidence", 404, "no delivery receipt yet"),
        ("evidence?part=tdd", 404, "no Tax Data Document receipt yet"),
        ("evidence?part=tdd_withdraw", 404, "no Withdraw Tax Data Document receipt yet"),
        ("evidence?part=x", 400, "part must be document, tdd, tdd_withdraw or all"),
        ("tdd", 404, "no Tax Data Document yet"),
        ("tdd?part=withdraw", 404, "no Tax Data Document yet"),
        ("tdd?part=x", 400, "part must be current or withdraw"),
    ] {
        let (got, v) = env.get(&key, &format!("/v1/documents/{id}/{path}")).await;
        assert!(got == code && v.to_string().contains(says), "{path}: {got} {v}");
    }
    env.until("reported", async || env.get(&key, &format!("/v1/documents/{id}/evidence?part=tdd")).await.0 == 200)
        .await;
    for (path, code) in [("tdd", 200), ("tdd?part=withdraw", 404), ("evidence?part=tdd_withdraw", 404)] {
        assert_eq!(env.get(&key, &format!("/v1/documents/{id}/{path}")).await.0, code, "{path}");
    }
    let (code, v) = env.get(&key, &format!("/v1/documents?number={}", "9".repeat(201))).await;
    assert_eq!(code, 400, "{v}");
}

/// Longer than an index of the database takes: "retry later" for ever, after a full check of the document each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_identifier_that_cannot_be_stored_is_refused_for_good() {
    let env = need_db!(setup("rg_long_id").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let long = "x".repeat(6000);
    let header = |id: &str| invoice_header(SELLER, BUYER, id);
    for (h, msg, what) in [
        (header(&Uuid::new_v4().to_string()), format!("{long}@x"), "MessageId"),
        (header(&long), new_message_id(), "InstanceIdentifier"),
    ] {
        let (code, body) = env.as4_send(&peer, &h, &invoice(1), &msg).await;
        assert!(code == 200 && body.contains("EBMS:0003") && body.contains(what), "{code} {body}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

/// The same MessageId and the same envelope around another document: refused, never receipted (a receipt
/// repeats the digests of what was sent, so it would sign for a document we do not hold).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_message_id_and_envelope_with_another_document_is_refused() {
    let env = need_db!(setup("reg_rx_reuse_payload").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let (msg, h) = (new_message_id(), invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string()));
    let first = invoice(1);
    let (_, body) = env.as4_send(&peer, &h, &first, &msg).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    let (_, body) = env.as4_send(&peer, &h, &first.replace("INV-2026-0001", "INV-2026-0999"), &msg).await;
    assert_eq!(ebms_code(&body).as_deref(), Some("EBMS:0003"), "{body}");
    assert!(!body.contains("eb:Receipt"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
}

/// A sender whose receipt was lost sends the same transmission again under the same MessageId, signed and
/// encrypted afresh (new digests, new timestamps): a duplicate to drop with a receipt, not a reuse to refuse
/// (a worker killed mid-send retries this way).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_under_the_same_message_id_is_a_duplicate_even_though_it_is_signed_again() {
    let env = need_db!(setup("reg_rx_retry_same_id").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let (h, xml, msg) = (invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string()), invoice(1), new_message_id());
    for _ in 0..2 {
        let (_, body) = env.as4_send(&peer, &h, &xml, &msg).await;
        assert!(body.contains("eb:Receipt"), "{body}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_resent_under_a_new_message_id_gets_a_receipt_not_a_database_error() {
    let env = need_db!(setup("reg_rx_resend").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let xml = invoice(1);
    let (_, body) = env.as4_send(&peer, &h, &xml, &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    // The sender lost our receipt and resends the same SBD with a fresh MessageId.
    let (_, body) = env.as4_send(&peer, &h, &xml, &new_message_id()).await;
    assert!(body.contains("eb:Receipt") && !body.contains("duplicate key"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 1);
}

/// A sender's software that sends an invoice again in a new envelope: a valid transmission, delivered, and told to the client.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_received_again_in_a_new_envelope_names_the_first() {
    let env = need_db!(setup("reg_rx_again").await);
    let (_, (_, key)) = env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let xml = invoice(1);
    // Two more of the same, and one with the same number that is another document (another UUID).
    for xml in [&xml, &xml, &xml, &invoice(1)] {
        let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
        let (_, body) = env.as4_send(&peer, &h, xml, &new_message_id()).await;
        assert!(body.contains("eb:Receipt"), "{body}");
    }
    let (_, list) = env.get(&key, "/v1/documents?direction=inbound").await;
    let ids: Vec<&str> = list["items"].as_array().unwrap().iter().rev().map(|d| d["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 4);
    for (n, id) in ids.iter().enumerate() {
        let doc = env.doc(&key, id).await;
        let events = doc["events"].as_array().unwrap();
        let notes: Vec<&str> =
            events.iter().filter(|e| e["event"] == "note").filter_map(|e| e["detail"].as_str()).collect();
        let named = notes.iter().any(|d| d.contains("received before") && d.contains(ids[0]));
        assert_eq!(named, n == 1 || n == 2, "document {n}: {notes:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_inbound_document_is_stored_completely_or_not_at_all() {
    let env = need_db!(setup("reg_rx_atomic").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (msg, xml) = (new_message_id(), invoice(1));
    break_inserts(&env, "jobs").await;
    let (_, body) = env.as4_send(&peer, &h, &xml, &msg).await;
    assert!(!body.contains("eb:Receipt") && !body.contains("simulated outage"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0, "nothing half-stored");
    repair_inserts(&env, "jobs").await;
    // The sender's retry (same MessageId) is then processed normally.
    let (_, body) = env.as4_send(&peer, &h, &xml, &msg).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind IN ('report', 'mls')").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submission_is_stored_completely_or_not_at_all() {
    let env = need_db!(setup("reg_tx_atomic").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let xml = invoice(1);
    break_inserts(&env, "jobs").await;
    let (code, v) = env.submit(&ka, &xml, Some("k1")).await;
    assert!(code >= 500, "{code} {v}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0, "no document without its jobs");
    repair_inserts(&env, "jobs").await;
    let (code, v) = env.submit(&ka, &xml, Some("k1")).await;
    assert_eq!(code, 202, "{v}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report')").await, 2);
}

async fn submit_many(env: &Env, key: &str, xml: &str, idem: impl Fn(usize) -> String) -> Vec<(u16, String)> {
    let mut set = tokio::task::JoinSet::new();
    for i in 0..8 {
        let (http, url, key, xml, idem) =
            (env.http.clone(), format!("{}/v1/documents", env.api), key.to_string(), xml.to_string(), idem(i));
        set.spawn(async move {
            let r = http
                .post(url)
                .bearer_auth(key)
                .header("Content-Type", "application/xml")
                .header("Idempotency-Key", idem)
                .body(xml)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        });
    }
    set.join_all().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_submissions_of_one_invoice_are_accepted_once() {
    let env = need_db!(setup("reg_tx_race").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let xml = invoice(1);
    // Eight different idempotency keys, one invoice UUID.
    let answers = submit_many(&env, &ka, &xml, |i| format!("key-{i}")).await;
    let accepted = answers.iter().filter(|(c, _)| *c == 202).count();
    assert_eq!(accepted, 1, "{answers:?}");
    assert!(answers.iter().all(|(c, _)| *c == 202 || *c == 409), "{answers:?}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    // Eight retries with one idempotency key: one document, never a 500.
    let xml = invoice(2);
    let answers = submit_many(&env, &ka, &xml, |_| "same-key".into()).await;
    assert!(answers.iter().all(|(c, _)| *c == 202 || *c == 200), "{answers:?}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 2);
}

// ---- validator outage ------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_validator_outage_is_a_retry_not_a_rejection() {
    let (l, url) = bind().await;
    serve(l, Router::new().route("/validate", post(|| async { (axum::http::StatusCode::BAD_GATEWAY, "down") })));
    let env = need_db!(setup_with("reg_validator", |c| c.validator_url = Some(format!("{url}/validate"))).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, v) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 503, "{v}");
    // Inbound: the sender is told to retry; nothing is rejected, reported or answered with an MLS.
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (code, body) = env.as4_send(&peer, &h, &invoice(2), &new_message_id()).await;
    assert!(!body.contains("eb:Receipt"), "{code} {body}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

// ---- CRL availability and integrity ---------------------------------------------------------------------------

type CrlAnswer = Arc<Mutex<(u16, Vec<u8>)>>;

async fn crl_server(answer: CrlAnswer) -> String {
    let (l, url) = bind().await;
    let app = Router::new().route(
        "/ap.crl",
        get(move || {
            let a = answer.clone();
            async move {
                let (code, body) = a.lock().unwrap().clone();
                (axum::http::StatusCode::from_u16(code).unwrap(), body)
            }
        }),
    );
    serve(l, app);
    format!("{url}/ap.crl")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crl_outage_delays_delivery_instead_of_failing_it() {
    let ca = TestCa::new("Test Peppol AP CA");
    let answer: CrlAnswer = Arc::new(Mutex::new((503, b"maintenance".to_vec())));
    let crl_url = crl_server(answer.clone()).await;
    let (receiver_cert, _) = ca.issue_with("POP000500", 50, Some(&crl_url), None);
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&dir, json!({ BUYER: { "url": "http://127.0.0.1:9/as4", "cert_pem": receiver_cert } }).to_string())
        .unwrap();
    let env = need_db!(
        setup_with("reg_crl_outage", |c| {
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.revocation_check = true;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.run_jobs().await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["state"], "validated", "retried later, not failed: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_crl_answer_is_never_cached() {
    let ca = TestCa::new("Test Peppol AP CA");
    let answer: CrlAnswer = Arc::new(Mutex::new((200, b"<html>captive portal</html>".to_vec())));
    let crl_url = crl_server(answer.clone()).await;
    let (cert, _) = ca.issue_with("POP000500", 50, Some(&crl_url), None);
    let cert = peppol::cert::Cert::from_pem(&cert).unwrap();
    let env = need_db!(
        setup_with("reg_crl_poison", |c| {
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.revocation_check = true;
        })
        .await
    );
    let trust = async || fiscenvo_asp::transport::trust(&env.st, env.st.ap_trust.as_ref(), &cert).await.is_ok();
    assert!(!trust().await);
    // The distribution point recovers: the next check uses the real CRL at once.
    *answer.lock().unwrap() = (200, ca.crl(&[]));
    assert!(trust().await);
    // A CRL signed by someone else is not cached over the good one either.
    let other = TestCa::new("Somebody");
    *answer.lock().unwrap() = (200, other.crl(&[50]));
    assert!(trust().await);
}

// ---- jobs that die on their last attempt ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_whose_worker_died_on_the_last_attempt_still_gets_its_final_state() {
    let env = need_db!(setup("reg_jobs_dead").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = Uuid::parse_str(d["id"].as_str().unwrap()).unwrap();
    sqlx::query("UPDATE jobs SET attempts = max_attempts, locked_until = now() - interval '1 minute' WHERE kind = 'report' AND ref_id = $1")
        .bind(id)
        .execute(&env.st.db)
        .await
        .unwrap();
    env.run_jobs().await;
    let d = env.doc(&ka, &id.to_string()).await;
    assert_eq!(
        (d["fta_state"].as_str(), d["failure"]["code"].as_str()),
        (Some("failed"), Some("service_error")),
        "{d}"
    );
}

// ---- SSRF through SMP endpoints --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_address_from_the_directory_is_never_called() {
    let (cert, _) = self_signed("POP000500");
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    std::fs::write(
        &dir,
        json!({ BUYER: { "url": "http://169.254.169.254/latest/meta-data", "cert_pem": cert } }).to_string(),
    )
    .unwrap();
    let env = need_db!(
        setup_with("reg_ssrf", |c| {
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
            c.allow_private_network = false;
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.run_jobs().await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(v.to_string().contains("not a public address"), "{v}");
}

// ---- body limits ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documents_up_to_max_document_bytes_are_accepted() {
    let env = need_db!(setup("reg_body_limit").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    // 3 MB (MAX_DOCUMENT_BYTES is 5 MiB here; the framework default is 2 MiB).
    let big = invoice(1).replacen(
        "<cbc:DocumentCurrencyCode>",
        &format!("<cbc:Note>{}</cbc:Note><cbc:DocumentCurrencyCode>", "x".repeat(3 * 1024 * 1024)),
        1,
    );
    let (code, v) = env.submit(&ka, &big, None).await;
    assert_eq!(code, 202, "{}", v.to_string().chars().take(300).collect::<String>());
}

// ---- response size limits ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_endless_answer_from_a_receiving_access_point_is_cut_off() {
    let (l, url) = bind().await;
    serve(
        l,
        Router::new().route(
            "/as4",
            post(|| async { ([("content-type", "application/soap+xml")], vec![b' '; 40 * 1024 * 1024]) }),
        ),
    );
    let (cert, _) = self_signed("POP000500");
    let dir = std::env::temp_dir().join(format!("asp-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&dir, json!({ BUYER: { "url": format!("{url}/as4"), "cert_pem": cert } }).to_string()).unwrap();
    let env = need_db!(
        setup_with("reg_resp_cap", |c| {
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    env.submit(&ka, &invoice(1), None).await;
    env.run_jobs().await;
    let (err,): (Option<String>,) =
        sqlx::query_as("SELECT last_error FROM jobs WHERE kind = 'send'").fetch_one(&env.st.db).await.unwrap();
    assert!(err.as_deref().unwrap_or("").contains("response too large"), "{err:?}");
}

// ---- the envelope must say what the invoice says ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_for_someone_else_inside_an_envelope_for_our_participant_is_rejected() {
    let env = need_db!(setup("reg_sbdh_ubl").await);
    let (_, (_, kb)) = env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let other_buyer = invoice(1).replace("1007654321</cbc:EndpointID>", "1000000099</cbc:EndpointID>");
    env.as4_send(&peer, &h, &other_buyer, &new_message_id()).await;
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let doc = &inbox["items"][0];
    assert_eq!(doc["state"], "rejected", "{inbox}");
    assert!(doc["errors"].to_string().contains("asp-sbdh"), "{doc}");
}

// ---- status state machine -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_confirmed_before_delivery_does_not_say_delivered() {
    let env = need_db!(setup("reg_status_early").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    // The FTA confirms before the buyer's access point has the invoice.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'send'")
        .execute(&env.st.db)
        .await
        .unwrap();
    for _ in 0..40 {
        jobs_round(&env).await;
        if env.doc(&ka, &id).await["fta_state"] == "accepted" {
            break;
        }
    }
    let v = env.doc(&ka, &id).await;
    assert_eq!((v["fta_state"].as_str(), v["status"].as_str()), (Some("accepted"), Some("submitted")), "{v}");
}

async fn jobs_round(env: &Env) {
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repeated_or_late_mls_does_not_rewrite_a_delivered_document() {
    let env = need_db!(setup("reg_status_mls").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    let (sbdh, _) = ids(&env, &id).await;
    // The buyer's access point is our own (seat POP000001).
    for code in [Code::Accepted, Code::Accepted, Code::Rejected] {
        let (h, x) = mls_message("000001", &sbdh, code);
        env.as4_send(env.st.ap.as_deref().unwrap(), &h, &x, &new_message_id()).await;
    }
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["state"], "delivered", "{v}");
    let delivered = v["events"].as_array().unwrap().iter().filter(|e| e["event"] == "delivered").count();
    assert_eq!(delivered, 1, "{v}");
}

// ---- SML faults ------------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sml_faults_are_read_not_guessed_from_words() {
    let answer: CrlAnswer = Arc::new(Mutex::new((500, vec![])));
    let (l, url) = bind().await;
    let a = answer.clone();
    serve(
        l,
        Router::new().route(
            "/manageparticipantidentifier",
            post(move || {
                let a = a.clone();
                async move {
                    let (code, body) = a.lock().unwrap().clone();
                    (axum::http::StatusCode::from_u16(code).unwrap(), body)
                }
            }),
        ),
    );
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("reg_sml", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.sml_smp_id = Some("SMP-1".into());
            c.sml_api_url = Some(url.clone());
        })
        .await
    );
    let p = peppol::sbdh::Id::participant(SELLER);
    let fault = |kind: &str, text: &str| {
        format!("<?xml version=\"1.0\"?><S:Envelope xmlns:S=\"http://schemas.xmlsoap.org/soap/envelope/\"><S:Body><S:Fault><faultcode>S:Client</faultcode><faultstring>{text}</faultstring><detail><ns2:{kind} xmlns:ns2=\"http://busdox.org/serviceMetadata/locator/1.0/\"><FaultMessage>{text}</FaultMessage></ns2:{kind}></detail></S:Fault></S:Body></S:Envelope>").into_bytes()
    };
    // The identifier belongs to another SMP: not "registered".
    *answer.lock().unwrap() = (500, fault("BadRequestFault", "The identifier 0235:1001234567 already exists"));
    assert!(fiscenvo_asp::sml::manage(&env.st, true, &p).await.is_err());
    // A wrong URL's 404 page is not "already deleted".
    *answer.lock().unwrap() = (404, b"<html>Not Found</html>".to_vec());
    assert!(fiscenvo_asp::sml::manage(&env.st, false, &p).await.is_err());
    let impostor = String::from_utf8(fault("NotFoundFault", "not found"))
        .unwrap()
        .replace("http://busdox.org/serviceMetadata/locator/1.0/", "urn:other");
    *answer.lock().unwrap() = (500, impostor.into_bytes());
    assert!(fiscenvo_asp::sml::manage(&env.st, false, &p).await.is_err());
    // The SML's own NotFoundFault on delete is.
    *answer.lock().unwrap() = (500, fault("NotFoundFault", "not found"));
    assert!(fiscenvo_asp::sml::manage(&env.st, false, &p).await.is_ok());
}

// ---- participants -----------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_that_is_not_registered_cannot_send_or_receive() {
    let env = need_db!(setup("reg_part_status").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    for status in ["failed", "deleting", "pending"] {
        sqlx::query("UPDATE participants SET status = $1").bind(status).execute(&env.st.db).await.unwrap();
        assert_eq!(env.submit(&ka, &invoice(1), None).await.0, 403, "{status}");
        let peer = self_signed_credentials("POP000222");
        let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
        let (_, body) = env.as4_send(&peer, &h, &invoice(2), &new_message_id()).await;
        assert!(body.contains("PEPPOL:NOT_SERVICED"), "{status}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claimed_tin_does_nothing_until_the_operator_verifies_it() {
    let env = need_db!(setup("reg_part_verify").await);
    let (_, ka) = env.client("Falcon Trading", ALL).await;
    let (code, p) = env
        .call(&ka, reqwest::Method::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "Falcon"})))
        .await;
    assert_eq!(code, 201, "{p}");
    assert_eq!(p["status"], "unverified");
    env.run_jobs().await;
    let pid = p["id"].as_str().unwrap();
    assert_eq!(env.get(&ka, &format!("/v1/participants/{pid}")).await.1["status"], "unverified", "not in the SML");
    assert_eq!(env.submit(&ka, &invoice(1), None).await.0, 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_registration_does_not_bring_back_a_deleted_participant() {
    let env = need_db!(setup("reg_part_race").await);
    let (client, ka) = env.client("Falcon Trading", ALL).await;
    let pid = Uuid::new_v4();
    sqlx::query("INSERT INTO participants (id, client_id, scheme, value, name, status) VALUES ($1, $2, '0235', $3, 'Falcon', 'pending')")
        .bind(pid)
        .bind(client)
        .bind(SELLER)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::pipeline::JOB_SMP_REGISTER, pid, 3600).await.unwrap();
    assert_eq!(env.call(&ka, reqwest::Method::DELETE, &format!("/v1/participants/{pid}"), None).await.0, 202);
    assert_eq!(env.call(&ka, reqwest::Method::DELETE, &format!("/v1/participants/{pid}"), None).await.0, 404, "once");
    // The delete runs first, then the delayed registration.
    env.run_jobs().await;
    sqlx::query("UPDATE jobs SET run_at = now() WHERE done_at IS NULL").execute(&env.st.db).await.unwrap();
    env.run_jobs().await;
    let (status,): (String,) =
        sqlx::query_as("SELECT status FROM participants WHERE id = $1").bind(pid).fetch_one(&env.st.db).await.unwrap();
    assert_eq!(status, "deleted");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_delete'").await, 1);
}

// ---- scopes ----------------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_only_key_cannot_acknowledge() {
    let env = need_db!(setup("reg_ack_scope").await);
    let (_, (b, kb)) = env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    env.as4_send(&peer, &h, &invoice(1), &new_message_id()).await;
    let bad = invoice(2).replace("<cbc:IssueDate>2026-12-15", "<cbc:IssueDate>15.12.2026");
    let h2 = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    env.as4_send(&peer, &h2, &bad, &new_message_id()).await;
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let find = |state: &str| {
        inbox["items"].as_array().unwrap().iter().find(|d| d["state"] == state).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (good, rejected) = (find("validated"), find("rejected"));
    let reader = env.key(b, &["documents:read"]).await;
    let env = &env;
    let ack = |key: String, id: String| async move {
        env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{id}/acknowledge"), None).await.0
    };
    assert_eq!(ack(reader, good.clone()).await, 403);
    assert_eq!(ack(kb.clone(), rejected).await, 409);
    assert_eq!(ack(kb, good).await, 200);
}

// ---- rejected submissions are not archived for years ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_non_invoice_is_kept_for_days_not_years() {
    let env = need_db!(setup("reg_reject_retention").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    assert_eq!(env.submit(&ka, "not xml at all", None).await.0, 422);
    let n = env.count("SELECT count(*) FROM documents WHERE retain_until < now() + interval '31 days'").await;
    assert_eq!(n, 1);
}

// ---- no RSA work for strangers; at the endpoint ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stranger_gets_an_unsigned_error() {
    let env = need_db!(setup("reg_unsigned").await);
    let junk = format!("<S12:Envelope xmlns:S12=\"{}\"><S12:Header/><S12:Body/></S12:Envelope>", peppol::as4::S12);
    let (code, body) = env.as4_post(peppol::as4::SOAP_CT, junk.into_bytes()).await;
    assert_eq!(code, 200);
    assert!(body.contains("eb:Error") && !body.contains("ds:Signature"), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_characters_in_a_mime_header_get_a_well_formed_error() {
    let env = need_db!(setup("reg_mime_ctl").await);
    let body = b"--b\r\nContent-Type: application/soap+xml\r\n\r\n<x/>\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-ID: <p@x>\r\nContent-Transfer-Encoding: \x01\r\n\r\nzz\r\n--b--\r\n";
    let (_, answer) = env.as4_post("multipart/related; boundary=b; type=\"application/soap+xml\"", body.to_vec()).await;
    assert!(peppol::xml::Document::parse(&answer).is_ok() && answer.contains("eb:Error"), "{answer:?}");
}

// ---- CRL outage inbound -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_whose_crl_cannot_be_fetched_is_asked_to_retry_not_refused() {
    let ca = TestCa::new("Test Peppol AP CA");
    let answer: CrlAnswer = Arc::new(Mutex::new((503, b"down".to_vec())));
    let crl_url = crl_server(answer.clone()).await;
    let (pc, pk) = ca.issue_with("POP000222", 70, Some(&crl_url), None);
    let peer = peppol::cert::Credentials::from_pem(&pc, &pk).unwrap();
    let env = need_db!(
        setup_with("reg_crl_inbound", |c| {
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.revocation_check = true;
        })
        .await
    );
    env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (code, body) = env.as4_send(&peer, &h, &invoice(1), &new_message_id()).await;
    assert_eq!(code, 503, "{body}");
    // Once the CRL is there, the same sender is accepted.
    *answer.lock().unwrap() = (200, ca.crl(&[]));
    let (code, body) = env.as4_send(&peer, &h, &invoice(1), &new_message_id()).await;
    assert!(code == 200 && body.contains("eb:Receipt"), "{body}");
}

// ---- an MLS addressed to another service provider -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_mls_for_another_service_provider_is_ignored() {
    let env = need_db!(setup("reg_mls_receiver").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    let (sbdh, _) = ids(&env, &id).await;
    let (h, x) = mls_message("000001", &sbdh, Code::Rejected);
    let x = x.replace("schemeID=\"0242\">000001<", "schemeID=\"0242\">000999<");
    assert!(x.contains(">000999<"), "{x}");
    let (code, body) = env.as4_send(env.st.ap.as_deref().unwrap(), &h, &x, &new_message_id()).await;
    // Per SPOG on MLS 1.0.0 §6.3.3, semantic MLS payload mismatches are receipted and ignored.
    assert_eq!(code, 200);
    assert!(body.contains("eb:Receipt"), "{body}");
    // So is one whose payload names another sender than its envelope, its certificate or both, or a code that is none.
    let (h, x) = mls_message("000001", &sbdh, Code::Rejected);
    let (h_foreign, x_foreign) = mls_message("000999", &sbdh, Code::Rejected);
    for (h, x) in [(&h, &x_foreign), (&h_foreign, &x), (&h_foreign, &x_foreign), (&h, &x.replace(">RE<", ">XX<"))] {
        let mut h = h.clone();
        h.instance_id = Uuid::new_v4().to_string();
        let (_, body) = env.as4_send(env.st.ap.as_deref().unwrap(), &h, x, &new_message_id()).await;
        assert!(body.contains("eb:Receipt"), "{body}");
    }
    // Addressed to another provider, or under another process, the message itself is refused.
    let mut elsewhere = h.clone();
    elsewhere.receiver.value = "0242:000999".into();
    let (_, body) = env.as4_send(env.st.ap.as_deref().unwrap(), &elsewhere, &x, &new_message_id()).await;
    assert!(body.contains("NOT_SERVICED"), "{body}");
    let mut process = h.clone();
    process.process.value.push('x');
    let (_, body) = env.as4_send(env.st.ap.as_deref().unwrap(), &process, &x, &new_message_id()).await;
    assert_eq!(ebms_code(&body).as_deref(), Some("EBMS:0003"), "{body}");
    assert_eq!(env.doc(&ka, &id).await["state"], "sent");
}

// ---- a report is not sent again ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reported_document_is_not_reported_again() {
    let env = need_db!(setup_with("reg_report_once", |c| c.report_only_endpoints = vec![BUYER.into()]).await);
    // Only the seller is ours, and the buyer is report-only: corner 5 gets exactly one TDD.
    let (a, ka) = env.client("Falcon Trading", ALL).await;
    env.registered(a, SELLER).await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = Uuid::parse_str(d["id"].as_str().unwrap()).unwrap();
    env.until("confirmed", async || env.doc(&ka, &id.to_string()).await["fta_state"] == "accepted").await;
    let before = env.c5.received.lock().unwrap().len();
    assert_eq!(before, 1);
    // A second report job (a retry after the transition was recorded, or a duplicate) sends nothing.
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::pipeline::JOB_REPORT, id, 0).await.unwrap();
    env.run_jobs().await;
    assert_eq!(env.c5.received.lock().unwrap().len(), before);
}

// ---- the archive export is streamed -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_archive_export_is_streamed() {
    let env = need_db!(setup("reg_export_stream").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    for n in 1..=3 {
        assert_eq!(env.submit(&ka, &invoice(n), None).await.0, 202);
    }
    let res = env
        .http
        .get(format!("{}/v1/archive/export?{}", env.api, common::around_now()))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap();
    assert_eq!(res.content_length(), None, "not buffered into one body");
    assert_eq!(res.text().await.unwrap().lines().count(), 3);
}

// ---- Peppol Reporting scheduling and purging ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reporting_period_is_queued_with_its_job_or_not_at_all() {
    let env = need_db!(setup("reg_report_schedule").await);
    break_inserts(&env, "jobs").await;
    assert!(fiscenvo_asp::peppol_reporting::schedule(&env.st).await.is_err());
    assert_eq!(env.count("SELECT count(*) FROM peppol_reports").await, 0, "no period row without its job");
    repair_inserts(&env, "jobs").await;
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'peppol_report'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn purging_also_removes_old_delivery_records() {
    let env = need_db!(setup_with("reg_purge", |c| c.purge_expired = true).await);
    // Old records sit in monthly partitions (migration 0005); a month goes whole once it is past 90 days.
    common::monthly_partitions(&env.st.db, 6).await;
    let (a, _) = env.client("A", ALL).await;
    sqlx::query("INSERT INTO webhook_events (id, client_id, event, payload, created_at) VALUES ($1, $2, 'x', '\\x00', now() - interval '130 days')")
        .bind(Uuid::new_v4())
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, max_attempts, done_at) VALUES ('webhook', $1, 1, now() - interval '130 days')",
    )
    .bind(Uuid::new_v4())
    .execute(&env.st.db)
    .await
    .unwrap();
    // Finished jobs leave the queue for the history (the leader's hourly "partitions" task), then age out.
    assert_eq!(fiscenvo_asp::partitions::move_finished_jobs(&env.st.db).await.unwrap(), 1);
    fiscenvo_asp::archive::purge_expired(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM webhook_events").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM jobs").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM job_history").await, 0);
}

// ---- the public SMP signs each answer once -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn smp_answers_are_signed_once_and_served_from_the_cache() {
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("reg_smp_cache", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.smp_public_url = Some("https://smp.example.ae".into());
        })
        .await
    );
    env.seller_and_buyer().await;
    let (l, url) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(env.st.clone()));
    let doctype = peppol::sbdh::Id::new(
        peppol::smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1*::2.1",
    );
    let path = peppol::smp::service_metadata_url(&url, &peppol::sbdh::Id::participant(SELLER), &doctype);
    for _ in 0..3 {
        let res = env.http.get(&path).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert!(res.text().await.unwrap().contains("SignedServiceMetadata"));
    }
    assert_eq!(env.st.cache.local_len(), 1);
    // What is not published is not found, whatever part of the question is wrong.
    let other = peppol::sbdh::Id::participant("0235:1009999999");
    for path in [
        peppol::smp::service_metadata_url(&url, &other, &doctype),
        peppol::smp::service_group_url(&url, &other),
        path.replace("ae-1", "ae-2"),
        format!("{}/services/none", peppol::smp::service_group_url(&url, &peppol::sbdh::Id::participant(SELLER))),
    ] {
        assert_eq!(env.http.get(&path).send().await.unwrap().status(), 404, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_spid_smp_answer_names_the_canonical_identifier_whatever_the_request_spelling() {
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("reg_smp_spid", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.smp_public_url = Some("https://smp.example.ae".into());
        })
        .await
    );
    let (l, url) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(env.st.clone()));
    let spid = format!("0242:{}", env.st.spid);
    let doctype = peppol::smp::encode(&peppol::mls::document_type());
    // The answer is signed once and shared: an unauthenticated caller's spelling must not end up in it.
    for scheme in ["ISO6523-ACTORID-UPIS", "iso6523-actorid-upis"] {
        let res = env.http.get(format!("{url}/{scheme}%3A%3A{}/services/{doctype}", spid.replace(':', "%3A"))).send();
        let body = res.await.unwrap().text().await.unwrap();
        assert!(body.contains(r#"scheme="iso6523-actorid-upis">"#), "{scheme}: {body}");
        assert!(!body.contains("ISO6523-ACTORID-UPIS"), "{scheme}: {body}");
    }
}

// ---- concurrency and time limits on the public listeners -------------------------------------------------------

/// Opens a request that announces a body and then sends nothing (a slow or stalled sender).
async fn stalled_request(base: &str, path: &str) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut s = tokio::net::TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
    s.write_all(
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/soap+xml\r\nContent-Length: 1000\r\n\r\n<"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saturated_listener_answers_busy_and_a_stalled_sender_is_cut_off() {
    let env = need_db!(
        setup_with("reg_limits", |c| {
            c.max_concurrent_requests = 1;
            c.request_timeout = std::time::Duration::from_secs(2);
        })
        .await
    );
    let base = env.as4.trim_end_matches("/as4").to_string();
    let mut held = stalled_request(&base, "/as4").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (code, _) = env.as4_post(peppol::as4::SOAP_CT, b"<x/>".to_vec()).await;
    assert_eq!(code, 503, "the only slot is taken");
    // The stalled request is answered 408 when its time is up, and the slot is free again.
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; 256];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), held.read(&mut buf)).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 408"), "{}", String::from_utf8_lossy(&buf[..n]));
    let (code, _) = env.as4_post(peppol::as4::SOAP_CT, b"<x/>".to_vec()).await;
    assert_eq!(code, 200);
}

#[tokio::test]
async fn sml_id_without_credentials_cannot_silently_register_locally() {
    let env = need_db!(
        setup_with("reg_sml_missing", |c| {
            c.sml_smp_id = Some("missing".into());
            c.sml_api_url = Some("https://127.0.0.1:1".into());
        })
        .await
    );
    let p = peppol::sbdh::Id::participant(SELLER);
    assert!(matches!(fiscenvo_asp::sml::manage(&env.st, true, &p).await, Err((false, _))));
}
