//! The sandbox (docs/SANDBOX.md): a sandbox account's documents go through the whole pipeline to a simulated
//! receiver and a simulated corner 5, its participants are never published, its data is cleaned up, and nothing
//! of it reaches the network, even when its work is routed to the real transport, SML client or corner-5 sender.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use fiscenvo_asp::config::Directory;
use fiscenvo_asp::sandbox::{ANSWERS_LATE, FTA_REJECTS, RECEIVER_REJECTS, REFUSED, REFUSED_AT_FIRST, UNREACHABLE};
use fiscenvo_asp::{jobs, net, transport};
use peppol::sbdh::Id;
use peppol::testpki::self_signed;
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

/// A listener that only counts connections: any traffic at all to it is a failure of the sandbox.
async fn canary() -> (String, Arc<AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            n2.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    (url, n)
}

/// An environment whose every Peppol-side target (any receiver, corner 5, the SML, the Directory) is the canary.
async fn trapped(schema: &str) -> Option<(Env, Arc<AtomicUsize>, String)> {
    let (url, hits) = canary().await;
    let (cert, _) = self_signed("POP000999");
    let (smp_cert, smp_key) = self_signed("SMP-1");
    let dir = std::env::temp_dir().join(format!("asp-sandbox-dir-{}.json", Uuid::new_v4()));
    let entry = json!({ "url": format!("{url}/as4"), "cert_pem": cert });
    std::fs::write(&dir, json!({ "*": entry, "0242:000773": entry, "0242:000001": entry }).to_string()).unwrap();
    let canary_url = url.clone();
    let env = setup_with(schema, move |c| {
        c.directory = Directory::Static { path: dir.to_string_lossy().into_owned() };
        c.smp_cert_pem = Some(smp_cert);
        c.smp_key_pem = Some(smp_key);
        c.sml_smp_id = Some("SMP-1".into());
        c.directory_api_url = Some(canary_url.replace("http://", "https://"));
        c.sml_api_url = Some(canary_url);
        c.smp_public_url = Some("https://smp.example".into());
        c.cluster.sandbox_step = std::time::Duration::ZERO;
    })
    .await?;
    Some((env, hits, url))
}

async fn submit_ok(env: &Env, key: &str, xml: &str) -> String {
    let (code, d) = env.submit(key, xml, None).await;
    assert_eq!(code, 202, "{d}");
    d["id"].as_str().unwrap().to_string()
}

async fn events(env: &Env, key: &str, id: &str) -> Vec<String> {
    env.doc(key, id).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_string())
        .collect()
}

async fn simulate_inbound(env: &Env, key: &str, xml: &str) -> (u16, Value) {
    let res = env
        .http
        .post(format!("{}/v1/sandbox/inbound", env.api))
        .bearer_auth(key)
        .header("Content-Type", "application/xml")
        .body(xml.to_string())
        .send()
        .await
        .unwrap();
    let code = res.status().as_u16();
    (code, serde_json::from_str(&res.text().await.unwrap()).unwrap_or(Value::Null))
}

/// An invoice from `sender` (a counterparty) to our sandbox participant SELLER: the fixture with the parties'
/// endpoints swapped.
fn inbound_from(n: u32, sender: &str) -> String {
    let (_, value) = sender.split_once(':').unwrap();
    invoice(n)
        .replace(">1001234567</cbc:EndpointID>", ">SELLER_TMP</cbc:EndpointID>")
        .replace(">1007654321</cbc:EndpointID>", ">1001234567</cbc:EndpointID>")
        .replace(">SELLER_TMP</cbc:EndpointID>", &format!(">{value}</cbc:EndpointID>"))
}

fn signed_by(secret: &str, sig: &str, body: &[u8]) -> bool {
    fiscenvo_asp::crypto::verify_webhook(
        secret.as_bytes(),
        sig,
        body,
        time::OffsetDateTime::now_utc().unix_timestamp(),
        300,
    )
}

/// The webhook deliveries of one event type, with whether each verifies under `secret`.
fn hooks_of(env: &Env, kind: &str, secret: &str) -> Vec<(bool, Value)> {
    env.hooks
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(sig, body)| {
            let v: Value = serde_json::from_slice(body).ok()?;
            (v["type"] == kind).then(|| (signed_by(secret, sig, body), v))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_invoice_goes_the_whole_way_and_nothing_leaves() {
    let (env, hits, _) = need_db!(trapped("sb_e2e").await);
    // The operator creates the partner; the partner does the rest through its API.
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (code, hook) = env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    assert_eq!(code, 200, "{hook}");
    let partner_secret = hook["secret"].as_str().unwrap().to_string();
    let (client, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let (code, me) = env.get(&key, "/v1/me").await;
    assert_eq!((code, me["client_id"].as_str()), (200, Some(client.as_str())), "{me}");
    let (_, h) = env.call(&key, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    let client_secret = h["secret"].as_str().unwrap().to_string();

    // The lookup answers from the simulated network.
    let (code, l) = env.get(&key, &format!("/v1/lookup?participant={BUYER}")).await;
    assert_eq!((code, l["reachable"].as_bool(), l["sandbox"].as_bool()), (200, Some(true), Some(true)), "{l}");
    let (_, l) = env.get(&key, &format!("/v1/lookup?participant={UNREACHABLE}")).await;
    assert_eq!(l["reachable"], false, "{l}");

    // Submit: validated, then sent, delivered (the receiver's MLS), reported and accepted (corner 5's MLS).
    let id = submit_ok(&env, &key, &invoice(1)).await;
    env.until("delivered and accepted", async || {
        let d = env.doc(&key, &id).await;
        d["state"] == "delivered" && d["fta_state"] == "accepted"
    })
    .await;
    let d = env.doc(&key, &id).await;
    assert_eq!(d["status"], "delivered", "{d}");
    // Delivery and reporting run side by side, each in its order.
    let ev = events(&env, &key, &id).await;
    let at = |e: &str| ev.iter().position(|x| x == e).unwrap_or_else(|| panic!("{e} in {ev:?}"));
    assert_eq!(ev.len(), 6, "{ev:?}");
    assert!(at("received") < at("validated") && at("validated") < at("sent") && at("sent") < at("delivered"));
    assert!(at("validated") < at("fta_reported") && at("fta_reported") < at("fta_accepted"));
    // The Tax Data Document is built and kept (and nobody got it); there is no AS4 receipt.
    let tdd = env.http.get(format!("{}/v1/documents/{id}/tdd", env.api)).bearer_auth(&key).send().await.unwrap();
    assert_eq!(tdd.status(), 200);
    assert!(tdd.text().await.unwrap().contains("TaxData"));
    assert_eq!(env.get(&key, &format!("/v1/documents/{id}/evidence")).await.0, 404);
    // Every change was a signed webhook to the client.
    env.until("six signed updates", async || hooks_of(&env, "document.updated", &client_secret).len() >= 6).await;
    assert!(hooks_of(&env, "document.updated", &client_secret).iter().all(|(ok, _)| *ok));

    // A simulated inbound document flows like a real one: validated, document.received, MLS, TDD to corner 5.
    let (code, inbound) = simulate_inbound(&env, &key, &inbound_from(2, BUYER)).await;
    assert_eq!(code, 202, "{inbound}");
    assert_eq!((inbound["direction"].as_str(), inbound["state"].as_str()), (Some("inbound"), Some("validated")));
    let bid = inbound["id"].as_str().unwrap().to_string();
    let received = hooks_of(&env, "document.received", &client_secret);
    env.until("document.received webhook", async || !hooks_of(&env, "document.received", &client_secret).is_empty())
        .await;
    assert!(received.iter().all(|(ok, _)| *ok));
    assert_eq!(env.call(&key, M::POST, &format!("/v1/documents/{bid}/acknowledge"), None).await.0, 200);
    env.until("inbound MLS and FTA", async || {
        let d = env.doc(&key, &bid).await;
        d["fta_state"] == "accepted"
            && d["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["detail"].as_str().is_some_and(|t| t.starts_with("MLS AP")))
    })
    .await;
    let (_, inbox) = env.get(&key, "/v1/documents?direction=inbound").await;
    assert_eq!(inbox["items"].as_array().unwrap().len(), 1);

    // The partner heard about the key it issued; usage counts both documents, as test documents.
    let created = hooks_of(&env, "key.created", &partner_secret);
    assert!(created.iter().any(|(ok, v)| *ok && v["data"]["client_id"] == client.as_str()), "{created:?}");
    let (_, u) = env.get(&pkey, &format!("/v1/partner/usage?{}", common::around_now())).await;
    let counted = |t: &str| (u[t]["outbound"].as_i64(), u[t]["inbound"].as_i64());
    assert_eq!((counted("sandbox_total"), counted("total")), ((Some(1), Some(1)), (Some(0), Some(0))), "{u}");

    // Nothing reached the network, and nothing counts for the Peppol Reporting.
    assert_eq!(hits.load(Ordering::SeqCst), 0, "connections to the Peppol side");
    assert_eq!(env.count("SELECT count(*) FROM transmissions").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE NOT sandbox").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_triggers_force_a_delivery_failure_a_rejection_and_an_fta_refusal() {
    let (env, hits, _) = need_db!(trapped("sb_triggers").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    // Told at once, as in production: nothing is stored, and the number stays free.
    let (code, v) = env.submit(&key, &invoice_to(1, UNREACHABLE), None).await;
    assert_eq!((code, v["error"].as_str()), (422, Some("receiver_not_on_peppol")), "{v}");
    assert!(v["message"].as_str().unwrap().contains("not registered in the Peppol SML"), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    let rejects = submit_ok(&env, &key, &invoice_to(2, RECEIVER_REJECTS)).await;
    let fta = submit_ok(&env, &key, &invoice_to(3, FTA_REJECTS)).await;
    env.until("all final", async || {
        let (b, c) = (env.doc(&key, &rejects).await, env.doc(&key, &fta).await);
        b["state"] == "failed" && c["fta_state"] == "rejected" && c["state"] == "delivered"
    })
    .await;
    let detail = |d: &Value, event: &str| -> String {
        d["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["event"] == event)
            .filter_map(|e| e["detail"].as_str())
            .collect()
    };
    let b = env.doc(&key, &rejects).await;
    let ev: Vec<String> = events(&env, &key, &rejects).await.into_iter().filter(|e| !e.starts_with("fta_")).collect();
    assert_eq!(ev, ["received", "validated", "sent", "failed"].map(String::from));
    assert!(detail(&b, "failed").contains("MLS RE"), "{b}");
    let c = env.doc(&key, &fta).await;
    assert_eq!(c["status"], "failed", "an FTA refusal needs the client's attention: {c}");
    assert!(detail(&c, "fta_rejected").contains("MLS RE"), "{c}");
    for (d, code, repair) in [(&b, "refused_by_receiver", "credit_note"), (&c, "report_refused", "operator")] {
        let failure = &d["failure"];
        assert_eq!((&failure["code"], &failure["repair"]), (&json!(code), &json!(repair)), "{failure}");
        assert_eq!(
            (&failure["reasons"][0]["code"], failure["reasons"][0]["location"].is_string()),
            (&json!("BV"), true)
        );
    }

    // Inbound: from the FTA trigger, the report is refused; an invalid document is rejected (MLS RE, TDD type F).
    let (code, i) = simulate_inbound(&env, &key, &inbound_from(4, FTA_REJECTS)).await;
    assert_eq!(code, 202, "{i}");
    let bad = inbound_from(5, BUYER).replace(">1050.00</cbc:TaxInclusiveAmount>", ">1051.00</cbc:TaxInclusiveAmount>");
    let (code, r) = simulate_inbound(&env, &key, &bad).await;
    assert_eq!((code, r["state"].as_str()), (202, Some("rejected")), "{r}");
    let (iid, rid) = (i["id"].as_str().unwrap().to_string(), r["id"].as_str().unwrap().to_string());
    env.until("inbound final", async || {
        let (x, y) = (env.doc(&key, &iid).await, env.doc(&key, &rid).await);
        x["fta_state"] == "rejected"
            && y["fta_state"] == "accepted"
            && y["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["detail"].as_str().is_some_and(|t| t.starts_with("MLS RE")))
    })
    .await;
    let tdd = env.http.get(format!("{}/v1/documents/{rid}/tdd", env.api)).bearer_auth(&key).send().await.unwrap();
    assert!(tdd.text().await.unwrap().contains(">F<"), "type F for a document that failed validation");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// As in production the client hears of the delay while the document waits for its next attempt, only sooner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_test_trigger_delays_a_document_until_its_second_attempt() {
    let (env, hits, _) = need_db!(trapped("sb_delay").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let id = submit_ok(&env, &key, &invoice_to(1, ANSWERS_LATE)).await;
    for _ in 0..200 {
        jobs::run_due(&env.st).await.unwrap();
        if events(&env, &key, &id).await.iter().any(|e| e == "delayed") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let d = env.doc(&key, &id).await;
    assert_eq!(d["state"], "validated", "{d}");
    let reason = d["delay"]["reason"].as_str().unwrap();
    assert!(reason.contains("access point SANDBOX does not answer"), "{reason}");
    let next = d["delay"]["next_attempt_at"].as_str().unwrap();
    assert!(next > d["delay"]["since"].as_str().unwrap(), "{d}");
    env.until("delivered", async || env.doc(&key, &id).await["state"] == "delivered").await;
    let ev: Vec<String> = events(&env, &key, &id).await.into_iter().filter(|e| !e.starts_with("fta_")).collect();
    assert_eq!(ev, ["received", "validated", "delayed", "sent", "delivered"].map(String::from));
    assert!(env.doc(&key, &id).await["delay"].is_null(), "it is over");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// As in production the client reads that a retry helps, and has the document sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_test_trigger_refuses_a_document_until_its_client_sends_it_again() {
    let (env, hits, _) = need_db!(trapped("sb_retry").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let id = submit_ok(&env, &key, &invoice_to(1, REFUSED_AT_FIRST)).await;
    env.until("failed", async || env.doc(&key, &id).await["state"] == "failed").await;
    let failure = &env.doc(&key, &id).await["failure"];
    assert_eq!(
        (&failure["code"], &failure["repair"]),
        (&json!("refused_by_access_point"), &json!("retry")),
        "{failure}"
    );
    assert_eq!(failure["reasons"][0]["code"], "EBMS:0004", "{failure}");
    let retry = async || env.call(&key, reqwest::Method::POST, &format!("/v1/documents/{id}/retry"), None).await;
    let (code, d) = retry().await;
    assert_eq!((code, &d["state"], &d["failure"]), (202, &json!("validated"), &Value::Null), "{d}");
    env.until("delivered", async || env.doc(&key, &id).await["state"] == "delivered").await;
    assert_eq!(retry().await.0, 409);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_of_the_sandbox_reaches_the_network_even_when_routed_to_the_real_senders() {
    let (env, hits, url) = need_db!(trapped("sb_misroute").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (client, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let id = submit_ok(&env, &key, &invoice(1)).await;
    let (_, inbound) = simulate_inbound(&env, &key, &inbound_from(2, BUYER)).await;
    let inbound = inbound["id"].as_str().unwrap().to_string();
    // Stop the sandbox's own jobs; then queue jobs whose lane is no sandbox account, so the worker routes them to
    // the real transport, corner-5 sender, MLS sender and clients of the SML and the Peppol Directory (as a routing mistake
    // would).
    sqlx::query("UPDATE jobs SET done_at = now() WHERE done_at IS NULL").execute(&env.st.db).await.unwrap();
    let (participant,): (Uuid,) = sqlx::query_as("SELECT id FROM participants WHERE client_id = $1")
        .bind(Uuid::parse_str(&client).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    sqlx::query("UPDATE participants SET status = 'pending' WHERE id = $1")
        .bind(participant)
        .execute(&env.st.db)
        .await
        .unwrap();
    for (kind, r) in [("send", &id), ("report", &id), ("mls", &inbound), ("report", &inbound)] {
        sqlx::query("INSERT INTO jobs (kind, ref_id, max_attempts, client_id) VALUES ($1, $2, 1, '00000000-0000-0000-0000-000000000000')")
            .bind(kind)
            .bind(Uuid::parse_str(r).unwrap())
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO jobs (kind, ref_id, max_attempts, client_id) SELECT kind, $1, 1, '00000000-0000-0000-0000-000000000000' FROM unnest(ARRAY['smp_register', 'directory']) kind")
        .bind(participant)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let errors: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, last_error FROM jobs WHERE client_id = '00000000-0000-0000-0000-000000000000' ORDER BY id",
    )
    .fetch_all(&env.st.db)
    .await
    .unwrap();
    assert_eq!(errors.len(), 6);
    for (kind, e) in &errors {
        assert!(e.as_deref().is_some_and(|e| e.contains(REFUSED)), "{kind}: {e:?}");
    }
    let (status,): (String,) = sqlx::query_as("SELECT status FROM participants WHERE id = $1")
        .bind(participant)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(status, "failed", "never registered");

    // Each layer on its own. The transport: a sandbox document, outside any sandbox scope.
    let ep = transport::Endpoint {
        url: format!("{url}/as4"),
        cert: peppol::cert::Cert::from_pem(&self_signed("POP000999").0).unwrap(),
        partner: None,
    };
    let (s, r) = (Id::participant(SELLER), Id::participant(BUYER));
    let doctype = Id::new("peppol-doctype-wildcard", "x");
    let process = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let post =
        |doc: Uuid| transport::post(&env.st, (doc, "document"), &ep, &s, &r, &doctype, &process, b"<x/>".to_vec());
    let e = post(Uuid::parse_str(&id).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains(REFUSED), "{e}");
    // Inside a sandbox account's work: the transport refuses any document, the lookup and the SML DNS too.
    let other = Uuid::new_v4();
    assert!(net::sandboxed(post(other)).await.unwrap_err().to_string().contains(REFUSED));
    let looked = net::sandboxed(transport::lookup(&env.st, &r, &doctype, &process)).await;
    assert!(looked.unwrap_err().to_string().contains(REFUSED));
    assert!(net::sandboxed(transport::smp_of(&env.st, &r)).await.is_err());
    // A cached SMP answer is no way round it.
    sqlx::query("INSERT INTO shared_cache (key, value, refresh_after, expires_at) VALUES ($1, $2, now() + interval '1 hour', now() + interval '1 hour')")
        .bind(format!("smpgroup:{}", BUYER.to_lowercase()))
        .bind(serde_json::to_vec(&json!([url, []])).unwrap())
        .execute(&env.st.db)
        .await
        .unwrap();
    let cached = net::sandboxed(transport::registrations(&env.st, &r)).await;
    assert!(cached.unwrap_err().to_string().contains(REFUSED));
    // The SML client inside the scope; outside it, the guard of the SML job and commands for a sandbox participant.
    let sml = net::sandboxed(fiscenvo_asp::sml::manage(&env.st, true, &Id::participant(BUYER))).await;
    assert!(sml.unwrap_err().1.contains(REFUSED));
    let directory = net::sandboxed(fiscenvo_asp::directory::tell(&env.st, &Id::participant(BUYER), true)).await;
    assert_eq!(directory, Err((false, REFUSED.into())));
    let guarded = fiscenvo_asp::sandbox::sml_guard(&env.st, &env.st.db, participant, true).await;
    assert!(guarded.unwrap_err().1.contains(REFUSED));
    assert!(
        fiscenvo_asp::sandbox::sml_guard(&env.st, &env.st.db, Uuid::new_v4(), true).await.is_err(),
        "no such participant"
    );
    // The Peppol HTTP client.
    assert!(net::sandboxed(async { env.st.http.client().map(|_| ()) }).await.unwrap_err().contains("sandbox"));
    assert!(env.st.http.client().is_ok());
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no connection from any of it");

    // The canary is real: a production account's invoice does reach it.
    let (prod, prod_key) = env.client("Real company", ALL).await;
    env.registered(prod, "0235:1000000003").await;
    let xml = invoice_to(3, "0235:1000000002").replace(">1001234567</cbc:EndpointID>", ">1000000003</cbc:EndpointID>");
    let pid = submit_ok(&env, &prod_key, &xml).await;
    env.until("a production send attempt", async || hits.load(Ordering::SeqCst) > 0).await;
    assert_eq!(env.doc(&prod_key, &pid).await["state"], "validated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandbox_participants_are_never_published_and_block_no_real_company() {
    let env = need_db!(setup_with("sb_publish", |c| c.smp_public_url = Some("https://smp.example".into())).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    // Another sandbox account may claim the same TIN; the real company still can, and is verified.
    let (_, other) = env.sandbox_client(&pkey, "Falcon Trading (test 2)").await;
    let (real, real_key) = env.client("Falcon Trading", ALL).await;
    let (code, p) =
        env.call(&real_key, M::POST, "/v1/participants", Some(json!({"identifier": SELLER, "name": "x"}))).await;
    assert_eq!((code, p["status"].as_str()), (201, Some("unverified")), "{p}");
    // The SMP does not serve a TIN only sandbox accounts hold.
    let smp = fiscenvo_asp::ap::smp_router(env.st.clone());
    let get = |path: String| {
        let smp = smp.clone();
        async move {
            use tower::ServiceExt;
            let req = axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap();
            smp.oneshot(req).await.unwrap().status().as_u16()
        }
    };
    let path = format!("/iso6523-actorid-upis%3A%3A{}", SELLER.replace(':', "%3A"));
    assert_eq!(get(path.clone()).await, 404);
    fiscenvo_asp::cli::verify_participant(
        &env.st,
        Uuid::parse_str(p["id"].as_str().unwrap()).unwrap(),
        &Default::default(),
    )
    .await
    .unwrap();
    env.run_jobs().await;
    assert_eq!(get(path).await, 200, "the real company is published");
    // A sandbox invoice number never blocks the real company's, and sandbox numbers are unique per account.
    let n = invoice(7);
    submit_ok(&env, &key, &n).await;
    let (code, dup) = env.submit(&key, &invoice(7), None).await;
    assert_eq!(code, 409, "same number, another UUID: {dup}");
    assert!(dup["message"].as_str().unwrap().contains("already submitted"), "{dup}");
    submit_ok(&env, &other, &n).await;
    submit_ok(&env, &real_key, &n).await;
    assert_eq!(env.count(&format!("SELECT count(*) FROM documents WHERE client_id = '{real}'")).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_daily_quota_refuses_and_tells_the_partner_once() {
    let env = need_db!(setup_with("sb_quota", |c| c.cluster.sandbox_daily_documents = 2).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, hook) = env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    let secret = hook["secret"].as_str().unwrap().to_string();
    let (client, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    submit_ok(&env, &key, &invoice(1)).await;
    let (code, _) = simulate_inbound(&env, &key, &inbound_from(2, BUYER)).await;
    assert_eq!(code, 202);
    for n in 3..6 {
        let (code, e) = env.submit(&key, &invoice(n), None).await;
        assert_eq!((code, e["error"].as_str()), (429, Some("quota_exceeded")), "{e}");
    }
    assert_eq!(simulate_inbound(&env, &key, &inbound_from(6, BUYER)).await.0, 429);
    env.until("quota.reached", async || !hooks_of(&env, "quota.reached", &secret).is_empty()).await;
    let reached = hooks_of(&env, "quota.reached", &secret);
    assert_eq!(reached.len(), 1, "once a day: {reached:?}");
    assert!(reached[0].0 && reached[0].1["data"]["client_id"] == client.as_str());
    // Production accounts have no such quota.
    let ((_, prod), _) = env.seller_and_buyer().await;
    for n in 10..13 {
        submit_ok(&env, &prod, &invoice(n)).await;
    }
}

async fn simulate_inbound_keyed(env: &Env, key: &str, xml: &str, idem: &str) -> (u16, Value) {
    let res = env
        .http
        .post(format!("{}/v1/sandbox/inbound", env.api))
        .bearer_auth(key)
        .header("Content-Type", "application/xml")
        .header("Idempotency-Key", idem)
        .body(xml.to_string())
        .send()
        .await
        .unwrap();
    let code = res.status().as_u16();
    (code, serde_json::from_str(&res.text().await.unwrap()).unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_of_what_was_stored_is_answered_even_at_the_quota() {
    let env = need_db!(setup_with("sb_quota_retry", |c| c.cluster.sandbox_daily_documents = 2).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let (xml, sub) = (inbound_from(1, BUYER), invoice(2));
    let (code, first) = simulate_inbound_keyed(&env, &key, &xml, "in-1").await;
    assert_eq!(code, 202, "{first}");
    let (code, d) = env.submit(&key, &sub, Some("out-1")).await;
    assert_eq!(code, 202, "{d}");
    // The quota is used up; the answers were lost and the client retries with the same keys: it gets what was
    // stored, not 429.
    let (code, again) = simulate_inbound_keyed(&env, &key, &xml, "in-1").await;
    assert_eq!((code, &again["id"]), (200, &first["id"]), "{again}");
    let (code, again) = env.submit(&key, &sub, Some("out-1")).await;
    assert_eq!((code, &again["id"]), (200, &d["id"]), "{again}");
    assert_eq!(simulate_inbound_keyed(&env, &key, &inbound_from(3, BUYER), "in-2").await.0, 429);
    let (code, v) = simulate_inbound_keyed(&env, &key, &inbound_from(3, BUYER), "in-1").await;
    assert_eq!(code, 409, "the key of another document: {v}");
    assert_eq!(simulate_inbound_keyed(&env, &key, &xml, &"k".repeat(201)).await.0, 400);
    let (code, v) = env.pcall(&key, M::POST, "/v1/sandbox/inbound", json!({})).await;
    assert_eq!((code, v.to_string().contains("as application/xml")), (415, true), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_simulated_inbound_document_without_addresses_is_refused() {
    let env = need_db!(setup("sb_no_address").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let xml: String = inbound_from(1, BUYER).lines().filter(|l| !l.contains("cbc:EndpointID")).collect();
    let (code, v) = simulate_inbound(&env, &key, &xml).await;
    assert_eq!((code, v["error"].as_str()), (422, Some("invalid_document")), "{v}");
    assert!(v.to_string().contains("no sender or receiver endpoint"), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_quota_and_sandbox_numbers_hold_under_concurrent_requests() {
    let env = need_db!(setup_with("sb_quota_race", |c| c.cluster.sandbox_daily_documents = 3).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    let (client, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    // One number submitted several times at once (each under a new UUID): stored once.
    let same: Vec<String> = (0..6).map(|_| invoice(7)).collect();
    let codes: Vec<u16> = futures_util::future::join_all(same.iter().map(|x| env.submit(&key, x, None)))
        .await
        .iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(codes.iter().filter(|c| **c == 202).count(), 1, "{codes:?}");
    assert!(codes.iter().all(|c| [202, 409].contains(c)), "{codes:?}");
    // Many documents at once with room for two more: two are stored, the rest refused.
    let many: Vec<String> = (10..22).map(invoice).collect();
    let answers = futures_util::future::join_all(many.iter().map(|x| env.submit(&key, x, None))).await;
    let stored = env.count(&format!("SELECT count(*) FROM documents WHERE client_id = '{client}'")).await;
    assert_eq!(stored, 3, "{:?}", answers.iter().map(|r| r.0).collect::<Vec<_>>());
    assert!(answers.iter().all(|(c, _)| [202, 429].contains(c)));
    // Refusals at the same moment tell the partner once.
    let more: Vec<String> = (30..42).map(invoice).collect();
    futures_util::future::join_all(more.iter().map(|x| env.submit(&key, x, None))).await;
    let told = format!("SELECT count(*) FROM audit_log WHERE client_id = '{client}' AND action = 'quota.reached'");
    assert_eq!(env.count(&told).await, 1);
    assert_eq!(env.count("SELECT count(*) FROM webhook_events WHERE event = 'quota.reached'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sandbox_retries_with_one_idempotency_key_return_200_even_at_quota() {
    let env = need_db!(setup_with("sb_idem_race", |c| c.cluster.sandbox_daily_documents = 2).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    env.pcall(&pkey, M::PUT, "/v1/partner/webhook", json!({ "url": env.hook_url })).await;
    let (client, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let cid = Uuid::parse_str(&client).unwrap();
    // Use 1 of 2 daily quota slots: 1 slot left.
    submit_ok(&env, &key, &invoice(1)).await;
    // Hold the client's row so four concurrent retries with one Idempotency-Key all pass the pre-tx checks and
    // meet inside the transaction at the last quota slot.
    let mut blocker = env.st.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR UPDATE").bind(cid).execute(&mut *blocker).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *blocker).await.unwrap();
    let body = invoice(2);
    let calls = (0..4).map(|_| env.submit(&key, &body, Some("race-last-slot")));
    let release = async {
        env.until("four requests waiting on the client row", async || {
            let waiting: i64 = sqlx::query_scalar(
                "WITH RECURSIVE w(pid) AS (SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))
                   UNION SELECT a.pid FROM pg_stat_activity a JOIN w ON w.pid = ANY(pg_blocking_pids(a.pid)))
                 SELECT count(*) FROM w",
            )
            .bind(pid)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
            waiting >= 4
        })
        .await;
        blocker.commit().await.unwrap();
    };
    let (answers, ()) = tokio::join!(futures_util::future::join_all(calls), release);
    let mut codes: Vec<u16> = answers.iter().map(|(c, _)| *c).collect();
    codes.sort();
    assert_eq!(codes, [200, 200, 200, 202], "concurrent retries at the last quota slot: {answers:?}");
    let ids: std::collections::HashSet<&str> = answers.iter().filter_map(|(_, v)| v["id"].as_str()).collect();
    assert_eq!(ids.len(), 1, "all retries return the same document: {answers:?}");
    assert_eq!(
        env.count("SELECT count(*) FROM webhook_events WHERE event = 'quota.reached'").await,
        0,
        "idempotent retries must not emit quota.reached"
    );

    // Same race well below the quota: check_number_in must not turn concurrent retries into 409.
    let env2 = need_db!(setup_with("sb_idem_race_num", |c| c.cluster.sandbox_daily_documents = 10).await);
    let (_, pkey2) = env2.partner("Desert ERP", false).await;
    let (client2, key2) = env2.sandbox_client(&pkey2, "Falcon Trading (test)").await;
    let cid2 = Uuid::parse_str(&client2).unwrap();
    let mut blocker2 = env2.st.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM clients WHERE id = $1 FOR UPDATE").bind(cid2).execute(&mut *blocker2).await.unwrap();
    let pid2: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *blocker2).await.unwrap();
    let body2 = invoice(3);
    let calls2 = (0..4).map(|_| env2.submit(&key2, &body2, Some("race-below-quota")));
    let release2 = async {
        env2.until("four requests waiting on the client row", async || {
            let waiting: i64 = sqlx::query_scalar(
                "WITH RECURSIVE w(pid) AS (SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))
                   UNION SELECT a.pid FROM pg_stat_activity a JOIN w ON w.pid = ANY(pg_blocking_pids(a.pid)))
                 SELECT count(*) FROM w",
            )
            .bind(pid2)
            .fetch_one(&env2.st.db)
            .await
            .unwrap();
            waiting >= 4
        })
        .await;
        blocker2.commit().await.unwrap();
    };
    let (answers2, ()) = tokio::join!(futures_util::future::join_all(calls2), release2);
    let mut codes2: Vec<u16> = answers2.iter().map(|(c, _)| *c).collect();
    codes2.sort();
    assert_eq!(codes2, [200, 200, 200, 202], "concurrent retries below quota: {answers2:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_after_its_document_was_cleaned_up_stores_it_again() {
    let env = need_db!(setup("sb_cleanup_retry").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let xml = inbound_from(1, BUYER);
    let (code, first) = simulate_inbound_keyed(&env, &key, &xml, "in-1").await;
    assert_eq!(code, 202, "{first}");
    // Its retention ends before its duplicate marker's would (a refused document is kept a month only).
    sqlx::query("UPDATE documents SET retain_until = now() - interval '1 day' WHERE id = $1::uuid")
        .bind(first["id"].as_str().unwrap())
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(op(&env, "sandbox-cleanup", &[]).await, "1 sandbox documents removed");
    assert_eq!(env.count("SELECT count(*) FROM as4_received").await, 0, "its duplicate marker went with it");
    let (code, again) = simulate_inbound_keyed(&env, &key, &xml, "in-1").await;
    assert_eq!(code, 202, "stored again, not a server error: {again}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandbox_documents_stay_out_of_the_production_counters() {
    let env = need_db!(setup_with("sb_metrics", |c| c.cluster.transmission_deadline_days = 14).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let m = &env.st.metrics;
    let counters = || {
        [&m.submitted, &m.rejected, &m.received, &m.late_transmissions]
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    };
    let issued = (time::OffsetDateTime::now_utc() - time::Duration::days(42)).date();
    let late = |n: u32| {
        invoice(n)
            .replace("<cbc:IssueDate>2026-12-15</cbc:IssueDate>", &format!("<cbc:IssueDate>{issued}</cbc:IssueDate>"))
    };
    submit_ok(&env, &key, &late(1)).await;
    assert_eq!(env.submit(&key, "<Invoice/>", None).await.0, 422);
    assert_eq!(simulate_inbound(&env, &key, &inbound_from(2, BUYER)).await.0, 202);
    assert_eq!(counters(), [0; 4], "a test document is no production document");
    let ((_, prod), _) = env.seller_and_buyer().await;
    submit_ok(&env, &prod, &late(3)).await;
    assert_eq!(counters(), [1, 0, 0, 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cleanup_removes_expired_sandbox_data_and_nothing_else() {
    let env = need_db!(setup("sb_cleanup").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let ((_, prod), _) = env.seller_and_buyer().await;
    let old = submit_ok(&env, &key, &invoice(1)).await;
    let (_, inbound) = simulate_inbound(&env, &key, &inbound_from(2, BUYER)).await;
    let fresh = submit_ok(&env, &key, &invoice(3)).await;
    let live = submit_ok(&env, &prod, &invoice(4)).await;
    env.until("reported", async || env.doc(&key, &old).await["fta_state"] == "accepted").await;
    // Sandbox documents are kept SANDBOX_RETENTION_DAYS, not years.
    let (days,): (f64,) = sqlx::query_as(
        "SELECT (extract(epoch FROM retain_until - created_at) / 86400)::float8 FROM documents WHERE id = $1::uuid",
    )
    .bind(&fresh)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert!((days - 30.0).abs() < 0.01, "{days}");
    // Two sandbox documents and the production one are past their date; only the sandbox ones go.
    for d in [&old, inbound["id"].as_str().unwrap(), &live] {
        sqlx::query("UPDATE documents SET retain_until = now() - interval '1 day' WHERE id = $1::uuid")
            .bind(d)
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    let production = env.count("SELECT count(*) FROM documents WHERE NOT sandbox").await;
    assert_eq!(op(&env, "sandbox-cleanup", &[]).await, "2 sandbox documents removed");
    assert_eq!(env.get(&key, &format!("/v1/documents/{old}")).await.0, 404);
    assert_eq!(env.get(&key, &format!("/v1/documents/{fresh}")).await.0, 200);
    assert_eq!(env.get(&prod, &format!("/v1/documents/{live}")).await.0, 200, "a tax record stays");
    assert_eq!(env.count(&format!("SELECT count(*) FROM document_events WHERE document_id = '{old}'")).await, 0);
    // The leader runs it as a periodic task.
    sqlx::query("UPDATE documents SET retain_until = now() - interval '1 day' WHERE id = $1::uuid")
        .bind(&fresh)
        .execute(&env.st.db)
        .await
        .unwrap();
    let task = fiscenvo_asp::periodic::TASKS.iter().find(|t| t.name == "sandbox_cleanup").unwrap();
    let token = fiscenvo_asp::leader::acquire(
        &env.st.db,
        fiscenvo_asp::periodic::LEASE,
        &env.st.instance,
        std::time::Duration::from_secs(30),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(fiscenvo_asp::periodic::run_task(&env.st, task, token, fiscenvo_asp::now_secs()).await.unwrap());
    assert_eq!(env.get(&key, &format!("/v1/documents/{fresh}")).await.0, 404);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE sandbox").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE NOT sandbox").await, production);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandbox_and_production_keys_never_cross() {
    let env = need_db!(setup_with("sb_keys", |c| c.cluster.sandbox_rate_limit_per_minute = 5).await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (client, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let ((_, prod), _) = env.seller_and_buyer().await;
    // A key's kind is part of it: edited to the other kind, it is no key.
    assert_eq!(env.get(&key.replacen("fasp_test_", "fasp_", 1), "/v1/me").await.0, 401);
    assert_eq!(env.get(&prod.replacen("fasp_", "fasp_test_", 1), "/v1/me").await.0, 401);
    // Only a sandbox account simulates inbound documents.
    let (code, e) = simulate_inbound(&env, &prod, &inbound_from(1, BUYER)).await;
    assert_eq!(code, 403, "{e}");
    // A sandbox account is never converted, by the API or in the database.
    let (code, e) = env
        .pcall(&pkey, M::PATCH, &format!("/v1/partner/clients/{client}"), json!({ "name": "x", "sandbox": false }))
        .await;
    assert_eq!(code, 422, "{e}");
    let converted =
        sqlx::query("UPDATE clients SET sandbox = false WHERE id = $1::uuid").bind(&client).execute(&env.st.db).await;
    assert!(converted.unwrap_err().to_string().contains("never change"));
    // Its own rate limit (SANDBOX_RATE_LIMIT_PER_MINUTE), apart from production keys'.
    let mut limited = false;
    for _ in 0..10 {
        limited |= env.get(&key, "/v1/me").await.0 == 429;
    }
    assert!(limited);
    for _ in 0..10 {
        assert_eq!(env.get(&prod, "/v1/me").await.0, 200);
    }
}

/// A sandbox account's participant (or an unverified claim) with a real company's TIN never stands in for it: the
/// country in the real company's Peppol Reporting record is its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_participant_never_stands_in_for_the_real_company() {
    let env = need_db!(setup("sb_country").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (sandbox, _) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let (squatter, _) = env.client("Squatter", ALL).await;
    for (client, status) in [(Uuid::parse_str(&sandbox).unwrap(), "sandbox"), (squatter, "unverified")] {
        sqlx::query("UPDATE participants SET country = 'SA' WHERE client_id = $1 AND status = $2")
            .bind(client)
            .bind(status)
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO participants (id, client_id, scheme, value, name, country, status) VALUES ($1, $2, '0235', $3, 'x', 'SA', 'unverified')")
        .bind(Uuid::new_v4())
        .bind(squatter)
        .bind(SELLER)
        .execute(&env.st.db)
        .await
        .unwrap();
    let ((_, key), _) = env.seller_and_buyer().await;
    let id = submit_ok(&env, &key, &invoice(1)).await;
    env.until("sent", async || env.doc(&key, &id).await["state"] == "sent").await;
    let (c1,): (Option<String>,) =
        sqlx::query_as("SELECT c1_country FROM transmissions WHERE direction = 'tx' AND end_user = $1 AND doctype LIKE '%::Invoice##%'")
            .bind(SELLER)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(c1.as_deref(), Some("AE"));
    let (c1,): (Option<String>,) =
        sqlx::query_as("SELECT c1_country FROM transmissions WHERE direction = 'rx' AND doctype LIKE '%::Invoice##%'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(c1.as_deref(), Some("AE"), "the envelope's COUNTRY_C1 too");
}

/// A JSON document from a sandbox account takes the sandbox path, as UBL does: validated, sent to the simulated
/// receiver, delivered by its MLS, reported to the simulated corner 5 and accepted; nothing reaches the network. A
/// partner key gets none of the JSON calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_json_invoice_goes_the_whole_way_and_nothing_leaves() {
    let (env, hits, _) = need_db!(trapped("sb_json").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon Trading (test)").await;
    let doc: Value = serde_json::from_str(&fixture("../json/standard-invoice.json")).unwrap();
    let post = |key: &str, path: &str, body: String| {
        env.http
            .post(format!("{}{path}", env.api))
            .bearer_auth(key)
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", format!("{:x}", key_for(&body)))
            .body(body)
            .send()
    };
    let res = post(&key, "/v1/validate", doc.to_string()).await.unwrap();
    let v: Value = res.json().await.unwrap();
    assert_eq!((v["valid"].as_bool(), v["totals"]["amount_due"].as_str()), (Some(true), Some("1050.00")), "{v}");
    let res = post(&key, "/v1/documents", doc.to_string()).await.unwrap();
    assert_eq!(res.status(), 202);
    let d: Value = res.json().await.unwrap();
    let id = d["id"].as_str().unwrap().to_string();
    env.until("delivered and accepted", async || {
        let d = env.doc(&key, &id).await;
        d["state"] == "delivered" && d["fta_state"] == "accepted"
    })
    .await;
    let ev = events(&env, &key, &id).await;
    for e in ["received", "validated", "sent", "delivered", "fta_reported", "fta_accepted"] {
        assert!(ev.contains(&e.to_string()), "{e} in {ev:?}");
    }
    // The stored record is the UBL written from the JSON; the document is a sandbox one.
    let xml = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&key).send().await.unwrap();
    let expected = fiscenvo_asp::json_doc::prepare(doc.to_string().as_bytes(), usize::MAX).unwrap().xml;
    assert_eq!(xml.text().await.unwrap(), expected);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE sandbox AND direction = 'outbound'").await, 1);
    // A refused JSON document is refused for the sandbox as for production, with its field.
    let mut bad = doc.clone();
    bad["seller"]["trn"] = json!("123");
    bad["number"] = json!("INV-2026-0002");
    bad["uuid"] = json!(Uuid::new_v4().to_string());
    let res = post(&key, "/v1/documents", bad.to_string()).await.unwrap();
    assert_eq!(res.status(), 422);
    let r: Value = res.json().await.unwrap();
    assert_eq!(r["errors"][0]["path"], "seller.trn", "{r}");
    // The partner key reaches no JSON call.
    for path in ["/v1/documents", "/v1/validate"] {
        assert_eq!(post(&pkey, path, doc.to_string()).await.unwrap().status(), 401, "{path}");
    }
    assert_eq!(env.get(&pkey, "/v1/schemas/document").await.0, 401);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "connections to the Peppol side");
    assert_eq!(env.count("SELECT count(*) FROM transmissions").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE NOT sandbox").await, 0);
}

/// An Idempotency-Key per body (a repeat of the same body is the same request).
fn key_for(body: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut h);
    h.finish()
}
