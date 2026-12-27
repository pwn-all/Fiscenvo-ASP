//! The client calls that come with a validation-only check, list filters, usage statistics and the webhook's
//! test call and delivery history (docs/API.md); each with what another account must not see.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use std::collections::HashSet;

use common::*;
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

async fn post(env: &Env, key: &str, path: &str, content_type: &str, body: Vec<u8>) -> (u16, Value) {
    let res = env
        .http
        .post(format!("{}{path}", env.api))
        .bearer_auth(key)
        .header("Content-Type", content_type)
        .body(body)
        .send()
        .await
        .unwrap();
    let code = res.status().as_u16();
    let text = res.text().await.unwrap();
    (code, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

fn rules(v: &Value) -> Vec<String> {
    v["errors"].as_array().unwrap().iter().map(|e| e["rule"].as_str().unwrap().to_string()).collect()
}

fn ids(v: &Value) -> Vec<String> {
    v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect()
}

/// Every page of a list, `limit` at a time, following `next_before` and `next_before_id`.
async fn every_page(env: &Env, key: &str, path: &str, limit: u32) -> Vec<String> {
    let mut seen = Vec::new();
    let mut cursor = String::new();
    loop {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (code, v) = env.get(key, &format!("{path}{sep}limit={limit}{cursor}")).await;
        assert_eq!(code, 200, "{v}");
        let page = ids(&v);
        if page.is_empty() {
            return seen;
        }
        seen.extend(page);
        let before = urlencoding(v["next_before"].as_str().unwrap());
        cursor = format!("&before={before}&before_id={}", v["next_before_id"].as_str().unwrap());
        assert!(seen.len() < 1000, "the cursor does not advance");
    }
}

fn urlencoding(s: &str) -> String {
    s.replace('+', "%2B").replace(':', "%3A")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn validate_answers_what_a_submission_would_and_stores_nothing() {
    let env = need_db!(setup("ext_validate").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (code, v) = post(&env, &ka, "/v1/validate", "application/xml", invoice(1).into_bytes()).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!((v["valid"].as_bool(), v["pint_version"].as_str()), (Some(true), Some("1.0.5")), "{v}");
    assert_eq!((v["kind"].as_str(), v["number"].as_str()), (Some("invoice"), Some("INV-2026-0001")));
    assert_eq!((v["sender"].as_str(), v["receiver"].as_str()), (Some(SELLER), Some(BUYER)));
    assert_eq!(v["errors"], json!([]));

    // A refused document: the very errors a submission gets.
    let bad = invoice(2).replace(">1050.00</cbc:TaxInclusiveAmount>", ">1050.01</cbc:TaxInclusiveAmount>");
    let (code, v) = post(&env, &ka, "/v1/validate", "text/xml; charset=utf-8", bad.clone().into_bytes()).await;
    assert_eq!((code, v["valid"].as_bool(), v["pint_version"].is_null()), (200, Some(false), true), "{v}");
    assert!(rules(&v).contains(&"ibr-co-15".to_string()), "{v}");
    let (code, s) = env.submit(&ka, &bad, None).await;
    assert_eq!(code, 422);
    assert_eq!(s["errors"], v["errors"]);
    // Our endpoint policy too: the 15-digit TRN is no participant.
    let trn = invoice(3).replace(">1007654321</cbc:EndpointID>", ">100765432100003</cbc:EndpointID>");
    let (_, v) = post(&env, &ka, "/v1/validate", "application/xml", trn.into_bytes()).await;
    assert_eq!(rules(&v), ["asp-ibt-049"], "{v}");
    // Who may send as the seller is the submission's question, not the validation's.
    let (_, other) = env.client("Third Company", ALL).await;
    let (_, v) = post(&env, &other, "/v1/validate", "application/xml", invoice(4).into_bytes()).await;
    assert_eq!(v["valid"], true, "{v}");
    assert_eq!(env.submit(&other, &invoice(4), None).await.0, 403);
    // The body is checked as a submission's.
    assert_eq!(
        post(&env, &ka, "/v1/validate", "application/json", invoice(5).into_bytes()).await.0,
        415,
        "UBL labelled JSON"
    );
    assert_eq!(post(&env, &ka, "/v1/validate", "text/plain", b"{}".to_vec()).await.0, 415);
    let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("<a/>".encode_utf16().flat_map(u16::to_le_bytes)).collect();
    assert_eq!(post(&env, &ka, "/v1/validate", "application/xml", utf16).await.0, 400);
    let (code, v) = post(&env, &ka, "/v1/validate", "application/xml", b"<html>proxy error</html>".to_vec()).await;
    assert_eq!((code, v["valid"].as_bool()), (200, Some(false)), "{v}");
    // Only the refused submission was stored; nothing was queued for the validations.
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report')").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn list_filters_and_a_cursor_that_steps_over_equal_times() {
    let env = need_db!(setup("ext_list").await);
    let ((a, ka), (_, kb)) = env.seller_and_buyer().await;
    for n in 1..=4 {
        assert_eq!(env.submit(&ka, &invoice(n), None).await.0, 202);
    }
    assert_eq!(env.submit(&ka, &fixture("credit-note.xml"), None).await.0, 202);
    let count = async |q: &str| {
        let (code, v) = env.get(&ka, &format!("/v1/documents?{q}")).await;
        assert_eq!(code, 200, "{q}: {v}");
        v["items"].as_array().unwrap().len()
    };
    assert_eq!(count("kind=credit_note").await, 1);
    assert_eq!(count("kind=invoice").await, 4);
    assert_eq!(count("number=INV-2026-0003").await, 1);
    assert_eq!(count(&format!("counterparty={BUYER}")).await, 5);
    assert_eq!(count(&format!("counterparty={SELLER}&kind=credit_note")).await, 1);
    assert_eq!(count("counterparty=0235:1000000001").await, 0);
    assert_eq!(count("issued_from=2026-12-15&issued_to=2026-12-15").await, 5);
    assert_eq!(count("issued_from=2026-12-16").await, 0);
    assert_eq!(count("issued_to=2026-12-14").await, 0);
    assert_eq!(count("fta_state=pending&direction=outbound").await, 5);
    assert_eq!(count("fta_state=accepted").await, 0);
    for bad in
        ["kind=order", "fta_state=done", "issued_from=15/12/2026", "before_id=x", "before=x", &format!("before_id={a}")]
    {
        let (code, v) = env.get(&ka, &format!("/v1/documents?{bad}")).await;
        assert_eq!(code, 400, "{bad}: {v}");
    }
    // Documents created in the same microsecond: every one exactly once, two at a time.
    sqlx::query("UPDATE documents SET created_at = '2026-12-16T10:00:00.123456Z' WHERE client_id = $1")
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    let all = every_page(&env, &ka, "/v1/documents", 2).await;
    assert_eq!((all.len(), all.iter().collect::<HashSet<_>>().len()), (5, 5), "{all:?}");
    // Without before_id, as before: only what is strictly older.
    let (_, v) = env.get(&ka, "/v1/documents?before=2026-12-16T10:00:00.123456Z").await;
    assert_eq!(ids(&v), Vec::<String>::new());
    // Another account sees none of it, whatever it filters on.
    let (_, v) = env.get(&kb, &format!("/v1/documents?counterparty={SELLER}")).await;
    assert_eq!(ids(&v), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_counts_the_accounts_documents_per_period() {
    let env = need_db!(setup("ext_usage").await);
    let ((a, ka), (_, kb)) = env.seller_and_buyer().await;
    for n in 1..=3 {
        assert_eq!(env.submit(&ka, &invoice(n), None).await.0, 202);
    }
    let refused = invoice(4).replace(">1050.00</cbc:TaxInclusiveAmount>", ">1050.01</cbc:TaxInclusiveAmount>");
    assert_eq!(env.submit(&ka, &refused, None).await.0, 422);
    for (number, at) in [
        ("INV-2026-0001", "2026-11-20T08:00:00Z"),
        ("INV-2026-0002", "2026-12-01T00:00:00Z"),
        ("INV-2026-0003", "2026-12-31T23:59:59Z"),
    ] {
        sqlx::query("UPDATE documents SET created_at = $2::timestamptz WHERE client_id = $1 AND number = $3")
            .bind(a)
            .bind(at)
            .bind(number)
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE documents SET created_at = '2026-12-02T12:00:00Z' WHERE client_id = $1 AND state = 'rejected'")
        .bind(a)
        .execute(&env.st.db)
        .await
        .unwrap();
    let starts = |v: &Value| -> Vec<(String, i64, i64)> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["period_start"].as_str().unwrap().into(),
                    i["outbound"].as_i64().unwrap(),
                    i["outbound_rejected"].as_i64().unwrap(),
                )
            })
            .collect()
    };
    let (code, v) = env.get(&ka, "/v1/usage?from=2026-11-01&to=2027-01-01").await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["period"], "month");
    assert_eq!(starts(&v), [("2026-11-01".into(), 1, 0), ("2026-12-01".into(), 2, 1)]);
    assert_eq!(v["total"], json!({"outbound": 3, "outbound_rejected": 1, "inbound": 0, "inbound_rejected": 0}));
    let (_, v) = env.get(&ka, "/v1/usage?from=2026-11-01&to=2027-01-01&period=week").await;
    assert_eq!(
        starts(&v),
        [("2026-11-16".into(), 1, 0), ("2026-11-30".into(), 1, 1), ("2026-12-28".into(), 1, 0)],
        "weeks start on Monday"
    );
    // `to` is exclusive.
    let (_, v) = env.get(&ka, "/v1/usage?from=2026-12-01&to=2026-12-31&period=day").await;
    assert_eq!(starts(&v), [("2026-12-01".into(), 1, 0), ("2026-12-02".into(), 0, 1)]);
    for bad in [
        "from=2026-12-01&to=2026-12-01",
        "from=2025-01-01&to=2026-12-01",
        "from=01/12/2026&to=2027-01-01",
        "from=2026-12-01&to=2027-01-01&period=year",
        "from=2026-12-01",
        // Years PostgreSQL cannot hold, or written in another form than YYYY-MM-DD.
        "from=-5000-01-01&to=-4999-01-01",
        "from=%2B2026-12-01&to=2027-01-01",
    ] {
        let (code, v) = env.get(&ka, &format!("/v1/usage?{bad}")).await;
        assert_eq!(code, 400, "{bad}: {v}");
    }
    // The buyer counts its own documents only: none of the seller's outbound ones.
    let (_, v) = env.get(&kb, "/v1/usage?from=2026-11-01&to=2027-01-01").await;
    assert_eq!(v["items"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webhook_test_call_and_delivery_history() {
    let env = need_db!(setup("ext_hooks").await);
    let ((a, ka), (_, kb)) = env.seller_and_buyer().await;
    let test = async |key: &str| env.call(key, M::POST, "/v1/webhook/test", None).await;
    assert_eq!(test(&ka).await.0, 409, "no webhook yet");
    let (code, v) = env.get(&ka, "/v1/webhook/deliveries").await;
    assert_eq!((code, v["items"].clone()), (200, json!([])));

    let (_, w) = env.call(&ka, M::PUT, "/v1/webhook", Some(json!({"url": env.hook_url}))).await;
    let secret = w["secret"].as_str().unwrap().to_string();
    let (code, v) = test(&ka).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!((v["delivered"].as_bool(), v["error"].is_null()), (Some(true), true), "{v}");
    let test_id = v["id"].as_str().unwrap().to_string();
    {
        let hooks = env.hooks.lock().unwrap();
        let (sig, body) = hooks.last().unwrap();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        assert!(fiscenvo_asp::crypto::verify_webhook(secret.as_bytes(), sig, body, now, 300), "signed as any delivery");
        let event: Value = serde_json::from_slice(body).unwrap();
        assert_eq!((event["type"].as_str(), event["id"].as_str()), (Some("webhook.test"), Some(test_id.as_str())));
    }

    // A document's events, delivered by the worker.
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let doc = d["id"].as_str().unwrap().to_string();
    env.until("delivered", async || {
        env.count("SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL").await == 0
    })
    .await;
    let (_, v) = env.get(&ka, "/v1/webhook/deliveries").await;
    let items = v["items"].as_array().unwrap();
    assert!(
        items.iter().all(|i| i["status"] == "delivered" && i["attempts"] == 1 && i["delivered_at"].is_string()),
        "{v}"
    );
    assert!(items.iter().any(|i| i["type"] == "document.updated" && i["data"]["id"] == doc.as_str()), "{v}");
    assert_eq!(items.last().unwrap()["id"], test_id.as_str(), "newest first");

    // A receiver that is down: the test says so; a document's event waits for its next attempt.
    let (closed, url) = bind().await;
    drop(closed);
    env.call(&ka, M::PUT, "/v1/webhook", Some(json!({"url": format!("{url}/hook")}))).await;
    let (_, v) = test(&ka).await;
    assert_eq!(v["delivered"], false, "{v}");
    assert!(v["error"].as_str().unwrap().contains("unreachable"), "{v}");
    let failed_test = v["id"].as_str().unwrap().to_string();
    env.submit(&ka, &invoice(2), None).await;
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let (_, v) = env.get(&ka, "/v1/webhook/deliveries?limit=200").await;
    let by_id = |id: &str| v["items"].as_array().unwrap().iter().find(|i| i["id"] == id).cloned().unwrap();
    assert_eq!(by_id(&failed_test)["status"], "failed", "a test is not retried");
    let pending: Vec<&Value> = v["items"].as_array().unwrap().iter().filter(|i| i["status"] == "pending").collect();
    assert!(pending.iter().all(|i| i["next_attempt_at"].is_string()), "{v}");
    assert!(
        pending.iter().any(|i| i["attempts"] == 1 && i["last_error"].as_str().unwrap_or("").contains("unreachable")),
        "{v}"
    );

    // Events of one transaction share their time: paging steps over them one by one.
    let mut tx = env.st.db.begin().await.unwrap();
    for _ in 0..3 {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO webhook_events (id, client_id, event, payload) VALUES ($1, $2, 'document.updated', $3)",
        )
        .bind(id)
        .bind(a)
        .bind(env.st.vault.seal(&format!("webhook:{id}"), b"{\"data\":{}}"))
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    // (Events the worker adds meanwhile are newer than the first page: only those here before must all show.)
    let before: Vec<(Uuid,)> = sqlx::query_as("SELECT id FROM webhook_events WHERE client_id = $1")
        .bind(a)
        .fetch_all(&env.st.db)
        .await
        .unwrap();
    let all = every_page(&env, &ka, "/v1/webhook/deliveries", 1).await;
    assert_eq!(all.len(), all.iter().collect::<HashSet<_>>().len(), "each once");
    assert!(before.iter().all(|(id,)| all.contains(&id.to_string())), "{all:?}");

    // The other account sees none of it and cannot trigger a call to this webhook.
    let (_, v) = env.get(&kb, "/v1/webhook/deliveries?limit=200").await;
    assert_eq!(v["items"], json!([]));
    let before = env.count("SELECT count(*) FROM webhook_events").await;
    assert_eq!(test(&kb).await.0, 409);
    assert_eq!(env.count("SELECT count(*) FROM webhook_events").await, before);
    for bad in ["before=x", "before_id=x", &format!("before_id={a}")] {
        assert_eq!(env.get(&ka, &format!("/v1/webhook/deliveries?{bad}")).await.0, 400, "{bad}");
    }
}

/// An invoice number in Arabic, say. Ignored without a word, the client would learn it from the 409 to its repeat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idempotency_key_that_cannot_be_used_is_refused_and_says_why() {
    let env = need_db!(setup("cax_idem").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (_, partner) = env.partner("Desert ERP", false).await;
    let (_, sandbox) = env.sandbox_client(&partner, "Falcon (test)").await;
    for (key, path) in [(&key, "/v1/documents"), (&sandbox, "/v1/sandbox/inbound")] {
        for (idem, why) in [("فاتورة-1", "ASCII"), (&*"k".repeat(201), "too long")] {
            let req = env.http.post(format!("{}{path}", env.api)).bearer_auth(key);
            let req = req.header("Content-Type", "application/xml").header("Idempotency-Key", idem.as_bytes());
            let res = req.body(invoice(1)).send().await.unwrap();
            assert_eq!(res.status(), 400, "{path} {idem}");
            let v: Value = res.json().await.unwrap();
            assert!(v["error"] == "bad_request" && v["message"].as_str().unwrap().contains(why), "{v}");
        }
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}
