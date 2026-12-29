//! Finding receivers the way the Peppol network does: the SML's DNS (BDXL U-NAPTR, served here by a small fake
//! DNS server on a non-standard port) points at an SMP, whose signed answer (under a test SMP CA) gives the AS4
//! endpoint and certificate. Our own SMP read API plays the receiver's SMP.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

#[path = "common/dns.rs"]
mod dns;
use dns::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use common::*;
use fiscenvo_asp::config::Directory;
use fiscenvo_asp::transport::{self, SendError};
use peppol::sbdh::Id;
use peppol::smp;
use peppol::testpki::TestCa;
use serde_json::{Value, json};

struct Net {
    env: Env,
    zone: Zone,
    smp_url: String,
}

/// Our access point with its own SMP (certificate under a test SMP CA) found through the fake SML DNS.
async fn network(schema: &str, smp_signer: Option<(String, String)>) -> Option<Net> {
    network_with(schema, smp_signer, |_| {}).await
}

async fn network_with(
    schema: &str,
    smp_signer: Option<(String, String)>,
    tweak: impl FnOnce(&mut fiscenvo_asp::config::Config),
) -> Option<Net> {
    let smp_ca = TestCa::new("Test Peppol SMP CA");
    let (smp_cert, smp_key) = smp_signer.unwrap_or_else(|| smp_ca.issue_with("PAE000009", 21, None, None));
    let zone: Zone = Default::default();
    let dns_addr = dns(zone.clone()).await;
    let (smp_l, smp_url) = bind().await;
    let env = setup_with(schema, |c| {
        c.directory = Directory::Sml { zone: ZONE.into() };
        c.dns_servers = vec![dns_addr];
        c.smp_cert_pem = Some(smp_cert.clone());
        c.smp_key_pem = Some(smp_key.clone());
        c.smp_public_url = Some(smp_url.clone());
        c.smp_trust_roots_pem = Some(smp_ca.pem.clone());
        c.fta_reporting = false;
        tweak(c);
    })
    .await?;
    serve(smp_l, fiscenvo_asp::ap::smp_router(env.st.clone()));
    Some(Net { env, zone, smp_url })
}

async fn lookup(env: &Env, key: &str, participant: &str) -> (u16, Value) {
    env.get(key, &format!("/v1/lookup?participant={participant}")).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_is_found_through_the_sml_dns_and_its_signed_smp_answer() {
    let net = need_db!(network("dsc_found", None).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), net.smp_url.clone());
    let (code, v) = lookup(&net.env, &ka, BUYER).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["reachable"], true, "{v}");
    assert_eq!(v["endpoint"], net.env.as4.as_str());
    assert_eq!(v["access_point"], "POP000001");
    // What the SML and the SMP say besides: the SMP, every registered document type, the certificate.
    assert_eq!(v["smp"], net.smp_url.as_str(), "{v}");
    let types: Vec<&str> = v["document_types"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
    assert_eq!(types.len(), 4, "{v}");
    assert!(types.iter().all(|t| t.starts_with("peppol-doctype-wildcard::") && t.contains("@ae-1*::2.1")), "{v}");
    assert!(v["document_type"].as_str().unwrap().ends_with("Invoice##urn:peppol:pint:billing-1@ae-1::2.1"), "{v}");
    let cert = &v["certificate"];
    assert!(cert["subject"].as_str().unwrap().contains("POP000001"), "{v}");
    assert!(cert["issuer"].is_string() && cert["serial"].is_string(), "{v}");
    assert!(cert["not_before"].as_str().unwrap() < cert["not_after"].as_str().unwrap(), "{v}");
    // Self-billed documents go to the seller's self-billing registration.
    for doc in ["self_billing_invoice", "self_billing_credit_note", "credit_note"] {
        let (code, v) = net.env.get(&ka, &format!("/v1/lookup?participant={BUYER}&document={doc}")).await;
        assert_eq!((code, v["reachable"].as_bool()), (200, Some(true)), "{doc}: {v}");
    }
    let (code, _) = net.env.get(&ka, &format!("/v1/lookup?participant={BUYER}&document=order")).await;
    assert_eq!(code, 400);
}

/// A buyer who is not there is told at once, so that no number is taken and nothing reported; a network that does not answer
/// says nothing about the buyer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submission_is_refused_when_the_network_says_that_the_receiver_is_not_there() {
    let net = need_db!(network_with("dsc_nobody", None, |c| c.fta_reporting = true).await);
    let env = &net.env;
    let ((_, key), _) = env.seller_and_buyer().await;
    let refused = async |why: &str| {
        let (code, v) = env.submit(&key, &invoice(1), None).await;
        assert_eq!((code, v["error"].as_str()), (422, Some("receiver_not_on_peppol")), "{v}");
        assert!(v["message"].as_str().unwrap().contains(why), "{v}");
    };
    refused("not registered in the Peppol SML").await;
    // Registered, but not for this document; our SMP says so (the answer before is not remembered).
    net.zone.lock().unwrap().insert(bdxl(BUYER), net.smp_url.clone());
    sqlx::query("UPDATE participants SET specifications = '{bis-billing-3}' WHERE value = $1")
        .bind(BUYER)
        .execute(&env.st.db)
        .await
        .unwrap();
    refused("cannot receive").await;
    sqlx::query("UPDATE participants SET specifications = '{pint-ae}'").execute(&env.st.db).await.unwrap();
    assert_eq!(env.submit(&key, &invoice(1), None).await.0, 202);
    // The DNS has a bad moment, or does not answer at all.
    for (n, trouble) in [(2, "servfail"), (3, "hang")] {
        net.zone.lock().unwrap().insert(bdxl(&format!("0235:199999990{n}")), trouble.into());
        let started = std::time::Instant::now();
        let (code, v) = env.submit(&key, &invoice_to(n, &format!("0235:199999990{n}")), None).await;
        assert_eq!(code, 202, "{trouble}: {v}");
        assert!(started.elapsed().as_secs() < 10, "{trouble}");
    }
}

/// BIS Billing 3 between a Norwegian and an Austrian participant of ours: published, found, sent, received and
/// confirmed, with nothing of it for the FTA.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bis_invoice_goes_between_participants_of_other_countries() {
    let international = international().await;
    let net = need_db!(
        network_with("dsc_bis", None, |c| {
            international(c);
            c.country = "DK".into();
            c.fta_reporting = true;
        })
        .await
    );
    let env = &net.env;
    let (client, key) = env.client("Nordic", ALL).await;
    for (value, country) in [(NO_SELLER, "NO"), (AT_BUYER, "AT")] {
        let body = json!({ "identifier": value, "name": "n", "country": country, "specifications": ["bis-billing-3"] });
        let (code, p) = env.pcall(&key, reqwest::Method::POST, "/v1/participants", body).await;
        assert_eq!(code, 201, "{p}");
        net.zone.lock().unwrap().insert(bdxl(value), net.smp_url.clone());
    }
    env.registered(client, BUYER).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), net.smp_url.clone());
    sqlx::query("UPDATE participants SET status = 'registered'").execute(&env.st.db).await.unwrap();

    // Our SMP publishes each participant's own document types: BIS exactly, PINT AE with its wildcard.
    let (code, v) = env.get(&key, &format!("/v1/lookup?participant={AT_BUYER}&specification=bis-billing-3")).await;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(true)), "{v}");
    let types: Vec<&str> = v["document_types"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
    assert_eq!(types.len(), 4, "{v}");
    assert!(types.iter().all(|t| t.starts_with("busdox-docid-qns::") && !t.contains('*')), "{v}");
    let (_, v) = lookup(env, &key, AT_BUYER).await;
    assert_eq!(v["reachable"], false, "no PINT AE: {v}");
    let (_, v) = env.get(&key, &format!("/v1/lookup?participant={BUYER}&specification=bis-billing-3")).await;
    assert_eq!(v["reachable"], false, "no BIS for a UAE participant: {v}");

    // Two invoices, neither with a UUID; before they are sent the sender may leave us, and claim another country.
    let mut ids = vec![];
    for n in 1..=2 {
        let (code, v) = env.submit(&key, &bis_invoice(n, NO_SELLER, AT_BUYER), None).await;
        assert_eq!((code, v["fta_state"].as_str()), (202, Some("not_required")), "{v}");
        assert!(["uuid", "pint_version"].iter().all(|k| v.get(k) == Some(&Value::Null)), "{v}");
        assert!(v["document_type"].as_str().unwrap().starts_with("busdox-docid-qns::"), "{v}");
        ids.push(v["id"].as_str().unwrap().to_string());
    }
    sqlx::query("UPDATE participants SET status = 'deleted', country = 'SE' WHERE value = $1")
        .bind(NO_SELLER)
        .execute(&env.st.db)
        .await
        .unwrap();
    // MLS_TYPE=ALWAYS_SEND: the receiving side (us) confirms once its client has the document.
    env.until("received", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'inbound' AND state = 'validated'").await == 2
    })
    .await;
    net.zone.lock().unwrap().insert(bdxl("0242:000001"), net.smp_url.clone());
    let first = "SELECT id::text FROM documents WHERE direction = 'inbound' AND number = 'NO-1'";
    let first: String = sqlx::query_scalar(first).fetch_one(&env.st.db).await.unwrap();
    env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{first}/acknowledge"), None).await;
    env.until("confirmed", async || {
        // The second one's grace period is over; the first one waits for nothing.
        sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'mls' AND done_at IS NULL AND ref_id <> $1::uuid")
            .bind(&first)
            .execute(&env.st.db)
            .await
            .unwrap();
        env.doc(&key, &ids[0]).await["state"] == "delivered" && env.doc(&key, &ids[1]).await["state"] == "delivered"
    })
    .await;
    for (id, says) in ids.iter().zip(["MLS AP", "MLS AB"]) {
        let events = env.doc(&key, id).await["events"].to_string();
        assert!(events.contains(says), "the buyer acknowledged the first one only: {events}");
    }
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind LIKE 'report%'").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE fta_state <> 'not_required'").await, 0);
    assert!(env.c5.received.lock().unwrap().is_empty(), "nothing went to corner 5");
    // The statistics name the participants' countries, and ours for our own MLS (both ways: we are both sides).
    let (tx, mls) = ("direction = 'tx' AND doctype LIKE '%billing:3.0%'", "doctype LIKE '%mls%'");
    assert_eq!(env.count(&format!("SELECT count(*) FROM transmissions WHERE {tx} AND c1_country = 'NO'")).await, 2);
    for way in
        ["direction = 'tx' AND c1_country = 'DK'", "direction = 'rx' AND c1_country = 'DK' AND c4_country = 'DK'"]
    {
        assert_eq!(env.count(&format!("SELECT count(*) FROM transmissions WHERE {mls} AND {way}")).await, 2, "{way}");
    }
    let rx = "SELECT count(*) FROM transmissions WHERE direction = 'rx' AND c1_country = 'NO' AND c4_country = 'AT'";
    assert_eq!(env.count(rx).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_is_delivered_and_confirmed_through_sml_discovery() {
    let net = need_db!(network("dsc_send", None).await);
    let ((_, ka), (_, kb)) = net.env.seller_and_buyer().await;
    for p in [BUYER, "0242:000001"] {
        net.zone.lock().unwrap().insert(bdxl(p), net.smp_url.clone());
    }
    let (_, d) = net.env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    let env = &net.env;
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    // The buyer acknowledges; its MLS finds our SPID participant through the same SML and SMP.
    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let bid = inbox["items"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(env.call(&kb, reqwest::Method::POST, &format!("/v1/documents/{bid}/acknowledge"), None).await.0, 200);
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'mls'").execute(&env.st.db).await.unwrap();
    env.until("delivered", async || env.doc(&ka, &id).await["state"] == "delivered").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_unserved_and_unreachable_receivers_are_told_apart() {
    let net = need_db!(network("dsc_unknown", None).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    // Not in the SML at all.
    let (code, v) = lookup(&net.env, &ka, "0235:1000000099").await;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(false)), "{v}");
    assert!(v["reason"].as_str().unwrap().contains("not registered in the Peppol SML"), "{v}");
    assert!(v.get("smp").is_none() && v.get("document_types").is_none() && v.get("certificate").is_none(), "{v}");
    // In the SML, but its SMP does not know it (our SMP serves registered participants only).
    net.zone.lock().unwrap().insert(bdxl("0235:1000000088"), net.smp_url.clone());
    let (_, v) = lookup(&net.env, &ka, "0235:1000000088").await;
    assert!(v["reason"].as_str().unwrap().contains("unknown to its SMP"), "{v}");
    // The DNS fails: a temporary problem, not a verdict.
    net.zone.lock().unwrap().insert(bdxl("0235:1000000077"), "servfail".into());
    let (code, v) = lookup(&net.env, &ka, "0235:1000000077").await;
    assert_eq!(code, 502, "{v}");
    // A NAPTR record that points nowhere useful.
    net.zone.lock().unwrap().insert(bdxl("0235:1000000066"), "ftp://smp.example".into());
    let (_, v) = lookup(&net.env, &ka, "0235:1000000066").await;
    assert_eq!(v["reachable"], false, "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_smp_answer_signed_outside_the_peppol_smp_ca_is_refused() {
    let net = need_db!(network("dsc_untrusted", Some(peppol::testpki::self_signed("PAE000666"))).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), net.smp_url.clone());
    let (_, v) = lookup(&net.env, &ka, BUYER).await;
    assert_eq!(v["reachable"], false, "{v}");
    assert!(v["reason"].as_str().unwrap().contains("SMP signature"), "{v}");
    let (_, _, _, err, done) = one_send(&net.env, &ka, 1).await;
    assert!(done && err.contains("SMP signature"), "final: {err}");
    // Its client hears whose fault it is, and not how this service has found out.
    let (_, list) = net.env.get(&ka, "/v1/documents").await;
    let failure = &list["items"][0]["failure"];
    assert_eq!((&failure["code"], &failure["repair"]), (&json!("receiver_unreachable"), &json!("retry")), "{list}");
    assert!(!failure.to_string().contains("signature"), "{failure}");
    // Where the sale would be reported, the sender hears it at once, and not that the buyer is not on Peppol.
    let stranger = Some(peppol::testpki::self_signed("PAE000666"));
    let net = need_db!(network_with("dsc_untrusted_reported", stranger, |c| c.fta_reporting = true).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), net.smp_url.clone());
    let (code, v) = net.env.submit(&ka, &invoice(1), None).await;
    assert_eq!((code, v["error"].as_str()), (422, Some("receiver_unreachable")), "{v}");
    let message = v["message"].as_str().unwrap();
    assert!(message.contains("SMP signature") && !message.contains("0235:9900000098"), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_smp_whose_certificate_ran_out_delays_sending_until_it_is_renewed() {
    use common::fault::{Proxy, addr_of};
    let ca = TestCa::new("Test Peppol SMP CA");
    let now = fiscenvo_asp::now_secs() as i64;
    let expired = ca.issue_with("PAE000009", 22, None, Some((now - 2 * 86_400, now - 86_400)));
    let (cert, key) = ca.issue_with("PAE000009", 23, None, None);
    let roots = ca.pem.clone();
    let net =
        need_db!(network_with("dsc_smp_expired", Some(expired), move |c| c.smp_trust_roots_pem = Some(roots)).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let (id, attempts, next, err, done) = one_send(&net.env, &ka, 1).await;
    assert!(!done && attempts == 1 && next > 25.0, "retried: {err}");
    assert!(err.contains("SMP signature") && err.contains("Expired"), "{err}");
    assert_eq!(
        net.env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await,
        0,
        "nothing was sent"
    );
    // The SMP signs with its new certificate: its cached answer does not hold the invoice.
    let mut cfg = (*net.env.st.cfg).clone();
    (cfg.smp_cert_pem, cfg.smp_key_pem) = (Some(cert), Some(key));
    let db = net.env.st.db.clone();
    let st = fiscenvo_asp::AppState::build(cfg, fiscenvo_asp::config::Service::Smp, db.clone(), db).unwrap();
    let (l, renewed) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(st));
    sqlx::query("DELETE FROM shared_cache WHERE key LIKE 'smpserve:%'").execute(&net.env.st.db).await.unwrap();
    *smp.upstreams.lock().unwrap() = vec![addr_of(&renewed)];
    smp.cut();
    net.env.until("sent", async || net.env.doc(&ka, &id).await["state"] == "sent").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_sml_already_exists_answer_counts_only_when_dns_points_at_our_smp() {
    let fault = "<S:Envelope xmlns:S=\"http://schemas.xmlsoap.org/soap/envelope/\"><S:Body><S:Fault><faultcode>S:Client</faultcode><faultstring>Duplicate identifier</faultstring><detail><ns2:BadRequestFault xmlns:ns2=\"http://busdox.org/serviceMetadata/locator/1.0/\"><FaultMessage>Duplicate identifier</FaultMessage></ns2:BadRequestFault></detail></S:Fault></S:Body></S:Envelope>";
    let (l, sml_url) = bind().await;
    serve(
        l,
        Router::new().route(
            "/manageparticipantidentifier",
            post(move || async move { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, fault) }),
        ),
    );
    let smp_ca = TestCa::new("Test Peppol SMP CA");
    let (smp_cert, smp_key) = smp_ca.issue_with("PAE000009", 21, None, None);
    let zone: Zone = Default::default();
    let dns_addr = dns(zone.clone()).await;
    let env = need_db!(
        setup_with("dsc_sml_exists", |c| {
            c.directory = Directory::Sml { zone: ZONE.into() };
            c.dns_servers = vec![dns_addr];
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.smp_public_url = Some("http://smp.ours.test".into());
            c.sml_smp_id = Some("SMP-1".into());
            c.sml_api_url = Some(sml_url.clone());
        })
        .await
    );
    let p = Id::participant(SELLER);
    zone.lock().unwrap().insert(bdxl(SELLER), "http://smp.other.test".into());
    assert!(matches!(fiscenvo_asp::sml::manage(&env.st, true, &p).await, Err((false, _))), "held by another SMP");
    // (Another participant: the resolver caches the first answer.)
    zone.lock().unwrap().insert(bdxl(BUYER), "http://smp.ours.test".into());
    assert!(fiscenvo_asp::sml::manage(&env.st, true, &Id::participant(BUYER)).await.is_ok(), "ours already");
    // Taken a moment ago, its answer lost: DNS does not show it yet.
    let late = fiscenvo_asp::sml::manage(&env.st, true, &Id::participant("0235:1000000099")).await;
    assert!(matches!(&late, Err((true, why)) if why.contains("Duplicate identifier")), "{late:?}");
}

/// Sends one invoice to BUYER and runs one worker round as production would; the send job's state.
async fn one_send(env: &Env, key: &str, n: u32) -> (String, i32, f64, String, bool) {
    let (code, d) = env.submit(key, &invoice(n), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    let _ = fiscenvo_asp::jobs::run_due(&env.st).await;
    let (attempts, next, err, done): (i32, f64, String, bool) = sqlx::query_as(
        "SELECT attempts, extract(epoch FROM run_at - now())::float8, coalesce(last_error, ''), done_at IS NOT NULL FROM jobs WHERE kind = 'send' AND ref_id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    (id, attempts, next, err, done)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn while_the_receivers_smp_is_down_its_cached_signed_answer_keeps_invoices_flowing() {
    use common::fault::{Fault, Proxy};
    let net = need_db!(network("dsc_smp_cached", None).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let env = &net.env;
    let (first, ..) = one_send(env, &ka, 1).await;
    env.until("sent", async || env.doc(&ka, &first).await["state"] == "sent").await;
    let lookups = smp.accepted.load(std::sync::atomic::Ordering::Relaxed);
    smp.set(Fault::Down);
    let (second, ..) = one_send(env, &ka, 2).await;
    env.until("sent from the cached answer", async || env.doc(&ka, &second).await["state"] == "sent").await;
    assert_eq!(smp.accepted.load(std::sync::atomic::Ordering::Relaxed), lookups, "no SMP call: the cache served");
    // The client's lookup answers from the caches too, its detail included.
    let (code, v) = lookup(env, &ka, BUYER).await;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(true)), "{v}");
    assert!(
        v["document_types"].as_array().is_some_and(|t| t.len() == 4) && v["certificate"]["subject"].is_string(),
        "{v}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_smp_that_is_down_hung_failing_or_cut_off_delays_sending_and_never_fails_it() {
    use common::fault::{Fault, Proxy, http};
    let net = need_db!(
        network_with("dsc_smp_down", None, |c| {
            c.cluster.smp_lookup_cache = std::time::Duration::ZERO;
            c.http_timeout = std::time::Duration::from_secs(2);
        })
        .await
    );
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let env = &net.env;
    let mut ids = vec![];
    for (i, (what, fault)) in [
        ("down", Fault::Down),
        ("hung", Fault::Hang),
        ("500", http("500 Internal Server Error", "text/plain", "error")),
        ("half an answer", Fault::Truncate(200)),
        ("an HTML maintenance page with 200", http("200 OK", "text/html", "<html>maintenance</html>")),
    ]
    .into_iter()
    .enumerate()
    {
        smp.set(fault);
        let (id, attempts, next, err, done) = one_send(env, &ka, 10 + i as u32).await;
        assert!(!done, "{what}: not failed: {err}");
        assert_eq!(attempts, 1, "{what}");
        assert!(next > 25.0, "{what}: backs off ({next})");
        assert!(err.contains("SMP"), "{what}: {err}");
        ids.push(id);
    }
    // What goes to receivers at other SMPs meanwhile says nothing about this one, and costs the waiting ones nothing.
    env.waited_for_hours().await;
    let (kc, elsewhere) = (env.client("Desert Foods", ALL).await.0, "0235:1000000099");
    env.registered(kc, elsewhere).await;
    net.zone.lock().unwrap().insert(bdxl(elsewhere), net.smp_url.clone());
    assert_eq!(env.submit(&ka, &invoice_to(19, elsewhere), None).await.0, 202);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let untouched = "SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL AND attempts = 1 AND woken = 0 AND run_at > now()";
    assert_eq!(env.count(untouched).await, ids.len() as i64);
    // It is back: the first that is found brings the others, which never got as far as an access point, hours before their
    // own next attempts.
    smp.set(Fault::None);
    let (.., found) = one_send(env, &ka, 20).await;
    assert!(found);
    for _ in 0..5 {
        fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    }
    for id in &ids {
        assert_eq!(env.doc(&ka, id).await["state"], "sent");
    }
}

/// A whole provider is away, its SMP and its access point, and comes back in that order. One answer of the SMP serves every
/// invoice to the same buyer from then on: whoever gets through with it brings the next ones, which ask nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_invoice_to_a_buyer_goes_out_soon_after_the_buyers_provider_is_back() {
    use common::fault::{Fault, Proxy, addr_of};
    let ap = Proxy::start(vec![]).await;
    let mut real = String::new();
    let net = need_db!(
        network_with("dsc_backlog", None, |c| {
            real = std::mem::replace(&mut c.ap_public_url, format!("{}/as4", ap.url()));
        })
        .await
    );
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let env = &net.env;
    smp.set(Fault::Down);
    for n in 1..=20 {
        assert_eq!(env.submit(&ka, &invoice(n), None).await.0, 202);
    }
    let rounds = async || {
        for _ in 0..8 {
            fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
        }
    };
    let waiting = |who: &str| format!("SELECT count(*) FROM jobs WHERE kind = 'send' AND waits_for LIKE '{who}%'");
    rounds().await;
    assert_eq!(env.count(&waiting("smp:")).await, 20);
    env.waited_for_hours().await;
    smp.set(Fault::None);
    assert!(!one_send(env, &ka, 21).await.4);
    rounds().await;
    assert_eq!(env.count(&waiting("ap:")).await, 21, "all are past the SMP");
    env.waited_for_hours().await;
    *ap.upstreams.lock().unwrap() = vec![addr_of(&real)];
    assert!(one_send(env, &ka, 22).await.4);
    rounds().await;
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'sent'").await, 22);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_or_silent_sml_dns_delays_sending_and_never_fails_it() {
    use hickory_resolver::config::{NameServerConfig, ResolverConfig};
    let mut net = need_db!(network("dsc_dns_down", None).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    // A pod's resolver: it has search domains, and `<name>.svc.cluster.local` does not exist whatever becomes of the SML.
    let addr = net.env.st.cfg.dns_servers[0];
    let mut server = NameServerConfig::udp_and_tcp(addr.ip());
    server.connections.iter_mut().for_each(|c| c.port = addr.port());
    let search = vec!["svc.cluster.local.".parse().unwrap()];
    let pod = ResolverConfig::from_parts(None, search, vec![server]);
    let resolver = hickory_resolver::Resolver::builder_with_config(pod, Default::default()).build().unwrap();
    net.env.st.lookup = std::sync::Arc::new(fiscenvo_asp::transport::Lookup::Sml { zone: ZONE.into(), resolver });
    let env = &net.env;
    for (i, what) in ["servfail", "hang"].into_iter().enumerate() {
        net.zone.lock().unwrap().insert(bdxl(BUYER), what.into());
        let started = std::time::Instant::now();
        let (_, attempts, next, err, done) = one_send(env, &ka, 20 + i as u32).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "{what}: bounded");
        assert!(!done, "{what}: not failed: {err}");
        assert_eq!(attempts, 1, "{what}");
        assert!(next > 25.0, "{what}");
        assert!(err.contains("SML lookup"), "{what}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_smp_says_retry_later_when_its_database_does_not_answer_and_is_not_ready() {
    let net = need_db!(network("dsc_replica_down", None).await);
    net.env.seller_and_buyer().await;
    // The SMP service with a read replica that does not answer.
    let dead = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(1))
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap();
    let on = |primary: &sqlx::PgPool| {
        let cfg = (*net.env.st.cfg).clone();
        fiscenvo_asp::AppState::build(cfg, fiscenvo_asp::config::Service::Smp, primary.clone(), dead.clone()).unwrap()
    };
    let st = on(&net.env.st.db);
    let (l, smp) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(st.clone()));
    let (l, ops) = bind().await;
    serve(l, fiscenvo_asp::ops_router(st));
    // (The cards are the primary's.)
    let (l, without) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(on(&dead)));
    // Senders take a 404 as "not registered here", the Peppol Directory as "no card"; an outage must be a 503 they retry.
    for url in [smp::service_group_url(&smp, &Id::participant(BUYER)), card_url(&without, &Id::participant(BUYER))] {
        let res = reqwest::get(&url).await.unwrap();
        assert_eq!(res.status().as_u16(), 503, "{url}");
        assert!(res.headers().contains_key("retry-after"), "{url}");
    }
    assert_eq!(reqwest::get(format!("{ops}/readyz")).await.unwrap().status().as_u16(), 503);
    // Unknown participants are still a 404 when the database answers.
    let up = fiscenvo_asp::AppState::build(
        (*net.env.st.cfg).clone(),
        fiscenvo_asp::config::Service::Smp,
        net.env.st.db.clone(),
        net.env.st.db.clone(),
    )
    .unwrap();
    let (l, smp) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(up));
    let url = peppol::smp::service_group_url(&smp, &Id::participant("0235:1000000077"));
    assert_eq!(reqwest::get(&url).await.unwrap().status().as_u16(), 404);
}

/// Its answers are not the last word: a 404 is final for senders, and a document that comes again is booked twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_replica_that_is_behind_denies_no_participant_and_brings_no_acknowledged_document_back() {
    use fiscenvo_asp::config::Service;
    let net = need_db!(network("dsc_behind", None).await);
    let env = &net.env;
    // It has got nothing yet of what the primary has.
    let behind = common::db("dsc_behind_replica").await.unwrap();
    let replica = |service| {
        let cfg = (*env.st.cfg).clone();
        fiscenvo_asp::AppState::build(cfg, service, env.st.db.clone(), behind.clone()).unwrap()
    };
    let (_, (_, key)) = env.seller_and_buyer().await;
    sqlx::query("UPDATE participants SET directory = true").execute(&env.st.db).await.unwrap();
    let (l, smp) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(replica(Service::Smp)));
    let h = common::invoice_header(SELLER, BUYER, "one");
    let doctype = fiscenvo_asp::spec::PINT_AE.registrations().next().unwrap().0;
    for (who, expected) in [(BUYER, 200), ("0235:1000000077", 404)] {
        let who = Id::participant(who);
        let metadata = smp::service_metadata_url(&smp, &who, &doctype);
        for url in [smp::service_group_url(&smp, &who), metadata, card_url(&smp, &who)] {
            assert_eq!(reqwest::get(&url).await.unwrap().status().as_u16(), expected, "{url}");
        }
    }
    let (l, api) = bind().await;
    serve(l, fiscenvo_asp::api_app(replica(Service::Api)));
    let peer = peppol::testpki::self_signed_credentials("POP000222");
    assert_eq!(env.as4_send(&peer, &h, &invoice(1), &new_message_id()).await.0, 200);
    let waiting = async || {
        let url = format!("{api}/v1/documents?direction=inbound&acknowledged=false");
        let v: Value = reqwest::Client::new().get(url).bearer_auth(&key).send().await.unwrap().json().await.unwrap();
        v["items"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let ids = waiting().await;
    assert_eq!(ids.len(), 1);
    // The replica has the document by now, and not its acknowledgement; and not that the company's name is no longer public.
    for table in ["clients", "documents", "participants"] {
        let rows = format!("SELECT coalesce(jsonb_agg(t), '[]') FROM {table} t");
        let rows: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(rows)).fetch_one(&env.st.db).await.unwrap();
        let copy = format!("INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1)");
        sqlx::query(sqlx::AssertSqlSafe(copy)).bind(rows).execute(&behind).await.unwrap();
    }
    let path = format!("/v1/documents/{}/acknowledge", ids[0]);
    assert_eq!(env.call(&key, reqwest::Method::POST, &path, None).await.0, 200);
    let stale = "SELECT count(*) FROM documents WHERE direction = 'inbound' AND acknowledged_at IS NULL";
    assert_eq!(sqlx::query_scalar::<_, i64>(stale).fetch_one(&behind).await.unwrap(), 1);
    assert!(waiting().await.is_empty());
    sqlx::query("UPDATE participants SET directory = false").execute(&env.st.db).await.unwrap();
    let card = reqwest::get(card_url(&smp, &Id::participant(BUYER))).await.unwrap();
    assert_eq!(card.status().as_u16(), 404);
}

fn card_url(smp: &str, who: &Id) -> String {
    format!("{smp}/businesscard/{}", smp::encode(who))
}

/// What the Peppol Directory reads about a participant (1.1.1, §5.2.2): its name and country, when it agreed to that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_smp_has_the_business_card_of_who_agreed_to_it_and_of_nobody_else() {
    let net = need_db!(network("dsc_card", None).await);
    let env = &net.env;
    let (client, key) = env.client("Falcon Trading", ALL).await;
    env.registered(client, BUYER).await;
    let claim = json!({ "identifier": SELLER, "name": "Falcon & Sons", "directory": true });
    let (code, p) = env.call(&key, reqwest::Method::POST, "/v1/participants", Some(claim)).await;
    assert_eq!((code, &p["directory"]), (201, &json!(true)), "{p}");
    let get = async |url: String| {
        let res = reqwest::get(url).await.unwrap();
        let media = res.headers().get("content-type").map(|t| t.to_str().unwrap().to_string()).unwrap_or_default();
        (res.status().as_u16(), media, res.text().await.unwrap())
    };
    let none = (404, String::new(), String::new());
    let seller = Id::participant(SELLER);
    let url = card_url(&net.smp_url, &seller);
    assert_eq!(get(url.clone()).await, none, "nobody has verified that this is the company");
    let set = async |status: &'static str| {
        let sql = "UPDATE participants SET status = $1 WHERE value = $2";
        sqlx::query(sql).bind(status).bind(SELLER).execute(&env.st.db).await.unwrap();
    };
    set("registered").await;
    let card = smp::business_card_xml(&seller, "Falcon & Sons", "AE");
    let found = (200, "application/xml; charset=UTF-8".to_string(), card);
    for spelling in [url.clone(), url.replace("%3A", ":"), url.replace("iso6523-actorid", "ISO6523-ActorID")] {
        assert_eq!(get(spelling.clone()).await, found, "{spelling}");
    }
    for who in [
        Id::participant(BUYER),
        Id::participant("0235:1000000077"),
        Id::participant(&format!("0242:{}", env.st.spid)),
        Id::new("another-scheme", SELLER),
    ] {
        assert_eq!(get(card_url(&net.smp_url, &who)).await, none, "{who:?}");
    }
    let id = p["id"].as_str().unwrap().to_string();
    for (on, expected) in [("off", &none), ("on", &found)] {
        fiscenvo_asp::cli::command(&env.st, "participant-directory", &[id.clone(), on.into()]).await.unwrap();
        assert_eq!(&get(url.clone()).await, expected, "{on}");
    }
    set("deleting").await;
    assert_eq!(get(url).await, none);
}

/// Another replica of our SMP that names `ap_cert_pem` as the access point's certificate.
async fn smp_naming(net: &Net, ap_cert_pem: &str) -> String {
    let mut cfg = (*net.env.st.cfg).clone();
    cfg.ap_cert_pem = ap_cert_pem.to_string();
    cfg.ap_key_pem = None;
    let db = net.env.st.db.clone();
    let st = fiscenvo_asp::AppState::build(cfg, fiscenvo_asp::config::Service::Smp, db.clone(), db).unwrap();
    let (l, url) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(st));
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_whose_certificate_is_no_longer_trusted_is_waited_for_until_it_is_replaced() {
    use common::fault::{Proxy, addr_of};
    let ca = TestCa::new("Test Peppol AP CA");
    let (cert, key) = ca.issue_with("POP000001", 31, None, None);
    let net = need_db!(
        network_with("dsc_rotation", None, move |c| {
            c.ap_cert_pem = cert;
            c.ap_key_pem = Some(key);
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.trust_any = false;
        })
        .await
    );
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    // The receiver's SMP still names a certificate that no Peppol CA of today issued (on 1 April 2026 the old CA's all went
    // at once): nothing is sent to it, and the invoice waits.
    let (old, _) = peppol::testpki::self_signed("POP000001");
    let smp = Proxy::to(&smp_naming(&net, &old).await).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let (id, attempts, next, err, done) = one_send(&net.env, &ka, 1).await;
    assert!(!done && attempts == 1 && next > 25.0, "retried: {err}");
    assert!(err.contains("receiver AP certificate") && err.contains("not trusted"), "{err}");
    assert_eq!(
        net.env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await,
        0,
        "nothing was sent"
    );
    let (code, v) = lookup(&net.env, &ka, BUYER).await;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(false)), "{v}");
    assert!(v["reason"].as_str().unwrap().contains("receiver AP certificate"), "{v}");
    // It publishes its new certificate: the cached answer naming the old one does not hold the invoice.
    *smp.upstreams.lock().unwrap() = vec![addr_of(&net.smp_url)];
    smp.cut();
    // A pooled connection the cut closed may make one attempt a 502 (retry later); never a final "no".
    let mut answer = lookup(&net.env, &ka, BUYER).await;
    for _ in 0..4 {
        if answer.0 != 502 {
            break;
        }
        answer = lookup(&net.env, &ka, BUYER).await;
    }
    let (code, v) = answer;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(true)), "{v}");
    net.env.until("sent", async || net.env.doc(&ka, &id).await["state"] == "sent").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receiver_whose_cached_certificate_expired_is_asked_again_at_once() {
    use common::fault::{Proxy, addr_of};
    let ca = TestCa::new("Test Peppol AP CA");
    let (cert, key) = ca.issue_with("POP000001", 31, None, None);
    let now = fiscenvo_asp::now_secs() as i64;
    let (expired, _) = ca.issue_with("POP000001", 32, None, Some((now - 2 * 86_400, now - 86_400)));
    let net = need_db!(
        network_with("dsc_expired", None, move |c| {
            c.ap_cert_pem = cert;
            c.ap_key_pem = Some(key);
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.trust_any = false;
        })
        .await
    );
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    // The receiver's SMP names its certificate that has just expired.
    let smp = Proxy::to(&smp_naming(&net, &expired).await).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let (code, v) = lookup(&net.env, &ka, BUYER).await;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(false)), "{v}");
    assert!(v["reason"].as_str().unwrap().contains("retrying until its operator renews it"), "{v}");
    // Its operator renews it: the next attempt reads the SMP again instead of the cached answer (minutes old).
    *smp.upstreams.lock().unwrap() = vec![addr_of(&net.smp_url)];
    smp.cut();
    let mut answer = lookup(&net.env, &ka, BUYER).await;
    for _ in 0..4 {
        if answer.0 != 502 {
            break;
        }
        answer = lookup(&net.env, &ka, BUYER).await;
    }
    let (code, v) = answer;
    assert_eq!((code, v["reachable"].as_bool()), (200, Some(true)), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookups_ask_the_receivers_smp_once_and_tell_clients_no_internal_detail() {
    use common::fault::{Fault, Proxy};
    let net = need_db!(network("dsc_lookup_cached", None).await);
    let ((_, ka), _) = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());
    let (_, v) = lookup(&net.env, &ka, BUYER).await;
    assert!(v["reachable"] == true && v["document_types"].as_array().is_some_and(|t| t.len() == 4), "{v}");
    // Later lookups answer from the caches: the receiver's SMP sees no request (it is down now).
    smp.set(Fault::Down);
    let before = smp.accepted.load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..5 {
        let (_, again) = lookup(&net.env, &ka, BUYER).await;
        assert_eq!(again, v);
    }
    assert_eq!(smp.accepted.load(std::sync::atomic::Ordering::Relaxed), before);
    // A failing directory is a 502 with a fixed message: no resolver address or upstream text.
    net.zone.lock().unwrap().insert(bdxl("0235:1000000077"), "servfail".into());
    let (code, v) = lookup(&net.env, &ka, "0235:1000000077").await;
    assert_eq!(code, 502, "{v}");
    let text = v.to_string();
    assert!(!text.contains("127.0.0.1") && !text.contains("SML lookup") && !text.contains("ServFail"), "{text}");
    // Participants are bounded.
    let (code, _) = lookup(&net.env, &ka, &format!("0235:{}", "1".repeat(300))).await;
    assert_eq!(code, 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_smp_metadata_does_not_override_authoritative_withdrawal_or_404() {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use common::fault::{Proxy, addr_of};
    use fiscenvo_asp::transport::{self, SendError};
    use peppol::sbdh::Id;

    let net = need_db!(network("dsc_stale_withdraw", None).await);
    let _ = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());

    let receiver = Id::participant(BUYER);
    let h = common::invoice_header(SELLER, BUYER, "test-id");
    let (doctype, process) = (h.document_type, h.process);
    let meta_key = format!("smp:{}|{}|{}", receiver.value.to_lowercase(), doctype.uri(), process.uri());
    let group_key = format!("smpgroup:{}", receiver.value.to_lowercase());
    let mark_stale = || async {
        net.env.st.cache.stale(&net.env.st.db, &meta_key).await;
        net.env.st.cache.stale(&net.env.st.db, &group_key).await;
    };
    let switch = |target: &str| {
        *smp.upstreams.lock().unwrap() = vec![addr_of(target)];
        smp.cut();
    };

    // Populate both cache layers from the live SMP.
    let ep = transport::lookup(&net.env.st, &receiver, &doctype, &process).await.expect("initial lookup succeeds");
    assert!(!ep.url.is_empty());

    // 1. Transient SMP outage (HTTP 503): stale-if-error still serves the cached signed metadata.
    let (l503, url503) = common::bind().await;
    common::serve(l503, Router::new().fallback(get(|| async { StatusCode::SERVICE_UNAVAILABLE })));
    switch(&url503);
    mark_stale().await;
    assert!(
        transport::lookup(&net.env.st, &receiver, &doctype, &process).await.is_ok(),
        "transient SMP 503 should fall back to stale cached metadata"
    );

    // 2. Authoritative document-type withdrawal (live ServiceGroup 200 without that document type):
    // must NOT fall back to the stale signed metadata.
    let empty_group = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <ServiceGroup xmlns=\"{}\">\
           <ParticipantIdentifier scheme=\"{}\">{}</ParticipantIdentifier>\
           <ServiceMetadataReferenceCollection/>\
         </ServiceGroup>",
        peppol::smp::SMP_NS,
        receiver.scheme,
        receiver.value
    );
    let (lw, url_withdrawn) = common::bind().await;
    common::serve(
        lw,
        Router::new().fallback(get(move || {
            let body = empty_group.clone();
            async move { (StatusCode::OK, [("content-type", "application/xml")], body) }
        })),
    );
    switch(&url_withdrawn);
    mark_stale().await;
    let err = transport::lookup(&net.env.st, &receiver, &doctype, &process).await.unwrap_err();
    assert!(
        matches!(err, SendError::Unsupported(_)),
        "withdrawn document type must return Unsupported, not serve stale metadata: {err:?}"
    );

    // 3. Re-populate from the real SMP, then mark stale and point at an authoritative SMP 404:
    // must NOT fall back to the stale ServiceGroup or metadata.
    net.env.st.cache.forget(&net.env.st.db, &group_key).await;
    switch(&net.smp_url);
    transport::lookup(&net.env.st, &receiver, &doctype, &process).await.expect("re-populated");
    let (l404, url404) = common::bind().await;
    common::serve(l404, Router::new().fallback(get(|| async { StatusCode::NOT_FOUND })));
    switch(&url404);
    mark_stale().await;
    let err = transport::lookup(&net.env.st, &receiver, &doctype, &process).await.unwrap_err();
    assert!(
        matches!(err, SendError::Unsupported(_)),
        "live SMP 404 must return Unsupported, not serve stale metadata: {err:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn smp_404_with_oversized_or_interrupted_body_never_falls_back_to_stale_cache() {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use common::fault::{Proxy, addr_of};
    use fiscenvo_asp::transport::{self, SendError};
    use peppol::sbdh::Id;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let net = need_db!(network("dsc_stale_404_body", None).await);
    let _ = net.env.seller_and_buyer().await;
    let smp = Proxy::to(&net.smp_url).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), smp.url());

    let receiver = Id::participant(BUYER);
    let h = common::invoice_header(SELLER, BUYER, "test-id");
    let (doctype, process) = (h.document_type, h.process);
    let meta_key = format!("smp:{}|{}|{}", receiver.value.to_lowercase(), doctype.uri(), process.uri());
    let group_key = format!("smpgroup:{}", receiver.value.to_lowercase());
    let mark_stale = || async {
        net.env.st.cache.stale(&net.env.st.db, &meta_key).await;
        net.env.st.cache.stale(&net.env.st.db, &group_key).await;
    };
    let switch = |target: &str| {
        *smp.upstreams.lock().unwrap() = vec![addr_of(target)];
        smp.cut();
    };

    // Populate both cache layers from the live SMP.
    transport::lookup(&net.env.st, &receiver, &doctype, &process).await.expect("initial lookup succeeds");

    // 1. Live SMP returns 404 with an oversized error page (> 1 MiB MAX_SMP_ANSWER): must still classify as
    // Unsupported from the response status before reading the body, never falling back to stale cache.
    let (l_big, url_big) = common::bind().await;
    common::serve(l_big, Router::new().fallback(get(|| async { (StatusCode::NOT_FOUND, vec![b'x'; 1_500_000]) })));
    switch(&url_big);
    mark_stale().await;
    let err = transport::lookup(&net.env.st, &receiver, &doctype, &process).await.unwrap_err();
    assert!(
        matches!(err, SendError::Unsupported(_)),
        "oversized SMP 404 must return Unsupported, not serve stale metadata: {err:?}"
    );

    // 2. Re-populate from the real SMP, then answer 404 with a truncated/interrupted body: must still classify
    // as Unsupported from the status line.
    net.env.st.cache.forget(&net.env.st.db, &group_key).await;
    net.env.st.cache.forget(&net.env.st.db, &meta_key).await;
    switch(&net.smp_url);
    transport::lookup(&net.env.st, &receiver, &doctype, &process).await.expect("re-populated");

    let (l_cut, url_cut) = common::bind().await;
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = l_cut.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 4096\r\nConnection: close\r\n\r\nnot found!")
                    .await;
                let _ = sock.shutdown().await;
            });
        }
    });
    switch(&url_cut);
    mark_stale().await;
    let err = transport::lookup(&net.env.st, &receiver, &doctype, &process).await.unwrap_err();
    assert!(
        matches!(err, SendError::Unsupported(_)),
        "interrupted SMP 404 must return Unsupported, not serve stale metadata: {err:?}"
    );
}

/// What an SMP publishes for a participant and a document type: a ServiceMetadata, or nothing (404).
type Published = Box<dyn Fn(&Id, &Id) -> Option<String> + Send>;

/// Another provider's SMP. It lists the document types of PINT AE for everybody.
struct OtherSmp {
    url: String,
    signer: peppol::cert::Credentials,
    publishes: Arc<Mutex<Published>>,
    /// How often one of its records was asked for.
    asked: Arc<AtomicUsize>,
}

impl OtherSmp {
    async fn start(signer: (String, String)) -> OtherSmp {
        let signer = peppol::cert::Credentials::from_pem(&signer.0, &signer.1).unwrap();
        let (l, url) = bind().await;
        let publishes: Arc<Mutex<Published>> = Arc::new(Mutex::new(Box::new(|_, _| None)));
        let smp = OtherSmp { url: url.clone(), signer: signer.clone(), publishes, asked: Default::default() };
        let (publishes, asked) = (smp.publishes.clone(), smp.asked.clone());
        let answer = move |req: axum::extract::Request| {
            let path: Vec<Id> = req.uri().path().split('/').filter_map(|s| Id::parse(&smp::decode(s)?)).collect();
            let listed: Vec<Id> = fiscenvo_asp::spec::PINT_AE.registrations().map(|(d, _)| d).collect();
            let said = match &path[..] {
                [who, doctype] => {
                    asked.fetch_add(1, Ordering::Relaxed);
                    publishes.lock().unwrap()(who, doctype).map(|metadata| smp::sign(&signer, &metadata))
                }
                [who] => Some(smp::service_group_xml(&url, who, &listed)),
                _ => None,
            };
            async move { said.ok_or(StatusCode::NOT_FOUND) }
        };
        serve(l, Router::new().fallback(answer));
        smp
    }

    fn publishes(&self, what: impl Fn(&Id, &Id) -> Option<String> + Send + 'static) {
        *self.publishes.lock().unwrap() = Box::new(what);
    }

    /// Sends everybody to the same record at `smp`, which signs as `subject`.
    fn redirects(&self, smp: &str, subject: &str) {
        let (smp, subject) = (smp.to_string(), subject.to_string());
        self.publishes(move |who, doctype| Some(redirect(&smp::service_metadata_url(&smp, who, doctype), &subject)));
    }
}

fn redirect(href: &str, subject: &str) -> String {
    use peppol::xml::{esc, esc_attr};
    format!(
        "<ServiceMetadata xmlns=\"{}\"><Redirect href=\"{}\"><CertificateUID>{}</CertificateUID></Redirect></ServiceMetadata>",
        smp::SMP_NS,
        esc_attr(href),
        esc(subject)
    )
}

/// The certificate that our SMP signs with in [`two_smps`], in the order of Norway's central SMP.
const OUR_SMP: &str = "C=AE,O=Fiscenvo ASP test,CN=PAE000009";

/// Our network, and the SMP of another provider under the same CA, which the SML names for the buyer.
async fn two_smps(schema: &str) -> Option<(Net, TestCa, OtherSmp)> {
    let ca = TestCa::new("Test Peppol SMP CA");
    let (ours, roots) = (ca.issue_with("PAE000009", 21, None, None), ca.pem.clone());
    let net = network_with(schema, Some(ours), move |c| c.smp_trust_roots_pem = Some(roots)).await?;
    let other = OtherSmp::start(ca.issue_with("PAE000010", 22, None, None)).await;
    net.zone.lock().unwrap().insert(bdxl(BUYER), other.url.clone());
    Some((net, ca, other))
}

/// A receiver may have some of its document types at another SMP, and a sender has to go there (SMP 1.4.0, §4.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_type_at_another_smp_is_found_through_the_redirect() {
    use common::fault::{Fault, Proxy, http};
    let (net, _, first) = need_db!(two_smps("dsc_redirect").await);
    let env = &net.env;
    let ((_, ka), _) = env.seller_and_buyer().await;
    let (to_first, to_second) = (Proxy::to(&first.url).await, Proxy::to(&net.smp_url).await);
    net.zone.lock().unwrap().insert(bdxl(BUYER), to_first.url());
    first.redirects(&to_second.url(), OUR_SMP);
    let asked = || first.asked.load(Ordering::Relaxed);
    let (code, v) = lookup(env, &ka, BUYER).await;
    assert_eq!((code, &v["reachable"], &v["endpoint"]), (200, &json!(true), &json!(env.as4)), "{v}");
    assert_eq!((&v["smp"], v["document_types"].as_array().map(Vec::len)), (&json!(to_first.url()), Some(4)), "{v}");
    assert_eq!(asked(), 1);

    // The cache has the answers of both.
    let down = |smp: &Proxy, is: bool| smp.set(if is { Fault::Down } else { Fault::None });
    down(&to_first, true);
    down(&to_second, true);
    let (id, ..) = one_send(env, &ka, 1).await;
    env.until("sent", async || env.doc(&ka, &id).await["state"] == "sent").await;
    // The first one is back, the second has a maintenance page that says 200: its last answer serves on.
    let h = common::invoice_header(SELLER, BUYER, "x");
    let find = async || transport::lookup(&env.st, &h.receiver, &h.document_type, &h.process).await;
    let cached = "SELECT key, value FROM shared_cache WHERE key LIKE 'smp:%'";
    let (key, kept): (String, Vec<u8>) = sqlx::query_as(cached).fetch_one(&env.st.db).await.unwrap();
    down(&to_first, false);
    to_second.set(http("200 OK", "text/html", "<html>maintenance</html>"));
    env.st.cache.stale(&env.st.db, &key).await;
    assert_eq!((find().await.unwrap().url, asked()), (env.as4.clone(), 2));
    down(&to_second, false);

    // What lies in the cache is checked like what has just arrived, both parts of it.
    let kept = String::from_utf8(kept).unwrap();
    let (redirect, there) = kept.split_once('\0').unwrap();
    let of_first = smp::service_metadata_xml(
        &h.receiver,
        &h.document_type,
        std::slice::from_ref(&h.process),
        "https://x/",
        "https://x/",
        &env.st.ap_cert,
    );
    let of_first = smp::sign(&first.signer, &of_first);
    let stranger = peppol::testpki::self_signed_credentials("PAE000666");
    let of_stranger = smp::sign(&stranger, &crate::redirect(&to_second.url(), OUR_SMP));
    for (value, why) in [
        (format!("{redirect}\0{}", there.replace(&env.as4, "https://x/")), "digest mismatch"),
        (format!("{}\0{there}", redirect.replace("PAE000009", "PAE000010")), "digest mismatch"),
        (format!("{of_stranger}\0{there}"), "SMP signature"),
        (format!("{redirect}\0{of_first}"), "names the certificate \"C=AE,O=Fiscenvo ASP test,CN=PAE000009\""),
        (format!("{of_first}\0{there}"), "not a redirect"),
        (redirect.to_string(), "only the first one is followed"),
    ] {
        sqlx::query("UPDATE shared_cache SET value = $2, refresh_after = now() + interval '5 minutes' WHERE key = $1")
            .bind(&key)
            .bind(value.into_bytes())
            .execute(&env.st.db)
            .await
            .unwrap();
        env.st.cache.forget_local(&key);
        let e = find().await.unwrap_err();
        assert!(matches!(&e, SendError::Permanent(m) if m.contains(why)), "{why}: {e:?}");
    }
    // Before a document fails of it, both are asked again.
    let (_, v) = lookup(env, &ka, BUYER).await;
    assert_eq!((&v["endpoint"], asked()), (&json!(env.as4), 3), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redirect_leads_to_the_smp_it_names_and_no_further() {
    let (net, ca, first) = need_db!(two_smps("dsc_redirect_no").await);
    let env = &net.env;
    let ((_, ka), _) = env.seller_and_buyer().await;
    let ours = common::fault::Proxy::to(&net.smp_url).await;
    let stranger = OtherSmp::start(peppol::testpki::self_signed("PAE000666")).await;
    let second = OtherSmp::start(ca.issue_with("PAE000011", 23, None, None)).await;
    let ap = env.st.ap_cert.clone();
    stranger.publishes(move |who, doctype| {
        let process = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
        Some(smp::service_metadata_xml(
            who,
            doctype,
            &[process],
            "https://stranger.example/as4",
            "https://stranger.example/as4",
            &ap,
        ))
    });
    second.redirects(&ours.url(), OUR_SMP);
    let of_seller = net.smp_url.clone();
    type Leads<'a> = Box<dyn Fn() + 'a>;
    let cases: [(Leads<'_>, &str); 5] = [
        (Box::new(|| first.redirects(&net.smp_url, "C=AE,O=Fiscenvo ASP test,CN=PAE000011")), "names the certificate"),
        (Box::new(|| first.redirects(&stranger.url, &stranger.signer.cert.subject())), "SMP signature"),
        (Box::new(|| first.redirects(&second.url, &second.signer.cert.subject())), "only the first one is followed"),
        (Box::new(|| first.redirects(&format!("{}/none", net.smp_url), OUR_SMP)), "cannot receive"),
        (
            Box::new(|| {
                let smp = of_seller.clone();
                first.publishes(move |_, doctype| {
                    let href = smp::service_metadata_url(&smp, &Id::participant(SELLER), doctype);
                    Some(redirect(&href, OUR_SMP))
                });
            }),
            "for another participant",
        ),
    ];
    for (n, (lead, why)) in cases.iter().enumerate() {
        lead();
        let (code, v) = lookup(env, &ka, BUYER).await;
        assert_eq!((code, &v["reachable"]), (200, &json!(false)), "{why}: {v}");
        assert!(v["reason"].as_str().unwrap().contains(why), "{why}: {v}");
        let (.., err, done) = one_send(env, &ka, n as u32 + 1).await;
        assert!(done && err.contains(why), "{why}: {err}");
    }
    assert!(second.asked.load(Ordering::Relaxed) > 0);
    // Whoever answers in an SMP's place sends us nowhere.
    let receiver = "0235:1000000099";
    net.zone.lock().unwrap().insert(bdxl(receiver), stranger.url.clone());
    stranger.redirects(&ours.url(), OUR_SMP);
    let (_, v) = lookup(env, &ka, receiver).await;
    assert!(v["reason"].as_str().unwrap().contains("SMP signature"), "{v}");
    assert_eq!(ours.accepted.load(Ordering::Relaxed), 0, "nobody went where these two lead");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 0, "nothing was sent");
}

/// The SMP that a redirect leads to has its bad days like the one that the SML names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trouble_at_the_smp_behind_a_redirect_delays_sending_and_never_fails_it() {
    use common::fault::{Fault, Proxy, http};
    let (net, _, first) = need_db!(two_smps("dsc_redirect_down").await);
    let env = &net.env;
    let ((_, ka), _) = env.seller_and_buyer().await;
    let second = Proxy::to(&net.smp_url).await;
    first.redirects(&second.url(), OUR_SMP);
    let troubles = [
        ("down", Fault::Down),
        ("500", http("500 Internal Server Error", "text/plain", "error")),
        ("half an answer", Fault::Truncate(200)),
        ("an HTML maintenance page with 200", http("200 OK", "text/html", "<html>maintenance</html>")),
    ];
    let documents = troubles.len() as i64;
    for (n, (what, fault)) in troubles.into_iter().enumerate() {
        second.set(fault);
        let (_, attempts, next, err, done) = one_send(env, &ka, n as u32 + 1).await;
        assert!(!done && attempts == 1 && next > 25.0 && err.contains("SMP"), "{what}: {err}");
    }
    second.set(Fault::None);
    let sent = "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'sent'";
    env.until("sent", async || env.count(sent).await == documents).await;
}

/// https in front of a server of ours, for the name `host`: its port, and the certificate that a client has to trust.
async fn https(host: &str, to: &str) -> (u16, reqwest::Certificate) {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    let own = rcgen::generate_simple_self_signed(vec![host.into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(own.signing_key.serialize_der()).into();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap();
    let tls = tls.with_no_client_auth().with_single_cert(vec![own.cert.der().clone()], key).unwrap();
    let (tls, to) = (tokio_rustls::TlsAcceptor::from(Arc::new(tls)), common::fault::addr_of(to));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = l.accept().await {
            let tls = tls.clone();
            tokio::spawn(async move {
                let mut client = tls.accept(client).await?;
                tokio::io::copy_bidirectional(&mut client, &mut tokio::net::TcpStream::connect(to).await?).await
            });
        }
    });
    (port, reqwest::Certificate::from_der(own.cert.der()).unwrap())
}

/// An SMP must not get this service to call its own network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_production_no_redirect_leads_to_a_private_address() {
    let (net, _, first) = need_db!(two_smps("dsc_redirect_private").await);
    net.env.seller_and_buyer().await;
    let private = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inside = private.local_addr().unwrap().port();
    // Two SMPs on the internet, as far as this service can tell.
    let ((first_port, first_cert), (second_port, second_cert)) =
        (https("first.example", &first.url).await, https("second.example", &net.smp_url).await);
    net.zone.lock().unwrap().insert(bdxl(BUYER), format!("https://first.example:{first_port}"));
    let mut st = net.env.st.clone();
    let cfg = Arc::make_mut(&mut st.cfg);
    (cfg.stage, cfg.allow_private_network) = (fiscenvo_asp::config::Stage::Production, false);
    let client = fiscenvo_asp::net::builder(false, std::time::Duration::from_secs(5))
        .resolve("first.example", ([127, 0, 0, 1], first_port).into())
        .resolve("second.example", ([127, 0, 0, 1], second_port).into())
        .add_root_certificate(first_cert)
        .add_root_certificate(second_cert);
    st.http = fiscenvo_asp::net::Peppol::new(client.build().unwrap());
    let h = common::invoice_header(SELLER, BUYER, "x");
    for (to, why) in [
        (format!("https://127.0.0.1:{inside}"), "127.0.0.1 is not a public address"),
        (format!("https://localhost:{inside}"), "unknown host, or one without a public address"),
        (format!("https://user:secret@second.example:{second_port}"), "credentials"),
        (format!("http://second.example:{second_port}"), "is not https"),
        // The one that may be asked was: our own access point is no public one.
        (format!("https://second.example:{second_port}"), "publishes a non-https endpoint"),
    ] {
        first.redirects(&to, OUR_SMP);
        let e = transport::lookup(&st, &h.receiver, &h.document_type, &h.process).await.unwrap_err();
        assert!(e.to_string().contains(why), "{to}: {e:?}");
    }
    let called = tokio::time::timeout(std::time::Duration::from_millis(100), private.accept()).await;
    assert!(called.is_err(), "nothing inside was called");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run explicitly"]
async fn smp_250_participants_cold_vs_warm() {
    let net = need_db!(network("dsc_bench250", None).await);
    let (client_id, _) = net.env.client("SMP Bench Client", ALL).await;
    let mut participants = Vec::with_capacity(250);
    for i in 0..250u32 {
        let ident = format!("0235:1000{:06}", i + 1);
        net.env.registered(client_id, &ident).await;
        net.zone.lock().unwrap().insert(bdxl(&ident), net.smp_url.clone());
        participants.push(Id::participant(&ident));
    }
    let doctype = Id::new(
        peppol::smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    );
    let process = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");

    let run_pass = |label: &str| {
        let label = label.to_string();
        let st = net.env.st.clone();
        let ps = participants.clone();
        let dt = doctype.clone();
        let pr = process.clone();
        async move {
            let mut lats = Vec::with_capacity(ps.len());
            let t0 = std::time::Instant::now();
            for p in &ps {
                let s = std::time::Instant::now();
                let ep = fiscenvo_asp::transport::lookup(&st, p, &dt, &pr).await.expect("lookup");
                assert!(!ep.url.is_empty());
                lats.push(s.elapsed().as_secs_f64() * 1000.0);
            }
            let total_s = t0.elapsed().as_secs_f64();
            lats.sort_by(f64::total_cmp);
            let pct = |q: f64| lats[((lats.len() as f64 - 1.0) * q).round() as usize];
            println!(
                "SMP_BENCH {label}: count={} total_s={:.3} rate={:.1}/s p50={:.3}ms p95={:.3}ms p99={:.3}ms max={:.3}ms",
                lats.len(),
                total_s,
                lats.len() as f64 / total_s,
                pct(0.50),
                pct(0.95),
                pct(0.99),
                pct(1.0)
            );
        }
    };

    run_pass("cold_250").await;
    run_pass("warm_250").await;
    // Also measure 16-way concurrent warm throughput across all 250 participants
    let t0 = std::time::Instant::now();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
    let mut set = tokio::task::JoinSet::new();
    for p in &participants {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let (st, p, dt, pr) = (net.env.st.clone(), p.clone(), doctype.clone(), process.clone());
        set.spawn(async move {
            let s = std::time::Instant::now();
            fiscenvo_asp::transport::lookup(&st, &p, &dt, &pr).await.expect("lookup");
            drop(permit);
            s.elapsed().as_secs_f64() * 1000.0
        });
    }
    let mut clats = Vec::with_capacity(250);
    while let Some(r) = set.join_next().await {
        clats.push(r.unwrap());
    }
    let cs = t0.elapsed().as_secs_f64();
    clats.sort_by(f64::total_cmp);
    let pct = |q: f64| clats[((clats.len() as f64 - 1.0) * q).round() as usize];
    println!(
        "SMP_BENCH warm_250_c16: count={} total_s={:.3} rate={:.1}/s p50={:.3}ms p95={:.3}ms p99={:.3}ms max={:.3}ms",
        clats.len(),
        cs,
        clats.len() as f64 / cs,
        pct(0.50),
        pct(0.95),
        pct(0.99),
        pct(1.0)
    );
}
