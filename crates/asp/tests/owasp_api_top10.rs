//! OWASP API Security Top 10 (2023), one section per item, against the real service over HTTP (and AS4 where the
//! item concerns the APIs we consume). docs/SECURITY-TESTS.md maps each test to the threat and the code that
//! stops it.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use common::*;
use peppol::as4::{self, EbmsError, Limits};
use peppol::cert::{Cert, Credentials};
use peppol::sbdh::Id;
use peppol::testpki::{TestCa, self_signed, self_signed_credentials};
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

/// A document from A (seller) to B (buyer) on this access point, sent and confirmed by corner 5, so the outbound
/// copy has a TDD and a receipt and B holds the inbound copy. Returns (A's key, B's key, A's id, B's id, A, B).
async fn exchanged(env: &Env) -> (String, String, String, String, Uuid, Uuid) {
    let ((a, ka), (b, kb)) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent and confirmed", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let bid = inbox["items"][0]["id"].as_str().unwrap().to_string();
    (ka, kb, id, bid, a, b)
}

async fn status(env: &Env, key: &str, method: M, path: &str) -> u16 {
    env.call(key, method, path, None).await.0
}

/// A failing trigger on `table`: every insert there is refused by the database.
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

fn dir_file(entries: Value) -> String {
    let p = std::env::temp_dir().join(format!("asp-ow-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&p, entries.to_string()).unwrap();
    p.to_string_lossy().into_owned()
}

fn static_dir(path: String) -> fiscenvo_asp::config::Directory {
    fiscenvo_asp::config::Directory::Static { path }
}

// ==== API1:2023 Broken Object Level Authorization ================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api1_no_document_route_serves_another_clients_document() {
    let env = need_db!(setup("ow_api1_docs").await);
    let (ka, kb, a_doc, b_doc, _, _) = exchanged(&env).await;
    // Every object route, both directions: A's outbound copy for B, B's inbound copy for A.
    for (key, id) in [(&kb, &a_doc), (&ka, &b_doc)] {
        for path in ["", "/xml", "/tdd", "/evidence"] {
            assert_eq!(status(&env, key, M::GET, &format!("/v1/documents/{id}{path}")).await, 404, "{path}");
        }
        for path in ["acknowledge", "retry"] {
            assert_eq!(status(&env, key, M::POST, &format!("/v1/documents/{id}/{path}")).await, 404, "{path}");
        }
    }
    // The owners still see their own.
    for (key, id) in [(&ka, &a_doc), (&kb, &b_doc)] {
        assert_eq!(status(&env, key, M::GET, &format!("/v1/documents/{id}")).await, 200);
    }
    // Lists hold only the caller's documents.
    let (_, la) = env.get(&ka, "/v1/documents").await;
    let ids: Vec<&str> = la["items"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [a_doc.as_str()]);
    // A third client with no documents sees nothing at all.
    let (_, kc) = env.client("Nobody", ALL).await;
    assert_eq!(env.get(&kc, "/v1/documents").await.1["items"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api1_no_participant_route_serves_or_deletes_another_clients_participant() {
    let env = need_db!(setup("ow_api1_parts").await);
    let ((a, ka), (_, kb)) = env.seller_and_buyer().await;
    let (pa,): (Uuid,) =
        sqlx::query_as("SELECT id FROM participants WHERE client_id = $1").bind(a).fetch_one(&env.st.db).await.unwrap();
    assert_eq!(status(&env, &kb, M::GET, &format!("/v1/participants/{pa}")).await, 404);
    assert_eq!(status(&env, &kb, M::DELETE, &format!("/v1/participants/{pa}")).await, 404);
    let record = format!("/v1/participants/{pa}/end-user");
    assert_eq!(status(&env, &kb, M::GET, &record).await, 404);
    assert_eq!(env.call(&kb, M::PATCH, &record, Some(json!({ "legal_name": "Taken over" }))).await.0, 404);
    assert_eq!(env.get(&ka, &record).await.1["record"], json!({}), "nor did B write A's record");
    let (status_now,): (String,) =
        sqlx::query_as("SELECT status FROM participants WHERE id = $1").bind(pa).fetch_one(&env.st.db).await.unwrap();
    assert_eq!(status_now, "registered", "B's delete did not touch A's participant");
    let (_, list) = env.get(&kb, "/v1/participants").await;
    assert!(list["items"].as_array().unwrap().iter().all(|p| p["identifier"] != SELLER), "{list}");
    assert_eq!(status(&env, &ka, M::GET, &format!("/v1/participants/{pa}")).await, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api1_the_archive_export_holds_only_the_callers_documents() {
    let env = need_db!(setup("ow_api1_export").await);
    let (ka, kb, a_doc, b_doc, _, _) = exchanged(&env).await;
    for (key, mine, theirs) in [(&ka, &a_doc, &b_doc), (&kb, &b_doc, &a_doc)] {
        let res = env
            .http
            .get(format!("{}/v1/archive/export?{}", env.api, common::around_now()))
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        let text = res.text().await.unwrap();
        let ids: Vec<String> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, std::slice::from_ref(mine));
        assert!(!text.contains(theirs.as_str()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api1_lookup_reveals_reachability_not_ownership() {
    let env = need_db!(setup("ow_api1_lookup").await);
    let ((a, _), (_, kb)) = env.seller_and_buyer().await;
    let (_, v) = env.get(&kb, &format!("/v1/lookup?participant={BUYER}")).await;
    assert_eq!(v["reachable"], true, "{v}");
    let text = v.to_string();
    assert!(!text.contains(&a.to_string()) && !text.contains("client"), "no account data: {text}");
}

// ==== API2:2023 Broken Authentication =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api2_every_kind_of_bad_credential_gets_the_same_401() {
    let env = need_db!(setup("ow_api2_bad").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    let key_id = key.split('_').nth(1).unwrap().to_string();
    let wrong_secret = format!("fasp_{key_id}_{}", "0".repeat(64));
    let unknown_id = format!("fasp_000000000000_{}", "a".repeat(64));
    let url = format!("{}/v1/me", env.api);
    let mut answers = Vec::new();
    for header in [
        None,
        Some(format!("Basic {key}")),
        Some("Bearer".to_string()),
        Some("Bearer ".to_string()),
        Some(format!("bearer {key}")),
        Some("Bearer fasp_zz".to_string()),
        Some(format!("Bearer {key}x")),
        Some(format!("Bearer {}", key.replace("fasp_", "fsk_"))),
        Some(format!("Bearer {unknown_id}")),
        Some(format!("Bearer {wrong_secret}")),
    ] {
        let mut r = env.http.get(&url);
        if let Some(h) = &header {
            r = r.header("Authorization", h);
        }
        let res = r.send().await.unwrap();
        answers.push((res.status().as_u16(), res.text().await.unwrap()));
    }
    // One answer for every failure: nothing tells an unknown key id from a wrong secret.
    let first = answers[0].clone();
    assert_eq!(first.0, 401);
    assert!(answers.iter().all(|a| *a == first), "{answers:?}");
    // The real key works, the client is who it says.
    let (code, me) = env.get(&key, "/v1/me").await;
    assert_eq!((code, me["client_id"].as_str()), (200, Some(client.to_string().as_str())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api2_revoked_keys_and_disabled_clients_are_locked_out_and_rotation_works() {
    let env = need_db!(setup("ow_api2_revoke").await);
    let (client, old) = env.client("Falcon Trading", ALL).await;
    // Rotation: a second key works next to the first; revoking the first leaves the second.
    let new = env.key(client, ALL).await;
    let old_id = old.split('_').nth(1).unwrap().to_string();
    fiscenvo_asp::cli::command(&env.st, "key-revoke", std::slice::from_ref(&old_id)).await.unwrap();
    assert_eq!(status(&env, &old, M::GET, "/v1/me").await, 401);
    assert_eq!(status(&env, &new, M::GET, "/v1/me").await, 200);
    assert!(fiscenvo_asp::cli::command(&env.st, "key-revoke", &[old_id]).await.is_err(), "revoked once");
    // A disabled client's keys stop at once.
    sqlx::query("UPDATE clients SET disabled = true WHERE id = $1").bind(client).execute(&env.st.db).await.unwrap();
    assert_eq!(status(&env, &new, M::GET, "/v1/me").await, 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api2_key_secrets_are_stored_hashed_and_compared_in_constant_time() {
    let env = need_db!(setup("ow_api2_hash").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let secret = key.rsplit('_').next().unwrap();
    let (hash,): (Vec<u8>,) = sqlx::query_as("SELECT hash FROM api_keys").fetch_one(&env.st.db).await.unwrap();
    assert_eq!(hash.len(), 32);
    assert!(!String::from_utf8_lossy(&hash).contains(secret));
    let dump: (String,) =
        sqlx::query_as("SELECT string_agg(api_keys::text, ',') FROM api_keys").fetch_one(&env.st.db).await.unwrap();
    assert!(!dump.0.contains(secret), "the secret is nowhere in the table");
    // The comparison is the constant-time one (subtle), and it is what auth.rs uses.
    use fiscenvo_asp::crypto::ct_eq;
    assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"abc", b"abcd"));
    let auth = std::fs::read_to_string(format!("{}/src/auth.rs", env!("CARGO_MANIFEST_DIR"))).unwrap();
    assert!(auth.contains("crypto::ct_eq(&stored, &hash)"));
}

// ==== API3:2023 Broken Object Property Level Authorization ======================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api3_extra_properties_cannot_set_status_owner_or_id() {
    let env = need_db!(setup("ow_api3_mass").await);
    let (_, ka) = env.client("Falcon Trading", ALL).await;
    let (b, kb) = env.client("Oasis Retail", ALL).await;
    let chosen = Uuid::new_v4();
    let (code, p) = env
        .call(
            &ka,
            M::POST,
            "/v1/participants",
            Some(json!({
                "identifier": SELLER, "name": "Falcon", "status": "registered", "client_id": b, "id": chosen,
                "scheme": "9999", "status_detail": "verified by the operator", "created_at": "2000-01-01T00:00:00Z"
            })),
        )
        .await;
    assert_eq!(code, 201, "{p}");
    assert_eq!(p["status"], "unverified");
    assert_ne!(p["id"], json!(chosen));
    assert_eq!(p["status_detail"], Value::Null);
    let pid = p["id"].as_str().unwrap();
    assert_eq!(status(&env, &ka, M::GET, &format!("/v1/participants/{pid}")).await, 200, "owned by the caller");
    assert_eq!(status(&env, &kb, M::GET, &format!("/v1/participants/{pid}")).await, 404);
    let (scheme,): (String,) = sqlx::query_as("SELECT scheme FROM participants").fetch_one(&env.st.db).await.unwrap();
    assert_eq!(scheme, "0235");
    // The webhook secret is ours to make; the URL is the caller's own.
    let (code, w) = env
        .call(
            &kb,
            M::PUT,
            "/v1/webhook",
            Some(json!({"url": "https://b.example/h", "secret": "mine", "client_id": Uuid::new_v4()})),
        )
        .await;
    assert_eq!(code, 200, "{w}");
    assert!(w["secret"].as_str().unwrap().starts_with("whsec_") && w["secret"] != "mine");
    let (_, me_a) = env.get(&ka, "/v1/me").await;
    assert_eq!(me_a["webhook_url"], Value::Null, "A's webhook untouched");
    // A JSON document cannot carry the document's state, owner or id either: unknown fields are refused.
    let mut doc: Value = serde_json::from_str(&fixture("../json/standard-invoice.json")).unwrap();
    for (k, v) in [
        ("status", json!("delivered")),
        ("client_id", json!(b)),
        ("id", json!(chosen)),
        ("fta_state", json!("accepted")),
    ] {
        doc[k] = v;
        let res = env
            .http
            .post(format!("{}/v1/documents", env.api))
            .bearer_auth(&ka)
            .header("Content-Type", "application/json")
            .body(doc.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 422, "{k}");
        doc.as_object_mut().unwrap().remove(k);
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    let _ = b;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api3_answers_expose_only_documented_properties() {
    let env = need_db!(setup("ow_api3_exposure").await);
    let (ka, _, a_doc, _, _, _) = exchanged(&env).await;
    let keys = |v: &Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    let documented = [
        "acknowledged_at",
        "amount_due",
        "buyer_name",
        "created_at",
        "currency",
        "direction",
        "document_type",
        "due_date",
        "errors",
        "failure",
        "fta_state",
        "id",
        "issue_date",
        "kind",
        "message",
        "number",
        "pint_version",
        "receiver",
        "seller_name",
        "sender",
        "state",
        "status",
        "updated_at",
        "uuid",
    ];
    let (_, list) = env.get(&ka, "/v1/documents").await;
    assert_eq!(keys(&list["items"][0]), documented);
    let mut with_events: Vec<&str> = documented.to_vec();
    with_events.push("events");
    with_events.sort();
    assert_eq!(keys(&env.doc(&ka, &a_doc).await), with_events);
    let (_, me) = env.get(&ka, "/v1/me").await;
    assert_eq!(keys(&me), ["client_id", "key_id", "name", "scopes", "webhook_url"]);
    let (_, parts) = env.get(&ka, "/v1/participants").await;
    assert_eq!(
        keys(&parts["items"][0]),
        [
            "country",
            "created_at",
            "directory",
            "end_user_status",
            "id",
            "identifier",
            "name",
            "specifications",
            "status",
            "status_detail"
        ]
    );
    // The webhook secret is shown once, never again.
    let (_, w) = env.call(&ka, M::PUT, "/v1/webhook", Some(json!({"url": "https://a.example/h"}))).await;
    let secret = w["secret"].as_str().unwrap().to_string();
    for path in ["/v1/me", "/v1/participants", "/v1/documents"] {
        assert!(!env.get(&ka, path).await.1.to_string().contains(&secret), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api3_database_errors_never_reach_events_or_webhooks() {
    let env = need_db!(setup_with("ow_api3_dberr", |c| c.fta_reporting = false).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    // Recording the peer before sending fails in the database on the last attempt: the document fails, and says only that.
    sqlx::query("CREATE OR REPLACE FUNCTION refuse() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'simulated outage'; END $$ LANGUAGE plpgsql")
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse BEFORE UPDATE OF peer_ap ON documents FOR EACH ROW EXECUTE FUNCTION refuse()")
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'send'").execute(&env.st.db).await.unwrap();
    env.run_jobs().await;
    let v = env.doc(&ka, &id).await;
    assert_eq!(v["state"], "failed", "{v}");
    let text = v.to_string();
    assert!(
        text.contains("database unavailable") && !text.contains("simulated outage") && !text.contains("peer_ap"),
        "{text}"
    );
}

// ==== API4:2023 Unrestricted Resource Consumption ===============================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api4_each_key_is_rate_limited_and_wrong_secrets_never_count() {
    let env = need_db!(setup_with("ow_api4_rate", |c| c.rate_limit_per_minute = 3).await);
    let (client, _) = env.client("Falcon Trading", ALL).await;
    let minute = || fiscenvo_asp::now_secs() / 60;
    for _ in 0..3 {
        // New keys for each try: a try cut by the minute's end has used up part of the next window.
        let (key, other) = (env.key(client, ALL).await, env.key(client, ALL).await);
        let start = minute();
        let mut codes = Vec::new();
        for _ in 0..4 {
            codes.push(status(&env, &key, M::GET, "/v1/me").await);
        }
        let (_, body) = env.get(&key, "/v1/me").await;
        let per_key = status(&env, &other, M::GET, "/v1/me").await;
        // Guessing the secret of a known key id (ids are not secret) never uses up that key's limit.
        let guess = format!("fasp_{}_{}", other.split('_').nth(1).unwrap(), "f".repeat(64));
        let mut guesses = Vec::new();
        for _ in 0..5 {
            guesses.push(status(&env, &guess, M::GET, "/v1/me").await);
        }
        let owner = status(&env, &other, M::GET, "/v1/me").await;
        if minute() != start {
            continue; // the window rolled over mid-test; try again
        }
        assert_eq!(codes, [200, 200, 200, 429]);
        assert_eq!(body["error"], "rate_limited");
        assert_eq!(per_key, 200, "per key");
        assert_eq!(guesses, [401; 5]);
        assert_eq!(owner, 200, "the owner keeps its limit");
        return;
    }
    panic!("could not run within one rate-limit window");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api4_bodies_are_limited_per_kind() {
    let env = need_db!(setup("ow_api4_body").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    // JSON endpoints take 64 KiB.
    let big_name = "x".repeat(70 * 1024);
    let (code, _) = env
        .call(&ka, M::POST, "/v1/participants", Some(json!({"identifier": "0235:1000000001", "name": big_name})))
        .await;
    assert_eq!(code, 413);
    let (code, _) = env
        .call(&ka, M::PUT, "/v1/webhook", Some(json!({"url": format!("https://a.example/{}", "x".repeat(70 * 1024))})))
        .await;
    assert_eq!(code, 413);
    // Documents take MAX_DOCUMENT_BYTES (5 MiB here); the server may answer from Content-Length alone.
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("Content-Type", "application/xml")
        .body("x".repeat(6 * 1024 * 1024))
        .send()
        .await;
    assert!(res.map(|r| r.status() == 413).unwrap_or(true));
    // So do JSON documents, and the UBL written from one.
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("Content-Type", "application/json")
        .body(format!("{{\"note\": \"{}\"}}", "x".repeat(6 * 1024 * 1024)))
        .send()
        .await;
    assert!(res.map(|r| r.status() == 413).unwrap_or(true));
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    // The AS4 endpoint takes twice that plus the envelope.
    let res =
        env.http.post(&env.as4).header("Content-Type", as4::SOAP_CT).body(vec![b' '; 12 * 1024 * 1024]).send().await;
    assert!(res.map(|r| r.status() == 413).unwrap_or(true));
}

/// Opens an authenticated request that announces a body and then sends nothing.
async fn stalled(base: &str, path: &str, key: &str) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut s = tokio::net::TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
    s.write_all(
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nContent-Length: 1000\r\n\r\n<"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api4_the_client_api_sheds_load_and_cuts_slow_uploads() {
    let env = need_db!(
        setup_with("ow_api4_conc", |c| {
            c.max_concurrent_requests = 1;
            c.request_timeout = Duration::from_secs(2);
        })
        .await
    );
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let mut held = stalled(&env.api, "/v1/documents", &key).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let res = env.http.get(format!("{}/v1/me", env.api)).bearer_auth(&key).send().await.unwrap();
    assert_eq!(res.status(), 503);
    assert!(res.headers().contains_key("retry-after"));
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(5), held.read(&mut buf)).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 408"));
    assert_eq!(status(&env, &key, M::GET, "/v1/me").await, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api4_exports_and_lists_are_bounded() {
    let env = need_db!(setup("ow_api4_bounds").await);
    let (client, key) = env.client("Falcon Trading", ALL).await;
    assert_eq!(status(&env, &key, M::GET, "/v1/archive/export?from=2025-01-01&to=2026-01-03").await, 400);
    assert_eq!(status(&env, &key, M::GET, "/v1/archive/export?from=2026-02-01&to=2026-01-01").await, 400);
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, retain_until)
         SELECT gen_random_uuid(), $1, 'outbound', 'rejected', 'not_required', 'unknown', '', '', '', '', '\\x00', '\\x00', gen_random_uuid()::text, now() + interval '1 day'
         FROM generate_series(1, 205)",
    )
    .bind(client)
    .execute(&env.st.db)
    .await
    .unwrap();
    for (limit, n) in [("100000", 200), ("0", 1), ("-5", 1), ("7", 7)] {
        let (_, v) = env.get(&key, &format!("/v1/documents?limit={limit}")).await;
        assert_eq!(v["items"].as_array().unwrap().len(), n, "limit={limit}");
    }
}

// ==== API5:2023 Broken Function Level Authorization =============================================================

/// Every route with the scope it needs; ids are random, so an authorised call answers 404, never 403.
fn routes() -> Vec<(M, String, &'static str, Option<(&'static str, String)>)> {
    let (doc, part) = (Uuid::new_v4(), Uuid::new_v4());
    let json = |v: Value| Some(("application/json", v.to_string()));
    vec![
        (M::POST, "/v1/documents".into(), "documents:write", Some(("application/xml", "not xml".to_string()))),
        (M::GET, "/v1/documents".into(), "documents:read", None),
        (M::GET, format!("/v1/documents/{doc}"), "documents:read", None),
        (M::GET, format!("/v1/documents/{doc}/xml"), "documents:read", None),
        (M::GET, format!("/v1/documents/{doc}/tdd"), "documents:read", None),
        (M::GET, format!("/v1/documents/{doc}/evidence"), "documents:read", None),
        (M::POST, format!("/v1/documents/{doc}/acknowledge"), "documents:write", None),
        (M::POST, format!("/v1/documents/{doc}/retry"), "documents:write", None),
        (
            M::POST,
            "/v1/participants".into(),
            "participants:write",
            json(json!({"identifier": "0235:1000000001", "name": "x"})),
        ),
        (M::GET, "/v1/participants".into(), "participants:read", None),
        (M::GET, format!("/v1/participants/{part}"), "participants:read", None),
        (M::DELETE, format!("/v1/participants/{part}"), "participants:write", None),
        (M::GET, format!("/v1/participants/{part}/end-user"), "participants:read", None),
        (
            M::PATCH,
            format!("/v1/participants/{part}/end-user"),
            "participants:write",
            json(json!({ "legal_name": "x" })),
        ),
        (M::GET, format!("/v1/lookup?participant={BUYER}"), "participants:read", None),
        (M::PUT, "/v1/webhook".into(), "webhooks:write", json(json!({"url": "https://a.example/h"}))),
        (M::DELETE, "/v1/webhook".into(), "webhooks:write", None),
        (M::GET, "/v1/archive/export?from=2026-01-01&to=2026-02-01".into(), "archive:read", None),
        (M::POST, "/v1/validate".into(), "documents:write", Some(("application/xml", "not xml".to_string()))),
        (M::POST, "/v1/documents".into(), "documents:write", Some(("application/json", "{}".to_string()))),
        (M::POST, "/v1/validate".into(), "documents:write", Some(("application/json", "{}".to_string()))),
        (M::GET, "/v1/usage?from=2026-01-01&to=2026-02-01".into(), "documents:read", None),
        (M::POST, "/v1/webhook/test".into(), "webhooks:write", None),
        (M::GET, "/v1/webhook/deliveries".into(), "webhooks:write", None),
    ]
}

async fn call_route(env: &Env, key: &str, method: &M, path: &str, body: &Option<(&str, String)>) -> (u16, String) {
    let mut r = env.http.request(method.clone(), format!("{}{path}", env.api)).bearer_auth(key);
    if let Some((ct, b)) = body {
        r = r.header("Content-Type", *ct).body(b.clone());
    }
    let res = r.send().await.unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api5_every_route_needs_its_scope_and_nothing_else_will_do() {
    let env = need_db!(setup("ow_api5_scopes").await);
    let (client, _) = env.client("Falcon Trading", ALL).await;
    let none = env.key(client, &[]).await;
    assert_eq!(status(&env, &none, M::GET, "/v1/me").await, 200, "a key without scopes still identifies itself");
    assert_eq!(status(&env, &none, M::GET, "/v1/schemas/document").await, 200, "the JSON Schema is for any key");
    for (method, path, scope, body) in routes() {
        let all_but: Vec<&str> = ALL.iter().copied().filter(|s| *s != scope).collect();
        for key in [none.clone(), env.key(client, &all_but).await] {
            let (code, text) = call_route(&env, &key, &method, &path, &body).await;
            assert_eq!(code, 403, "{method} {path} without {scope}: {text}");
            assert!(text.contains(scope), "{text}");
        }
        let only = env.key(client, &[scope]).await;
        let (code, text) = call_route(&env, &only, &method, &path, &body).await;
        assert!(code != 403 && code != 401, "{method} {path} with {scope}: {code} {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api5_a_read_only_key_changes_nothing() {
    let env = need_db!(setup("ow_api5_readonly").await);
    let (_, (b, kb)) = env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    env.as4_send(&peer, &h, &invoice(1), &new_message_id()).await;
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let inbound = inbox["items"][0]["id"].as_str().unwrap().to_string();
    let (pid,): (Uuid,) =
        sqlx::query_as("SELECT id FROM participants WHERE client_id = $1").bind(b).fetch_one(&env.st.db).await.unwrap();
    let reader = env.key(b, &["documents:read", "participants:read", "archive:read"]).await;
    let attempts = [
        (M::POST, "/v1/documents".to_string(), Some(("application/xml", invoice(2)))),
        (M::POST, format!("/v1/documents/{inbound}/acknowledge"), None),
        (M::POST, format!("/v1/documents/{inbound}/retry"), None),
        (
            M::POST,
            "/v1/participants".to_string(),
            Some(("application/json", json!({"identifier": "0235:1000000002", "name": "x"}).to_string())),
        ),
        (M::DELETE, format!("/v1/participants/{pid}"), None),
        (
            M::PATCH,
            format!("/v1/participants/{pid}/end-user"),
            Some(("application/json", json!({ "legal_name": "x" }).to_string())),
        ),
        (
            M::PUT,
            "/v1/webhook".to_string(),
            Some(("application/json", json!({"url": "https://b.example/h"}).to_string())),
        ),
        (M::DELETE, "/v1/webhook".to_string(), None),
        (M::POST, "/v1/webhook/test".to_string(), None),
    ];
    for (m, p, body) in attempts {
        assert_eq!(call_route(&env, &reader, &m, &p, &body).await.0, 403, "{m} {p}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE acknowledged_at IS NOT NULL").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM participants WHERE status = 'registered'").await, 2);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'outbound'").await, 0);
}

/// `#/components/...` of the served OpenAPI document, resolved.
fn spec_resolve<'a>(spec: &'a Value, v: &'a Value) -> &'a Value {
    v["$ref"].as_str().map(|r| spec.pointer(r.trim_start_matches('#')).unwrap()).unwrap_or(v)
}

/// A request for an operation of docs/openapi.yaml: its path with random ids, its required query parameters from
/// their examples, and a body (UBL that is no invoice, or the JSON example with the test's webhook receiver).
fn spec_request(spec: &Value, path: &str, op: &Value, hook: &str) -> (String, Option<(&'static str, String)>) {
    let random = Uuid::new_v4().to_string();
    let mut url =
        path.replace("{id}", &random).replace("{key_id}", "000000000000").replace("{participant_id}", &random);
    let query: Vec<String> = op["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| spec_resolve(spec, p))
        .filter(|p| p["in"] == "query" && p["required"] == true)
        .map(|p| format!("{}={}", p["name"].as_str().unwrap(), p["example"].as_str().unwrap()))
        .collect();
    if !query.is_empty() {
        url = format!("{url}?{}", query.join("&"));
    }
    let body = op.get("requestBody").map(|b| {
        let content = &spec_resolve(spec, b)["content"];
        if content.get("application/xml").is_some() {
            return ("application/xml", "<x/>".to_string());
        }
        let media = &content["application/json"];
        let mut example = match media.get("example") {
            Some(e) => e.clone(),
            None => media["examples"].as_object().unwrap().values().next().unwrap()["value"].clone(),
        };
        if example.get("url").is_some() {
            example["url"] = json!(hook);
        }
        ("application/json", example.to_string())
    });
    (url, body)
}

/// Every operation of docs/openapi.yaml as documented: the public ones answer without a key and every other is
/// `401` without one; a key of a kind the operation does not name is refused; with the documented scope missing
/// it is `403`, and the documented scope alone is enough.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api5_each_operation_needs_the_key_kind_and_scope_its_openapi_operation_names() {
    let env = need_db!(setup("ow_api5_spec").await);
    let spec: Value = serde_json::from_str(fiscenvo_asp::api::OPENAPI).unwrap();
    let (client, _) = env.client("Falcon Trading", &[]).await;
    let (partner, pk) = env.partner("Desert ERP", false).await;
    let (sandbox, _) = env.sandbox_client(&pk, "Falcon (test)").await;
    let all = |kind: &str| if kind == "partnerKey" { PARTNER_ALL.to_vec() } else { ALL.to_vec() };
    let mut keys = std::collections::HashMap::<String, String>::new();
    let mut key = async |kind: &str, scopes: &[&str]| -> String {
        let id = format!("{kind} {}", scopes.join(","));
        if let Some(k) = keys.get(&id) {
            return k.clone();
        }
        let k = match kind {
            "clientKey" => env.key(client, scopes).await,
            "sandboxKey" => {
                let path = format!("/v1/partner/clients/{sandbox}/keys");
                let (code, k) = env.pcall(&pk, M::POST, &path, json!({ "scopes": scopes })).await;
                assert_eq!(code, 201, "{k}");
                k["key"].as_str().unwrap().to_string()
            }
            _ => op(&env, "partner-key-create", &[&partner.to_string(), &scopes.join(",")]).await,
        };
        keys.insert(id, k.clone());
        k
    };
    let mut checked = 0;
    for (method, path, operation) in spec_operations() {
        let at = format!("{method} {path}");
        let m = M::from_bytes(method.as_bytes()).unwrap();
        let (url, body) = spec_request(&spec, &path, &operation, &env.hook_url);
        let mut anonymous = env.http.request(m.clone(), format!("{}{url}", env.api));
        if let Some((ct, b)) = &body {
            anonymous = anonymous.header("Content-Type", *ct).body(b.clone());
        }
        let code = anonymous.send().await.unwrap().status().as_u16();
        let security = operation["security"].as_array().unwrap();
        if security.is_empty() {
            assert_eq!(code, 200, "{at} is public");
            continue;
        }
        assert_eq!(code, 401, "{at} without a key");
        let partner_op = security.iter().any(|r| r.get("partnerKey").is_some());
        for kind in ["clientKey", "sandboxKey", "partnerKey"] {
            let Some(scopes) = security.iter().find_map(|r| r.get(kind)) else {
                // Across the client/partner divide a key is no key; a production key on a sandbox-only call is 403.
                let k = key(kind, &all(kind)).await;
                let (code, text) = call_route(&env, &k, &m, &url, &body).await;
                let want = if (kind == "partnerKey") == partner_op { 403 } else { 401 };
                assert_eq!(code, want, "{at} with a {kind}: {text}");
                continue;
            };
            match scopes.as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect::<Vec<_>>()[..] {
                [] => {
                    let (code, text) = call_route(&env, &key(kind, &all(kind)).await, &m, &url, &body).await;
                    assert_eq!(code, 200, "{at} with a {kind}: {text}");
                }
                [scope] => {
                    let but: Vec<&str> = all(kind).into_iter().filter(|s| *s != scope).collect();
                    let (code, text) = call_route(&env, &key(kind, &but).await, &m, &url, &body).await;
                    assert_eq!(code, 403, "{at} with a {kind} without {scope}: {text}");
                    assert!(text.contains(scope), "{text}");
                    let (code, text) = call_route(&env, &key(kind, &[scope]).await, &m, &url, &body).await;
                    assert!(code != 401 && code != 403, "{at} with a {kind} with {scope} alone: {code} {text}");
                }
                _ => panic!("{at}: more than one scope"),
            }
            checked += 1;
        }
    }
    assert!(checked >= 60, "{checked}");
}

// ==== API6:2023 Unrestricted Access to Sensitive Business Flows =================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api6_claiming_a_tin_registers_nothing_and_a_verified_tin_cannot_be_hijacked() {
    let env = need_db!(setup("ow_api6_claims").await);
    let (_, ka) = env.client("Falcon Trading", ALL).await;
    let (_, kb) = env.client("Squatter", ALL).await;
    let env = &env;
    let claim = |key: String| async move {
        env.call(&key, M::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "x"}))).await
    };
    let (code, pa) = claim(ka.clone()).await;
    assert_eq!(code, 201);
    for _ in 0..5 {
        assert_eq!(claim(ka.clone()).await.0, 409, "one claim per account");
    }
    // A second account may claim too (claims block nobody), but nothing reaches the SML or can send.
    let (code, pb) = claim(kb.clone()).await;
    assert_eq!(code, 201);
    env.run_jobs().await;
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_register'").await, 0);
    assert_eq!(env.submit(&kb, &invoice(1), None).await.0, 403);
    // The operator verifies the real owner; the squatter's claim can then never be verified.
    let id = |p: &Value| Uuid::parse_str(p["id"].as_str().unwrap()).unwrap();
    fiscenvo_asp::cli::verify_participant(&env.st, id(&pa), &Default::default()).await.unwrap();
    let e = fiscenvo_asp::cli::verify_participant(&env.st, id(&pb), &Default::default()).await.unwrap_err();
    assert!(e.contains("another client"), "{e}");
    env.until("registered", async || {
        env.get(&ka, &format!("/v1/participants/{}", id(&pa))).await.1["status"] == "registered"
    })
    .await;
    let (_, kc) = env.client("Late squatter", ALL).await;
    assert_eq!(claim(kc).await.0, 409, "a verified TIN cannot be claimed again");
    assert_eq!(env.submit(&kb, &invoice(2), None).await.0, 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api6_a_submission_flood_sends_one_invoice_once() {
    let env = need_db!(setup_with("ow_api6_flood", |c| c.rate_limit_per_minute = 12).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let xml = invoice(1);
    let mut codes = Vec::new();
    for i in 0..20 {
        codes.push(env.submit(&ka, &xml, Some(&format!("k{i}"))).await.0);
    }
    assert_eq!(codes.iter().filter(|c| **c == 202).count(), 1, "{codes:?}");
    assert!(codes.iter().all(|c| matches!(c, 202 | 409 | 429)), "{codes:?}");
    assert!(codes.contains(&429), "the rest of the flood is throttled: {codes:?}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'send'").await, 1);
}

// ==== API7:2023 Server Side Request Forgery =====================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api7_webhook_urls_to_internal_addresses_are_refused() {
    let env = need_db!(setup_with("ow_api7_put", |c| c.allow_private_network = false).await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    for url in [
        "http://erp.example.com/h",
        "https://127.0.0.1/h",
        "https://127.1/h",
        "https://0x7f000001/h",
        "https://2130706433/h",
        "https://10.0.0.5/h",
        "https://192.168.1.1/h",
        "https://172.16.0.1/h",
        "https://100.64.0.1/h",
        "https://169.254.169.254/latest/meta-data/",
        "https://0.0.0.0/h",
        "https://[::1]/h",
        "https://[::ffff:127.0.0.1]/h",
        "https://[fd00::1]/h",
        "https://[fe80::1]/h",
        "https://[64:ff9b::a9fe:a9fe]/h",
        "https://[2002:a9fe:a9fe::]/h",
        "https://224.0.0.1/h",
        "https://user:pass@erp.example.com/h",
        "ftp://erp.example.com/h",
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/_FLUSHALL",
        "javascript:alert(1)",
        "not a url",
    ] {
        let (code, v) = env.call(&key, M::PUT, "/v1/webhook", Some(json!({ "url": url }))).await;
        assert_eq!(code, 400, "{url}: {v}");
    }
    assert_eq!(env.count("SELECT count(*) FROM clients WHERE webhook_url IS NOT NULL").await, 0);
}

async fn listening_hook() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let (l, url) = bind().await;
    let h = hits.clone();
    serve(
        l,
        Router::new().route(
            "/hook",
            post(move || {
                h.fetch_add(1, Ordering::SeqCst);
                async { "ok" }
            }),
        ),
    );
    (url, hits)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api7_webhook_delivery_never_reaches_internal_hosts_even_by_name() {
    let env = need_db!(setup_with("ow_api7_deliver", |c| c.allow_private_network = false).await);
    let ((a, ka), _) = env.seller_and_buyer().await;
    let (url, hits) = listening_hook().await;
    let port = url.rsplit(':').next().unwrap().to_string();
    // Stored directly (as if set before the rules, or by a rebinding name): a literal loopback address and a
    // name that resolves to it.
    for target in [format!("http://127.0.0.1:{port}/hook"), format!("http://localhost:{port}/hook")] {
        sqlx::query("UPDATE clients SET webhook_url = $2, webhook_secret = $3 WHERE id = $1")
            .bind(a)
            .bind(&target)
            .bind(env.st.vault.seal(&format!("client:{a}:webhook"), b"whsec_x"))
            .execute(&env.st.db)
            .await
            .unwrap();
        env.submit(&ka, "not xml", None).await;
        for _ in 0..3 {
            fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0, "{target}");
    }
    assert!(env.count("SELECT count(*) FROM webhook_events").await > 0);
    assert_eq!(env.count("SELECT count(*) FROM webhook_events WHERE delivered_at IS NOT NULL").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api7_private_endpoints_from_the_directory_are_never_called() {
    let (cert, _) = self_signed("POP000500");
    for (i, url) in
        ["http://127.0.0.1:9/as4", "https://[::1]:9/as4", "http://10.1.2.3/as4", "http://[64:ff9b::7f00:1]/as4"]
            .into_iter()
            .enumerate()
    {
        let dir = dir_file(json!({ BUYER: { "url": url, "cert_pem": cert } }));
        let env = need_db!(
            setup_with(&format!("ow_api7_ep{i}"), |c| {
                c.directory = static_dir(dir.clone());
                c.allow_private_network = false;
                c.fta_reporting = false;
            })
            .await
        );
        let ((_, ka), _) = env.seller_and_buyer().await;
        let (_, d) = env.submit(&ka, &invoice(1), None).await;
        env.run_jobs().await;
        let v = env.doc(&ka, d["id"].as_str().unwrap()).await;
        assert_eq!(v["state"], "failed", "{url}: {v}");
        assert!(v.to_string().contains("not a public address"), "{url}: {v}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api7_crl_urls_of_unchained_certificates_are_never_fetched() {
    let fetched = Arc::new(AtomicUsize::new(0));
    let (l, url) = bind().await;
    let f = fetched.clone();
    serve(
        l,
        Router::new().route(
            "/x.crl",
            get(move || {
                f.fetch_add(1, Ordering::SeqCst);
                async { "x" }
            }),
        ),
    );
    let trusted = TestCa::new("Test Peppol AP CA");
    let stranger = TestCa::new("Attacker CA");
    let env = need_db!(
        setup_with("ow_api7_crl", |c| {
            c.ap_trust_roots_pem = Some(trusted.pem.clone());
            c.revocation_check = true;
        })
        .await
    );
    let (pem, _) = stranger.issue_with("POP000666", 1, Some(&format!("{url}/x.crl")), None);
    let cert = Cert::from_pem(&pem).unwrap();
    assert!(fiscenvo_asp::transport::trust(&env.st, env.st.ap_trust.as_ref(), &cert).await.is_err());
    assert_eq!(fetched.load(Ordering::SeqCst), 0, "an attacker's certificate makes us fetch nothing");
}

// ==== API8:2023 Security Misconfiguration =========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api8_errors_are_generic_json_without_internals() {
    let env = need_db!(setup("ow_api8_errors").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    break_inserts(&env, "jobs").await;
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(&ka)
        .header("Content-Type", "application/xml")
        .body(invoice(1))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 500);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body, json!({"error": "internal", "message": "internal error"}));
    // Unknown routes and methods: no stack trace, no framework banner.
    for (m, path) in [(M::GET, "/nope"), (M::GET, "/v1/../../etc/passwd"), (M::PATCH, "/v1/documents")] {
        let res = env.http.request(m.clone(), format!("{}{path}", env.api)).bearer_auth(&ka).send().await.unwrap();
        let code = res.status().as_u16();
        let text = res.text().await.unwrap();
        assert!(code == 404 || code == 405, "{m} {path}: {code}");
        for leak in ["panicked", "src/", "sqlx", "axum", "backtrace"] {
            assert!(!text.contains(leak), "{m} {path}: {text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api8_no_cors_no_banner_and_no_ops_endpoints_on_public_listeners() {
    let env = need_db!(setup("ow_api8_headers").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let res = env
        .http
        .get(format!("{}/v1/me", env.api))
        .bearer_auth(&key)
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    for h in ["access-control-allow-origin", "access-control-allow-credentials", "server", "x-powered-by"] {
        assert!(!res.headers().contains_key(h), "{h}");
    }
    let pre = env
        .http
        .request(M::OPTIONS, format!("{}/v1/documents", env.api))
        .header("Origin", "https://evil.example")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .unwrap();
    assert!(!pre.headers().contains_key("access-control-allow-origin"));
    assert_ne!(pre.status(), 200);
    // Metrics and readiness live on the internal ops listener only.
    for path in ["/metrics", "/readyz"] {
        assert_eq!(env.http.get(format!("{}{path}", env.api)).send().await.unwrap().status(), 404, "{path}");
        let as4_base = env.as4.trim_end_matches("/as4");
        assert_eq!(env.http.get(format!("{as4_base}{path}")).send().await.unwrap().status(), 404, "{path}");
    }
    // Liveness is public and says nothing more.
    let hz = env.http.get(format!("{}/healthz", env.api)).send().await.unwrap();
    assert_hardened(&hz);
    assert_eq!(hz.text().await.unwrap(), "ok");
    // Every answer of the client API, errors included, carries the hardening headers.
    let me = env.http.get(format!("{}/v1/me", env.api)).bearer_auth(&key).send().await.unwrap();
    let unauthorised = env.http.get(format!("{}/v1/me", env.api)).send().await.unwrap();
    let missing = env
        .http
        .get(format!("{}/v1/documents/{}/xml", env.api, Uuid::new_v4()))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    for (res, code) in [(&me, 200), (&unauthorised, 401), (&missing, 404)] {
        assert_eq!(res.status().as_u16(), code);
        assert_hardened(res);
    }
}

fn assert_hardened(res: &reqwest::Response) {
    let h = |n: &str| res.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    assert_eq!(h("x-content-type-options"), "nosniff");
    assert_eq!(h("content-security-policy"), "default-src 'none'; frame-ancestors 'none'");
    assert_eq!(h("cache-control"), "no-store");
    assert_eq!(h("referrer-policy"), "no-referrer");
    assert!(!res.headers().contains_key("access-control-allow-origin"));
}

// Test-stage shortcuts (PEPPOL_TRUST_ANY, ALLOW_PRIVATE_NETWORK, static directory, revocation off, http AP URL,
// world-readable keys) refusing to start in production: config::tests in crates/asp/src/config.rs
// (missing_invalid_or_dangerous_settings_refuse_to_start_with_a_clear_message,
// a_world_readable_private_key_is_refused_in_production).

// ==== API9:2023 Improper Inventory Management ====================================================================

/// (method, path) pairs from the `.route(...)` calls of the client API (api.rs and lib.rs `api_app`).
fn routes_in_code() -> std::collections::BTreeSet<(String, String)> {
    let dir = env!("CARGO_MANIFEST_DIR");
    let read = |f: &str| std::fs::read_to_string(format!("{dir}/src/{f}")).unwrap();
    // The client API, the partner API and the sandbox's own route are all served by api_app.
    let api = [read("api.rs"), read("partner.rs"), read("sandbox.rs")].join("\n");
    let lib = read("lib.rs");
    let app = &lib[lib.find("pub fn api_app").unwrap()..];
    let app = &app[..app.find("\n}").unwrap()];
    let mut out = std::collections::BTreeSet::new();
    for line in api.lines().chain(app.lines()).filter(|l| l.contains(".route(\"")) {
        let rest = &line[line.find(".route(\"").unwrap() + 8..];
        let path = &rest[..rest.find('"').unwrap()];
        let calls = &rest[rest.find('"').unwrap()..];
        for m in ["get", "post", "put", "patch", "delete"] {
            let pat = format!("{m}(");
            let found = calls.match_indices(&pat).any(|(i, _)| {
                i == 0 || !calls.as_bytes()[i - 1].is_ascii_alphanumeric() && calls.as_bytes()[i - 1] != b'_'
            });
            if found {
                out.insert((m.to_uppercase(), path.to_string()));
            }
        }
    }
    out
}

/// The operations of docs/openapi.yaml, from the served copy (tests/openapi.rs compares the two):
/// (METHOD, path template, operation).
fn spec_operations() -> Vec<(String, String, Value)> {
    let spec: Value = serde_json::from_str(fiscenvo_asp::api::OPENAPI).unwrap();
    let mut out = vec![];
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap().iter().filter(|(m, _)| *m != "parameters") {
            out.push((method.to_uppercase(), path.clone(), op.clone()));
        }
    }
    out
}

/// (method, path) pairs named in docs/API.md and the partner and sandbox guides it links (`GET /v1/...`).
fn routes_in_docs() -> std::collections::BTreeSet<(String, String)> {
    let read = |f: &str| std::fs::read_to_string(format!("{}/../../docs/{f}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let doc = [read("API.md"), read("PARTNERS.md"), read("SANDBOX.md")].join("\n");
    let mut out = std::collections::BTreeSet::new();
    for seg in doc.split('`') {
        for m in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            if let Some(rest) = seg.strip_prefix(&format!("{m} /")) {
                let path: String = rest.chars().take_while(|c| !matches!(c, ' ' | '?')).collect();
                out.insert((m.to_string(), format!("/{path}")));
            }
        }
    }
    out
}

#[test]
fn api9_every_route_is_documented_and_every_documented_route_exists() {
    let code = routes_in_code();
    let spec: std::collections::BTreeSet<(String, String)> =
        spec_operations().into_iter().map(|(m, p, _)| (m, p)).collect();
    assert!(code.len() >= 40, "{code:?}");
    assert_eq!(
        code,
        spec,
        "not in docs/openapi.yaml: {:?}; in docs/openapi.yaml but not served: {:?}",
        code.difference(&spec).collect::<Vec<_>>(),
        spec.difference(&code).collect::<Vec<_>>()
    );
    let named = routes_in_docs();
    let absent: Vec<_> = named.difference(&code).collect();
    assert!(named.len() >= 15 && absent.is_empty(), "the guides name routes that do not exist: {absent:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api9_undocumented_and_legacy_paths_do_not_exist() {
    let env = need_db!(setup("ow_api9_probe").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let as4_base = env.as4.trim_end_matches("/as4").to_string();
    for base in [env.api.clone(), as4_base] {
        for path in [
            "/admin",
            "/v1/admin",
            "/v1/clients",
            "/v1/keys",
            "/v1/api_keys",
            "/debug",
            "/debug/vars",
            "/swagger.json",
            "/openapi.json",
            "/.env",
            "/.git/config",
            "/v2/documents",
            "/v0/documents",
            "/v1/documents/export",
            "/actuator/health",
            "/server-status",
        ] {
            let res = env.http.get(format!("{base}{path}")).bearer_auth(&key).send().await.unwrap();
            assert_eq!(res.status(), 404, "{base}{path}");
        }
    }
}

// ==== API10:2023 Unsafe Consumption of APIs ======================================================================

fn pint_doctype() -> Id {
    Id::new(
        peppol::smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    )
}

#[test]
fn api10_malicious_smp_answers_are_refused() {
    use peppol::smp;
    let smp_creds = self_signed_credentials("SMP-1");
    let p = Id::participant(BUYER);
    let d = pint_doctype();
    let proc_ = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let now = "2026-12-16T10:00:00Z";
    let ok = |_: &Cert| Ok(());
    let read =
        |x: &str, trust: &dyn Fn(&Cert) -> Result<(), String>| smp::read_signed_metadata(x, &p, &d, &proc_, trust, now);
    let good = smp::signed_metadata_xml(
        &smp_creds,
        &p,
        &d,
        std::slice::from_ref(&proc_),
        "https://ap.example.ae/as4",
        "https://ap.example.ae/as4",
        &smp_creds.cert,
    );
    assert!(read(&good, &ok).is_ok());
    // Unsigned: the signature element removed.
    let i = good.find("<ds:Signature").unwrap();
    let j = good.find("</ds:Signature>").unwrap() + "</ds:Signature>".len();
    let unsigned = format!("{}{}", &good[..i], &good[j..]);
    assert!(read(&unsigned, &ok).is_err());
    // Signed by a certificate outside the SMP CA.
    assert!(read(&good, &|_| Err("not under the Peppol SMP CA".into())).is_err());
    // Signed with another key than the certificate it shows.
    let other = self_signed_credentials("SMP-2");
    let forged = smp::signed_metadata_xml(
        &other,
        &p,
        &d,
        std::slice::from_ref(&proc_),
        "https://evil.example/as4",
        "https://evil.example/as4",
        &other.cert,
    )
    .replace(&other.cert.base64(), &smp_creds.cert.base64());
    assert!(read(&forged, &ok).is_err());
    // For another participant, and for another document type.
    let theirs = smp::signed_metadata_xml(
        &smp_creds,
        &Id::participant(SELLER),
        &d,
        std::slice::from_ref(&proc_),
        "https://ap.example.ae/as4",
        "https://ap.example.ae/as4",
        &smp_creds.cert,
    );
    assert!(read(&theirs, &ok).is_err());
    // Huge (node flood), DOCTYPE, redirect.
    let huge =
        good.replacen("<smp:ServiceInformation>", &format!("<smp:ServiceInformation>{}", "<x/>".repeat(60_000)), 1);
    assert!(read(&huge, &ok).unwrap_err().0.contains("too many nodes"));
    let dtd = good.replacen("?>", "?><!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>", 1);
    assert!(read(&dtd, &ok).is_err());
    let redirect = smp::signed_metadata_xml(
        &smp_creds,
        &p,
        &d,
        std::slice::from_ref(&proc_),
        "https://ap.example.ae/as4",
        "https://ap.example.ae/as4",
        &smp_creds.cert,
    );
    let redirect = redirect
        .replace("<smp:ServiceInformation>", "<smp:Redirect href=\"http://169.254.169.254/\"><smp:ServiceInformation>");
    assert!(read(&redirect, &ok).is_err());
    // A valid answer that publishes an internal endpoint: read, then refused before any call.
    let internal = smp::signed_metadata_xml(
        &smp_creds,
        &p,
        &d,
        std::slice::from_ref(&proc_),
        "http://169.254.169.254/as4",
        "http://169.254.169.254/as4",
        &smp_creds.cert,
    );
    let ep = read(&internal, &ok).unwrap();
    assert!(fiscenvo_asp::net::check_target(&ep.url, false).is_err());
}

/// What a malicious receiving access point (or corner 5) answers.
#[derive(Clone, Copy, PartialEq)]
enum Evil {
    UnsignedError,
    SignedErrorAboutAnotherMessage,
    ReceiptForAnotherMessage,
    ReceiptSignedByAnotherKey,
    GarbageWith200,
    SignedErrorAboutOurMessage,
}

#[derive(Clone)]
struct EvilAp {
    creds: Arc<Credentials>,
    stranger: Arc<Credentials>,
    mode: Arc<Mutex<Evil>>,
}

async fn evil_answer(State(e): State<EvilAp>, headers: HeaderMap, body: Bytes) -> axum::response::Response {
    use axum::response::IntoResponse;
    let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let mode = *e.mode.lock().unwrap();
    let answer = tokio::task::spawn_blocking(move || {
        let i = as4::receive(&ct, &body, &e.creds, &|_| Ok(()), Limits::default()).expect("a real message");
        let id = i.meta.message_id.clone();
        // A refusal resending cannot cure (EBMS:0003); a generic EBMS:0004 is retried (real_world::rw30).
        let no = EbmsError::value_inconsistent("refused");
        match mode {
            Evil::UnsignedError => as4::build_unsigned_error(Some(&id), &no, "evil"),
            Evil::SignedErrorAboutAnotherMessage => as4::build_error(&e.creds, Some("other@evil"), &no, "evil"),
            Evil::ReceiptForAnotherMessage => as4::build_receipt(&e.creds, "other@evil", &i.signed_references, "evil"),
            Evil::ReceiptSignedByAnotherKey => as4::build_receipt(&e.stranger, &id, &i.signed_references, "evil"),
            Evil::GarbageWith200 => "<html>ok</html>".to_string(),
            Evil::SignedErrorAboutOurMessage => as4::build_error(&e.creds, Some(&id), &no, "evil"),
        }
    })
    .await
    .unwrap();
    (StatusCode::OK, [("content-type", as4::SOAP_CT)], answer).into_response()
}

/// A malicious AP on loopback and a directory routing `participant` to it.
async fn evil_ap(participant: &str) -> (Arc<Mutex<Evil>>, String) {
    let (pem, key) = self_signed("POP000666");
    let ap = EvilAp {
        creds: Arc::new(Credentials::from_pem(&pem, &key).unwrap()),
        stranger: Arc::new(self_signed_credentials("POP000667")),
        mode: Arc::new(Mutex::new(Evil::UnsignedError)),
    };
    let (l, url) = bind().await;
    let mode = ap.mode.clone();
    serve(l, Router::new().route("/as4", post(evil_answer)).with_state(ap));
    (mode, dir_file(json!({ participant: { "url": format!("{url}/as4"), "cert_pem": pem } })))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api10_a_receiving_access_points_answer_is_evidence_only_when_it_proves_delivery() {
    let (mode, dir) = evil_ap(BUYER).await;
    let env = need_db!(
        setup_with("ow_api10_peer", |c| {
            c.directory = static_dir(dir.clone());
            c.fta_reporting = false;
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    for (n, m) in [
        Evil::UnsignedError,
        Evil::SignedErrorAboutAnotherMessage,
        Evil::ReceiptForAnotherMessage,
        Evil::ReceiptSignedByAnotherKey,
        Evil::GarbageWith200,
    ]
    .into_iter()
    .enumerate()
    {
        *mode.lock().unwrap() = m;
        let (_, d) = env.submit(&ka, &invoice(n as u32 + 1), None).await;
        let id = d["id"].as_str().unwrap().to_string();
        fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
        let v = env.doc(&ka, &id).await;
        assert_eq!(v["state"], "validated", "neither sent nor failed for good: {v}");
        let receipt: (Option<Vec<u8>>,) = sqlx::query_as("SELECT receipt FROM documents WHERE id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&env.st.db)
            .await
            .unwrap();
        assert!(receipt.0.is_none(), "no evidence stored");
    }
    // A signed refusal of this very message is final.
    *mode.lock().unwrap() = Evil::SignedErrorAboutOurMessage;
    let (_, d) = env.submit(&ka, &invoice(9), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&ka, &id).await["state"], "failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api10_a_fake_corner_5_answer_does_not_count_as_reported() {
    let (mode, dir) = evil_ap("0242:000773").await;
    let env = need_db!(
        setup_with("ow_api10_c5", |c| {
            c.directory = static_dir(dir.clone());
            c.report_only_endpoints = vec![BUYER.into()];
        })
        .await
    );
    let (a, ka) = env.client("Falcon Trading", ALL).await;
    env.registered(a, SELLER).await;
    *mode.lock().unwrap() = Evil::ReceiptForAnotherMessage;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&ka, &id).await["fta_state"], "pending", "retried, not reported");
    *mode.lock().unwrap() = Evil::UnsignedError;
    env.run_jobs().await;
    assert_eq!(env.doc(&ka, &id).await["fta_state"], "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api10_a_misbehaving_validator_never_rejects_a_document() {
    let answer: Arc<Mutex<(u16, Vec<u8>)>> = Arc::new(Mutex::new((200, vec![])));
    let (l, url) = bind().await;
    let a = answer.clone();
    serve(
        l,
        Router::new().route(
            "/validate",
            post(move || {
                let a = a.clone();
                async move {
                    let (code, body) = a.lock().unwrap().clone();
                    (StatusCode::from_u16(code).unwrap(), body)
                }
            }),
        ),
    );
    let env = need_db!(setup_with("ow_api10_validator", |c| c.validator_url = Some(format!("{url}/validate"))).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let big = format!("{{\"errors\":[{{\"rule\":\"x\",\"message\":\"{}\"}}]}}", "y".repeat(5 * 1024 * 1024));
    for (code, body) in [
        (500, b"boom".to_vec()),
        (200, b"<html>not json</html>".to_vec()),
        (200, big.into_bytes()),
        (302, b"".to_vec()),
        (200, b"{\"errors\": \"none\"}".to_vec()),
    ] {
        *answer.lock().unwrap() = (code, body);
        let (status, v) = env.submit(&ka, &invoice(1), None).await;
        assert_eq!(status, 503, "{code}: {v}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0, "nothing stored, nothing rejected");
    // A real verdict still counts.
    *answer.lock().unwrap() = (200, br#"{"errors":[{"rule":"BR-AE-01","severity":"fatal","message":"m"}]}"#.to_vec());
    let (status, v) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!((status, v["errors"][0]["rule"].as_str()), (422, Some("BR-AE-01")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api10_a_misbehaving_sml_never_counts_as_registered() {
    let answer: Arc<Mutex<(u16, Vec<u8>)>> = Arc::new(Mutex::new((200, vec![])));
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
                    (StatusCode::from_u16(code).unwrap(), body)
                }
            }),
        ),
    );
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("ow_api10_sml", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.sml_smp_id = Some("SMP-1".into());
            c.sml_api_url = Some(url.clone());
        })
        .await
    );
    let p = Id::participant(SELLER);
    for (code, body) in [
        (200, b"not SOAP".to_vec()),
        (200, b"<html>OK</html>".to_vec()),
        (200, vec![]),
        (200, vec![b' '; 2 * 1024 * 1024]),
        (401, b"<html>Unauthorized</html>".to_vec()),
        (500, b"<S:Envelope xmlns:S=\"http://schemas.xmlsoap.org/soap/envelope/\"><S:Body><S:Fault><faultstring>already exists</faultstring></S:Fault></S:Body></S:Envelope>".to_vec()),
        (500, b"<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><x>&e;</x>".to_vec()),
    ] {
        *answer.lock().unwrap() = (code, body);
        assert!(fiscenvo_asp::sml::manage(&env.st, true, &p).await.is_err(), "{code}");
    }
}

// ==== Partners and the sandbox (docs/PARTNERS.md, docs/SANDBOX.md) =============================================

/// A partner with a client (a key and a participant); a second partner with its own client.
async fn two_partners(env: &Env) -> ((String, String, String), (String, String)) {
    let (_, pa) = env.partner("Desert ERP", true).await;
    let (_, pb) = env.partner("Gulf Ledger", true).await;
    let (ca, _) = env.sandbox_client(&pa, "Falcon (test)").await;
    let (_, k) = env
        .pcall(&pa, M::POST, &format!("/v1/partner/clients/{ca}/keys"), json!({ "scopes": ["documents:read"] }))
        .await;
    let key_id = k["id"].as_str().unwrap().to_string();
    let (cb, _) = env.sandbox_client(&pb, "Oasis (test)").await;
    ((pa, ca, key_id), (pb, cb))
}

/// Every partner route with the scope it needs and a body that would be accepted.
fn partner_routes(client: &str, key_id: &str, participant: &str) -> Vec<(M, String, &'static str, Option<Value>)> {
    let c = format!("/v1/partner/clients/{client}");
    vec![
        (M::GET, "/v1/partner/clients".into(), "clients:read", None),
        (M::POST, "/v1/partner/clients".into(), "clients:write", Some(json!({ "name": "x" }))),
        (M::GET, c.clone(), "clients:read", None),
        (M::PATCH, c.clone(), "clients:write", Some(json!({ "name": "y" }))),
        (M::POST, format!("{c}/suspend"), "clients:write", None),
        (M::POST, format!("{c}/reactivate"), "clients:write", None),
        (M::GET, format!("{c}/keys"), "clients:read", None),
        (M::POST, format!("{c}/keys"), "keys:write", Some(json!({ "scopes": [] }))),
        (M::POST, format!("{c}/keys/{key_id}/rotate"), "keys:write", Some(json!({}))),
        (M::DELETE, format!("{c}/keys/{key_id}"), "keys:write", None),
        (M::GET, format!("{c}/participants"), "clients:read", None),
        (M::POST, format!("{c}/participants"), "clients:write", Some(json!({ "identifier": BUYER, "name": "x" }))),
        (M::DELETE, format!("{c}/participants/{participant}"), "clients:write", None),
        (
            M::PATCH,
            format!("{c}/participants/{participant}/end-user"),
            "clients:write",
            Some(json!({ "legal_name": "x" })),
        ),
        (M::GET, format!("{c}/usage?from=2026-01-01&to=2026-02-01"), "clients:read", None),
        (M::GET, "/v1/partner/usage?from=2026-01-01&to=2026-02-01".into(), "clients:read", None),
        (M::PUT, "/v1/partner/webhook".into(), "webhooks:write", Some(json!({ "url": "https://a.example/h" }))),
        (M::DELETE, "/v1/partner/webhook".into(), "webhooks:write", None),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api1_a_partner_never_reaches_another_partners_clients_or_keys() {
    let env = need_db!(setup("ow_api1_partner").await);
    let ((pa, ca, ka_id), (pb, cb)) = two_partners(&env).await;
    let operators = env.client("Direct customer", ALL).await.0;
    let registered = env.registered(operators, "0235:1003333333").await.to_string();
    let operators = operators.to_string();
    let sandbox: String = sqlx::query_scalar("SELECT id::text FROM participants WHERE client_id = $1::uuid")
        .bind(&ca)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    // B on A's client (and on the operator's own client): every client route is 404, nothing changes.
    for (target, participant) in [(&ca, &sandbox), (&operators, &registered)] {
        for (method, path, _, body) in partner_routes(target, &ka_id, participant) {
            if !path.contains(target.as_str()) {
                continue;
            }
            let (code, v) = env.call(&pb, method.clone(), &path, body).await;
            assert_eq!(code, 404, "{method} {path}: {v}");
        }
    }
    let (_, a) = env.get(&pa, &format!("/v1/partner/clients/{ca}")).await;
    assert_eq!((a["name"].as_str(), a["status"].as_str()), (Some("Falcon (test)"), Some("active")));
    // A's key cannot be revoked or rotated through B's own client either.
    for (method, path) in [
        (M::DELETE, format!("/v1/partner/clients/{cb}/keys/{ka_id}")),
        (M::POST, format!("/v1/partner/clients/{cb}/keys/{ka_id}/rotate")),
    ] {
        assert_eq!(env.call(&pb, method, &path, None).await.0, 404, "{path}");
    }
    let (_, keys) = env.get(&pa, &format!("/v1/partner/clients/{ca}/keys")).await;
    assert!(keys["items"].as_array().unwrap().iter().all(|k| k["active"] == true));
    // Nor are the others' participants removed or described through it.
    for participant in [&sandbox, &registered] {
        let path = format!("/v1/partner/clients/{cb}/participants/{participant}");
        assert_eq!(env.call(&pb, M::DELETE, &path, None).await.0, 404, "{path}");
        let record = json!({ "legal_name": "x" });
        assert_eq!(env.pcall(&pb, M::PATCH, &format!("{path}/end-user"), record).await.0, 404, "{path}");
    }
    let left: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT id::text, status, (SELECT count(*) FROM end_user_history) FROM participants p WHERE id::text = ANY($1) ORDER BY status",
    )
    .bind([sandbox.clone(), registered.clone()])
    .fetch_all(&env.st.db)
    .await
    .unwrap();
    assert_eq!(left, [(registered, "registered".into(), 0), (sandbox, "sandbox".into(), 0)], "as they were");
    // Lists and usage hold only the caller's clients; a foreign cursor yields nothing.
    let (_, list) = env.get(&pb, "/v1/partner/clients").await;
    assert_eq!(list["items"].as_array().unwrap().iter().map(|c| c["id"].clone()).collect::<Vec<_>>(), [json!(cb)]);
    let (_, foreign) = env.get(&pb, &format!("/v1/partner/clients?after={ca}")).await;
    assert!(foreign["items"].as_array().unwrap().is_empty());
    let (_, usage) = env.get(&pb, "/v1/partner/usage?from=2026-01-01&to=2026-12-31").await;
    assert_eq!(usage["clients"].as_array().unwrap().len(), 1);
    // A partner never reads a client's documents: there is no such route, and its key is no client key.
    assert_eq!(env.get(&pa, &format!("/v1/partner/clients/{ca}/documents")).await.0, 404);
    assert_eq!(env.get(&pa, "/v1/documents").await.0, 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api2_partner_keys_and_client_keys_never_cross_and_fail_alike() {
    let env = need_db!(setup("ow_api2_partner").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let (_, sandbox_key) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let (_, client_key) = env.client("Oasis", ALL).await;
    // A client key (production or sandbox) is never a partner key, and the reverse.
    for k in [&client_key, &sandbox_key] {
        assert_eq!(env.get(k, "/v1/partner/me").await.0, 401);
        assert_eq!(env.pcall(k, M::POST, "/v1/partner/clients", json!({ "name": "x" })).await.0, 401);
    }
    for path in ["/v1/me", "/v1/documents", "/v1/participants", "/v1/usage?from=2026-01-01&to=2026-02-01"] {
        assert_eq!(env.get(&pkey, path).await.0, 401, "{path}");
    }
    // Every bad partner credential gets one answer.
    let id = &pkey[13..25];
    let revoked = op(&env, "partner-key-create", &[&partner.to_string()]).await;
    op(&env, "partner-key-revoke", &[&revoked[13..25]]).await;
    let (other, disabled) = env.partner("Gone", false).await;
    op(&env, "partner-set", &[&other.to_string(), "disabled", "on"]).await;
    let mut answers = Vec::new();
    for key in [
        format!("fasp_partner_{id}_{}", "0".repeat(64)),
        format!("fasp_partner_000000000000_{}", "a".repeat(64)),
        format!("fasp_partner_{id}"),
        pkey.replacen("fasp_partner_", "fasp_", 1),
        format!("{pkey}0"),
        revoked,
        disabled,
        client_key.clone(),
    ] {
        let res = env.http.get(format!("{}/v1/partner/me", env.api)).bearer_auth(&key).send().await.unwrap();
        answers.push((res.status().as_u16(), res.text().await.unwrap()));
    }
    assert!(answers.iter().all(|a| *a == answers[0]) && answers[0].0 == 401, "{answers:?}");
    // Hashed at rest, like client keys.
    let dump: (String,) = sqlx::query_as("SELECT string_agg(partner_keys::text, ',') FROM partner_keys")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(!dump.0.contains(&pkey[26..]), "the secret is nowhere in the table");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api3_partner_bodies_cannot_set_what_they_do_not_name_and_answers_hold_no_secrets() {
    let env = need_db!(setup("ow_api3_partner").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, other) = env.partner("Gulf Ledger", true).await;
    let (ob, _) = env.sandbox_client(&other, "Theirs").await;
    let (client, _) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let c = format!("/v1/partner/clients/{client}");
    for (method, path, body) in [
        (M::POST, "/v1/partner/clients".to_string(), json!({ "name": "x", "partner_id": Uuid::new_v4() })),
        (M::POST, "/v1/partner/clients".to_string(), json!({ "name": "x", "sandbox": false, "production": true })),
        (M::POST, "/v1/partner/clients".to_string(), json!({ "name": "x", "id": ob, "disabled": true })),
        (M::PATCH, c.clone(), json!({ "name": "x", "sandbox": false })),
        (M::PATCH, c.clone(), json!({ "name": "x", "partner_id": Uuid::new_v4() })),
        (M::PATCH, c.clone(), json!({ "name": "x", "status": "active" })),
        (M::POST, format!("{c}/keys"), json!({ "scopes": [], "client_id": ob })),
        (M::POST, format!("{c}/keys"), json!({ "scopes": [], "key": "fasp_test_aaaaaaaaaaaa_x", "hash": "00" })),
        (M::POST, format!("{c}/participants"), json!({ "identifier": BUYER, "name": "x", "status": "registered" })),
        (M::POST, format!("{c}/participants"), json!({ "identifier": BUYER, "name": "x", "client_id": ob })),
        (
            M::POST,
            format!("{c}/participants"),
            json!({ "identifier": BUYER, "name": "x", "end_user": { "checked_at": "2026-12-01" } }),
        ),
        (M::PUT, "/v1/partner/webhook".to_string(), json!({ "url": "https://a.example/h", "secret": "mine" })),
    ] {
        let (code, v) = env.pcall(&pkey, method.clone(), &path, body.clone()).await;
        assert_eq!(code, 422, "{method} {path} {body}: {v}");
    }
    let (_, theirs) = env.get(&other, &format!("/v1/partner/clients/{ob}")).await;
    assert_eq!((theirs["name"].as_str(), theirs["status"].as_str()), (Some("Theirs"), Some("active")));
    // What the answers show: documented properties, a key's secret only when it is issued.
    let keys_of = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    let (_, one) = env.get(&pkey, &c).await;
    assert_eq!(keys_of(&one), ["created_at", "id", "name", "sandbox", "status"]);
    let (_, k) = env.pcall(&pkey, M::POST, &format!("{c}/keys"), json!({ "scopes": ["documents:read"] })).await;
    assert_eq!(keys_of(&k), ["id", "key", "label", "sandbox", "scopes"]);
    let (_, list) = env.get(&pkey, &format!("{c}/keys")).await;
    for item in list["items"].as_array().unwrap() {
        assert_eq!(keys_of(item), ["active", "created_at", "id", "label", "last_used_at", "revoked_at", "scopes"]);
    }
    let (_, me) = env.get(&pkey, "/v1/partner/me").await;
    assert!(!me.to_string().contains("whsec_") && me.get("webhook_secret").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api4_partner_keys_are_rate_limited_and_partner_bodies_are_bounded() {
    let env = need_db!(setup_with("ow_api4_partner", |c| c.cluster.partner_rate_limit_per_minute = 3).await);
    let (partner, _) = env.partner("Desert ERP", true).await;
    let partner = partner.to_string();
    let other = op(&env, "partner-key-create", &[&partner]).await;
    let minute = || fiscenvo_asp::now_secs() / 60;
    let mut done = false;
    for _ in 0..3 {
        // New keys for each try: a try cut by the minute's end has used up part of the next window.
        let pkey = op(&env, "partner-key-create", &[&partner]).await;
        let fresh = op(&env, "partner-key-create", &[&partner]).await;
        let start = minute();
        let mut codes = Vec::new();
        for _ in 0..4 {
            codes.push(status(&env, &pkey, M::GET, "/v1/partner/me").await);
        }
        let per_key = status(&env, &fresh, M::GET, "/v1/partner/me").await;
        if minute() == start {
            assert_eq!(codes, [200, 200, 200, 429]);
            assert_eq!(per_key, 200, "per key");
            done = true;
            break;
        }
    }
    assert!(done, "could not run within one rate-limit window");
    let (code, _) = env.pcall(&other, M::POST, "/v1/partner/clients", json!({ "name": "x".repeat(70 * 1024) })).await;
    assert_eq!(code, 413);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api4_partner_lists_and_evidence_are_bounded() {
    let env = need_db!(setup("ow_api4_plist").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    for i in 0..3 {
        env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": format!("c{i}") })).await;
    }
    for (limit, n) in [("0", 1), ("-5", 1), ("2", 2), ("100000", 3)] {
        let (_, v) = env.get(&pkey, &format!("/v1/partner/clients?limit={limit}")).await;
        assert_eq!(v["items"].as_array().unwrap().len(), n, "limit={limit}");
    }
    let (_, v) = env.get(&pkey, "/v1/partner/clients").await;
    let c = v["items"][0]["id"].as_str().unwrap();
    let big = json!({ "identifier": BUYER, "name": "x", "evidence": { "scan": "A".repeat(9 * 1024) } });
    assert_eq!(env.pcall(&pkey, M::POST, &format!("/v1/partner/clients/{c}/participants"), big).await.0, 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api5_every_partner_route_needs_its_scope() {
    let env = need_db!(setup("ow_api5_partner").await);
    let (partner, _) = env.partner("Desert ERP", true).await;
    let key_with = |scopes: Vec<&str>| {
        let (env, partner, scopes) = (&env, partner.to_string(), scopes.join(","));
        async move { op(env, "partner-key-create", &[&partner, &scopes]).await }
    };
    let all = key_with(PARTNER_ALL.to_vec()).await;
    let (client, _) = env.sandbox_client(&all, "Falcon (test)").await;
    for (method, path, scope, body) in partner_routes(&client, "000000000000", &Uuid::new_v4().to_string()) {
        let but: Vec<&str> = PARTNER_ALL.iter().copied().filter(|s| *s != scope).collect();
        let (code, v) = env.call(&key_with(but).await, method.clone(), &path, body.clone()).await;
        assert_eq!(code, 403, "{method} {path} without {scope}: {v}");
        assert!(v["message"].as_str().unwrap().contains(scope), "{v}");
        let (code, v) = env.call(&key_with(vec![scope]).await, method.clone(), &path, body).await;
        assert!(code != 403 && code != 401, "{method} {path} with {scope}: {code} {v}");
    }
    let (code, me) = env.get(&key_with(vec![]).await, "/v1/partner/me").await;
    assert_eq!(code, 200, "a key without scopes still identifies itself: {me}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api5_a_suspended_client_is_locked_out_at_once_and_only_its_partner_brings_it_back() {
    let env = need_db!(setup("ow_api5_suspend").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let (_, other) = env.partner("Gulf Ledger", true).await;
    let (client, key) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let second = env.key(Uuid::parse_str(&client).unwrap(), ALL).await;
    assert_eq!(env.call(&pkey, M::POST, &format!("/v1/partner/clients/{client}/suspend"), None).await.0, 200);
    for k in [&key, &second] {
        for path in ["/v1/me", "/v1/documents", "/v1/participants"] {
            assert_eq!(env.get(k, path).await.0, 401, "{path}");
        }
        assert_eq!(env.submit(k, &invoice(1), None).await.0, 401);
    }
    assert_eq!(env.call(&other, M::POST, &format!("/v1/partner/clients/{client}/reactivate"), None).await.0, 404);
    assert_eq!(env.get(&key, "/v1/me").await.0, 401);
    assert_eq!(env.call(&pkey, M::POST, &format!("/v1/partner/clients/{client}/reactivate"), None).await.0, 200);
    assert_eq!(env.get(&key, "/v1/me").await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api6_issued_keys_never_exceed_what_the_partner_may_grant() {
    let env = need_db!(setup("ow_api6_scopes").await);
    let (partner, pkey) = env.partner("Desert ERP", true).await;
    let (client, _) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let keys = format!("/v1/partner/clients/{client}/keys");
    op(&env, "partner-set", &[&partner.to_string(), "scopes", "documents:read"]).await;
    for scopes in [json!(["documents:write"]), json!(["documents:read", "archive:read"]), json!(["webhooks:write"])] {
        let (code, v) = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": scopes })).await;
        assert_eq!(code, 403, "{scopes}: {v}");
    }
    // Partner scopes, made-up ones and lookalikes are no client scopes.
    for scopes in [
        json!(["clients:write"]),
        json!(["keys:write"]),
        json!(["documents:*"]),
        json!(["Documents:Read"]),
        json!([" documents:read"]),
    ] {
        let (code, v) = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": scopes })).await;
        assert_eq!(code, 400, "{scopes}: {v}");
    }
    let (code, k) = env.pcall(&pkey, M::POST, &keys, json!({ "scopes": ["documents:read"] })).await;
    assert_eq!(code, 201);
    let (_, me) = env.get(k["key"].as_str().unwrap(), "/v1/me").await;
    assert_eq!(me["scopes"], json!(["documents:read"]));
    assert_eq!(env.submit(k["key"].as_str().unwrap(), &invoice(1), None).await.0, 403, "read only");
    // A partner key cannot widen itself either: there is no route for partner keys or the partner's own flags.
    for path in ["/v1/partner/keys", "/v1/partner", "/v1/partner/settings"] {
        assert_eq!(env.pcall(&pkey, M::POST, path, json!({ "scopes": ["clients:write"] })).await.0, 404, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api6_no_partner_or_client_can_make_a_production_participant_live() {
    let env = need_db!(setup("ow_api6_live").await);
    let (_, pkey) = env.partner("Desert ERP", true).await;
    let (_, c) = env.pcall(&pkey, M::POST, "/v1/partner/clients", json!({ "name": "Falcon", "sandbox": false })).await;
    let client = c["id"].as_str().unwrap();
    let (_, k) =
        env.pcall(&pkey, M::POST, &format!("/v1/partner/clients/{client}/keys"), json!({ "scopes": ALL })).await;
    let key = k["key"].as_str().unwrap();
    let (_, p) = env
        .pcall(
            &pkey,
            M::POST,
            &format!("/v1/partner/clients/{client}/participants"),
            json!({ "identifier": SELLER, "name": "x" }),
        )
        .await;
    // The same TIN claimed again by the client, in a sandbox account, or with "registered" in the body: still
    // unverified, and nothing is sent or queued for the SML.
    let (code, _) =
        env.call(key, M::POST, "/v1/participants", Some(json!({ "identifier": SELLER, "name": "x" }))).await;
    assert_eq!(code, 409);
    env.sandbox_client(&pkey, "Falcon (test)").await;
    env.run_jobs().await;
    assert_eq!(
        env.get(key, &format!("/v1/participants/{}", p["id"].as_str().unwrap())).await.1["status"],
        "unverified"
    );
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_register'").await, 0);
    let (code, e) = env.submit(key, &invoice(1), None).await;
    assert_eq!(code, 403, "{e}");
}
