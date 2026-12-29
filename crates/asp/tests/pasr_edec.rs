//! UAE PASR (2025.06.10), UAE Peppol DCTCE EIA 1.0.0 / SA 1.0.5, and OpenPeppol eDEC (2026-07-02)
//! compliance tests:
//! * TDD SBDH `MLS_TYPE=ALWAYS_SEND`
//! * Dynamic `TDT-011` (`D`, `IP`, `INP`) and all three predefined endpoints (`9900000097`, `9900000098`, `9900000099`)
//! * C3 inbound international (non-`0235:*`) sender skips TDD reporting
//! * Strict `MLS_TO` SPIS + C2 certificate SPID correlation validation and SMP fallback
//! * TDD Withdraw (`TDT-006 = "W"`) on C3 negative MLS (both before and after C5 submission)
//! * TDD Resubmit (`TDT-006 = "R"`) via operator `document-retry` after C5 negative MLS
//! * Peppol Reporting (TSR includes MLS with C2 `ReceiverCountry = AE`; EUSR excludes MLS)
//! * Inbound `asp_mls_overdue` SLA monitoring

mod common;

use std::time::Duration;

use common::*;
use fiscenvo_asp::fake_peer::FakePeer;
use peppol::cert::Credentials;
use peppol::mls::Code;
use peppol::sbdh::{self, Id};
use peppol::testpki::self_signed;
use reqwest::Method as M;
use serde_json::json;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tdd_always_sends_mls_type_and_sets_dynamic_scope_for_d_ip_and_all_predefined_inp_endpoints() {
    // Add a foreign Peppol buyer (0088:7300010000001) routed to a local FakePeer to test IP scope.
    let (foreign_cert, foreign_key) = self_signed("PDE000444");
    let foreign_peer = FakePeer::new(Credentials::from_pem(&foreign_cert, &foreign_key).unwrap(), None);
    let (fl, furl) = bind().await;
    serve(fl, foreign_peer.clone().router());
    let foreign_url = format!("{furl}/as4");

    let env = need_db!(
        setup_with("pasr_tdd_scope", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir["0088:7300010000001"] = json!({ "url": foreign_url, "cert_pem": foreign_cert });
            let p = format!("{path}.pasr-scope.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;

    // 1. Domestic UAE Peppol -> TDT-011 = D
    let (code, dom) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{dom}");
    let dom_id = dom["id"].as_str().unwrap().to_string();

    // 2. Cross-border Peppol (non-0235 receiver) -> TDT-011 = IP
    let ip_xml = invoice_to(2, "0088:7300010000001");
    let (code, ip) = env.submit(&ka, &ip_xml, None).await;
    assert_eq!(code, 202, "{ip}");
    let ip_id = ip["id"].as_str().unwrap().to_string();

    // 3. All three official predefined / substitute endpoints -> report_only, TDT-011 = INP, no C2->C3 send job
    let mut inp_ids = vec![];
    for (n, endpoint) in [(3, "0235:9900000097"), (4, "0235:9900000098"), (5, "0235:9900000099")] {
        let (code, d) = env.submit(&ka, &invoice_to(n, endpoint), None).await;
        assert_eq!(code, 202, "{endpoint}: {d}");
        inp_ids.push((endpoint, d["id"].as_str().unwrap().to_string()));
    }

    env.until("all outbound TDDs accepted by corner 5", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND fta_state = 'accepted'").await == 5
    })
    .await;

    // No send jobs were created for any of the three predefined endpoints.
    for (endpoint, id) in &inp_ids {
        assert_eq!(
            env.count(&format!("SELECT count(*) FROM jobs WHERE kind = 'send' AND ref_id = '{id}'")).await,
            0,
            "{endpoint} must be report-only"
        );
        let v = env.doc(&ka, id).await;
        assert_eq!(
            (v["state"].as_str(), v["status"].as_str()),
            (Some("validated"), Some("delivered")),
            "{endpoint}: {v}"
        );
    }

    // Inspect every TDD received by C5: MUST carry MLS_TYPE=ALWAYS_SEND in SBDH and the expected TDT-011 scope.
    let sbd_by_instance: std::collections::HashMap<String, (sbdh::Header, String)> = env
        .c5
        .received
        .lock()
        .unwrap()
        .iter()
        .filter_map(|raw| sbdh::parse(raw).ok())
        .filter(|(h, _)| h.document_type.value.contains("TaxData"))
        .map(|(h, payload)| (h.instance_id.clone(), (h, payload)))
        .collect();

    assert!(sbd_by_instance.len() >= 5, "expected at least 5 TDDs at C5, got {}", sbd_by_instance.len());
    for (h, _) in sbd_by_instance.values() {
        assert_eq!(
            h.mls_type.as_deref(),
            Some("ALWAYS_SEND"),
            "every TDD SBDH must include MLS_TYPE=ALWAYS_SEND (SA 1.0.5 §3.2/§4.2/§5.2/§7.2/§15.5)"
        );
        assert_eq!(
            h.type_version, "1.0",
            "every TaxData TDD SBDH must emit TypeVersion=1.0 (SA 1.0.5 §15.5, eDEC v9.8)"
        );
    }

    let check_scope = |tdd_id: &str, expected: &str| {
        let (_, payload) = sbd_by_instance.get(tdd_id).expect("TDD delivered to C5");
        assert!(
            payload.contains(&format!("<pxs:DocumentScope>{expected}</pxs:DocumentScope>")),
            "expected scope {expected}, got: {payload}"
        );
    };

    let tdd_id_of = |doc_id: String| {
        let db = env.st.db.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
                .bind(doc_id)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };

    check_scope(&tdd_id_of(dom_id).await, "D");
    check_scope(&tdd_id_of(ip_id).await, "IP");
    for (_, id) in inp_ids {
        check_scope(&tdd_id_of(id).await, "INP");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c3_inbound_international_sender_skips_tdd_while_uae_sender_reports_tdd() {
    let env = need_db!(setup("pasr_c3_intl").await);
    let (b, kb) = env.client("Oasis Retail", ALL).await;
    env.registered(b, BUYER).await;
    let peer = env.c5.creds.clone();

    // 1. Foreign (non-0235) sender -> must NOT report TDD to C5 (EIA 1.0.0 §5.4, SA 1.0.5 §8).
    let foreign_sender = "0088:7300010000001";
    let foreign_xml = invoice(1).replace(
        "<cbc:EndpointID schemeID=\"0235\">1001234567</cbc:EndpointID>",
        "<cbc:EndpointID schemeID=\"0088\">7300010000001</cbc:EndpointID>",
    );
    let mut h_foreign = invoice_header(foreign_sender, BUYER, &Uuid::new_v4().to_string());
    h_foreign.country_c1 = Some("DE".into());
    let (_, body) = env.as4_send(&peer, &h_foreign, &foreign_xml, &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");

    // 2. Domestic UAE (0235) sender -> MUST report TDD to C5.
    let h_dom = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (_, body) = env.as4_send(&peer, &h_dom, &invoice(2), &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");

    let (_, inbox) = env.get(&kb, "/v1/documents?direction=inbound").await;
    let items = inbox["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{inbox}");
    let foreign_doc = items.iter().find(|d| d["sender"] == foreign_sender).unwrap();
    let dom_doc = items.iter().find(|d| d["sender"] == SELLER).unwrap();
    let foreign_id = foreign_doc["id"].as_str().unwrap();
    let dom_id = dom_doc["id"].as_str().unwrap();

    assert_eq!(foreign_doc["fta_state"], "not_required", "foreign inbound must skip TDD reporting: {foreign_doc}");
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{foreign_id}'")).await,
        0
    );

    env.until("domestic inbound TDD accepted by C5", async || env.doc(&kb, dom_id).await["fta_state"] == "accepted")
        .await;

    let tdds: Vec<String> = env.c5.received.lock().unwrap().iter().filter(|s| s.contains("TaxData")).cloned().collect();
    assert_eq!(tdds.len(), 1, "only domestic inbound should produce a TDD: {tdds:?}");
    assert!(tdds[0].contains("<pxs:ReporterRole>02</pxs:ReporterRole>"));
    assert!(tdds[0].contains("<pxs:DocumentScope>D</pxs:DocumentScope>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mls_to_rejects_uncorrelated_spid_and_falls_back_on_unregistered_sub_spis() {
    let (rogue_cert, rogue_key) = self_signed("POP000222");
    let rogue_peer = FakePeer::new(Credentials::from_pem(&rogue_cert, &rogue_key).unwrap(), None);
    let (rl, rurl) = bind().await;
    serve(rl, rogue_peer.clone().router());
    let rogue_url = format!("{rurl}/as4");
    let now = fiscenvo_asp::now_secs() as i64;
    let ca = peppol::testpki::TestCa::new("Test Peppol AP CA");
    let (expired, _) = ca.issue_with("POP000773", 32, None, Some((now - 2 * 86_400, now - 86_400)));

    let env = need_db!(
        setup_with("pasr_mls_to", |cfg| {
            cfg.fta_reporting = false;
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir["0242:000222"] = json!({ "url": rogue_url, "cert_pem": rogue_cert });
            dir["0242:000773-MLS.old"] = json!({ "url": "http://127.0.0.1:9/as4", "cert_pem": expired });
            let p = format!("{path}.mls-to.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let (b, kb) = env.client("Oasis Retail", ALL).await;
    env.registered(b, BUYER).await;

    // 1. Rogue C2 (POP000222) tries to redirect MLS to another SP (0242:000773).
    //    C3 MUST ignore the uncorrelated MLS_TO and send MLS to 0242:000222 instead.
    let mut h_spoof = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    h_spoof.mls_to = Some(Id::participant("0242:000773"));
    let (_, body) = env.as4_send(&rogue_peer.creds, &h_spoof, &invoice(1), &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");

    let stored_mls_to: Option<String> =
        sqlx::query_scalar("SELECT mls_to FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_spoof.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(stored_mls_to, None, "uncorrelated MLS_TO must be ignored and not stored");

    let doc1_id: String =
        sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_spoof.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    env.call(&kb, M::POST, &format!("/v1/documents/{doc1_id}/acknowledge"), None).await;
    env.until("MLS sent to rogue C2's own SPID 0242:000222", async || {
        rogue_peer.received.lock().unwrap().iter().any(|s| s.contains("ApplicationResponse"))
    })
    .await;
    assert!(
        !env.c5.received.lock().unwrap().iter().any(|s| s.contains("ApplicationResponse")),
        "rogue C2 must NOT be able to redirect MLS to 0242:000773"
    );

    // 2. Legitimate C2 (POP000773) sends a syntactically valid, correlated sub-SPIS MLS_TO
    //    (0242:000773-MLS.svc01) that is not registered in the directory: C3 stores it, fails SMP
    //    lookup for the sub-SPIS, and falls back to 0242:000773 (SPOG on MLS §5.1 & §5.4).
    let mut h_sub = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    h_sub.mls_to = Some(Id::participant("0242:000773-MLS.svc01"));
    let (_, body) = env.as4_send(&env.c5.creds, &h_sub, &invoice(2), &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");

    let stored_sub: Option<String> =
        sqlx::query_scalar("SELECT mls_to FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_sub.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(stored_sub.as_deref(), Some("0242:000773-MLS.svc01"));

    let doc2_id: String =
        sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_sub.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    env.call(&kb, M::POST, &format!("/v1/documents/{doc2_id}/acknowledge"), None).await;
    env.until("MLS falls back to 0242:000773", async || {
        env.c5.received.lock().unwrap().iter().any(|s| s.contains("ApplicationResponse"))
    })
    .await;
    let mls_sbd = env.c5.received.lock().unwrap().iter().find(|s| s.contains("ApplicationResponse")).unwrap().clone();
    let (h, payload) = sbdh::parse(&mls_sbd).unwrap();
    assert_eq!(h.receiver.value, "0242:000773");
    assert!(payload.contains("<cbc:EndpointID schemeID=\"0242\">000773</cbc:EndpointID>"), "{payload}");

    // The certificate there has expired: an MLS is due within minutes, not when its operator renews it.
    let mut h_old = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    h_old.mls_to = Some(Id::participant("0242:000773-MLS.old"));
    let (_, body) = env.as4_send(&env.c5.creds, &h_old, &invoice(4), &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    let old: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE sbdh_instance_id = $1")
        .bind(&h_old.instance_id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    env.call(&kb, M::POST, &format!("/v1/documents/{old}/acknowledge"), None).await;
    let sent = format!(
        "SELECT count(*) FROM documents WHERE id = '{old}' AND mls_sent_at IS NOT NULL AND mls_target = '0242:000773'"
    );
    env.until("MLS falls back to 0242:000773", async || env.count(&sent).await == 1).await;

    // 3. Neither the sub-SPIS nor the C2's own SPID is registered: a gap that may close, so it is tried again.
    let nowhere = peppol::testpki::self_signed_credentials("POP000444");
    let mut h_gap = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    h_gap.mls_to = Some(Id::participant("0242:000444-MLS.svc01"));
    let (_, body) = env.as4_send(&nowhere, &h_gap, &invoice(3), &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");
    let gap: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE sbdh_instance_id = $1")
        .bind(&h_gap.instance_id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    env.call(&kb, M::POST, &format!("/v1/documents/{gap}/acknowledge"), None).await;
    let waiting = format!(
        "SELECT count(*) FROM jobs WHERE kind = 'mls' AND ref_id = '{gap}' AND done_at IS NULL AND attempts > 0
            AND last_error LIKE 'default MLS destination 0242:000444 unavailable in SMP%'"
    );
    env.until("the confirmation waits for the SMP", async || env.count(&waiting).await == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tdd_withdraw_skips_unsent_tdd_and_withdraws_already_submitted_tdd() {
    let (c3_cert, c3_key) = self_signed("POP000333");
    let c3_creds = Credentials::from_pem(&c3_cert, &c3_key).unwrap();
    let c3_peer = FakePeer::new(c3_creds.clone(), None);
    let (l3, url3) = bind().await;
    serve(l3, c3_peer.clone().router());
    let c3_as4 = format!("{url3}/as4");

    let env = need_db!(
        setup_with("pasr_tdd_withdraw", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir[BUYER] = json!({ "url": c3_as4, "cert_pem": c3_cert });
            let p = format!("{path}.withdraw.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;

    // --- Case A: C3 sends RE BEFORE TDD is ever sent to C5 -> TDD is skipped, fta_state = not_required ---
    let (code, d_a) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d_a}");
    let id_a = d_a["id"].as_str().unwrap().to_string();
    // Hold the report job so only `send` runs first.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'report' AND ref_id = $1::uuid")
        .bind(&id_a)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&ka, &id_a).await["state"], "sent");
    assert_eq!(env.c5.received.lock().unwrap().len(), 0);

    let sbdh_a: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id_a)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (mh, mx) = mls_message("000333", &sbdh_a, Code::Rejected);
    let (st_code, body) = env.as4_send(&c3_creds, &mh, &mx, &new_message_id()).await;
    assert_eq!(st_code, 200, "{body}");

    let v_a = env.doc(&ka, &id_a).await;
    assert_eq!((v_a["state"].as_str(), v_a["fta_state"].as_str()), (Some("failed"), Some("not_required")), "{v_a}");
    // Running due jobs (including the deferred report job) must NOT send any TDD to C5.
    env.run_jobs().await;
    assert_eq!(env.c5.received.lock().unwrap().len(), 0, "no TDD should be sent after pre-TDD C3 RE");

    // --- Case B: C3 sends RE AFTER TDD was already submitted and accepted by C5 -> sends Withdraw TDD (W) ---
    let (code, d_b) = env.submit(&ka, &invoice(2), None).await;
    assert_eq!(code, 202, "{d_b}");
    let id_b = d_b["id"].as_str().unwrap().to_string();
    env.until("sent to C3 and TDD accepted by C5", async || {
        let v = env.doc(&ka, &id_b).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let orig_tdd_id: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id_b)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let sbdh_b: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id_b)
        .fetch_one(&env.st.db)
        .await
        .unwrap();

    // C3 rejects the outbound invoice via MLS RE.
    let (mh, mx) = mls_message("000333", &sbdh_b, Code::Rejected);
    let (st_code, body) = env.as4_send(&c3_creds, &mh, &mx, &new_message_id()).await;
    assert_eq!(st_code, 200, "{body}");

    // C2 sends Withdraw TDD (TDT-006=W) to C5, and C5 confirms it via MLS AP -> fta_state = withdrawn.
    env.until("Withdraw TDD confirmed by C5", async || env.doc(&ka, &id_b).await["fta_state"] == "withdrawn").await;

    let v_b = env.doc(&ka, &id_b).await;
    assert_eq!((v_b["state"].as_str(), v_b["fta_state"].as_str()), (Some("failed"), Some("withdrawn")), "{v_b}");
    let withdraw_id: String = sqlx::query_scalar("SELECT tdd_withdraw_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id_b)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_ne!(withdraw_id, orig_tdd_id, "Withdraw TDD must use a fresh SBDH InstanceIdentifier");

    let c5_msgs = env.c5.received.lock().unwrap().clone();
    assert_eq!(c5_msgs.len(), 2, "C5 should have received initial S TDD and Withdraw W TDD");
    let (wh, wpayload) = sbdh::parse(&c5_msgs[1]).unwrap();
    assert_eq!(wh.instance_id, withdraw_id);
    assert_eq!(wh.type_version, "1.0");
    assert_eq!(wh.mls_type.as_deref(), Some("ALWAYS_SEND"));
    assert!(wpayload.contains("<pxs:DocumentTypeCode>W</pxs:DocumentTypeCode>"), "{wpayload}");
    assert!(wpayload.contains("<pxs:DocumentScope>D</pxs:DocumentScope>"), "{wpayload}");
    assert!(wpayload.contains("<pxs:ReportedDocument>"), "{wpayload}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tdd_resubmit_sends_type_r_with_fresh_instance_id_after_c5_rejection() {
    let env = need_db!(setup("pasr_tdd_resubmit").await);
    let ((_, ka), _) = env.seller_and_buyer().await;

    // Make C5 reject the initial TDD with MLS RE.
    *env.c5.verdict.lock().unwrap() = Some(Code::Rejected);
    let (code, doc) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{doc}");
    let id = doc["id"].as_str().unwrap().to_string();

    env.until("initial TDD rejected by C5", async || env.doc(&ka, &id).await["fta_state"] == "rejected").await;
    let first_tdd_id: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();

    // Now C5 accepts the resubmitted TDD.
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry should queue Resubmit TDD (TDT-006=R)");

    env.until("resubmitted TDD accepted by C5", async || env.doc(&ka, &id).await["fta_state"] == "accepted").await;

    let (second_tdd_id, attempt): (String, i32) =
        sqlx::query_as("SELECT tdd_instance_id, tdd_attempt FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(attempt, 1);
    assert_ne!(second_tdd_id, first_tdd_id, "Resubmit TDD must use a fresh SBDH InstanceIdentifier");

    // Distinct peer_acceptances keys ("tdd" and "tdd-r-1").
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT transmission FROM peer_acceptances WHERE ref_id = $1::uuid AND transmission LIKE 'tdd%' ORDER BY transmission",
    )
    .bind(&id)
    .fetch_all(&env.st.db)
    .await
    .unwrap();
    assert_eq!(keys, vec!["tdd".to_string(), "tdd-r-1".to_string()]);

    let c5_msgs = env.c5.received.lock().unwrap().clone();
    let resubmit_sbd = c5_msgs
        .iter()
        .find(|s| sbdh::parse(s).ok().is_some_and(|(h, _)| h.instance_id == second_tdd_id))
        .expect("Resubmit TDD delivered to C5");
    let (rh, rpayload) = sbdh::parse(resubmit_sbd).unwrap();
    assert_eq!(rh.type_version, "1.0");
    assert_eq!(rh.mls_type.as_deref(), Some("ALWAYS_SEND"));
    assert!(rpayload.contains("<pxs:DocumentTypeCode>R</pxs:DocumentTypeCode>"), "{rpayload}");

    // Corner 5 says once more that it refuses the first one: that is history.
    let (h, mls) = mls_message("000773", &first_tdd_id, Code::Rejected);
    assert_eq!(env.as4_send(&env.c5.creds, &h, &mls, &new_message_id()).await.0, 200);
    assert_eq!(env.doc(&ka, &id).await["fta_state"], "accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peppol_reporting_counts_mls_in_tsr_with_receiver_country_and_excludes_mls_from_eusr() {
    let env = need_db!(setup("pasr_mls_reporting").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;

    let (code, doc) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{doc}");
    let out_id = doc["id"].as_str().unwrap().to_string();

    env.until("outbound sent and accepted, inbound stored", async || {
        env.doc(&ka, &out_id).await["fta_state"] == "accepted"
            && env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await == 1
    })
    .await;

    // Acknowledge inbound document so C3 sends MLS AP to C2 (our own AP receives it).
    let in_id: String = sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' LIMIT 1")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    env.call(&kb, M::POST, &format!("/v1/documents/{in_id}/acknowledge"), None).await;
    env.until("outbound delivered via MLS AP", async || env.doc(&ka, &out_id).await["state"] == "delivered").await;

    // Verify transmissions rows for MLS: both tx and rx exist, end_user is NULL, and rx has c4_country = 'AE'.
    let mls_dt = peppol::mls::document_type().uri();
    let tx_mls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM transmissions WHERE doctype = $1 AND direction = 'tx' AND end_user IS NULL AND c1_country = 'AE' AND c4_country IS NULL",
    )
    .bind(&mls_dt)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    let rx_mls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM transmissions WHERE doctype = $1 AND direction = 'rx' AND end_user IS NULL AND c1_country = 'AE' AND c4_country = 'AE'",
    )
    .bind(&mls_dt)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert!(tx_mls >= 1, "outbound MLS must be recorded in transmissions");
    assert!(rx_mls >= 1, "inbound MLS must be recorded with c4_country = 'AE' (SPOG on MLS §10.1)");

    let now = time::OffsetDateTime::now_utc();
    let period = format!("{:04}-{:02}", now.year(), now.month() as u8);
    let (tsr, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, &period).await.unwrap();
    assert!(tsr.contains("urn:peppol:edec:mls:1.0::2.1"), "TSR must include MLS: {tsr}");
    assert!(
        tsr.contains("<Key metaSchemeID=\"CC\" schemeID=\"ReceiverCountry\">AE</Key>"),
        "TSR PerSP-DT-PR-CC must report C2's ReceiverCountry = AE (not ZZ): {tsr}"
    );
    assert!(!eusr.contains("urn:peppol:edec:mls:1.0::2.1"), "EUSR must NOT include MLS: {eusr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_unsent_mls_past_deadline_is_counted_in_asp_mls_overdue() {
    let env = need_db!(setup_with("pasr_mls_overdue", |c| c.fta_reporting = false).await);
    let (b, kb) = env.client("Oasis Retail", ALL).await;
    env.registered(b, BUYER).await;

    let mut h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    h.mls_to = Some(Id::participant("0242:000773"));
    let (_, body) = env.as4_send(&env.c5.creds, &h, &invoice(1), &new_message_id()).await;
    assert!(body.contains("eb:Receipt"), "{body}");

    let id: String = sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' LIMIT 1")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let fta = Duration::from_secs(15 * 60);
    let mls = Duration::from_secs(10 * 60);

    assert_eq!(fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap().mls_overdue, 0);

    // Backdate created_at beyond MLS_DEADLINE_MINUTES while the MLS job is still open.
    sqlx::query("UPDATE documents SET created_at = now() - interval '11 minutes' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap().mls_overdue, 1);

    // Once acknowledged and MLS is sent, asp_mls_overdue returns to 0.
    env.call(&kb, M::POST, &format!("/v1/documents/{id}/acknowledge"), None).await;
    env.until("MLS AP sent", async || {
        env.c5.received.lock().unwrap().iter().any(|s| s.contains("ApplicationResponse"))
    })
    .await;
    assert_eq!(fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap().mls_overdue, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdraw_mls_re_overrides_accepted_and_late_original_mls_never_corrupts_withdraw() {
    let (c3_cert, c3_key) = self_signed("POP000333");
    let c3_creds = Credentials::from_pem(&c3_cert, &c3_key).unwrap();
    let c3_peer = FakePeer::new(c3_creds.clone(), None);
    let (l3, url3) = bind().await;
    serve(l3, c3_peer.clone().router());
    let c3_as4 = format!("{url3}/as4");

    let env = need_db!(
        setup_with("pasr_w_races", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir[BUYER] = json!({ "url": c3_as4, "cert_pem": c3_cert });
            let p = format!("{path}.w-races.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;

    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    let uuid = Uuid::parse_str(&id).unwrap();

    env.until("sent to C3 and initial TDD accepted by C5", async || {
        let v = env.doc(&ka, &id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let (sbdh_id, orig_tdd_id): (String, String) =
        sqlx::query_as("SELECT sbdh_instance_id, tdd_instance_id FROM documents WHERE id = $1")
            .bind(uuid)
            .fetch_one(&env.st.db)
            .await
            .unwrap();

    // Pause automatic C5 MLS so we can precisely order W MLS RE before receipt commit.
    *env.c5.verdict.lock().unwrap() = None;

    // C3 sends MLS RE -> enqueues report_withdraw.
    let (mh, mx) = mls_message("000333", &sbdh_id, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh, &mx, &new_message_id()).await.0, 200);

    // Pre-populate tdd_withdraw + tdd_withdraw_instance_id + tdd_withdraw_peer_ap + durable tdd-w acceptance
    // WITHOUT tdd_withdraw_receipt (simulating crash right after C5 accepted W and before receipt commit).
    let w_inst = Uuid::new_v4().to_string();
    let fake_w_xml = env.st.blobs.put(&env.st.vault, &format!("doc:{id}:tdd_withdraw"), b"<TaxData/>").await.unwrap();
    sqlx::query(
        "UPDATE documents
            SET tdd_withdraw = $2, tdd_withdraw_instance_id = $3, tdd_withdraw_peer_ap = 'POP000773',
                tdd_withdraw_dispatched_at = now()
          WHERE id = $1",
    )
    .bind(uuid)
    .bind(&fake_w_xml)
    .bind(&w_inst)
    .execute(&env.st.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, peer_ap, xml, dispatched_at)
         VALUES ($1, 0, 'W', 'tdd-w', $2, 'POP000773', $3, now())",
    )
    .bind(uuid)
    .bind(&w_inst)
    .bind(&fake_w_xml)
    .execute(&env.st.db)
    .await
    .unwrap();

    // Scenario 1: Fast C5 MLS RE for TDD(W) lands while fta_state is still 'accepted' (before receipt commit).
    let (wmh, wmx) = mls_message("000773", &w_inst, Code::Rejected);
    assert_eq!(env.as4_send(&env.c5.creds, &wmh, &wmx, &new_message_id()).await.0, 200);
    let (fta_after_re, w_rej): (String, bool) =
        sqlx::query_as("SELECT fta_state, tdd_withdraw_mls_rejected FROM documents WHERE id = $1")
            .bind(uuid)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(fta_after_re, "rejected", "C5 MLS RE for W must override accepted");
    assert!(w_rej, "tdd_withdraw_mls_rejected must be set");

    // Now run report_withdraw: it posts W and commits tdd_withdraw_receipt — MUST NOT overwrite 'rejected' back to 'reported'!
    env.until("tdd_withdraw_receipt committed", async || {
        env.count(&format!("SELECT count(*) FROM documents WHERE id = '{id}' AND tdd_withdraw_receipt IS NOT NULL"))
            .await
            == 1
    })
    .await;
    assert_eq!(
        env.doc(&ka, &id).await["fta_state"],
        "rejected",
        "committing W receipt must preserve earlier C5 MLS RE"
    );

    // Scenario 2: Late C5 MLS AP for original TDD(S) must not corrupt fta_state while withdrawal is active.
    let (late_s_h, late_s_x) = mls_message("000773", &orig_tdd_id, Code::Accepted);
    assert_eq!(env.as4_send(&env.c5.creds, &late_s_h, &late_s_x, &new_message_id()).await.0, 200);
    assert_eq!(env.doc(&ka, &id).await["fta_state"], "rejected", "late S MLS must not alter withdraw state");

    // Scenario 3: Operator document-retry retries the rejected W as attempt 1 (tdd-w-1) and preserves attempt 0!
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry should retry rejected Withdraw TDD");
    env.until("retried Withdraw TDD confirmed", async || env.doc(&ka, &id).await["fta_state"] == "withdrawn").await;

    // Verify all 3 attempts (S + rejected W #0 + accepted W #1) are preserved in archive export and /evidence?part=all!
    let (ec, ev) = env.get(&ka, &format!("/v1/documents/{id}/evidence?part=all")).await;
    assert_eq!(ec, 200, "{ev}");
    let attempts = ev["tdd_attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 3, "S + W#0 + W#1 must all be retained: {attempts:?}");
    assert_eq!(attempts[0]["kind"], "S");
    assert_eq!(attempts[1]["kind"], "W");
    assert_eq!(attempts[1]["mls_code"], "RE");
    assert_eq!(attempts[2]["kind"], "W");
    assert_eq!(attempts[2]["mls_code"], "AP");
    assert!(ev["tdd_withdraw_base64"].is_string());
    assert!(ev["tdd_withdraw_receipt_base64"].is_string());
    assert_eq!(env.get(&ka, &format!("/v1/documents/{id}/tdd?part=withdraw")).await.0, 200);
    assert_eq!(env.get(&ka, &format!("/v1/documents/{id}/evidence?part=tdd")).await.0, 200);
    assert_eq!(env.get(&ka, &format!("/v1/documents/{id}/evidence?part=tdd_withdraw")).await.0, 200);

    // Export archive and verify tdd_withdraw_base64, tdd_withdraw_receipt_base64, and tdd_attempts are present.
    let today = time::OffsetDateTime::now_utc().date();
    let from = (today - time::Duration::days(1)).to_string();
    let to = (today + time::Duration::days(2)).to_string();
    let resp = env
        .http
        .get(format!("{}/v1/archive/export?from={from}&to={to}", env.api))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body = resp.text().await.unwrap();
    let line: serde_json::Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert!(line["tdd_withdraw_base64"].is_string(), "{line}");
    assert!(line["tdd_withdraw_receipt_base64"].is_string(), "{line}");
    assert_eq!(line["tdd_attempts"].as_array().unwrap().len(), 3, "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn early_withdraw_ap_reconciles_receipt_and_ambiguous_dispatch_never_skips_withdraw() {
    let (c3_cert, c3_key) = self_signed("POP000333");
    let c3_creds = Credentials::from_pem(&c3_cert, &c3_key).unwrap();
    let c3_peer = FakePeer::new(c3_creds.clone(), None);
    let (l3, url3) = bind().await;
    serve(l3, c3_peer.clone().router());
    let c3_as4 = format!("{url3}/as4");

    let env = need_db!(
        setup_with("pasr_ambig_w", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir[BUYER] = json!({ "url": c3_as4, "cert_pem": c3_cert });
            let p = format!("{path}.ambig-w.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;

    // --- Part A: Ambiguous dispatch (tdd_peer_ap set, no receipt) + C3 RE must not skip withdraw ---
    let (_, d1) = env.submit(&ka, &invoice(1), None).await;
    let id1 = d1["id"].as_str().unwrap().to_string();
    let u1 = Uuid::parse_str(&id1).unwrap();
    // Hold report job, deliver to C3.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'report' AND ref_id = $1")
        .bind(u1)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    // Simulate dispatch intent persisted right before a lost-receipt crash.
    let s_inst = Uuid::new_v4().to_string();
    let fake_s_xml = env.st.blobs.put(&env.st.vault, &format!("doc:{id1}:tdd"), b"<TaxData/>").await.unwrap();
    sqlx::query(
        "UPDATE documents SET tdd = $2, tdd_instance_id = $3, tdd_peer_ap = 'POP000773', tdd_dispatched_at = now()
          WHERE id = $1",
    )
    .bind(u1)
    .bind(&fake_s_xml)
    .bind(&s_inst)
    .execute(&env.st.db)
    .await
    .unwrap();
    let sbdh1: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u1)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    // C3 sends RE -> report must NOT skip (tdd_peer_ap is set), and report_withdraw MUST send TDD(W)!
    let (mh, mx) = mls_message("000333", &sbdh1, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh, &mx, &new_message_id()).await.0, 200);
    // As long as the report waits, for days perhaps, the withdrawal looks once a minute, and that is no attempt.
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let (tried, first, again): (i32, Option<time::OffsetDateTime>, f64) = sqlx::query_as(
        "SELECT attempts, first_attempt_at, extract(epoch FROM run_at - now())::float8 FROM jobs
          WHERE kind = 'report_withdraw' AND ref_id = $1",
    )
    .bind(u1)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert!(tried == 0 && first.is_none() && (20.0..=60.0).contains(&again), "{tried} {first:?} {again}");
    sqlx::query("UPDATE jobs SET run_at = now() WHERE ref_id = $1 AND done_at IS NULL")
        .bind(u1)
        .execute(&env.st.db)
        .await
        .unwrap();
    env.until("ambiguous dispatch reconciled and withdrawn", async || {
        env.doc(&ka, &id1).await["fta_state"] == "withdrawn"
    })
    .await;
    assert!(
        env.count(&format!("SELECT count(*) FROM documents WHERE id = '{id1}' AND tdd_withdraw_receipt IS NOT NULL"))
            .await
            == 1
    );

    // --- Part B: Late authenticated C5 MLS AP on a not_required + mls_rejected doc triggers withdraw ---
    let (_, d2) = env.submit(&ka, &invoice(2), None).await;
    let id2 = d2["id"].as_str().unwrap().to_string();
    let u2 = Uuid::parse_str(&id2).unwrap();
    sqlx::query("UPDATE jobs SET done_at = now() WHERE ref_id = $1").bind(u2).execute(&env.st.db).await.unwrap();
    let late_inst = Uuid::new_v4().to_string();
    let fake_s2 = env.st.blobs.put(&env.st.vault, &format!("doc:{id2}:tdd"), b"<TaxData/>").await.unwrap();
    sqlx::query(
        "UPDATE documents
            SET state = 'failed', mls_rejected = true, fta_state = 'not_required',
                tdd = $2, tdd_instance_id = $3, tdd_peer_ap = 'POP000773'
          WHERE id = $1",
    )
    .bind(u2)
    .bind(&fake_s2)
    .bind(&late_inst)
    .execute(&env.st.db)
    .await
    .unwrap();
    let (lmh, lmx) = mls_message("000773", &late_inst, Code::Accepted);
    assert_eq!(env.as4_send(&env.c5.creds, &lmh, &lmx, &new_message_id()).await.0, 200);
    env.until("late C5 AP escaped not_required and withdrew", async || {
        env.doc(&ka, &id2).await["fta_state"] == "withdrawn"
    })
    .await;

    // --- Part C: Early W AP sets fta_state='withdrawn' before receipt commit -> still reconciles receipt ---
    let (_, d3) = env.submit(&ka, &invoice(3), None).await;
    let id3 = d3["id"].as_str().unwrap().to_string();
    let u3 = Uuid::parse_str(&id3).unwrap();
    env.until("d3 accepted", async || env.doc(&ka, &id3).await["fta_state"] == "accepted").await;
    let sbdh3: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u3)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (mh3, mx3) = mls_message("000333", &sbdh3, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh3, &mx3, &new_message_id()).await.0, 200);
    // Mark fta_state = 'withdrawn' prematurely (as if early C5 MLS AP arrived before receipt commit).
    sqlx::query("UPDATE documents SET fta_state = 'withdrawn', tdd_withdraw_dispatched_at = now() WHERE id = $1")
        .bind(u3)
        .execute(&env.st.db)
        .await
        .unwrap();
    env.until("tdd_withdraw_receipt reconciled despite early withdrawn", async || {
        env.count(&format!("SELECT count(*) FROM documents WHERE id = '{id3}' AND tdd_withdraw_receipt IS NOT NULL"))
            .await
            == 1
    })
    .await;
    assert_eq!(env.doc(&ka, &id3).await["fta_state"], "withdrawn");

    // --- Part D: corner 5 never says what became of W: past the deadline the operator confirms and W goes again ---
    let (_, d4) = env.submit(&ka, &invoice(4), None).await;
    let id4 = d4["id"].as_str().unwrap().to_string();
    env.until("d4 accepted", async || env.doc(&ka, &id4).await["fta_state"] == "accepted").await;
    let sbdh4: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id4)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    *env.c5.verdict.lock().unwrap() = None;
    let (mh4, mx4) = mls_message("000333", &sbdh4, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh4, &mx4, &new_message_id()).await.0, 200);
    let unanswered = format!(
        "SELECT count(*) FROM documents WHERE id = '{id4}' AND tdd_withdraw_receipt IS NOT NULL AND fta_state = 'reported'"
    );
    env.until("W sent, no answer", async || env.count(&unanswered).await == 1).await;
    sqlx::query("UPDATE documents SET tdd_withdraw_sent_at = now() - interval '15 minutes' WHERE id = $1::uuid")
        .bind(&id4)
        .execute(&env.st.db)
        .await
        .unwrap();
    let e = fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id4)).await.unwrap_err();
    assert!(e.contains("--confirm-c5-missing"), "{e}");
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", &["--confirm-c5-missing".into(), id4.clone()]).await.unwrap();
    env.until("W sent again and accepted", async || env.doc(&ka, &id4).await["fta_state"] == "withdrawn").await;
    let events = env.doc(&ka, &id4).await["events"].to_string();
    assert!(events.contains("Operator confirmed missing C5 MLS past deadline (--confirm-c5-missing)"), "{events}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overdue_missing_c5_mls_recovery_and_rejected_inbound_tds_resubmits_as_r() {
    let env = need_db!(setup("pasr_overdue_r").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;

    // 1. Missing C5 MLS recovery: C5 receipts TDD(S) silently, document is overdue past MLS deadline.
    *env.c5.verdict.lock().unwrap() = None;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    let uuid = Uuid::parse_str(&id).unwrap();
    env.until("TDD reported silently", async || env.doc(&ka, &id).await["fta_state"] == "reported").await;

    // Freshly reported -> document-retry refuses (not overdue yet).
    assert!(fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.is_err());

    // Backdate tdd_sent_at past MLS_DEADLINE_MINUTES -> plain document-retry refuses with --confirm-c5-missing hint,
    // and --confirm-c5-missing sends the same report again (SA 1.0.5 §3.2.2: S, not R) with an audited operator
    // confirmation note, while the first one stays in tdd_attempts.
    sqlx::query("UPDATE documents SET tdd_sent_at = now() - interval '15 minutes' WHERE id = $1")
        .bind(uuid)
        .execute(&env.st.db)
        .await
        .unwrap();
    let err = fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect_err("overdue reported retry without --confirm-c5-missing must be refused");
    assert!(err.contains("--confirm-c5-missing"), "hint must name --confirm-c5-missing: {err}");
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", &[id.clone(), "--confirm-c5-missing".into()])
        .await
        .expect("overdue reported document must be retryable with --confirm-c5-missing");
    env.until("overdue TDD sent again and accepted", async || env.doc(&ka, &id).await["fta_state"] == "accepted").await;
    let events = env.doc(&ka, &id).await["events"].as_array().cloned().unwrap_or_default();
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "note" && e["detail"].as_str().is_some_and(|d| d.contains("--confirm-c5-missing"))),
        "confirmation note must be audited: {events:?}"
    );
    let (ec, ev) = env.get(&ka, &format!("/v1/documents/{id}/evidence?part=all")).await;
    assert_eq!(ec, 200);
    let attempts = ev["tdd_attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2, "both must be preserved: {attempts:?}");
    assert_eq!((attempts[0]["kind"].as_str(), attempts[1]["kind"].as_str()), (Some("S"), Some("S")));
    let submitted =
        "<pxs:DocumentTypeCode>S</pxs:DocumentTypeCode><pxs:DocumentScope>D</pxs:DocumentScope><pxs:ReporterRole>01<";
    assert_eq!(env.c5.received.lock().unwrap().iter().filter(|s| s.contains(submitted)).count(), 2, "on the wire too");

    // 2. Rejected inbound TDS (F) resubmission must send R, not F again.
    *env.c5.verdict.lock().unwrap() = Some(Code::Rejected);
    let bad_ubl = invoice(99).replace(
        "<cbc:TaxAmount currencyID=\"AED\">50.00</cbc:TaxAmount>",
        "<cbc:TaxAmount currencyID=\"AED\">99.00</cbc:TaxAmount>",
    );
    let h_bad = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h_bad, &bad_ubl, &new_message_id()).await.0, 200);
    let in_id: String =
        sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_bad.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    env.until("inbound F TDS rejected by C5", async || env.doc(&kb, &in_id).await["fta_state"] == "rejected").await;

    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&in_id))
        .await
        .expect("rejected inbound TDS must be resubmittable");
    env.until("inbound R TDD accepted by C5", async || env.doc(&kb, &in_id).await["fta_state"] == "accepted").await;

    let r_inst: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&in_id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let r_sbd = env
        .c5
        .received
        .lock()
        .unwrap()
        .iter()
        .find(|s| sbdh::parse(s).ok().is_some_and(|(h, _)| h.instance_id == r_inst))
        .cloned()
        .expect("resubmitted inbound TDD delivered to C5");
    assert!(
        r_sbd.contains("<pxs:DocumentTypeCode>R</pxs:DocumentTypeCode>"),
        "resubmitting a rejected inbound F TDS must emit TDT-006=R on the wire: {r_sbd}"
    );
}

/// SA 1.0.5 §7.2.2 and table 16.3 rows 11 and 12: what corner 5 does not answer goes again as what it was, a report about a
/// document that failed validation too (`F`); and its late answer to the first one is an answer to both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_report_goes_again_as_it_was_and_either_answer_counts() {
    let env = need_db!(setup("pasr_again").await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    *env.c5.verdict.lock().unwrap() = None;
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let out = d["id"].as_str().unwrap().to_string();
    let bad = invoice(99).replace(
        "<cbc:TaxAmount currencyID=\"AED\">50.00</cbc:TaxAmount>",
        "<cbc:TaxAmount currencyID=\"AED\">99.00</cbc:TaxAmount>",
    );
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h, &bad, &new_message_id()).await.0, 200);
    let failed: String = sqlx::query_scalar("SELECT id::text FROM documents WHERE sbdh_instance_id = $1")
        .bind(&h.instance_id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    for (key, id, kind) in [(&ka, &out, "S"), (&kb, &failed, "F")] {
        env.until("reported", async || env.doc(key, id).await["fta_state"] == "reported").await;
        let first: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
            .bind(id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
        let retry = ["--confirm-c5-missing".to_string(), id.clone()];
        for sent in 2..=3 {
            sqlx::query("UPDATE documents SET tdd_sent_at = now() - interval '15 minutes' WHERE id = $1::uuid")
                .bind(id)
                .execute(&env.st.db)
                .await
                .unwrap();
            fiscenvo_asp::cli::command(&env.st, "document-retry", &retry).await.unwrap();
            let again = format!(
                "SELECT count(*) FROM tdd_attempts WHERE document_id = '{id}' AND kind = '{kind}' AND receipt IS NOT NULL"
            );
            env.until("sent again", async || env.count(&again).await == sent).await;
        }
        assert_eq!(env.doc(key, id).await["fta_state"], "reported");
        let (h, mls) = mls_message("000773", &first, Code::Accepted);
        assert_eq!(env.as4_send(&env.c5.creds, &h, &mls, &new_message_id()).await.0, 200);
        assert_eq!(env.doc(key, id).await["fta_state"], "accepted", "{kind}");
        assert_eq!(env.count(&format!("SELECT count(*) FROM tdd_attempts WHERE document_id = '{id}'")).await, 3);
        // Release 2.0.0 left it aside when corner 5 had refused a later one: the retry finds it, and sends nothing.
        let left = "UPDATE documents SET fta_state = 'rejected', fta_mls_rejected = true WHERE id = $1::uuid";
        sqlx::query(left).bind(id).execute(&env.st.db).await.unwrap();
        fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(id)).await.unwrap();
        env.until("accepted", async || env.doc(key, id).await["fta_state"] == "accepted").await;
        let sent = "SELECT count(*) FROM tdd_attempts WHERE dispatched_at IS NOT NULL AND document_id =";
        assert_eq!(env.count(&format!("{sent} '{id}'")).await, 3, "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sla_clocks_exclude_cross_border_and_failure_only_and_track_exhausted_inbound_mls() {
    let (foreign_cert, foreign_key) = self_signed("PDE000444");
    let foreign_peer = FakePeer::new(Credentials::from_pem(&foreign_cert, &foreign_key).unwrap(), None);
    let (fl, furl) = bind().await;
    serve(fl, foreign_peer.clone().router());
    let foreign_url = format!("{furl}/as4");

    let env = need_db!(
        setup_with("pasr_sla_clocks", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir["0088:7300010000001"] = json!({ "url": foreign_url, "cert_pem": foreign_cert });
            let p = format!("{path}.sla-clocks.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), _) = env.seller_and_buyer().await;
    let fta = Duration::from_secs(15 * 60);
    let mls = Duration::from_secs(10 * 60);

    // 1. Cross-border IP outbound invoice stays state='sent' with no C3 MLS: must NEVER trigger asp_mls_overdue!
    let (_, ip) = env.submit(&ka, &invoice_to(1, "0088:7300010000001"), None).await;
    let ip_id = ip["id"].as_str().unwrap().to_string();
    env.until("IP sent and accepted", async || {
        let v = env.doc(&ka, &ip_id).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    sqlx::query("UPDATE documents SET created_at = now() - interval '1 hour', sent_at = now() - interval '1 hour' WHERE id = $1::uuid")
        .bind(&ip_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    let q = fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap();
    assert_eq!(q.mls_overdue, 0, "cross-border IP invoice must not trigger asp_mls_overdue");

    // 2. Freshly reported R/W for an old document (created 1 hour ago, tdd_sent_at = now) is NOT overdue!
    sqlx::query("UPDATE documents SET fta_state = 'reported', tdd_sent_at = now() WHERE id = $1::uuid")
        .bind(&ip_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    let q = fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap();
    assert_eq!(q.fta_overdue, 0, "already-reported doc is not pending FTA overdue");
    assert_eq!(q.mls_overdue, 0, "fresh tdd_sent_at must not trigger asp_mls_overdue");
    sqlx::query("UPDATE documents SET fta_state = 'accepted' WHERE id = $1::uuid")
        .bind(&ip_id)
        .execute(&env.st.db)
        .await
        .unwrap();

    // 3. Exhausted inbound MLS job (done_at IS NOT NULL, mls_sent_at IS NULL) MUST stay visible in asp_mls_overdue!
    let h_in = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h_in, &invoice(2), &new_message_id()).await.0, 200);
    let in_id: String =
        sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_in.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    sqlx::query("UPDATE jobs SET done_at = now(), last_error = 'exhausted' WHERE kind = 'mls' AND ref_id = $1::uuid")
        .bind(&in_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("UPDATE documents SET created_at = now() - interval '15 minutes' WHERE id = $1::uuid")
        .bind(&in_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    let q = fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap();
    assert_eq!(q.mls_overdue, 1, "exhausted inbound MLS obligation must remain visible in asp_mls_overdue");
    // The operator sends it after all, once.
    let id = Uuid::parse_str(&in_id).unwrap();
    assert_eq!(fiscenvo_asp::pipeline::retry(&env.st, id).await.unwrap(), ["mls"]);
    assert!(fiscenvo_asp::pipeline::retry(&env.st, id).await.unwrap().is_empty(), "queued already");
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let sent = env.c5.received.lock().unwrap().iter().filter(|s| s.contains("ApplicationResponse")).count();
    let q = fiscenvo_asp::metrics::queue(&env.st.db, fta, mls).await.unwrap();
    assert_eq!((sent, q.mls_overdue), (1, 0));
    assert!(fiscenvo_asp::pipeline::retry(&env.st, id).await.unwrap().is_empty(), "sent");

    // 4. Retention safety floor: purge_expired refuses to purge a non-sandbox non-rejected doc < 7 years old.
    let mut cfg2 = (*env.st.cfg).clone();
    cfg2.purge_expired = true;
    let st_purge = fiscenvo_asp::AppState { cfg: std::sync::Arc::new(cfg2), ..env.st.clone() };
    sqlx::query("UPDATE documents SET retain_until = now() - interval '1 day' WHERE id = $1::uuid")
        .bind(&ip_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(
        fiscenvo_asp::archive::purge_expired(&st_purge).await.unwrap(),
        0,
        "purge_expired must enforce 7-year floor even if retain_until was stale"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_ignores_unknown_jobs_invalid_mls_ignored_and_single_mls_outcome_preserved() {
    let env = need_db!(setup_with("pasr_hardening", |c| c.fta_reporting = false).await);
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;

    // 1. Unknown future job kind is never claimed or dead-lettered by claim().
    let future_ref = Uuid::new_v4();
    sqlx::query("INSERT INTO jobs (kind, ref_id, max_attempts) VALUES ('future_job_v2', $1, 5)")
        .bind(future_ref)
        .execute(&env.st.db)
        .await
        .unwrap();
    let claimed = fiscenvo_asp::jobs::claim(&env.st, 10).await.unwrap();
    assert!(claimed.is_empty(), "claim() must ignore unknown job kinds: {claimed:?}");
    let still_open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE kind = 'future_job_v2' AND ref_id = $1 AND done_at IS NULL",
    )
    .bind(future_ref)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert_eq!(still_open, 1);

    // 2. Semantically invalid MLS payload (wrong ProfileID or mismatched SenderParty) is receipted and ignored (SPOG §6.3.3).
    let (_, d) = env.submit(&ka, &invoice(1), None).await;
    let out_id = d["id"].as_str().unwrap().to_string();
    env.until("outbound sent", async || env.doc(&ka, &out_id).await["state"] == "sent").await;
    let sbdh_out: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&out_id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (h_bad, x_bad) = mls_message("000001", &sbdh_out, Code::Rejected);
    let bad_profile = x_bad.replace("urn:peppol:edec:mls", "urn:invalid:profile");
    let (st1, b1) = env.as4_send(env.st.ap.as_deref().unwrap(), &h_bad, &bad_profile, &new_message_id()).await;
    assert_eq!(st1, 200);
    assert!(b1.contains("eb:Receipt"), "invalid MLS payload should be receipted per SPOG §6.3.3: {b1}");
    assert_eq!(env.doc(&ka, &out_id).await["state"], "sent", "invalid MLS must not mutate state");

    let bad_sender = x_bad.replacen("schemeID=\"0242\">000001<", "schemeID=\"0242\">000888<", 1);
    let (st2, b2) = env.as4_send(env.st.ap.as_deref().unwrap(), &h_bad, &bad_sender, &new_message_id()).await;
    assert_eq!(st2, 200);
    assert!(b2.contains("eb:Receipt"), "{b2}");
    assert_eq!(env.doc(&ka, &out_id).await["state"], "sent", "sender-mismatched MLS must not mutate state");

    // 3. Single-outcome MLS durability: if mls-AB was accepted before crash and buyer later acknowledges,
    //    reconciliation completes mls-AB without sending a second mls-AP!
    let in_id: String = sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' LIMIT 1")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let in_uuid = Uuid::parse_str(&in_id).unwrap();
    let sealed_rcpt = env.st.vault.seal(&format!("acceptance:{in_id}:mls-AB"), b"<soap/>");
    sqlx::query(
        "INSERT INTO peer_acceptances (ref_id, transmission, as4_message_id, peer_ap, receipt)
         VALUES ($1, 'mls-AB', 'msg-ab@test', 'POP000001', $2)",
    )
    .bind(in_uuid)
    .bind(sealed_rcpt)
    .execute(&env.st.db)
    .await
    .unwrap();
    env.call(&kb, M::POST, &format!("/v1/documents/{in_id}/acknowledge"), None).await;
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'mls' AND ref_id = $1 AND done_at IS NULL")
        .bind(in_uuid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let mls_outcome: Option<String> = sqlx::query_scalar("SELECT mls_outcome FROM documents WHERE id = $1")
        .bind(in_uuid)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(mls_outcome.as_deref(), Some("AB"), "must reconcile prior mls-AB acceptance instead of sending AP");

    // 4. Strict predefined UAE endpoints & cross-border EAS scheme validation.
    let (bad_predef, _) = env.submit(&ka, &invoice_to(10, "0235:9900000001"), None).await;
    assert_eq!(bad_predef, 422, "0235:9900000001 must be rejected as an invalid predefined endpoint");
    let (bad_spis, _) = env.submit(&ka, &invoice_to(11, "0242:abc"), None).await;
    assert_eq!(bad_spis, 422, "0242:abc (SPIS scheme) must be rejected as a business receiver");
    let (bad_gln, _) = env.submit(&ka, &invoice_to(12, "0088:0"), None).await;
    assert_eq!(bad_gln, 422, "0088:0 (wrong GLN length) must be rejected at submission");

    // 5. UTF-8 boundary and malformed suffix in MLS EndpointID must never panic and must not mutate state.
    for bad_ep in ["00001é", "000001garbage"] {
        let mut x_utf8 = x_bad.replacen("schemeID=\"0242\">000001<", &format!("schemeID=\"0242\">{bad_ep}<"), 1);
        x_utf8 = x_utf8.replace("schemeID=\"0242\">000001<", &format!("schemeID=\"0242\">{bad_ep}<"));
        let (st_u, b_u) = env.as4_send(env.st.ap.as_deref().unwrap(), &h_bad, &x_utf8, &new_message_id()).await;
        assert_eq!(st_u, 200, "malformed SPIS {bad_ep} must not panic: {b_u}");
        assert!(b_u.contains("eb:Receipt"), "malformed SPIS {bad_ep} must be receipted and ignored: {b_u}");
        assert_eq!(env.doc(&ka, &out_id).await["state"], "sent");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_receipt_c5_re_first_verdict_wins_historical_evidence_retention_and_receipt_binding() {
    let (c3_cert, c3_key) = self_signed("POP000333");
    let c3_creds = Credentials::from_pem(&c3_cert, &c3_key).unwrap();
    let c3_peer = FakePeer::new(c3_creds.clone(), None);
    let (l3, url3) = bind().await;
    serve(l3, c3_peer.clone().router());
    let c3_as4 = format!("{url3}/as4");

    let env = need_db!(
        setup_with("pasr_tdd_evidence", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir[BUYER] = json!({ "url": c3_as4, "cert_pem": c3_cert });
            let p = format!("{path}.tdd-evidence.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;

    // --- 1. Evidence cryptographic binding for business doc + C5 TDD receipts ---
    let (_, d1) = env.submit(&ka, &invoice(1), None).await;
    let id1 = d1["id"].as_str().unwrap().to_string();
    let u1 = Uuid::parse_str(&id1).unwrap();
    env.until("d1 sent and C5 accepted", async || {
        let v = env.doc(&ka, &id1).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let (ec, ev) = env.get(&ka, &format!("/v1/documents/{id1}/evidence?part=all")).await;
    assert_eq!(ec, 200, "{ev}");
    use base64::Engine;
    let decode_digests = |v: &serde_json::Value| -> Vec<(String, Vec<u8>)> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p[0].as_str().unwrap().to_string(),
                    base64::engine::general_purpose::STANDARD.decode(p[1].as_str().unwrap()).unwrap(),
                )
            })
            .collect()
    };
    let doc_mid = ev["as4_message_id"].as_str().unwrap();
    let doc_digests = decode_digests(&ev["sent_ref_digests"]);
    let doc_soap = String::from_utf8(
        base64::engine::general_purpose::STANDARD.decode(ev["receipt_base64"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let tdd_mid = ev["tdd_as4_message_id"].as_str().unwrap();
    let tdd_digests = decode_digests(&ev["tdd_ref_digests"]);
    let tdd_soap = String::from_utf8(
        base64::engine::general_purpose::STANDARD.decode(ev["tdd_receipt_base64"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let c3_pub = peppol::cert::Cert::from_pem(&c3_cert).unwrap();
    assert!(peppol::as4::verify_receipt_soap(&doc_soap, Some(doc_mid), Some(&doc_digests), &c3_pub).is_ok());
    assert!(peppol::as4::verify_receipt_soap(&tdd_soap, Some(tdd_mid), Some(&tdd_digests), &env.c5.creds.cert).is_ok());
    // Swapped RefToMessageId or tampered digest MUST fail TDD receipt verification!
    assert!(
        peppol::as4::verify_receipt_soap(&tdd_soap, Some(doc_mid), Some(&tdd_digests), &env.c5.creds.cert).is_err()
    );
    let mut bad_digests = tdd_digests.clone();
    bad_digests[0].1[0] ^= 0xFF;
    assert!(
        peppol::as4::verify_receipt_soap(&tdd_soap, Some(tdd_mid), Some(&bad_digests), &env.c5.creds.cert).is_err()
    );

    // --- 2. Lost-receipt C5 RE + conflicting W AP + give_up preservation + document-retry recovery ---
    *env.c5.verdict.lock().unwrap() = None;
    let sbdh1: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u1)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (mh, mx) = mls_message("000333", &sbdh1, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh, &mx, &new_message_id()).await.0, 200);

    // Pause report_withdraw job and verify asp_fta_reports_overdue tracks tdd_withdraw_requested_at even while fta_state='accepted'!
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'report_withdraw' AND ref_id = $1")
        .bind(u1)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("UPDATE documents SET tdd_withdraw_requested_at = now() - interval '20 minutes' WHERE id = $1")
        .bind(u1)
        .execute(&env.st.db)
        .await
        .unwrap();
    let q = fiscenvo_asp::metrics::queue(&env.st.db, Duration::from_secs(15 * 60), Duration::from_secs(10 * 60))
        .await
        .unwrap();
    assert_eq!(q.fta_overdue, 1, "pending undelivered withdraw must show in asp_fta_reports_overdue");

    // Simulate dispatched W whose HTTP receipt was lost (no peer_acceptances, tdd_withdraw_receipt IS NULL).
    let w_inst = Uuid::new_v4().to_string();
    let fake_w = env.st.blobs.put(&env.st.vault, &format!("doc:{id1}:tdd_withdraw"), b"<TaxData/>").await.unwrap();
    sqlx::query(
        "UPDATE documents
            SET tdd_withdraw = $2, tdd_withdraw_instance_id = $3, tdd_withdraw_peer_ap = 'POP000773',
                tdd_withdraw_dispatched_at = now()
          WHERE id = $1",
    )
    .bind(u1)
    .bind(&fake_w)
    .bind(&w_inst)
    .execute(&env.st.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, peer_ap, xml, dispatched_at)
         VALUES ($1, 0, 'W', 'tdd-w', $2, 'POP000773', $3, now())",
    )
    .bind(u1)
    .bind(&w_inst)
    .bind(&fake_w)
    .execute(&env.st.db)
    .await
    .unwrap();

    // First authenticated verdict: C5 sends MLS RE for W -> fta_state = 'rejected', tdd_withdraw_mls_rejected = true.
    let (wre_h, wre_x) = mls_message("000773", &w_inst, Code::Rejected);
    assert_eq!(env.as4_send(&env.c5.creds, &wre_h, &wre_x, &new_message_id()).await.0, 200);
    assert_eq!(env.doc(&ka, &id1).await["fta_state"], "rejected");

    // Conflicting second verdict: C5 sends MLS AP for the SAME W instance under another MessageId -> MUST be ignored!
    let (wap_h, wap_x) = mls_message("000773", &w_inst, Code::Accepted);
    assert_eq!(env.as4_send(&env.c5.creds, &wap_h, &wap_x, &new_message_id()).await.0, 200);
    assert_eq!(
        env.doc(&ka, &id1).await["fta_state"],
        "rejected",
        "first authenticated verdict (RE) must win over later AP"
    );

    // Exhaust report_withdraw via abandoned() -> give_up() MUST NOT overwrite 'rejected' with 'failed'!
    sqlx::query(
        "UPDATE jobs SET attempts = max_attempts, locked_until = now() - interval '1 minute', run_at = now() - interval '1 minute'
          WHERE kind = 'report_withdraw' AND ref_id = $1 AND done_at IS NULL",
    )
    .bind(u1)
    .execute(&env.st.db)
    .await
    .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&ka, &id1).await["fta_state"], "rejected", "give_up must preserve authenticated C5 RE");

    // Operator document-retry recovers the lost-receipt rejected W into attempt 1 -> withdrawn!
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id1))
        .await
        .expect("document-retry must recover lost-receipt rejected Withdraw TDD");
    env.until("recovered W withdrawn", async || env.doc(&ka, &id1).await["fta_state"] == "withdrawn").await;

    // --- 3. Historical tdd_attempts evidence prevents not_required ---
    let (_, d2) = env.submit(&ka, &invoice(2), None).await;
    let id2 = d2["id"].as_str().unwrap().to_string();
    let u2 = Uuid::parse_str(&id2).unwrap();
    env.until("d2 sent and C5 accepted", async || {
        let v = env.doc(&ka, &id2).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    // Simulate R queued (current tdd_* columns cleared + no peer_acceptances for S), leaving ONLY historical tdd_attempts row!
    sqlx::query("DELETE FROM peer_acceptances WHERE ref_id = $1 AND transmission LIKE 'tdd%'")
        .bind(u2)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE documents
            SET fta_state = 'pending', tdd_attempt = 1,
                tdd = NULL, tdd_instance_id = NULL, tdd_receipt = NULL, tdd_peer_ap = NULL, tdd_dispatched_at = NULL
          WHERE id = $1",
    )
    .bind(u2)
    .execute(&env.st.db)
    .await
    .unwrap();
    let sbdh2: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u2)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (mh2, mx2) = mls_message("000333", &sbdh2, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh2, &mx2, &new_message_id()).await.0, 200);
    env.until("historical tdd_attempts forced Withdraw TDD instead of not_required", async || {
        env.doc(&ka, &id2).await["fta_state"] == "withdrawn"
    })
    .await;

    // --- 4. Inbound rejected transaction (TDT-006=F) is protected by 7-year retention floor ---
    let bad_inbound = invoice(99).replace(
        "<cbc:RegistrationName>Falcon Trading L.L.C</cbc:RegistrationName>",
        "<cbc:RegistrationName></cbc:RegistrationName>",
    );
    let h_rej = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    assert_eq!(env.as4_send(&env.c5.creds, &h_rej, &bad_inbound, &new_message_id()).await.0, 200);
    let in_rej_id: String =
        sqlx::query_scalar("SELECT id::text FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1")
            .bind(&h_rej.instance_id)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    let in_rej_uuid = Uuid::parse_str(&in_rej_id).unwrap();
    env.until("inbound rejected F TDS accepted", async || env.doc(&kb, &in_rej_id).await["fta_state"] == "accepted")
        .await;
    // Also verify missing RegistrationName refuses TDT-006=R resubmission BEFORE clearing fta_mls_rejected!
    sqlx::query("UPDATE documents SET fta_state = 'rejected', fta_mls_rejected = true WHERE id = $1")
        .bind(in_rej_uuid)
        .execute(&env.st.db)
        .await
        .unwrap();
    let resubmit_err = fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&in_rej_id))
        .await
        .expect_err("document-retry must reject incomplete R payload before clearing fta_mls_rejected");
    assert!(
        resubmit_err.contains("missing required reporting fields"),
        "error must explain why TDT-006=R cannot be built: {resubmit_err}"
    );
    let (fta_after, mls_rej_after, attempt_after): (String, bool, i32) =
        sqlx::query_as("SELECT fta_state, fta_mls_rejected, tdd_attempt FROM documents WHERE id = $1")
            .bind(in_rej_uuid)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!(fta_after, "rejected", "fta_state must remain rejected when pre-validation fails");
    assert!(mls_rej_after, "fta_mls_rejected must remain true when pre-validation fails");
    assert_eq!(attempt_after, 0, "tdd_attempt must not increment when pre-validation fails");
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{in_rej_id}' AND done_at IS NULL"
        ))
        .await,
        0,
        "no report job may be queued when TDT-006=R pre-validation fails"
    );
    // Its status message was given up as well: that one goes, and the operator hears of both.
    for given_up in [
        "UPDATE jobs SET done_at = now() WHERE kind = 'mls' AND ref_id = $1 AND done_at IS NULL",
        "UPDATE documents SET mls_required = true, mls_sent_at = NULL WHERE id = $1",
    ] {
        sqlx::query(given_up).bind(in_rej_uuid).execute(&env.st.db).await.unwrap();
    }
    let args = [in_rej_id.clone(), "--json".into()];
    let retried = async || {
        let said = fiscenvo_asp::ops::cli(&env.st, "document-retry", &args, "operator").await.unwrap();
        let said: serde_json::Value = serde_json::from_str(&said).unwrap();
        let why = said["left_out"][0]["why"].as_str().unwrap();
        assert!(why.contains("cannot be corrected") && why.contains("missing required reporting fields"), "{why}");
        said["queued"].clone()
    };
    assert_eq!(retried().await, json!([{ "document": in_rej_id, "jobs": ["mls"] }]));
    // The same when it waits for its next attempt.
    let waits = "UPDATE jobs SET attempts = 1, run_at = '2100-06-01 12:00+00' WHERE kind = 'mls' AND ref_id = $1 AND done_at IS NULL";
    sqlx::query(waits).bind(in_rej_uuid).execute(&env.st.db).await.unwrap();
    let now = json!([{ "document": in_rej_id, "jobs": ["mls"], "waited_until": { "mls": "2100-06-01T12:00:00Z" } }]);
    assert_eq!(retried().await, now);
    let mls = "SELECT count(*) FROM jobs j JOIN documents d ON d.id = j.ref_id
                WHERE j.kind = 'mls' AND j.done_at IS NULL AND d.fta_state = 'rejected' AND d.tdd_attempt = 0";
    assert_eq!(env.count(mls).await, 1, "and its report stays as it is");
    // Now backdate retain_until to yesterday on BOTH the inbound rejected doc and a refused outbound doc.
    let (refused_code, refused_doc) = env.submit(&ka, &invoice(100).replace("380", "999"), None).await;
    assert_eq!(refused_code, 422);
    let out_rej_id = refused_doc["id"].as_str().unwrap().to_string();
    sqlx::query("UPDATE documents SET retain_until = now() - interval '1 day' WHERE id IN ($1::uuid, $2::uuid)")
        .bind(&in_rej_id)
        .bind(&out_rej_id)
        .execute(&env.st.db)
        .await
        .unwrap();
    let mut cfg_purge = (*env.st.cfg).clone();
    cfg_purge.purge_expired = true;
    let st_purge = fiscenvo_asp::AppState { cfg: std::sync::Arc::new(cfg_purge), ..env.st.clone() };
    let purged = fiscenvo_asp::archive::purge_expired(&st_purge).await.unwrap();
    assert_eq!(purged, 1, "only client-API-refused outbound doc may purge before 7 years");
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM documents WHERE id = '{in_rej_id}'")).await,
        1,
        "inbound rejected Peppol transaction (TDT-006=F) MUST stay protected for 7 years"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM documents WHERE id = '{out_rej_id}'")).await,
        0,
        "outbound API-refused doc may purge after 30 days"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pasr_backfill_withdraw_give_up_duplicate_digests_and_withdraw_gate() {
    let (c3_cert, c3_key) = self_signed("PAE000333");
    let c3_creds = Credentials::from_pem(&c3_cert, &c3_key).unwrap();
    let c3_peer = FakePeer::new(c3_creds.clone(), None);
    let (c3l, c3url) = bind().await;
    serve(c3l, c3_peer.clone().router());
    let c3_as4 = format!("{c3url}/as4");
    const BUYER_C3: &str = "0235:1007654322";

    let env = need_db!(
        setup_with("pasr_backfill_guards", |cfg| {
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir[BUYER_C3] = json!({ "url": c3_as4, "cert_pem": c3_cert });
            let p = format!("{path}.pasr-backfill-guards.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka), (cb, _kb)) = env.seller_and_buyer().await;

    // 1. Cross-border 0211:0 must be rejected at submission (strict 11-digit Italian VAT check).
    let (bad_code, bad_resp) = env.submit(&ka, &invoice_to(10, "0211:0"), None).await;
    assert_eq!(
        (bad_code, bad_resp["status"].as_str()),
        (422, Some("rejected")),
        "an invalid Italian VAT endpoint: {bad_resp}"
    );

    // 2. Inbound mls_sent_at backfilled before inbound mls_required so historical sent MLS rows do not page.
    let mk_hist_inbound = |state: &str| {
        let id = Uuid::new_v4();
        let state = state.to_string();
        let db = env.st.db.clone();
        async move {
            sqlx::query(
                "INSERT INTO documents (
                     id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                     request_sha256, payload, sbdh_instance_id, as4_message_id, retain_until,
                     mls_required, mls_sent_at, sandbox, created_at
                 ) VALUES (
                     $1, $2, 'inbound', $3, 'accepted', 'invoice', '0235:1001234567', '0235:1007654321',
                     'dt', 'proc', decode(repeat('aa', 32), 'hex'), '\\x01'::bytea, $4, $5,
                     now() + interval '2562 days', false, NULL, false, now() - interval '1 hour'
                 )",
            )
            .bind(id)
            .bind(cb)
            .bind(&state)
            .bind(Uuid::new_v4().to_string())
            .bind(format!("hist-{id}@peer.test"))
            .execute(&db)
            .await
            .unwrap();
            id
        }
    };
    // (a) Rejected inbound doc that already sent mls-RE (in peer_acceptances, job_history already pruned)
    let doc_a = mk_hist_inbound("rejected").await;
    sqlx::query(
        "INSERT INTO peer_acceptances (ref_id, transmission, as4_message_id, peer_ap, receipt, accepted_at)
         VALUES ($1, 'mls-RE', $2, 'PAE000333', '\\x01'::bytea, now() - interval '55 minutes')",
    )
    .bind(doc_a)
    .bind(format!("{doc_a}-mls-RE@asp.test"))
    .execute(&env.st.db)
    .await
    .unwrap();
    // (b) Rejected inbound doc with completed mls job in job_history (no peer_acceptances)
    let doc_b = mk_hist_inbound("rejected").await;
    sqlx::query(
        "INSERT INTO job_history (id, kind, ref_id, client_id, priority, attempts, max_attempts, reclaims,
                                  last_error, run_at, created_at, done_at)
         VALUES (990001, 'mls', $1, $2, 10, 1, 10, 0, NULL, now() - interval '55 minutes',
                 now() - interval '55 minutes', now() - interval '54 minutes')",
    )
    .bind(doc_b)
    .bind(cb)
    .execute(&env.st.db)
    .await
    .unwrap();
    // (c) Rejected inbound doc whose mls job exhausted with error (genuinely never sent!)
    let doc_c = mk_hist_inbound("rejected").await;
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, client_id, priority, attempts, max_attempts, last_error, run_at, done_at)
         VALUES ('mls', $1, $2, 10, 10, 10, 'peer down', now() - interval '55 minutes', now() - interval '50 minutes')",
    )
    .bind(doc_c)
    .bind(cb)
    .execute(&env.st.db)
    .await
    .unwrap();
    // (d) Inbound doc with peer_acceptances AND an open mls job still awaiting reconciliation
    let doc_d = mk_hist_inbound("received").await;
    sqlx::query(
        "INSERT INTO peer_acceptances (ref_id, transmission, as4_message_id, peer_ap, receipt, accepted_at)
         VALUES ($1, 'mls-AB', $2, 'PAE000333', '\\x01'::bytea, now() - interval '55 minutes')",
    )
    .bind(doc_d)
    .bind(format!("{doc_d}-mls-AB@asp.test"))
    .execute(&env.st.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, client_id, priority, max_attempts, run_at)
         VALUES ('mls', $1, $2, 10, 10, now() + interval '1 hour')",
    )
    .bind(doc_d)
    .bind(cb)
    .execute(&env.st.db)
    .await
    .unwrap();

    // (e) Rejected inbound docs of this release, whose sender's access point is gone for good or has refused the MLS: the
    // operator has ended it (`mls-end`).
    let doc_e = [mk_hist_inbound("rejected").await, mk_hist_inbound("rejected").await];
    let mut cfg = (*env.st.cfg).clone();
    cfg.cluster.mls_deadline = Duration::ZERO;
    let operator = fiscenvo_asp::AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    for (doc, refused) in doc_e.iter().zip([false, true]) {
        sqlx::query("UPDATE documents SET mls_required = true, created_at = now() WHERE id = $1")
            .bind(doc)
            .execute(&env.st.db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO jobs (kind, ref_id, max_attempts, last_error, done_at)
             VALUES ('mls', $1, 1500, 'gone', CASE WHEN $2 THEN now() END)",
        )
        .bind(doc)
        .bind(refused)
        .execute(&env.st.db)
        .await
        .unwrap();
        fiscenvo_asp::ops::cli(&operator, "mls-end", &[doc.to_string(), "gone for good".into()], "operator")
            .await
            .unwrap();
    }

    common::migrate("pasr_backfill_guards", None).await;

    let ended: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM documents WHERE id = ANY($1) AND NOT mls_required AND mls_sent_at IS NULL",
    )
    .bind(doc_e)
    .fetch_one(&env.st.db)
    .await
    .unwrap();
    assert_eq!(ended, 2, "doc_e: ended stays ended, and is not taken for sent");
    let (a_req, a_sent, a_out): (bool, Option<time::OffsetDateTime>, Option<String>) =
        sqlx::query_as("SELECT mls_required, mls_sent_at, mls_outcome FROM documents WHERE id = $1")
            .bind(doc_a)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(!a_req && a_sent.is_some() && a_out.as_deref() == Some("RE"), "doc_a must backfill mls_sent_at + RE");
    let (b_req, b_sent): (bool, Option<time::OffsetDateTime>) =
        sqlx::query_as("SELECT mls_required, mls_sent_at FROM documents WHERE id = $1")
            .bind(doc_b)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(!b_req && b_sent.is_some(), "doc_b must backfill mls_sent_at from job_history");
    let (c_req, c_sent): (bool, Option<time::OffsetDateTime>) =
        sqlx::query_as("SELECT mls_required, mls_sent_at FROM documents WHERE id = $1")
            .bind(doc_c)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(c_req && c_sent.is_none(), "doc_c exhausted mls must stay overdue");
    let (d_req, d_sent): (bool, Option<time::OffsetDateTime>) =
        sqlx::query_as("SELECT mls_required, mls_sent_at FROM documents WHERE id = $1")
            .bind(doc_d)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(d_req && d_sent.is_none(), "doc_d open mls job must stay open for send_mls reconciliation");
    let q = fiscenvo_asp::metrics::queue(&env.st.db, Duration::from_secs(15 * 60), Duration::from_secs(10 * 60))
        .await
        .unwrap();
    assert_eq!(q.mls_overdue, 2, "only doc_c and doc_d may count as overdue, not historical sent mls-RE rows");
    // Clean up open synthetic job on doc_d so it doesn't interfere with later worker rounds.
    sqlx::query("DELETE FROM jobs WHERE ref_id = $1").bind(doc_d).execute(&env.st.db).await.unwrap();

    // 3. tdd_withdraw_mls_rejected backfill requires unambiguous W attempt with mls_code='RE'.
    *env.c5.verdict.lock().unwrap() = Some(Code::Rejected);
    let (_, d_f2) = env.submit(&ka, &invoice_to(20, BUYER_C3), None).await;
    let id_f2 = d_f2["id"].as_str().unwrap().to_string();
    let u_f2 = Uuid::parse_str(&id_f2).unwrap();
    env.until("d_f2 sent and TDD(S) rejected", async || {
        let v = env.doc(&ka, &id_f2).await;
        v["state"] == "sent" && v["fta_state"] == "rejected"
    })
    .await;
    // Simulate in-flight TDD(W) persisted before HTTP POST while fta_state is still 'rejected' from TDD(S).
    let w_inst = Uuid::new_v4().to_string();
    let fake_w = env.st.blobs.put(&env.st.vault, &format!("doc:{id_f2}:tdd_withdraw"), b"<TaxData/>").await.unwrap();
    sqlx::query(
        "UPDATE documents
            SET mls_rejected = true, tdd_withdraw = $2, tdd_withdraw_instance_id = $3,
                tdd_withdraw_peer_ap = 'POP000773', tdd_withdraw_mls_rejected = false
          WHERE id = $1",
    )
    .bind(u_f2)
    .bind(&fake_w)
    .bind(&w_inst)
    .execute(&env.st.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tdd_attempts (document_id, attempt_no, kind, transmission_key, instance_id, peer_ap, xml, dispatched_at)
         VALUES ($1, 0, 'W', 'tdd-w', $2, 'POP000773', $3, now())",
    )
    .bind(u_f2)
    .bind(&w_inst)
    .bind(&fake_w)
    .execute(&env.st.db)
    .await
    .unwrap();
    // Routine migrate MUST NOT flip tdd_withdraw_mls_rejected = true for an in-flight W!
    common::migrate("pasr_backfill_guards", None).await;
    let w_rej_after_migrate: bool = sqlx::query_scalar("SELECT tdd_withdraw_mls_rejected FROM documents WHERE id = $1")
        .bind(u_f2)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(!w_rej_after_migrate, "migrate must not mark in-flight W as C5-rejected when only S was rejected");
    // Now C5 sends AP for w_inst -> MUST transition cleanly to 'withdrawn'!
    let (wap_h, wap_x) = mls_message("000773", &w_inst, Code::Accepted);
    assert_eq!(env.as4_send(&env.c5.creds, &wap_h, &wap_x, &new_message_id()).await.0, 200);
    assert_eq!(env.doc(&ka, &id_f2).await["fta_state"], "withdrawn");

    // Conversely, when tdd_attempts has explicit kind='W' AND mls_code='RE' on current instance_id, migrate repairs it.
    sqlx::query("UPDATE documents SET fta_state = 'rejected', tdd_withdraw_mls_rejected = false WHERE id = $1")
        .bind(u_f2)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("UPDATE tdd_attempts SET mls_code = 'RE' WHERE document_id = $1 AND instance_id = $2")
        .bind(u_f2)
        .bind(&w_inst)
        .execute(&env.st.db)
        .await
        .unwrap();
    common::migrate("pasr_backfill_guards", None).await;
    let w_rej_repaired: bool = sqlx::query_scalar("SELECT tdd_withdraw_mls_rejected FROM documents WHERE id = $1")
        .bind(u_f2)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(w_rej_repaired, "migrate must repair tdd_withdraw_mls_rejected when W attempt has mls_code='RE'");

    // The UAE's seven years are its documents': another country's keeps the date that RETENTION_YEARS gave it.
    for (id, party) in [(doc_a, "0235:1001234567"), (doc_b, "0192:991825827")] {
        let short = "UPDATE documents SET retain_until = created_at + interval '400 days', sender = $2, receiver = $2 WHERE id = $1";
        sqlx::query(short).bind(id).bind(party).execute(&env.st.db).await.unwrap();
    }
    common::migrate("pasr_backfill_guards", None).await;
    let kept = "SELECT (extract(epoch FROM retain_until - created_at) / 86400)::int8 FROM documents WHERE id = $1";
    let kept = async |id: Uuid| -> i64 { sqlx::query_scalar(kept).bind(id).fetch_one(&env.st.db).await.unwrap() };
    assert_eq!((kept(doc_a).await, kept(doc_b).await), (2562, 400));

    // 4. jobs::give_up for report_withdraw preserves 'accepted' and 'reported' without corrupting fta_state.
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    let (_, d_acc) = env.submit(&ka, &invoice_to(21, BUYER_C3), None).await;
    let id_acc = d_acc["id"].as_str().unwrap().to_string();
    let u_acc = Uuid::parse_str(&id_acc).unwrap();
    env.until("d_acc accepted", async || {
        let v = env.doc(&ka, &id_acc).await;
        v["state"] == "sent" && v["fta_state"] == "accepted"
    })
    .await;
    let sbdh_acc: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u_acc)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (mh_acc, mx_acc) = mls_message("000333", &sbdh_acc, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh_acc, &mx_acc, &new_message_id()).await.0, 200);
    // Exhaust report_withdraw via abandoned() -> give_up()
    sqlx::query(
        "UPDATE jobs SET attempts = max_attempts, locked_until = now() - interval '1 minute', run_at = now() - interval '1 minute'
          WHERE kind = 'report_withdraw' AND ref_id = $1 AND done_at IS NULL",
    )
    .bind(u_acc)
    .execute(&env.st.db)
    .await
    .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let v_acc = env.doc(&ka, &id_acc).await;
    assert_eq!(v_acc["fta_state"], "accepted", "give_up must NOT overwrite fta_state='accepted' with 'failed'");
    let ev_acc = v_acc["events"].as_array().unwrap();
    assert!(
        ev_acc.iter().any(|e| e["event"] == "note"
            && e["detail"].as_str().unwrap_or("").contains("Withdraw Tax Data Document delivery failed after retries")),
        "give_up must record audit note for failed withdraw: {ev_acc:?}"
    );
    assert!(!ev_acc.iter().any(|e| e["event"] == "fta_failed"), "must not emit fta_failed on accepted doc");
    // document-retry must still recover it via withdraw_failed -> withdrawn!
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id_acc))
        .await
        .expect("document-retry must recover failed withdraw while fta_state='accepted'");
    env.until("d_acc withdrawn after retry", async || env.doc(&ka, &id_acc).await["fta_state"] == "withdrawn").await;

    // Also verify 'reported' is preserved when report_withdraw gives up.
    *env.c5.verdict.lock().unwrap() = None;
    let (_, d_rep) = env.submit(&ka, &invoice_to(22, BUYER_C3), None).await;
    let id_rep = d_rep["id"].as_str().unwrap().to_string();
    let u_rep = Uuid::parse_str(&id_rep).unwrap();
    env.until("d_rep reported", async || {
        let v = env.doc(&ka, &id_rep).await;
        v["state"] == "sent" && v["fta_state"] == "reported"
    })
    .await;
    let sbdh_rep: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u_rep)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (mh_rep, mx_rep) = mls_message("000333", &sbdh_rep, Code::Rejected);
    assert_eq!(env.as4_send(&c3_creds, &mh_rep, &mx_rep, &new_message_id()).await.0, 200);
    sqlx::query(
        "UPDATE jobs SET attempts = max_attempts, locked_until = now() - interval '1 minute', run_at = now() - interval '1 minute'
          WHERE kind = 'report_withdraw' AND ref_id = $1 AND done_at IS NULL",
    )
    .bind(u_rep)
    .execute(&env.st.db)
    .await
    .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(env.doc(&ka, &id_rep).await["fta_state"], "reported", "give_up must NOT overwrite fta_state='reported'");
    *env.c5.verdict.lock().unwrap() = Some(Code::Accepted);
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id_rep))
        .await
        .expect("document-retry must recover failed withdraw while fta_state='reported'");
    env.until("d_rep withdrawn after retry", async || env.doc(&ka, &id_rep).await["fta_state"] == "withdrawn").await;

    // 5. A receipt for the repeat preserves computed ref_digests in peer_acceptances and documents. (A signed duplicate
    // notice instead of a receipt: real_world.rs.)
    let (_, d_dup) = env.submit(&ka, &invoice(23), None).await;
    let id_dup = d_dup["id"].as_str().unwrap().to_string();
    let u_dup = Uuid::parse_str(&id_dup).unwrap();
    env.until("d_dup sent", async || env.doc(&ka, &id_dup).await["state"] == "sent").await;
    // Simulate lost HTTP receipt: wipe local receipt + acceptance while receiving AP (env.as4) remembers MessageId.
    sqlx::query("DELETE FROM peer_acceptances WHERE ref_id = $1 AND transmission = 'document'")
        .bind(u_dup)
        .execute(&env.st.db)
        .await
        .unwrap();
    sqlx::query("UPDATE documents SET state = 'validated', receipt = NULL, sent_ref_digests = NULL WHERE id = $1")
        .bind(u_dup)
        .execute(&env.st.db)
        .await
        .unwrap();
    let cid_a: Uuid = sqlx::query_scalar("SELECT client_id FROM documents WHERE id = $1")
        .bind(u_dup)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO jobs (kind, ref_id, client_id, priority, max_attempts) VALUES ('send', $1, $2, 10, 10)")
        .bind(u_dup)
        .bind(cid_a)
        .execute(&env.st.db)
        .await
        .unwrap();
    env.until("d_dup recovered by its repeat", async || env.doc(&ka, &id_dup).await["state"] == "sent").await;
    let pa_digests: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT ref_digests FROM peer_acceptances WHERE ref_id = $1 AND transmission = 'document'")
            .bind(u_dup)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    let doc_digests: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT sent_ref_digests FROM documents WHERE id = $1")
            .bind(u_dup)
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(
        pa_digests.as_ref().and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()),
        "the repeat must persist non-empty ref_digests in peer_acceptances: {pa_digests:?}"
    );
    assert!(
        doc_digests.as_ref().and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()),
        "the repeat must persist non-empty sent_ref_digests on documents: {doc_digests:?}"
    );

    // 6. ENABLE_TDD_WITHDRAW=false defers report_withdraw while recording clock & allowing document-retry.
    let env_now = need_db!(
        setup_with("pasr_withdraw_gate", |cfg| {
            cfg.enable_tdd_withdraw = false;
            let fiscenvo_asp::config::Directory::Static { path } = &cfg.directory else { unreachable!() };
            let mut dir: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            dir[BUYER_C3] = json!({ "url": c3_as4, "cert_pem": c3_cert });
            let p = format!("{path}.pasr-withdraw-gate.json");
            std::fs::write(&p, dir.to_string()).unwrap();
            cfg.directory = fiscenvo_asp::config::Directory::Static { path: p };
        })
        .await
    );
    let ((_, ka_now), _) = env_now.seller_and_buyer().await;
    let (_, d_now) = env_now.submit(&ka_now, &invoice_to(24, BUYER_C3), None).await;
    let id_now = d_now["id"].as_str().unwrap().to_string();
    let u_now = Uuid::parse_str(&id_now).unwrap();
    env_now
        .until("d_now accepted", async || {
            let v = env_now.doc(&ka_now, &id_now).await;
            v["state"] == "sent" && v["fta_state"] == "accepted"
        })
        .await;
    let sbdh_now: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1")
        .bind(u_now)
        .fetch_one(&env_now.st.db)
        .await
        .unwrap();
    let (mh_now, mx_now) = mls_message("000333", &sbdh_now, Code::Rejected);
    assert_eq!(env_now.as4_send(&c3_creds, &mh_now, &mx_now, &new_message_id()).await.0, 200);
    let (mls_rej_now, w_req_at): (bool, Option<time::OffsetDateTime>) =
        sqlx::query_as("SELECT mls_rejected, tdd_withdraw_requested_at FROM documents WHERE id = $1")
            .bind(u_now)
            .fetch_one(&env_now.st.db)
            .await
            .unwrap();
    assert!(
        mls_rej_now && w_req_at.is_some(),
        "ENABLE_TDD_WITHDRAW=false must still stamp mls_rejected + tdd_withdraw_requested_at"
    );
    assert_eq!(
        env_now
            .count(&format!("SELECT count(*) FROM jobs WHERE kind = 'report_withdraw' AND ref_id = '{id_now}'"))
            .await,
        0,
        "ENABLE_TDD_WITHDRAW=false must NOT enqueue report_withdraw"
    );
    // Backdate tdd_withdraw_requested_at past 15m -> asp_fta_reports_overdue must flag it!
    sqlx::query("UPDATE documents SET tdd_withdraw_requested_at = now() - interval '20 minutes' WHERE id = $1")
        .bind(u_now)
        .execute(&env_now.st.db)
        .await
        .unwrap();
    let q_now =
        fiscenvo_asp::metrics::queue(&env_now.st.db, Duration::from_secs(15 * 60), Duration::from_secs(10 * 60))
            .await
            .unwrap();
    assert_eq!(q_now.fta_overdue, 1, "deferred withdrawal past SLA must surface in asp_fta_reports_overdue");
    // Once workers are upgraded, operator document-retry queues report_withdraw -> reaches withdrawn!
    fiscenvo_asp::cli::command(&env_now.st, "document-retry", std::slice::from_ref(&id_now))
        .await
        .expect("document-retry must queue deferred withdrawal once enabled");
    env_now
        .until("d_now withdrawn via document-retry", async || {
            env_now.doc(&ka_now, &id_now).await["fta_state"] == "withdrawn"
        })
        .await;

    // 7. Deferred withdraw where TDD was built but never dispatched on the wire (tdd_withdraw_requested_at set,
    //    tdd_peer_ap/tdd_dispatched_at NULL): document-retry must still pick it up and clear to not_required!
    let u_strand = Uuid::new_v4();
    let id_strand = u_strand.to_string();
    let strand_payload = env_now.st.vault.seal(&format!("doc:{u_strand}:payload"), invoice_to(25, BUYER_C3).as_bytes());
    let strand_tdd = env_now.st.vault.seal(&format!("doc:{u_strand}:tdd"), b"<TaxData/>");
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, mls_rejected, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, tdd, tdd_instance_id, tdd_withdraw_requested_at, retain_until)
         SELECT $1, client_id, 'outbound', 'failed', 'pending', true, 'invoice', sender, receiver, doctype, process, '\\x05', $2, $3, $4, $5, now() - interval '20 minutes', retain_until
           FROM documents WHERE id = $6",
    )
    .bind(u_strand)
    .bind(&strand_payload)
    .bind(Uuid::new_v4().to_string())
    .bind(&strand_tdd)
    .bind(Uuid::new_v4().to_string())
    .bind(u_now)
    .execute(&env_now.st.db)
    .await
    .unwrap();
    fiscenvo_asp::cli::command(&env_now.st, "document-retry", std::slice::from_ref(&id_strand))
        .await
        .expect("document-retry must recover stranded deferred withdrawal with tdd_withdraw_requested_at");
    env_now
        .until("stranded deferred withdrawal cleared to not_required", async || {
            env_now.doc(&ka_now, &id_strand).await["fta_state"] == "not_required"
        })
        .await;
    let w_req_cleared: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT tdd_withdraw_requested_at FROM documents WHERE id = $1")
            .bind(u_strand)
            .fetch_one(&env_now.st.db)
            .await
            .unwrap();
    assert!(w_req_cleared.is_none(), "report_withdraw must clear tdd_withdraw_requested_at on not_required");

    // 8. Exhausting a retried report_withdraw while fta_state = 'pending' must NOT overwrite fta_state to 'failed'.
    let u_pend = Uuid::new_v4();
    let id_pend = u_pend.to_string();
    let pend_payload = env_now.st.vault.seal(&format!("doc:{u_pend}:payload"), invoice_to(26, BUYER_C3).as_bytes());
    let pend_tdd = env_now.st.vault.seal(&format!("doc:{u_pend}:tdd"), b"<TaxData/>");
    let pend_rcpt = env_now.st.vault.seal(&format!("doc:{u_pend}:tdd_receipt"), b"<Receipt/>");
    sqlx::query(
        "INSERT INTO documents (id, client_id, direction, state, fta_state, mls_rejected, kind, sender, receiver, doctype, process, request_sha256, payload, sbdh_instance_id, tdd, tdd_instance_id, tdd_receipt, tdd_withdraw_requested_at, retain_until)
         SELECT $1, client_id, 'outbound', 'failed', 'pending', true, 'invoice', sender, receiver, doctype, process, '\\x06', $2, $3, $4, $5, $6, now(), retain_until
           FROM documents WHERE id = $7",
    )
    .bind(u_pend)
    .bind(&pend_payload)
    .bind(Uuid::new_v4().to_string())
    .bind(&pend_tdd)
    .bind(Uuid::new_v4().to_string())
    .bind(&pend_rcpt)
    .bind(u_now)
    .execute(&env_now.st.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (kind, ref_id, attempts, max_attempts, locked_until, run_at)
         VALUES ('report_withdraw', $1, 40, 40, now() - interval '1 minute', now() - interval '2 minutes')",
    )
    .bind(u_pend)
    .execute(&env_now.st.db)
    .await
    .unwrap();
    fiscenvo_asp::jobs::run_due(&env_now.st).await.unwrap();
    let v_pend = env_now.doc(&ka_now, &id_pend).await;
    assert_eq!(
        v_pend["fta_state"], "pending",
        "give_up on report_withdraw must never overwrite pending fta_state with failed"
    );
    assert!(
        v_pend["events"].as_array().unwrap().iter().any(|e| e["event"] == "note"
            && e["detail"].as_str().unwrap_or("").contains("Withdraw Tax Data Document delivery failed after retries")),
        "give_up on pending report_withdraw must record audit note"
    );
}
