//! JSON submissions over HTTP: the same pipeline, statuses and errors as the equivalent XML (the stored tax record
//! is the generated UBL), refusals that store nothing and name the field, validation with the generated UBL,
//! the published schema, authorization, limits, and end to end: JSON in → AS4 to the receiver → Tax Data
//! Document to corner 5.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.
mod common;
mod json_gen;

use common::*;
use fiscenvo_asp::json_doc;
use reqwest::Method as M;
use serde_json::{Value, json};

fn example(name: &str) -> Value {
    serde_json::from_str(&fixture(&format!("../json/{name}.json"))).unwrap()
}

async fn post(env: &Env, key: &str, path: &str, content_type: &str, body: String, idem: Option<&str>) -> (u16, Value) {
    let mut r =
        env.http.post(format!("{}{path}", env.api)).bearer_auth(key).header("Content-Type", content_type).body(body);
    if let Some(k) = idem {
        r = r.header("Idempotency-Key", k);
    }
    let res = r.send().await.unwrap();
    let code = res.status().as_u16();
    let text = res.text().await.unwrap();
    (code, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

async fn submit_json(env: &Env, key: &str, doc: &Value, idem: Option<&str>) -> (u16, Value) {
    post(env, key, "/v1/documents", "application/json", doc.to_string(), idem).await
}

async fn stored_xml(env: &Env, key: &str, id: &str) -> String {
    env.http
        .get(format!("{}/v1/documents/{id}/xml", env.api))
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

/// A JSON document that names BIS Billing 3.0 goes the way of its XML: to the receiver as the UBL that we wrote. What
/// the service or the rules refuse is refused at the field, and one of a specification that is not exchanged at its
/// name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_json_invoice_of_another_specification_reaches_its_receiver() {
    let international = international().await;
    let env = setup_with("json_bis", |c| {
        international(c);
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        peers[AT_BUYER] = peers[BUYER].clone();
        std::fs::write(path, peers.to_string()).unwrap();
    });
    let env = need_db!(env.await);
    let ((_, uae), _) = env.seller_and_buyer().await;
    let (a, seller) = env.client("Nordic", ALL).await;
    let (b, buyer) = env.client("Alpine", ALL).await;
    for (client, value, country) in [(a, NO_SELLER, "NO"), (b, AT_BUYER, "AT")] {
        let id = env.registered(client, value).await;
        sqlx::query("UPDATE participants SET country = $2, specifications = '{bis-billing-3}' WHERE id = $1")
            .bind(id)
            .bind(country)
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    let mut doc = example("bis-billing-3");
    doc["seller"]["endpoint"] = json!(NO_SELLER);
    doc["buyer"]["endpoint"] = json!(AT_BUYER);
    let ours = json_doc::prepare(doc.to_string().as_bytes(), usize::MAX).unwrap().xml;
    let (code, v) = post(&env, &seller, "/v1/validate", "application/json", doc.to_string(), None).await;
    assert_eq!((code, v["valid"].as_bool(), v["ubl"].as_str()), (200, Some(true), Some(ours.as_str())), "{v}");
    assert!(v["pint_version"].is_null() && v["document_type"].as_str().unwrap().contains(BIS3), "{v}");
    assert_eq!((v["totals"]["amount_due"].as_str(), v["totals"].get("vat_total_aed")), (Some("1514.74"), None), "{v}");
    let (code, d) = submit_json(&env, &seller, &doc, Some("k-1")).await;
    assert_eq!(
        (code, d["state"].as_str(), d["fta_state"].as_str()),
        (202, Some("validated"), Some("not_required")),
        "{d}"
    );
    let id = d["id"].as_str().unwrap();
    assert_eq!(stored_xml(&env, &seller, id).await, ours);
    env.until("sent", async || env.doc(&seller, id).await["state"] == "sent").await;
    let (_, inbox) = env.get(&buyer, "/v1/documents?direction=inbound").await;
    let item = &inbox["items"][0];
    assert_eq!((&item["number"], &item["seller_name"]), (&doc["number"], &doc["seller"]["name"]), "{inbox}");
    assert_eq!((&item["amount_due"], &item["due_date"]), (&json!("1514.74"), &doc["due_date"]), "{inbox}");
    let received = stored_xml(&env, &buyer, inbox["items"][0]["id"].as_str().unwrap()).await;
    assert_eq!(received.trim(), ours.split_once('\n').unwrap().1.trim());
    // The same number once more, and somebody else's participant.
    assert_eq!(submit_json(&env, &seller, &doc, Some("k-2")).await.0, 409);
    assert_eq!(submit_json(&env, &uae, &doc, None).await.0, 403);
    let refused = async |change: &dyn Fn(&mut Value), rule: &str, path: Option<&str>| {
        let mut doc = doc.clone();
        doc["number"] = json!("WRONG");
        change(&mut doc);
        let (code, v) = submit_json(&env, &seller, &doc, None).await;
        let error = &v["errors"][0];
        assert_eq!((code, error["rule"].as_str(), error["path"].as_str()), (422, Some(rule), path), "{v}");
    };
    refused(&|d| d["specification"] = json!("nlcius"), "asp-specification", Some("specification")).await;
    refused(&|d| d["specification"] = json!("ubl"), "json-schema", Some("specification")).await;
    refused(&|d| d["uuid"] = json!("5b0b1b7e-0000-4000-8000-000000000000"), "json-schema", Some("uuid")).await;
    refused(&|d| d["buyer"]["endpoint"] = json!("0037:01234567"), "asp-ibt-049", Some("buyer.endpoint")).await;
    // (A rule of the validation service that says nothing about where.)
    refused(&|d| d["note"] = json!("REFUSE"), "BR-01", None).await;
    // The UAE's own companies have PINT AE.
    let mut doc = doc.clone();
    doc["seller"]["endpoint"] = json!(SELLER);
    let (code, v) = submit_json(&env, &uae, &doc, None).await;
    let error = &v["errors"][0];
    assert_eq!((code, &error["rule"], &error["path"]), (422, &json!("asp-uae-issuer"), &json!("specification")), "{v}");
}

fn rules(errors: &Value) -> Vec<(String, String)> {
    errors
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["rule"].as_str().unwrap().to_string(), e["message"].as_str().unwrap().to_string()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_json_submission_is_the_equivalent_xml_submission() {
    let env = need_db!(setup("json_equivalent").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let doc = example("standard-invoice");
    let (code, d) = submit_json(&env, &ka, &doc, Some("k-1")).await;
    assert_eq!(code, 202, "{d}");
    assert_eq!(
        (
            d["status"].as_str(),
            d["state"].as_str(),
            d["kind"].as_str(),
            d["number"].as_str(),
            d["pint_version"].as_str()
        ),
        (Some("submitted"), Some("validated"), Some("invoice"), Some("INV-2026-0001"), Some("1.0.5"))
    );
    assert_eq!(d["uuid"], doc["uuid"]);
    let id = d["id"].as_str().unwrap().to_string();
    // The tax record is the generated UBL.
    let expected = json_doc::prepare(doc.to_string().as_bytes(), usize::MAX).unwrap().xml;
    assert_eq!(stored_xml(&env, &ka, &id).await, expected);
    // Idempotency: the same body and key is the same document; another body with the key a conflict; the same
    // invoice under another key a duplicate.
    let (code, again) = submit_json(&env, &ka, &doc, Some("k-1")).await;
    assert_eq!((code, again["id"].as_str()), (200, Some(id.as_str())));
    let mut other = doc.clone();
    other["number"] = json!("INV-2026-0099");
    assert_eq!(submit_json(&env, &ka, &other, Some("k-1")).await.0, 409);
    assert_eq!(submit_json(&env, &ka, &doc, Some("k-2")).await.0, 409, "the same UUID twice");
    // The same invoice as XML: the same duplicate.
    let (code, x) = env.submit(&ka, &expected, Some("k-3")).await;
    assert_eq!(code, 409, "{x}");
    // Without a UUID one is derived from the issuer and number: a retry under another key is still a duplicate.
    let mut derived = doc.clone();
    derived.as_object_mut().unwrap().remove("uuid");
    derived["number"] = json!("INV-2026-0100");
    let (code, d1) = submit_json(&env, &ka, &derived, None).await;
    assert_eq!(code, 202, "{d1}");
    assert_eq!(submit_json(&env, &ka, &derived, Some("k-4")).await.0, 409);
    assert_ne!(d1["uuid"], doc["uuid"]);
    // A rejected document: stored and refused like its XML, with the same rules and messages, plus the field.
    let mut bad = doc.clone();
    bad["number"] = json!("INV-2026-0200");
    bad["uuid"] = json!(uuid::Uuid::new_v4().to_string());
    bad["lines"][0]["vat"] = json!({ "category": "E" });
    bad["lines"].as_array_mut().unwrap().push(example("standard-invoice")["lines"][0].clone());
    bad.as_object_mut().unwrap().remove("totals");
    let (code, j) = submit_json(&env, &ka, &bad, None).await;
    assert_eq!((code, j["status"].as_str(), j["state"].as_str()), (422, Some("rejected"), Some("rejected")), "{j}");
    assert_eq!(j["errors"][0]["path"], "lines[0].vat.exemption_reason_code", "{j}");
    let ubl = json_doc::prepare(bad.to_string().as_bytes(), usize::MAX).unwrap().xml;
    let (code, x) = env.submit(&ka, &ubl, None).await;
    assert_eq!((code, x["status"].as_str()), (422, Some("rejected")));
    assert_eq!(rules(&j["errors"]), rules(&x["errors"]));
    assert!(x["errors"][0].get("path").is_none(), "an XML submission has no JSON fields");
    // The stored document keeps the fields.
    let stored = env.doc(&ka, j["id"].as_str().unwrap()).await;
    assert_eq!(stored["errors"], j["errors"]);
    assert_eq!(stored["message"], x["message"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_json_stores_nothing_and_names_the_field() {
    let env = need_db!(setup("json_refused").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let mut doc = example("standard-invoice");
    doc["totals"]["amount_due"] = json!("1050.01");
    let (code, v) = submit_json(&env, &ka, &doc, Some("k-1")).await;
    assert_eq!((code, v["error"].as_str()), (422, Some("invalid_document")), "{v}");
    assert_eq!(
        v["errors"],
        json!([{ "rule": "json-total", "severity": "fatal", "path": "totals.amount_due",
                                    "message": "totals.amount_due is 1050.01, but it is 1050.00", "expected": "1050.00" }])
    );
    let mut typo = example("standard-invoice");
    typo["lines"][0]["vat"]["catgory"] = json!("S");
    let (code, v) = submit_json(&env, &ka, &typo, None).await;
    assert_eq!((code, v["errors"][0]["path"].as_str()), (422, Some("lines[0].vat.catgory")), "{v}");
    let (code, v) = post(&env, &ka, "/v1/documents", "application/json", "{\"kind\":".into(), None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("json-syntax")), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0, "nothing stored");
    // The key was not used up: the corrected document goes through with it.
    doc["totals"]["amount_due"] = json!("1050.00");
    assert_eq!(submit_json(&env, &ka, &doc, Some("k-1")).await.0, 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn validate_returns_the_generated_ubl_and_stores_nothing() {
    let env = need_db!(setup("json_validate").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let doc = example("foreign-currency");
    let (code, v) = post(&env, &ka, "/v1/validate", "application/json", doc.to_string(), None).await;
    assert_eq!((code, v["valid"].as_bool(), v["pint_version"].as_str()), (200, Some(true), Some("1.0.5")), "{v}");
    assert_eq!(v["ubl"], json_doc::prepare(doc.to_string().as_bytes(), usize::MAX).unwrap().xml);
    assert_eq!(
        (v["totals"]["amount_due"].as_str(), v["totals"]["total_with_vat_aed"].as_str()),
        (Some("1918.45"), Some("7045.51"))
    );
    assert_eq!(v["sender"], SELLER);
    // Refused by the rules: the field and the UBL; refused as JSON: the field, no UBL.
    let mut bad = doc.clone();
    bad["seller"]["trn"] = json!("100123456700004");
    let (code, v) = post(&env, &ka, "/v1/validate", "application/json", bad.to_string(), None).await;
    assert_eq!(
        (code, v["valid"].as_bool(), v["errors"][0]["path"].as_str()),
        (200, Some(false), Some("seller.trn")),
        "{v}"
    );
    assert!(v["ubl"].as_str().unwrap().contains(">100123456700004<"));
    bad["lines"][0]["quantity"] = json!("1,5");
    let (code, v) = post(&env, &ka, "/v1/validate", "application/json", bad.to_string(), None).await;
    assert_eq!(
        (code, v["valid"].as_bool(), v["errors"][0]["path"].as_str()),
        (200, Some(false), Some("lines[0].quantity"))
    );
    assert!(v["ubl"].is_null() && v["totals"].is_null());
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    // XML validation answers as before (no ubl, no totals).
    let (_, x) = post(&env, &ka, "/v1/validate", "application/xml", fixture("invoice.xml"), None).await;
    assert!(x["valid"] == true && x.get("ubl").is_none(), "{x}");
    assert_eq!(submit_json(&env, &ka, &doc, None).await.0, 202, "the number is still free");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_schema_is_served_to_any_key_and_only_to_keys() {
    let env = need_db!(setup("json_schema").await);
    let (client, _) = env.client("Falcon Trading", ALL).await;
    let none = env.key(client, &[]).await;
    let res = env.http.get(format!("{}/v1/schemas/document", env.api)).bearer_auth(&none).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/schema+json");
    assert_eq!(res.text().await.unwrap(), json_doc::SCHEMA);
    let res = env.http.get(format!("{}/v1/schemas/document", env.api)).send().await.unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(
        env.http.post(format!("{}/v1/schemas/document", env.api)).bearer_auth(&none).send().await.unwrap().status(),
        405
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_submissions_keep_tenants_scopes_and_media_types() {
    // Without reports nobody asks whether the seller of the self-billed one is on Peppol.
    let env = need_db!(setup_with("json_authz", |c| c.fta_reporting = false).await);
    let ((a, ka), (b, kb)) = env.seller_and_buyer().await;
    let doc = example("standard-invoice");
    // B cannot issue A's invoice; a read-only key cannot submit or validate.
    let (code, v) = submit_json(&env, &kb, &doc, None).await;
    assert_eq!(code, 403, "{v}");
    let reader = env.key(a, &["documents:read"]).await;
    assert_eq!(submit_json(&env, &reader, &doc, None).await.0, 403);
    assert_eq!(post(&env, &reader, "/v1/validate", "application/json", doc.to_string(), None).await.0, 403);
    // Self-billing: the buyer issues it, as its own participant.
    let mut sb = doc.clone();
    sb["self_billing"] = json!(true);
    sb["number"] = json!("SB-1");
    sb.as_object_mut().unwrap().remove("uuid");
    sb.as_object_mut().unwrap().remove("totals");
    assert_eq!(submit_json(&env, &ka, &sb, None).await.0, 403, "A is not the issuer of a self-billed invoice");
    let (code, v) = submit_json(&env, &kb, &sb, None).await;
    assert_eq!((code, v["sender"].as_str(), v["receiver"].as_str()), (202, Some(BUYER), Some(SELLER)), "{v}");
    // Property-level authorization: what a document says is not what the account is.
    let mut extra = doc.clone();
    extra["status"] = json!("delivered");
    extra["client_id"] = json!(b);
    let (code, v) = submit_json(&env, &ka, &extra, None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("json-schema")), "{v}");
    // Media types.
    let (code, v) = post(&env, &ka, "/v1/documents", "text/plain", doc.to_string(), None).await;
    assert_eq!(code, 415);
    assert!(v["message"].as_str().unwrap().contains("application/json"));
    let (code, _) = post(&env, &ka, "/v1/documents", "application/json; charset=utf-8", doc.to_string(), None).await;
    assert_eq!(code, 202);
    // A's document is not B's.
    let (_, list) = env.get(&kb, "/v1/documents?direction=outbound").await;
    assert!(list["items"].as_array().unwrap().iter().all(|d| d["sender"] == BUYER), "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_bodies_and_their_ubl_are_limited() {
    let env = need_db!(setup_with("json_limits", |c| c.max_document_bytes = 64 * 1024).await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    // The body itself.
    let mut big = example("standard-invoice");
    big["note"] = json!("x".repeat(3000));
    big["lines"] = Value::Array(vec![big["lines"][0].clone(); 400]);
    let body = big.to_string();
    assert!(body.len() > 64 * 1024);
    assert_eq!(post(&env, &ka, "/v1/documents", "application/json", body, None).await.0, 413);
    // A body under the limit whose UBL is not.
    let mut lines = example("standard-invoice");
    lines.as_object_mut().unwrap().remove("totals");
    lines["lines"] = Value::Array(vec![lines["lines"][0].clone(); 90]);
    let body = lines.to_string();
    assert!(body.len() < 64 * 1024);
    let (code, v) = post(&env, &ka, "/v1/documents", "application/json", body.clone(), None).await;
    assert_eq!((code, v["error"].as_str()), (413, Some("payload_too_large")), "{v}");
    assert_eq!(post(&env, &ka, "/v1/validate", "application/json", body, None).await.0, 413);
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_invoice_end_to_end_over_as4_with_fta_reporting() {
    let env = need_db!(setup("json_e2e").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let mut r = json_gen::Rng::new(42);
    let g = json_gen::document(&mut r, SELLER, BUYER);
    let mut doc = g.doc;
    // An ordinary tax invoice from A to B (the generator may make it self-billed).
    doc.as_object_mut().unwrap().remove("self_billing");
    let (code, d) = submit_json(&env, &ka, &doc, Some("e2e-1")).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    env.until("sent over AS4 and confirmed by corner 5", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    // B received exactly the UBL A's JSON became.
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let bid = inbox["items"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox["items"][0]["number"], doc["number"]);
    let sent = stored_xml(&env, &ka, &id).await;
    assert_eq!(
        stored_xml(&env, &kb, &bid).await.trim(),
        sent.trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n").trim()
    );
    let got = env.c5.received.lock().unwrap().clone();
    let number = doc["number"].as_str().unwrap();
    assert!(
        got.iter().any(|t| t.contains("<pxs:ReporterRole>01</pxs:ReporterRole>")
            && t.contains(&format!("<cbc:ID>{number}</cbc:ID>")))
    );
    let a = env.doc(&ka, &id).await;
    let events: Vec<&str> = a["events"].as_array().unwrap().iter().map(|e| e["event"].as_str().unwrap()).collect();
    for e in ["received", "validated", "sent", "fta_reported", "fta_accepted"] {
        assert!(events.contains(&e), "{e} in {events:?}");
    }
    assert_eq!(env.call(&kb, M::GET, &format!("/v1/documents/{id}"), None).await.0, 404, "tenant isolation");
}
