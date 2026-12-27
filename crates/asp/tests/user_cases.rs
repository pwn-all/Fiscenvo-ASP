//! User cases: every flow a client company (through Fiscenvo or an ERP) and the operator go through, end to
//! end over real HTTP and AS4, with the job worker driven by the test.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use common::*;
use fiscenvo_asp::config::Directory;
use fiscenvo_asp::crypto;
use fiscenvo_asp::fake_peer::FakePeer;
use peppol::cert::Credentials;
use peppol::mls::Code;
use peppol::sbdh::Id;
use peppol::testpki::self_signed;
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

fn credit_note(n: u32) -> String {
    fixture("credit-note.xml")
        .replace("0c8e5a2b-7d41-4f6e-9a3b-5e2d1c0b9a87", &Uuid::new_v4().to_string())
        .replace("CN-2026-0001", &format!("CN-2026-{n:04}"))
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// A static directory file with these entries.
fn directory(entries: Value) -> Directory {
    let path = std::env::temp_dir().join(format!("asp-uc-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&path, entries.to_string()).unwrap();
    Directory::Static { path: path.to_string_lossy().into() }
}

/// A corner 5 of our own that keeps what it gets and never confirms (the test sends corner 5's MLS itself).
async fn quiet_c5() -> (FakePeer, Credentials, String, String) {
    let (cert, key) = self_signed("POP000773");
    let creds = Credentials::from_pem(&cert, &key).unwrap();
    let peer = FakePeer::new(Credentials::from_pem(&cert, &key).unwrap(), None);
    let (l, url) = bind().await;
    serve(l, peer.clone().router());
    (peer, creds, format!("{url}/as4"), cert)
}

async fn ids(env: &Env, id: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT sbdh_instance_id, tdd_instance_id FROM documents WHERE id = $1")
        .bind(Uuid::parse_str(id).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap()
}

fn events(v: &Value) -> Vec<String> {
    v["events"]
        .as_array()
        .map(|a| a.iter().map(|e| e["event"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

async fn submitted(env: &Env, key: &str, xml: &str) -> String {
    let (code, d) = env.submit(key, xml, None).await;
    assert_eq!(code, 202, "{d}");
    d["id"].as_str().unwrap().to_string()
}

// ---- Clients and API keys -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operator_creates_a_client_and_keys_and_a_key_is_rotated_then_revoked() {
    let env = need_db!(setup("uc_keys").await);
    fiscenvo_asp::cli::command(&env.st, "client-create", &args(&["Acme Trading"])).await.unwrap();
    let (client,): (Uuid,) =
        sqlx::query_as("SELECT id FROM clients WHERE name = 'Acme Trading'").fetch_one(&env.st.db).await.unwrap();
    // key-create stores only the hash, with the scopes asked for (all by default); unknown scopes are refused.
    let c = client.to_string();
    fiscenvo_asp::cli::command(&env.st, "key-create", &args(&[&c, "documents:read", "reporting"])).await.unwrap();
    fiscenvo_asp::cli::command(&env.st, "key-create", &args(&[&c])).await.unwrap();
    let scopes: Vec<(Vec<String>, Option<String>)> =
        sqlx::query_as("SELECT scopes, label FROM api_keys WHERE client_id = $1 ORDER BY array_length(scopes, 1)")
            .bind(client)
            .fetch_all(&env.st.db)
            .await
            .unwrap();
    assert_eq!(scopes[0], (vec!["documents:read".to_string()], Some("reporting".to_string())));
    assert_eq!(scopes[1].0.len(), 6);
    let e = fiscenvo_asp::cli::command(&env.st, "key-create", &args(&[&c, "documents:read,admin"])).await;
    assert!(e.unwrap_err().contains("unknown scope admin"));
    assert!(fiscenvo_asp::cli::command(&env.st, "key-create", &args(&["not-a-uuid"])).await.is_err());

    // The client uses a key; rotation: a second key works, the first is revoked and stops working at once.
    let old = env.key(client, ALL).await;
    let (code, me) = env.get(&old, "/v1/me").await;
    assert_eq!(code, 200, "{me}");
    assert_eq!((me["name"].as_str(), me["scopes"].as_array().unwrap().len()), (Some("Acme Trading"), 6));
    let new = env.key(client, ALL).await;
    let old_id = old.split('_').nth(1).unwrap();
    assert_eq!(me["key_id"], old_id);
    fiscenvo_asp::cli::command(&env.st, "key-revoke", &args(&[old_id])).await.unwrap();
    assert_eq!(env.get(&old, "/v1/me").await.0, 401);
    assert_eq!(env.get(&new, "/v1/me").await.0, 200);
    assert!(fiscenvo_asp::cli::command(&env.st, "key-revoke", &args(&[old_id])).await.is_err(), "once");
    // A disabled client's keys stop working; the usage line is answered for unknown commands.
    sqlx::query("UPDATE clients SET disabled = true WHERE id = $1").bind(client).execute(&env.st.db).await.unwrap();
    assert_eq!(env.get(&new, "/v1/me").await.0, 401);
    assert!(fiscenvo_asp::cli::command(&env.st, "frobnicate", &[]).await.unwrap_err().contains("usage"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_without_a_valid_key_are_refused() {
    let env = need_db!(setup("uc_auth").await);
    let (_, key) = env.client("A", ALL).await;
    assert_eq!(env.http.get(format!("{}/v1/me", env.api)).send().await.unwrap().status(), 401);
    // The same key id with one secret digit changed.
    let flipped = format!("{}{}", &key[..key.len() - 1], if key.ends_with('0') { '1' } else { '0' });
    for bad in ["", "fasp_000000000000_00", &key.replace("fasp_", "Basic "), &flipped] {
        assert_eq!(env.get(bad, "/v1/me").await.0, 401, "{bad}");
    }
    let (code, v) = env.get("fasp_000000000000_00", "/v1/me").await;
    assert_eq!((code, v["error"].as_str()), (401, Some("unauthorized")));
}

// ---- Participants ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_participant_is_claimed_verified_registered_and_removed() {
    let env = need_db!(setup("uc_participant").await);
    let (_, ka) = env.client("Falcon", ALL).await;
    let (code, p) = env
        .call(
            &ka,
            M::POST,
            "/v1/participants",
            Some(json!({"identifier": SELLER, "name": " Falcon ", "country": "ae"})),
        )
        .await;
    assert_eq!(code, 201, "{p}");
    assert_eq!(
        (p["status"].as_str(), p["name"].as_str(), p["country"].as_str()),
        (Some("unverified"), Some("Falcon"), Some("AE"))
    );
    let pid = p["id"].as_str().unwrap().to_string();
    assert_eq!(env.get(&ka, "/v1/participants").await.1["items"].as_array().unwrap().len(), 1);
    fiscenvo_asp::cli::verify_participant(&env.st, Uuid::parse_str(&pid).unwrap(), &Default::default()).await.unwrap();
    assert_eq!(env.get(&ka, &format!("/v1/participants/{pid}")).await.1["status"], "pending");
    env.until("registered", async || {
        env.get(&ka, &format!("/v1/participants/{pid}")).await.1["status"] == "registered"
    })
    .await;
    let v = env.get(&ka, &format!("/v1/participants/{pid}")).await.1;
    assert!(v["status_detail"].as_str().unwrap().contains("recorded locally"), "{v}");
    // Now it sends.
    let xml = invoice(1).replace("1007654321</cbc:EndpointID>", "9900000099</cbc:EndpointID>");
    assert_eq!(env.submit(&ka, &xml, None).await.0, 202);
    // Removal: deleting (sending stops at once), then deleted; listed no more; once.
    assert_eq!(env.call(&ka, M::DELETE, &format!("/v1/participants/{pid}"), None).await.0, 202);
    assert_eq!(env.get(&ka, &format!("/v1/participants/{pid}")).await.1["status"], "deleting");
    assert_eq!(
        env.submit(&ka, &invoice(2).replace("1007654321</cbc:EndpointID>", "9900000099</cbc:EndpointID>"), None)
            .await
            .0,
        403
    );
    env.until("deleted", async || env.get(&ka, &format!("/v1/participants/{pid}")).await.1["status"] == "deleted")
        .await;
    assert_eq!(env.get(&ka, "/v1/participants").await.1["items"].as_array().unwrap().len(), 0);
    assert_eq!(env.call(&ka, M::DELETE, &format!("/v1/participants/{pid}"), None).await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tin_is_verified_for_one_client_only_and_unverified_claims_are_simply_removed() {
    let env = need_db!(setup("uc_participant_claims").await);
    let (_, ka) = env.client("Falcon", ALL).await;
    let (_, kb) = env.client("Squatter", ALL).await;
    let (ca, a) =
        env.call(&ka, M::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "Falcon"}))).await;
    let (cb, b) =
        env.call(&kb, M::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "Falcon"}))).await;
    assert_eq!((ca, cb), (201, 201), "an unverified claim blocks nobody");
    assert_eq!(
        env.call(&ka, M::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "x"}))).await.0,
        409
    );
    let a = Uuid::parse_str(a["id"].as_str().unwrap()).unwrap();
    let b = Uuid::parse_str(b["id"].as_str().unwrap()).unwrap();
    fiscenvo_asp::cli::verify_participant(&env.st, a, &Default::default()).await.unwrap();
    assert!(
        fiscenvo_asp::cli::verify_participant(&env.st, b, &Default::default())
            .await
            .unwrap_err()
            .contains("another client")
    );
    assert!(
        fiscenvo_asp::cli::verify_participant(&env.st, a, &Default::default())
            .await
            .unwrap_err()
            .contains("no unverified")
    );
    let (_, kc) = env.client("Late", ALL).await;
    assert_eq!(
        env.call(&kc, M::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "x"}))).await.0,
        409
    );
    // The squatter's claim goes at once (it was never in the SML): no job.
    assert_eq!(env.call(&kb, M::DELETE, &format!("/v1/participants/{b}"), None).await.0, 204);
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_delete'").await, 0);
    // A client cannot see or remove another's participant.
    assert_eq!(env.get(&kb, &format!("/v1/participants/{a}")).await.0, 404);
    assert_eq!(env.call(&kb, M::DELETE, &format!("/v1/participants/{a}"), None).await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn participant_input_is_checked() {
    let env = need_db!(setup("uc_participant_input").await);
    let (_, ka) = env.client("Falcon", ALL).await;
    for body in [
        json!({"identifier": "0088:1001234567", "name": "x"}),
        json!({"identifier": "0235:2001234567", "name": "x"}),
        json!({"identifier": "0235:100123456", "name": "x"}),
        json!({"identifier": SELLER, "name": "  "}),
        json!({"identifier": SELLER, "name": "x".repeat(301)}),
        json!({"identifier": SELLER, "name": "x", "country": "UAE"}),
        json!({"identifier": SELLER, "name": "x", "country": "a1"}),
    ] {
        assert_eq!(env.call(&ka, M::POST, "/v1/participants", Some(body.clone())).await.0, 400, "{body}");
    }
    // Wrong JSON shapes are refused by the extractor.
    assert!(env.call(&ka, M::POST, "/v1/participants", Some(json!({"identifier": 1}))).await.0 >= 400);
    assert_eq!(env.get(&ka, "/v1/participants/not-a-uuid").await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookup_says_whether_a_receiver_can_get_pint_ae_documents() {
    let env = need_db!(setup("uc_lookup").await);
    let (_, ka) = env.client("Falcon", ALL).await;
    for doc in ["", "&document=invoice", "&document=credit_note"] {
        let (code, v) = env.get(&ka, &format!("/v1/lookup?participant={BUYER}{doc}")).await;
        assert_eq!(code, 200, "{v}");
        assert_eq!((v["reachable"].as_bool(), v["endpoint"].as_str()), (Some(true), Some(env.as4.as_str())));
        assert_eq!(v["access_point"], "POP000001");
    }
    let (_, v) = env.get(&ka, "/v1/lookup?participant=0235:1000000001").await;
    assert_eq!(v["reachable"], false);
    assert!(v["reason"].as_str().unwrap().contains("not in the static directory"));
    assert_eq!(env.get(&ka, &format!("/v1/lookup?participant={BUYER}&document=order")).await.0, 400);
    assert_eq!(env.get(&ka, "/v1/lookup").await.0, 400);
}

// ---- Submitting documents -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_is_validated_sent_reported_confirmed_and_delivered() {
    let env = need_db!(setup("uc_invoice").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    assert_eq!(
        (d["status"].as_str(), d["state"].as_str(), d["kind"].as_str()),
        (Some("submitted"), Some("validated"), Some("invoice"))
    );
    assert_eq!((d["sender"].as_str(), d["receiver"].as_str()), (Some(SELLER), Some(BUYER)));
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent and confirmed by corner 5", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    assert_eq!(env.doc(&ka, &id).await["status"], "accepted");
    // The buyer takes it; its MLS AP makes the invoice delivered.
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let bid = inbox["items"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(env.call(&kb, M::POST, &format!("/v1/documents/{bid}/acknowledge"), None).await.0, 200);
    env.until("delivered", async || env.doc(&ka, &id).await["state"] == "delivered").await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["status"], "delivered");
    let ev = events(&v);
    for e in ["received", "validated", "fta_reported", "fta_accepted", "sent", "delivered"] {
        assert!(ev.contains(&e.to_string()), "{e} in {ev:?}");
    }
    assert!(v["events"].to_string().contains("MLS AP"), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credit_note_is_validated_and_routed_like_an_invoice() {
    let env = need_db!(setup("uc_credit_note").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let id = submitted(&env, &ka, &credit_note(1)).await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["kind"], "credit_note");
    assert!(v["document_type"].as_str().unwrap().contains("CreditNote-2::CreditNote##urn:peppol:pint:billing-1@ae-1"));
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let b = &inbox["items"][0];
    assert_eq!(
        (b["kind"].as_str(), b["number"].as_str(), b["state"].as_str()),
        (Some("credit_note"), Some("CN-2026-0001"), Some("validated"))
    );
    let tdd = env.http.get(format!("{}/v1/documents/{id}/tdd", env.api)).bearer_auth(&ka).send().await.unwrap();
    let tdd = tdd.text().await.unwrap();
    assert!(tdd.contains("<pxs:DocumentTypeCode>381</pxs:DocumentTypeCode>") || tdd.contains(">381<"), "{tdd}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resubmission_is_idempotent_and_a_second_copy_is_refused() {
    let env = need_db!(setup("uc_idempotent").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let xml = invoice(1);
    let (code, d) = env.submit(&ka, &xml, Some("erp-42")).await;
    assert_eq!(code, 202);
    let (code, again) = env.submit(&ka, &xml, Some("erp-42")).await;
    assert_eq!((code, &again["id"]), (200, &d["id"]));
    assert_eq!(env.submit(&ka, &invoice(2), Some("erp-42")).await.0, 409, "same key, other document");
    let (code, v) = env.submit(&ka, &xml, None).await;
    assert_eq!(code, 409, "same UUID without a key");
    assert!(v["message"].as_str().unwrap().contains(d["id"].as_str().unwrap()));
    // A refused document does not block its corrected version.
    let uuid = Uuid::new_v4().to_string();
    let good = invoice(3).replacen(&xml_uuid(&invoice(3)), &uuid, 1);
    let bad = good.replace(">1050.00</cbc:TaxInclusiveAmount>", ">1051.00</cbc:TaxInclusiveAmount>");
    assert_eq!(env.submit(&ka, &bad, None).await.0, 422);
    assert_eq!(env.submit(&ka, &good, None).await.0, 202);
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 3);
}

fn xml_uuid(xml: &str) -> String {
    let i = xml.find("<cbc:UUID>").unwrap() + "<cbc:UUID>".len();
    xml[i..i + 36].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submissions_are_checked_before_anything_is_stored() {
    let env = need_db!(setup("uc_submit_checks").await);
    let ((a, ka), (_, kb)) = env.seller_and_buyer().await;
    let post = |key: &str, ct: &str, body: Vec<u8>, idem: Option<String>| {
        let mut r =
            env.http.post(format!("{}/v1/documents", env.api)).bearer_auth(key).header("Content-Type", ct).body(body);
        if let Some(k) = idem {
            r = r.header("Idempotency-Key", k);
        }
        async move { r.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(post(&ka, "application/json", invoice(1).into_bytes(), None).await, 415);
    assert_eq!(post(&ka, "application/xml", vec![0xff, 0xfe, 0x00], None).await, 400);
    assert_eq!(post(&ka, "text/xml; charset=UTF-8", invoice(1).into_bytes(), Some("k".repeat(201))).await, 400);
    // B is not the seller of the invoice; a read-only key cannot submit.
    assert_eq!(post(&kb, "application/xml", invoice(1).into_bytes(), None).await, 403);
    let reader = env.key(a, &["documents:read"]).await;
    assert_eq!(post(&reader, "application/xml", invoice(1).into_bytes(), None).await, 403);
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    // A refused document is stored (for the client's troubleshooting) with the rule ids.
    let (code, v) =
        env.submit(&ka, &invoice(2).replace("<cbc:IssueDate>2026-12-15", "<cbc:IssueDate>15/12/2026"), None).await;
    assert_eq!(code, 422);
    assert_eq!((v["status"].as_str(), v["fta_state"].as_str()), (Some("rejected"), Some("not_required")));
    assert_eq!(v["errors"][0]["rule"], "asp-ibt-002");
    assert!(v["message"].as_str().unwrap().starts_with("Rejected:"));
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report')").await, 0);
}

// ---- Status transitions, failures and retries ----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_that_keeps_failing_is_retried_and_then_failed() {
    let (cert, _) = self_signed("POP000500");
    let dir = directory(json!({ BUYER: { "url": "http://127.0.0.1:9/as4", "cert_pem": cert } }));
    let env = need_db!(
        setup_with("uc_send_fails", |c| {
            c.directory = dir;
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &ka, &invoice(1)).await;
    env.run_jobs().await;
    let (attempts, err): (i32, Option<String>) =
        sqlx::query_as("SELECT attempts, last_error FROM jobs WHERE kind = 'send'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
    assert!(err.unwrap().contains("AS4 POST"), "a connection error is retried");
    assert_eq!(env.doc(&ka, &id).await["state"], "validated");
    env.until("failed after the last attempt", async || env.doc(&ka, &id).await["state"] == "failed").await;
    let v = env.doc(&ka, &id).await;
    assert_eq!((v["status"].as_str(), v["fta_state"].as_str()), (Some("failed"), Some("not_required")));
    let (attempts, max, done): (i32, i32, bool) =
        sqlx::query_as("SELECT attempts, max_attempts, done_at IS NOT NULL FROM jobs WHERE kind = 'send'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    let budget = fiscenvo_asp::pipeline::JOB_SEND.1;
    assert_eq!((attempts, max, done), (budget, budget, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_corner_5_outage_is_retried_until_the_report_gets_through() {
    // Only the seller is ours and the buyer report-only, so corner 5 gets exactly one Tax Data Document.
    let env = need_db!(setup_with("uc_c5_outage", |c| c.report_only_endpoints = vec![BUYER.into()]).await);
    let (a, ka) = env.client("Falcon Trading", ALL).await;
    env.registered(a, SELLER).await;
    *env.c5.fail_next.lock().unwrap() = 3;
    let id = submitted(&env, &ka, &invoice(1)).await;
    env.until("reported", async || env.doc(&ka, &id).await["fta_state"] != "pending").await;
    let (attempts,): (i32,) = sqlx::query_as("SELECT attempts FROM jobs WHERE kind = 'report' AND ref_id = $1")
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(attempts, 4, "three failures, then success");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_receivers_mls_makes_a_document_delivered_or_failed() {
    let env = need_db!(setup("uc_mls_codes").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let ab = submitted(&env, &ka, &invoice(1)).await;
    let re = submitted(&env, &ka, &invoice(2)).await;
    env.until("both sent", async || {
        env.doc(&ka, &ab).await["state"] == "sent" && env.doc(&ka, &re).await["state"] == "sent"
    })
    .await;
    // The buyer's access point is ours (POP000001), so its MLS comes from our own certificate.
    let (h, x) = mls_message("000001", &ids(&env, &ab).await.0, Code::AcknowledgedOnly);
    assert!(env.as4_send(env.st.ap.as_deref().unwrap(), &h, &x, &new_message_id()).await.1.contains("eb:Receipt"));
    let (h, x) = mls_message("000001", &ids(&env, &re).await.0, Code::Rejected);
    let x = x.replace("</cac:DocumentResponse>", "<cac:LineResponse><cac:LineReference><cbc:LineID>NA</cbc:LineID></cac:LineReference><cac:Response><cbc:Description>Unknown buyer</cbc:Description><cac:Status><cbc:StatusReasonCode>BV</cbc:StatusReasonCode></cac:Status></cac:Response></cac:LineResponse></cac:DocumentResponse>");
    assert!(env.as4_send(env.st.ap.as_deref().unwrap(), &h, &x, &new_message_id()).await.1.contains("eb:Receipt"));
    let v = env.doc(&ka, &ab).await;
    assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("delivered"), Some("delivered")));
    let v = env.doc(&ka, &re).await;
    assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("failed"), Some("failed")));
    assert!(v["events"].to_string().contains("[BV] Unknown buyer"), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corner_5_accepts_or_rejects_the_tax_data_document() {
    let (c5, c5_creds, c5_url, c5_cert) = quiet_c5().await;
    let dir = directory(json!({ "0242:000773": { "url": c5_url, "cert_pem": c5_cert } }));
    let env = need_db!(
        setup_with("uc_fta_verdict", |c| {
            c.directory = dir;
            // Both buyers are report-only: no Peppol delivery, the FTA's verdict decides.
            c.report_only_endpoints = vec!["0235:9900000097".into(), "0235:9900000099".into()];
        })
        .await
    );
    let (a, ka) = env.client("Falcon", ALL).await;
    env.registered(a, SELLER).await;
    let accepted =
        submitted(&env, &ka, &invoice(1).replace("1007654321</cbc:EndpointID>", "9900000097</cbc:EndpointID>")).await;
    let rejected =
        submitted(&env, &ka, &invoice(2).replace("1007654321</cbc:EndpointID>", "9900000099</cbc:EndpointID>")).await;
    env.until("both reported", async || {
        env.doc(&ka, &accepted).await["fta_state"] == "reported"
            && env.doc(&ka, &rejected).await["fta_state"] == "reported"
    })
    .await;
    assert_eq!(c5.received.lock().unwrap().len(), 2);
    assert_eq!(env.doc(&ka, &accepted).await["status"], "delivered", "report-only: done once the FTA has it");
    for (id, code) in [(&accepted, Code::Accepted), (&rejected, Code::Rejected)] {
        let (h, x) = mls_message("000773", ids(&env, id).await.1.as_deref().unwrap(), code);
        let (_, body) = env.as4_send(&c5_creds, &h, &x, &new_message_id()).await;
        assert!(body.contains("eb:Receipt"), "{body}");
    }
    let v = env.doc(&ka, &accepted).await;
    assert_eq!(
        (v["fta_state"].as_str(), v["status"].as_str(), v["state"].as_str()),
        (Some("accepted"), Some("delivered"), Some("validated"))
    );
    let v = env.doc(&ka, &rejected).await;
    assert_eq!((v["fta_state"].as_str(), v["status"].as_str()), (Some("rejected"), Some("failed")));
    assert!(events(&v).contains(&"fta_rejected".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_only_receiver_is_not_sent_over_peppol() {
    let env = need_db!(setup("uc_report_only").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let id =
        submitted(&env, &ka, &invoice(1).replace("1007654321</cbc:EndpointID>", "9900000097</cbc:EndpointID>")).await;
    env.until("accepted by corner 5", async || env.doc(&ka, &id).await["fta_state"] == "accepted").await;
    let v = env.doc(&ka, &id).await;
    assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("validated"), Some("delivered")));
    assert!(v["events"].to_string().contains("report-only receiver"));
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'send'").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_fta_reporting_off_nothing_is_reported() {
    let env = need_db!(setup_with("uc_fta_off", |c| c.fta_reporting = false).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &ka, &invoice(1)).await;
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["fta_state"], "not_required");
    assert!(v["events"].to_string().contains("FTA_REPORTING=off"));
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'report'").await, 0);
    assert_eq!(env.c5.received.lock().unwrap().len(), 0);
}

// ---- Inbound ---------------------------------------------------------------------------------------------------

/// An invoice from a foreign access point to our buyer, asking for MLS at corner 5's fake (which records it).
fn inbound_header() -> peppol::sbdh::Header {
    let mut h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    h.mls_to = Some(Id::participant("0242:000773"));
    h
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_inbound_invoice_is_listed_downloaded_acknowledged_and_answered_with_mls_ap() {
    let env = need_db!(setup("uc_inbound").await);
    let (b, kb) = env.client("Oasis Retail", ALL).await;
    env.registered(b, BUYER).await;
    env.call(&kb, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let peer = env.c5.creds.clone();
    let xml = invoice(1);
    let (_, body) = env.as4_send(&peer, &inbound_header(), &xml, &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound&acknowledged=false").await;
    let items = inbox["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{inbox}");
    let id = items[0]["id"].as_str().unwrap().to_string();
    assert_eq!((items[0]["state"].as_str(), items[0]["sender"].as_str()), (Some("validated"), Some(SELLER)));
    let res = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&kb).send().await.unwrap();
    assert_eq!(res.headers()["content-type"], "application/xml; charset=UTF-8");
    assert_eq!(
        res.text().await.unwrap().trim(),
        xml.trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n").trim()
    );
    assert_eq!(env.get(&kb, &format!("/v1/documents/{id}/evidence")).await.0, 404, "no outbound receipt for inbound");
    let (code, v) = env.call(&kb, M::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
    assert_eq!(code, 200);
    assert!(v["acknowledged_at"].is_string());
    assert_eq!(
        env.get(&kb, "/v1/documents?direction=inbound&acknowledged=false").await.1["items"].as_array().unwrap().len(),
        0
    );
    assert_eq!(
        env.get(&kb, "/v1/documents?direction=inbound&acknowledged=true").await.1["items"].as_array().unwrap().len(),
        1
    );
    // The MLS AP is due at once after the acknowledgement, and goes where the sender asked (MLS_TO).
    env.until("MLS sent", async || env.c5.received.lock().unwrap().iter().any(|s| s.contains("ApplicationResponse")))
        .await;
    let got = env.c5.received.lock().unwrap().clone();
    assert!(got.iter().any(|s| s.contains("<cbc:ResponseCode>AP</cbc:ResponseCode>")), "{got:?}");
    // The receiver's Tax Data Document (role 02) went to corner 5 as well.
    env.until("reported", async || env.doc(&kb, &id).await["fta_state"] == "accepted").await;
    assert!(env.c5.received.lock().unwrap().iter().any(|s| s.contains("<pxs:ReporterRole>02</pxs:ReporterRole>")));
    // The client heard about the arrival.
    env.until("webhook", async || {
        env.hooks.lock().unwrap().iter().any(|(_, b)| String::from_utf8_lossy(b).contains("document.received"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unacknowledged_inbound_invoice_is_answered_with_mls_ab() {
    let env = need_db!(setup_with("uc_inbound_ab", |c| c.fta_reporting = false).await);
    let (b, _) = env.client("Oasis Retail", ALL).await;
    env.registered(b, BUYER).await;
    let peer = env.c5.creds.clone();
    env.as4_send(&peer, &inbound_header(), &invoice(1), &new_message_id()).await;
    let (delay,): (f64,) =
        sqlx::query_as("SELECT extract(epoch FROM run_at - created_at)::float8 FROM jobs WHERE kind = 'mls'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(
        (290.0..=310.0).contains(&delay),
        "five minutes of grace (MLS_GRACE_SECONDS=300), inside the 10-minute UAE PASR MLS SLA: {delay}"
    );
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'mls'").execute(&env.st.db).await.unwrap();
    env.until("MLS AB", async || {
        env.c5.received.lock().unwrap().iter().any(|s| s.contains("<cbc:ResponseCode>AB</cbc:ResponseCode>"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invalid_inbound_invoice_gets_mls_re_and_a_type_f_report() {
    let env = need_db!(setup("uc_inbound_invalid").await);
    let (b, kb) = env.client("Oasis Retail", ALL).await;
    env.registered(b, BUYER).await;
    let peer = env.c5.creds.clone();
    let bad = invoice(1).replace(">1050.00</cbc:TaxInclusiveAmount>", ">1051.00</cbc:TaxInclusiveAmount>");
    let (_, body) = env.as4_send(&peer, &inbound_header(), &bad, &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "received, then rejected by validation: {body}");
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound&state=rejected").await;
    let id = inbox["items"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox["items"][0]["errors"][0]["rule"], "ibr-co-15");
    assert_eq!(env.call(&kb, M::POST, &format!("/v1/documents/{id}/acknowledge"), None).await.0, 409);
    env.until("MLS RE and TDD F at corner 5", async || {
        let got = env.c5.received.lock().unwrap();
        got.iter().any(|s| s.contains("<cbc:ResponseCode>RE</cbc:ResponseCode>"))
            && got.iter().any(|s| s.contains("<pxs:DocumentTypeCode>F</pxs:DocumentTypeCode>"))
    })
    .await;
    let got = env.c5.received.lock().unwrap().clone();
    let mls = got.iter().find(|s| s.contains("ApplicationResponse")).unwrap();
    assert!(mls.contains("ibr-co-15") && mls.contains("<cbc:StatusReasonCode>BV</cbc:StatusReasonCode>"), "{mls}");
}

// ---- Webhooks ---------------------------------------------------------------------------------------------------

type Flaky = Arc<Mutex<(u32, Vec<(String, Vec<u8>)>)>>;

/// A webhook receiver that fails its first `n` deliveries.
async fn flaky_hook(n: u32) -> (String, Flaky) {
    async fn take(State(f): State<Flaky>, headers: HeaderMap, body: Bytes) -> StatusCode {
        let mut g = f.lock().unwrap();
        if g.0 > 0 {
            g.0 -= 1;
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        let sig = headers.get("X-ASP-Signature").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        g.1.push((sig, body.to_vec()));
        StatusCode::OK
    }
    let f: Flaky = Arc::new(Mutex::new((n, vec![])));
    let (l, url) = bind().await;
    serve(l, Router::new().route("/hook", post(take)).with_state(f.clone()));
    (format!("{url}/hook"), f)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webhooks_are_signed_retried_and_verifiable_only_within_the_window_and_with_the_clients_secret() {
    let env = need_db!(setup_with("uc_webhooks", |c| c.fta_reporting = false).await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let (url, got) = flaky_hook(2).await;
    let (code, w) = env.call(&ka, M::PUT, "/v1/webhook", Some(json!({ "url": url }))).await;
    assert_eq!(code, 200, "{w}");
    let secret = w["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with("whsec_") && secret.len() == 70);
    assert_eq!(env.get(&ka, "/v1/me").await.1["webhook_url"], url.as_str());
    let (_, wb) = env.call(&kb, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let id = submitted(&env, &ka, &invoice(1)).await;
    env.until("delivered after two failures", async || {
        env.count("SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL").await == 0
            && !got.lock().unwrap().1.is_empty()
    })
    .await;
    // Two failed attempts were retried; every event ended delivered, with no error left.
    let (attempts, delivered, errors): (i64, i64, i64) = sqlx::query_as(
        "SELECT sum(attempts)::int8, count(*), count(last_error) FROM webhook_events e JOIN clients c ON c.id = e.client_id WHERE c.name = 'Falcon Trading'",
    )
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert_eq!((attempts - delivered, errors), (2, 0));
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let deliveries = got.lock().unwrap().1.clone();
    for (sig, body) in &deliveries {
        assert!(crypto::verify_webhook(secret.as_bytes(), sig, body, now, 300));
        // Replayed six minutes later: refused. Someone else's secret: refused. A changed body: refused.
        assert!(!crypto::verify_webhook(secret.as_bytes(), sig, body, now + 360, 300));
        assert!(!crypto::verify_webhook(wb["secret"].as_str().unwrap().as_bytes(), sig, body, now, 300));
        assert!(!crypto::verify_webhook(secret.as_bytes(), sig, &[body.as_slice(), b" "].concat(), now, 300));
    }
    let mine: Vec<Value> = deliveries.iter().map(|(_, b)| serde_json::from_slice(b).unwrap()).collect();
    assert!(mine.iter().all(|e| e["type"] == "document.updated" && e["data"]["id"] == id.as_str()), "{mine:?}");
    let states: Vec<&str> = mine.iter().filter_map(|e| e["data"]["event"].as_str()).collect();
    assert!(states.contains(&"received") && states.contains(&"validated") && states.contains(&"sent"), "{states:?}");
    // Removing the webhook stops new events from being stored.
    assert_eq!(env.call(&ka, M::DELETE, "/v1/webhook", None).await.0, 204);
    let before = env.count("SELECT count(*) FROM webhook_events").await;
    let b_events = env
        .count(
            "SELECT count(*) FROM webhook_events e JOIN clients c ON c.id = e.client_id WHERE c.name = 'Oasis Retail'",
        )
        .await;
    submitted(&env, &ka, &invoice(2)).await;
    assert_eq!(
        env.count("SELECT count(*) FROM webhook_events").await - before,
        env.count(
            "SELECT count(*) FROM webhook_events e JOIN clients c ON c.id = e.client_id WHERE c.name = 'Oasis Retail'"
        )
        .await
            - b_events
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_public_https_webhook_urls_are_accepted() {
    let env = need_db!(setup_with("uc_webhook_urls", |c| c.allow_private_network = false).await);
    let (_, ka) = env.client("A", ALL).await;
    for bad in [
        "http://erp.example.com/h",
        "https://127.0.0.1/h",
        "https://[fd00::1]/h",
        "https://user:pw@erp.example.com/h",
        "erp.example.com",
    ] {
        assert_eq!(env.call(&ka, M::PUT, "/v1/webhook", Some(json!({ "url": bad }))).await.0, 400, "{bad}");
    }
    assert_eq!(
        env.call(&ka, M::PUT, "/v1/webhook", Some(json!({ "url": "https://erp.example.com/hooks" }))).await.0,
        200
    );
    // Setting a webhook needs the webhooks:write scope.
    let (client,): (Uuid,) = sqlx::query_as("SELECT id FROM clients").fetch_one(&env.st.db).await.unwrap();
    let reader = env.key(client, &["documents:read"]).await;
    assert_eq!(
        env.call(&reader, M::PUT, "/v1/webhook", Some(json!({ "url": "https://erp.example.com/h" }))).await.0,
        403
    );
}

// ---- Archive and retention ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_archive_export_holds_each_clients_own_documents_with_report_receipt_and_events() {
    let env = need_db!(setup("uc_archive").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let xml = invoice(1);
    let id = submitted(&env, &ka, &xml).await;
    env.until("sent and reported", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let today = time::OffsetDateTime::now_utc().date();
    let export = |key: String, q: String| {
        let r = env.http.get(format!("{}/v1/archive/export?{q}", env.api)).bearer_auth(key);
        async move {
            let res = r.send().await.unwrap();
            (res.status().as_u16(), res.text().await.unwrap())
        }
    };
    let range = common::around_now();
    let (code, a) = export(ka.clone(), range.clone()).await;
    assert_eq!(code, 200);
    let lines: Vec<Value> = a.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 1, "A's outbound copy only");
    let line = &lines[0];
    assert_eq!((line["id"].as_str(), line["direction"].as_str()), (Some(id.as_str()), Some("outbound")));
    let b64 = |v: &Value| {
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(v.as_str().unwrap()).unwrap()).unwrap()
    };
    assert_eq!(b64(&line["document_base64"]), xml);
    assert!(b64(&line["tdd_base64"]).contains("urn:peppol:taxdata:ae-1"));
    assert!(b64(&line["receipt_base64"]).contains("NonRepudiationInformation"));
    assert!(line["events"].as_array().unwrap().len() >= 4);
    // B sees its inbound copy, not A's.
    let (_, b) = export(kb.clone(), range).await;
    let lines: Vec<Value> = b.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!((lines.len(), lines[0]["direction"].as_str()), (1, Some("inbound")));
    // Ranges are checked; the scope is required.
    let tomorrow = today.next_day().unwrap();
    for q in [
        format!("from={tomorrow}&to={today}"),
        format!("from={today}&to={today}"),
        "from=2025-01-01&to=2026-12-31".into(),
        "from=today&to=tomorrow".into(),
        String::new(),
    ] {
        assert_eq!(export(ka.clone(), q.clone()).await.0, 400, "{q}");
    }
    let (client,): (Uuid,) = sqlx::query_as("SELECT client_id FROM participants WHERE value = $1")
        .bind(SELLER)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let no_archive = env.key(client, &["documents:read"]).await;
    assert_eq!(export(no_archive, format!("from={today}&to={tomorrow}")).await.0, 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documents_are_kept_for_retention_years_and_refused_ones_for_thirty_days() {
    let env = need_db!(setup_with("uc_retention", |c| c.retention_years = 7).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let kept = submitted(&env, &ka, &invoice(1)).await;
    let (code, refused) = env.submit(&ka, "<Invoice/>", None).await;
    assert_eq!(code, 422);
    let env = &env;
    let days = |id: String| async move {
        let (d,): (f64,) = sqlx::query_as(
            "SELECT extract(epoch FROM retain_until - now())::float8 / 86400 FROM documents WHERE id = $1",
        )
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap();
        d
    };
    let d = days(kept).await;
    assert!((7.0 * 365.0..=7.0 * 366.0 + 1.0).contains(&d), "{d}");
    let d = days(refused["id"].as_str().unwrap().to_string()).await;
    assert!((29.0..=30.1).contains(&d), "{d}");
    // Everything at rest is sealed: no invoice text in the table.
    let (raw,): (Vec<u8>,) =
        sqlx::query_as("SELECT payload FROM documents WHERE kind = 'invoice'").fetch_one(&env.st.db).await.unwrap();
    assert!(!String::from_utf8_lossy(&raw).contains("INV-2026-0001"));
}

// ---- Peppol Reporting ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_monthly_tsr_and_eusr_count_transmissions_and_go_to_openpeppol() {
    // The reports' receiver is routed to the fake corner 5, which records what it gets.
    let mut env =
        need_db!(setup_with("uc_peppol_reporting", |c| c.peppol_reporting_receiver = "0242:000773".into()).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let id = submitted(&env, &ka, &invoice(1)).await;
    env.until("sent and confirmed", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let now = time::OffsetDateTime::now_utc();
    let period = format!("{:04}-{:02}", now.year(), now.month() as u8);
    let (tsr, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, &period).await.unwrap();
    // Out: the invoice and A's TDD (B's TDD may still be on its way); in: the invoice and C5's confirmation(s).
    assert!(tsr.contains("<Outgoing>") && tsr.contains("TransactionStatisticsReport"), "{tsr}");
    assert!(eusr.contains("<SendingEndUsers>"), "{eusr}");
    assert!(fiscenvo_asp::peppol_reporting::build(&env.st, "2026-13").await.is_err());
    // A queued period is built and sent once, both reports, and marked sent.
    let rid = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, $2)")
        .bind(rid)
        .bind(&period)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid, 0).await.unwrap();
    env.until("reports sent", async || {
        env.count("SELECT count(*) FROM peppol_reports WHERE sent_at IS NOT NULL").await == 1
    })
    .await;
    let got = env.c5.received.lock().unwrap().clone();
    assert!(
        got.iter().any(|s| s.contains("TransactionStatisticsReport"))
            && got.iter().any(|s| s.contains("EndUserStatisticsReport"))
    );
    // Scheduling queues last month once, however often it runs.
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM peppol_reports").await, 2);
    // OpenPeppol cannot be found for a moment: the job waits.
    let known = env.st.lookup.clone();
    env.st.lookup = Arc::new(fiscenvo_asp::transport::Lookup::Static(Default::default()));
    env.run_jobs().await;
    let open = "SELECT count(*) FROM jobs WHERE kind = 'peppol_report' AND done_at IS NULL";
    assert_eq!(env.count(open).await, 1);
    // Its attempts run out: the next day's run queues the period again, and only that one.
    let used_up =
        "UPDATE jobs SET done_at = now(), attempts = max_attempts WHERE kind = 'peppol_report' AND done_at IS NULL";
    sqlx::query(used_up).execute(&env.st.db).await.unwrap();
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    assert_eq!(env.count(open).await, 1);
    // Release 0.1.1-beta ended the job at the first lookup that failed: so did nobody's refusal.
    let ended = "UPDATE jobs SET done_at = now(), attempts = 1 WHERE kind = 'peppol_report' AND done_at IS NULL";
    sqlx::query(ended).execute(&env.st.db).await.unwrap();
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    assert_eq!(env.count(open).await, 1);
    // Neither one that OpenPeppol has refused, which ends the job at once, nor one of years ago: that is for the operator.
    sqlx::query(ended).execute(&env.st.db).await.unwrap();
    let period_of = "SELECT id FROM peppol_reports WHERE sent_at IS NULL";
    let last: Uuid = sqlx::query_scalar(period_of).fetch_one(&env.st.db).await.unwrap();
    let refused = "INSERT INTO peer_refusals (ref_id, transmission) VALUES ($1, 'TransactionStatisticsReport')";
    sqlx::query(refused).bind(last).execute(&env.st.db).await.unwrap();
    let old = "INSERT INTO peppol_reports (id, period, sent_at) VALUES (gen_random_uuid(), '2024-01', NULL)";
    sqlx::query(old).execute(&env.st.db).await.unwrap();
    // (One refused months ago has no job on record any more: RETENTION_OPERATIONAL_DAYS.)
    let forgotten = "WITH r AS (INSERT INTO peppol_reports (id, period)
                                VALUES (gen_random_uuid(), to_char(now() - interval '4 months', 'YYYY-MM')) RETURNING id)
                     INSERT INTO peer_refusals (ref_id, transmission) SELECT id, 'TransactionStatisticsReport' FROM r";
    sqlx::query(forgotten).execute(&env.st.db).await.unwrap();
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    assert_eq!(env.count(open).await, 0);
    // Its attempts ran out where the setting named the wrong one, one of them answered with a passing error, which is recorded
    // as a refusal too. Mended, the period goes to the right one.
    let used_up = "UPDATE jobs SET attempts = max_attempts WHERE ref_id = $1";
    sqlx::query(used_up).bind(last).execute(&env.st.db).await.unwrap();
    sqlx::query("UPDATE peppol_reports SET receiver = '0242:999999' WHERE id = $1")
        .bind(last)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::peppol_reporting::schedule(&env.st).await.unwrap();
    env.st.lookup = known;
    env.until("last month's reports sent", async || {
        env.count("SELECT count(*) FROM peppol_reports WHERE sent_at IS NOT NULL").await == 2
    })
    .await;
}

// ---- Health, readiness, metrics -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn health_readiness_and_metrics_answer_on_the_ops_listener() {
    let env = need_db!(setup("uc_ops").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    submitted(&env, &ka, &invoice(1)).await;
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(env.st.clone()));
    let get = |path: &str| {
        let r = env.http.get(format!("{ops}{path}"));
        async move {
            let res = r.send().await.unwrap();
            (res.status().as_u16(), res.text().await.unwrap())
        }
    };
    assert_eq!(get("/healthz").await, (200, "ok".into()));
    assert_eq!(get("/readyz").await, (200, "ready".into()));
    let (_, m) = get("/metrics").await;
    assert!(m.contains("asp_documents_submitted_total 1") && m.contains("asp_jobs_due 2"), "{m}");
    // The client API answers liveness for load balancers too; the ops listener is not part of it.
    assert_eq!(env.http.get(format!("{}/healthz", env.api)).send().await.unwrap().text().await.unwrap(), "ok");
    assert_eq!(env.http.get(format!("{}/metrics", env.api)).send().await.unwrap().status(), 404);
    // Without its database the service is alive but not ready.
    env.st.db.close().await;
    assert_eq!(get("/readyz").await.0, 503);
    assert_eq!(get("/healthz").await.0, 200);
}

/// The legacy-only credit note (valid under PINT AE 1.0.4, not 1.0.5: two credit note reason codes, rule
/// ibr-198-ae) with a fresh UUID.
fn legacy_credit_note() -> String {
    fixture("credit-note-legacy-only-1.0.4.xml")
        .replace("0c8e5a2b-7d41-4f6e-9a3b-5e2d1c0b9a87", &Uuid::new_v4().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_current_and_the_previous_pint_ae_versions_are_accepted_and_recorded() {
    let env = need_db!(setup("uc_pint_versions").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    // Valid under 1.0.5 (and not 1.0.4: no BTAE-17 for its service line, ibr-185-ae): current.
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!((code, d["pint_version"].as_str()), (202, Some("1.0.5")), "{d}");
    // Valid under both: recorded with the current one.
    let both = fixture("invoice-1.0.4.xml")
        .replace("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", &Uuid::new_v4().to_string())
        .replace("INV-2026-0001", "INV-2026-0104");
    let (code, d) = env.submit(&ka, &both, None).await;
    assert_eq!((code, d["pint_version"].as_str()), (202, Some("1.0.5")), "{d}");
    // Valid under 1.0.4 only: accepted as legacy, sent and reported like any other.
    let (code, d) = env.submit(&ka, &legacy_credit_note(), None).await;
    assert_eq!((code, d["pint_version"].as_str()), (202, Some("1.0.4")), "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    env.until("legacy document sent and reported", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    // The receiver got it and validated it the same way (legacy accepted inbound too).
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let versions: Vec<&str> =
        inbox["items"].as_array().unwrap().iter().filter_map(|i| i["pint_version"].as_str()).collect();
    assert!(versions.contains(&"1.0.4") && versions.contains(&"1.0.5"), "{inbox}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_only_the_current_version_accepted_a_legacy_only_document_is_refused_with_the_current_rules() {
    let env = need_db!(setup_with("uc_pint_current_only", |c| c.pint_versions = vec!["1.0.5"]).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &legacy_credit_note(), None).await;
    assert_eq!(code, 422, "{d}");
    assert!(d["errors"].to_string().contains("ibr-198-ae"), "{d}");
    assert!(d["pint_version"].is_null());
    assert_eq!(env.submit(&ka, &invoice(2), None).await.0, 202);
    // And with only the legacy one, a current-only document is refused with the legacy rules.
    let env = need_db!(setup_with("uc_pint_legacy_only", |c| c.pint_versions = vec!["1.0.4"]).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &invoice(3), None).await;
    assert_eq!(code, 422, "{d}");
    assert!(d["errors"].to_string().contains("ibr-185-ae"), "{d}");
}
