//! End to end over real HTTP and real AS4: client A submits an invoice → validation → our access point sends
//! it over AS4 to client B's participant (served by the same access point) → B receives, acknowledges →
//! MLS back to A → both sides report a Tax Data Document to a fake corner 5, which confirms with an MLS →
//! statuses and signed webhooks along the way. Plus auth, tenant isolation, idempotency, retries, archive.
//!
//! Needs PostgreSQL: `DATABASE_URL_TEST=postgres://…/asp_test_e2e cargo test -p fiscenvo-asp --test e2e`
//! (the database name must start with asp_test_; its public schema is recreated). Skipped when unset.

mod common;

use common::*;
use fiscenvo_asp::crypto;
use serde_json::{Value, json};
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invoice_round_trip_over_peppol_with_fta_reporting() {
    let env = need_db!(setup("e2e_round_trip").await);
    let (hooks, hook_url) = (env.hooks.clone(), env.hook_url.clone());
    let (_a, ka) = env.client("Falcon Trading", ALL).await;
    let (_b, kb) = env.client("Oasis Retail", ALL).await;
    use reqwest::Method as M;

    // Auth: no key, bad key, missing scope.
    assert_eq!(env.http.get(format!("{}/v1/me", env.api)).send().await.unwrap().status(), 401);
    assert_eq!(env.call("fasp_000000000000_00", M::GET, "/v1/me", None).await.0, 401);
    let read_only = env.key(_a, &["documents:read"]).await;
    assert_eq!(env.submit(&read_only, &fixture("invoice.xml"), None).await.0, 403);

    // Participants (SML not configured: registered locally).
    let (code, p) = env
        .call(
            &ka,
            M::POST,
            "/v1/participants",
            Some(json!({"identifier": "0235:1001234567", "name": "Falcon Trading L.L.C"})),
        )
        .await;
    assert_eq!(code, 201, "{p}");
    assert_eq!(p["status"], "unverified");
    assert_eq!(
        env.call(&ka, M::POST, "/v1/participants", Some(json!({"identifier": "0088:123", "name": "x"}))).await.0,
        400
    );
    let (code, _) = env
        .call(
            &kb,
            M::POST,
            "/v1/participants",
            Some(json!({"identifier": "0235:1007654321", "name": "Oasis Retail LLC"})),
        )
        .await;
    assert_eq!(code, 201);
    let pid = p["id"].as_str().unwrap().to_string();
    // The operator checks both companies own their TINs.
    let (_, ps) = env.get(&kb, "/v1/participants").await;
    for id in [pid.clone(), ps["items"][0]["id"].as_str().unwrap().to_string()] {
        fiscenvo_asp::cli::verify_participant(&env.st, Uuid::parse_str(&id).unwrap()).await.unwrap();
    }
    env.until("participants registered", async || {
        env.call(&ka, M::GET, &format!("/v1/participants/{pid}"), None).await.1["status"] == "registered"
    })
    .await;
    assert_eq!(env.call(&kb, M::GET, &format!("/v1/participants/{pid}"), None).await.0, 404, "tenant isolation");
    // Once verified, nobody else can claim the TIN.
    assert_eq!(
        env.call(&kb, M::POST, "/v1/participants", Some(json!({"identifier": "0235:1001234567", "name": "squatter"})))
            .await
            .0,
        409
    );

    // Webhooks for both clients.
    let (code, wa) = env.call(&ka, M::PUT, "/v1/webhook", Some(json!({ "url": hook_url }))).await;
    assert_eq!(code, 200, "{wa}");
    let secret_a = wa["secret"].as_str().unwrap().to_string();
    env.call(&kb, M::PUT, "/v1/webhook", Some(json!({ "url": hook_url }))).await;

    // B cannot send as A's participant.
    assert_eq!(env.submit(&kb, &fixture("invoice.xml"), None).await.0, 403);

    // A submits; idempotent retries return the same document; the same key with another body conflicts.
    let xml = fixture("invoice.xml");
    let (code, d) = env.submit(&ka, &xml, Some("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d")).await;
    assert_eq!(code, 202, "{d}");
    assert_eq!(d["status"], "submitted");
    assert_eq!(d["state"], "validated");
    let id = d["id"].as_str().unwrap().to_string();
    let (code, again) = env.submit(&ka, &xml, Some("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d")).await;
    assert_eq!((code, again["id"].as_str()), (200, Some(id.as_str())));
    assert_eq!(
        env.submit(&ka, &xml.replace("INV-2026-0001", "INV-2026-0009"), Some("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d"))
            .await
            .0,
        409
    );
    assert_eq!(env.submit(&ka, &xml, Some("another-key")).await.0, 409, "same invoice UUID twice");

    // The fake corner 5 is down for the first attempt: the report is retried.
    *env.c5.fail_next.lock().unwrap() = 1;

    // Sent over AS4 to B (our own AP), delivered with a signed receipt; reported to C5.
    env.until("A's invoice sent and reported", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] != "pending"
    })
    .await;
    let retried: (i32, Option<String>) =
        sqlx::query_as("SELECT attempts, last_error FROM jobs WHERE kind = 'report' AND ref_id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(retried.0, 2, "one failed attempt, then success");

    // B sees the inbound invoice, downloads and acknowledges it; the MLS "AP" goes back to A.
    let (_, inbox) = env.call(&kb, M::GET, "/v1/documents?direction=inbound&acknowledged=false", None).await;
    let items = inbox["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{inbox}");
    let bid = items[0]["id"].as_str().unwrap().to_string();
    assert_eq!(items[0]["sender"], "0235:1001234567");
    assert_eq!(items[0]["number"], "INV-2026-0001");
    let res = env.http.get(format!("{}/v1/documents/{bid}/xml", env.api)).bearer_auth(&kb).send().await.unwrap();
    assert_eq!(
        res.text().await.unwrap().trim(),
        xml.trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n").trim()
    );
    assert_eq!(env.call(&ka, M::GET, &format!("/v1/documents/{bid}"), None).await.0, 404, "A cannot read B's copy");
    assert_eq!(env.call(&kb, M::POST, &format!("/v1/documents/{bid}/acknowledge"), None).await.0, 200);
    let mls_job = sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'mls'").execute(&env.st.db).await.unwrap();
    assert_eq!(mls_job.rows_affected(), 1);

    env.until("delivered to A by MLS and FTA confirmations for both sides", async || {
        let a = env.doc(&ka, &id).await;
        let b = env.doc(&kb, &bid).await;
        a["state"] == "delivered" && a["fta_state"] == "accepted" && b["fta_state"] == "accepted"
    })
    .await;
    let a = env.doc(&ka, &id).await;
    assert_eq!(a["status"], "delivered");
    let events: Vec<&str> = a["events"].as_array().unwrap().iter().map(|e| e["event"].as_str().unwrap()).collect();
    for e in ["received", "validated", "sent", "fta_reported", "fta_accepted", "delivered"] {
        assert!(events.contains(&e), "{e} in {events:?}");
    }
    // C5 got two Tax Data Documents: role 01 from A, role 02 from B, both naming the invoice's SBDH id.
    let got = env.c5.received.lock().unwrap().clone();
    assert_eq!(got.len(), 2);
    assert!(
        got.iter()
            .any(|t| t.contains("<pxs:ReporterRole>01</pxs:ReporterRole>")
                && t.contains("schemeID=\"0235\">1001234567<"))
    );
    assert!(
        got.iter()
            .any(|t| t.contains("<pxs:ReporterRole>02</pxs:ReporterRole>")
                && t.contains("schemeID=\"0235\">1007654321<"))
    );
    assert!(
        got.iter().all(|t| t.contains("<cbc:ID>INV-2026-0001</cbc:ID>") && t.contains("schemeID=\"0242\">000773<"))
    );

    // Evidence, Tax Data Document and archive export.
    let ev = env
        .http
        .get(format!("{}/v1/documents/{id}/evidence", env.api))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(ev.contains("NonRepudiationInformation"));
    let tdd = env
        .http
        .get(format!("{}/v1/documents/{id}/tdd", env.api))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(tdd.contains("urn:peppol:taxdata:ae-1"));
    let today = time::OffsetDateTime::now_utc().date();
    let export = env
        .http
        .get(format!("{}/v1/archive/export?from={}&to={}", env.api, today, today.next_day().unwrap()))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let lines: Vec<Value> = export.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 1, "only A's own documents");
    assert!(lines[0]["receipt_base64"].is_string() && lines[0]["tdd_base64"].is_string());

    // Peppol Reporting for this month: invoice, two TDDs and the MLS went out; the invoice, the MLS and C5's two
    // confirmations came in (the same AP sent and received the invoice).
    let now_t = time::OffsetDateTime::now_utc();
    let (tsr, eusr) =
        fiscenvo_asp::peppol_reporting::build(&env.st, &format!("{:04}-{:02}", now_t.year(), now_t.month() as u8))
            .await
            .unwrap();
    assert!(tsr.contains("<Total><Incoming>4</Incoming><Outgoing>4</Outgoing></Total>"), "{tsr}");
    assert!(tsr.contains("schemeID=\"SenderCountry\">AE<"), "{tsr}");
    assert!(eusr.contains("<FullSet><SendingEndUsers>2</SendingEndUsers><ReceivingEndUsers>1</ReceivingEndUsers><SendingOrReceivingEndUsers>2</SendingOrReceivingEndUsers></FullSet>"), "{eusr}");

    // Everything at rest is sealed: no invoice text in the table.
    let raw: (Vec<u8>,) = sqlx::query_as("SELECT payload FROM documents WHERE id = $1")
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&raw.0).contains("INV-2026-0001"));

    // Signed webhooks reached A (drain the queue first).
    env.until("webhooks delivered", async || {
        let n: (i64,) = sqlx::query_as("SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
        n.0 == 0
    })
    .await;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let hooks = hooks.lock().unwrap().clone();
    let mine: Vec<Value> = hooks
        .iter()
        .filter(|(sig, body)| crypto::verify_webhook(secret_a.as_bytes(), sig, body, now, 300))
        .map(|(_, b)| serde_json::from_slice(b).unwrap())
        .collect();
    let states: Vec<&str> =
        mine.iter().filter(|e| e["data"]["id"] == id.as_str()).filter_map(|e| e["data"]["event"].as_str()).collect();
    assert!(states.contains(&"sent") && states.contains(&"delivered"), "{states:?}");
    assert!(mine.len() < hooks.len(), "B's webhooks are signed with B's secret, not A's");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_documents_are_rejected_with_rule_ids() {
    let env = need_db!(setup("e2e_invalid").await);
    let (a, ka) = env.client("Falcon Trading", ALL).await;
    sqlx::query("INSERT INTO participants (id, client_id, scheme, value, name, status) VALUES ($1, $2, '0235', '0235:1001234567', 'Falcon', 'registered')")
        .bind(Uuid::new_v4())
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    // Totals that do not add up: refused before anything is sent.
    let bad = fixture("invoice.xml").replace(
        "<cbc:TaxInclusiveAmount currencyID=\"AED\">1050.00",
        "<cbc:TaxInclusiveAmount currencyID=\"AED\">1051.00",
    );
    let (code, v) = env.submit(&ka, &bad, Some("k1")).await;
    assert_eq!(code, 422, "{v}");
    assert_eq!(v["status"], "rejected");
    assert_eq!(v["errors"][0]["rule"], "ibr-co-15");
    // Not XML at all, and an XXE attempt.
    for body in ["not xml", "<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><Invoice>&e;</Invoice>"] {
        let (code, v) = env.submit(&ka, body, None).await;
        assert_eq!(code, 422, "{v}");
        assert_eq!(v["errors"][0]["rule"], "asp-xml");
    }
    // Nothing was queued for sending or reporting.
    let jobs: (i64,) = sqlx::query_as("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report')")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(jobs.0, 0);
    // Too large.
    // The server answers 413 from the Content-Length alone and may close before the body is written.
    let huge = "x".repeat(6 * 1024 * 1024);
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("Content-Type", "application/xml")
        .body(huge)
        .send()
        .await;
    assert!(res.map(|r| r.status() == 413).unwrap_or(true));
    let stored: (i64,) = sqlx::query_as("SELECT count(*) FROM documents WHERE kind = 'unknown' AND state = 'rejected'")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(stored.0, 3, "the three refused documents above, not the oversized body");
    // A report-only receiver (export endpoint): reported to the FTA, not sent over Peppol.
    let export = fixture("invoice.xml").replace("1007654321</cbc:EndpointID>", "9900000099</cbc:EndpointID>");
    let (code, v) = env.submit(&ka, &export, Some("k2")).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    env.until("export reported", async || env.doc(&ka, &id).await["fta_state"] == "accepted").await;
    let v = env.doc(&ka, &id).await;
    assert_eq!((v["state"].as_str(), v["status"].as_str()), (Some("validated"), Some("delivered")));
}
