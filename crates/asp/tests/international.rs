//! Participants of other countries and other Peppol specifications than PINT AE (`asp::spec`), and that neither
//! is a way around the UAE's rules. The whole way through an SMP is in tests/discovery.rs.
mod common;

use common::*;
use peppol::sbdh::{Header, Id};
use reqwest::Method as M;
use serde_json::json;
use uuid::Uuid;

/// The fixture participants, a Norwegian seller and an Austrian buyer in BIS Billing 3: (UAE key, foreign key).
async fn everyone(env: &Env) -> (String, String) {
    let ((_, uae), _) = env.seller_and_buyer().await;
    (uae, foreigners(env).await)
}

/// The Norwegian seller and the Austrian buyer in BIS Billing 3: their client's key.
async fn foreigners(env: &Env) -> String {
    let (client, key) = env.client("Nordic", ALL).await;
    for (value, country) in [(NO_SELLER, "NO"), (AT_BUYER, "AT")] {
        let id = env.registered(client, value).await;
        sqlx::query("UPDATE participants SET country = $2, specifications = '{bis-billing-3}' WHERE id = $1")
            .bind(id)
            .bind(country)
            .execute(&env.st.db)
            .await
            .unwrap();
    }
    key
}

fn bis_header(sender: &str, receiver: &str) -> Header {
    let mut h = invoice_header(sender, receiver, &Uuid::new_v4().to_string());
    h.document_type = Id::new(
        "busdox-docid-qns",
        &format!("urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##{BIS3}::2.1"),
    );
    h.process = Id::new("cenbii-procid-ubl", "urn:fdc:peppol.eu:2017:poacc:billing:01:1.0");
    h.country_c1 = Some("DE".into());
    h
}

/// A simulated inbound document of a sandbox account.
async fn simulated(env: &Env, key: &str, xml: String) -> (u16, serde_json::Value) {
    let res = env.http.post(format!("{}/v1/sandbox/inbound", env.api)).bearer_auth(key);
    let res = res.header("Content-Type", "application/xml").body(xml).send().await.unwrap();
    (res.status().as_u16(), res.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn participants_of_other_countries_name_their_country_and_specifications() {
    let env = need_db!(setup_with("intl_participants", international().await).await);
    let (client, key) = env.client("Nordic", ALL).await;
    let bis = json!(["bis-billing-3"]);
    for (identifier, country, specifications, mentions) in [
        (NO_SELLER, json!(null), bis.clone(), "country is required"),
        (NO_SELLER, json!("AE"), bis.clone(), "0235"),
        (NO_SELLER, json!("UK"), bis.clone(), "ISO 3166-1"),
        (NO_SELLER, json!("XI"), bis.clone(), "ISO 3166-1"),
        (NO_SELLER, json!("BR"), json!(null), "at least one"),
        (NO_SELLER, json!("NO"), json!([]), "at least one"),
        ("0192:991825828", json!("NO"), json!(null), "scheme 0192 is for 9 digits with their check digit"),
        (NO_SELLER, json!("FI"), json!(null), "a participant in Finland is identified by scheme 0216"),
        (NO_SELLER, json!("NO"), json!(["pint-ae"]), "pint-ae is not one of bis-billing-3"),
        (NO_SELLER, json!("NO"), json!(["pint-sg"]), "pint-sg is not one of bis-billing-3"),
        (NO_SELLER, json!("NO"), json!(["x"]), "not a specification"),
        ("0212:12345678", json!("FI"), bis.clone(), "identifier must be"),
        ("0242:000001", json!("NO"), bis.clone(), "identifier must be"),
        ("0235:123", json!("NO"), bis.clone(), "identifier must be"),
        ("9914:X%41", json!("AT"), bis.clone(), "identifier must be"),
        (SELLER, json!("AE"), bis.clone(), "pint-ae only"),
    ] {
        let body =
            json!({ "identifier": identifier, "name": "n", "country": country, "specifications": specifications });
        let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body.clone()).await;
        assert_eq!(code, 400, "{body}: {v}");
        assert!(v.to_string().contains(mentions), "{body}: {v}");
    }
    let body = json!({ "identifier": NO_SELLER, "name": "n", "country": "NO", "specifications": bis });
    let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
    assert_eq!((code, &v["specifications"], v["country"].as_str()), (201, &bis, Some("NO")), "{v}");
    let claim = v;
    let (code, v) = env.pcall(&key, M::POST, "/v1/participants", json!({ "identifier": SELLER, "name": "n" })).await;
    assert_eq!((code, &v["specifications"], v["country"].as_str()), (201, &json!(["pint-ae"]), Some("AE")), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM participants WHERE scheme = '0192'").await, 1);
    // Forms the PINT AE rules refuse in an endpoint, and the code list does not.
    for (identifier, country, specifications) in [
        // Left out: those of its country's preset that are exchanged here.
        ("0184:12345678", "DK", json!(null)),
        (&*format!("0225:{}", "a".repeat(130)), "FR", bis.clone()),
    ] {
        let body =
            json!({ "identifier": identifier, "name": "n", "country": country, "specifications": specifications });
        let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
        assert_eq!((code, &v["specifications"]), (201, &bis), "{v}");
    }
    // The operator who verifies the claim sees them.
    let pending = op(&env, "participant-pending", &[]).await;
    let row = pending.lines().map(|l| l.split('\t').collect::<Vec<_>>()).find(|c| c[1] == NO_SELLER).unwrap();
    let column = |name: &str| claim[name].as_str().unwrap();
    let client = format!("client {client} (Nordic)");
    let before = [column("id"), NO_SELLER, "n", &client, "partner -", column("created_at"), "evidence "];
    let lacks = "record lacks legal_id, legal_name, address, contact, proof_of_ownership, signatory, intermediaries, consent, agreement_date";
    assert_eq!(row, [&before[..], &["NO", "bis-billing-3", lacks]].concat(), "the old columns, then the new ones");
}

/// The operator turned a specification off after a participant asked for it: nobody is published with no document
/// type at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_is_registered_for_specifications_that_were_turned_off() {
    let mut env = need_db!(setup_with("intl_turned_off", international().await).await);
    let (_, key) = env.client("Nordic", ALL).await;
    let mut ids = vec![];
    for (value, country) in [(NO_SELLER, "NO"), (AT_BUYER, "AT")] {
        let body = json!({ "identifier": value, "name": "n", "country": country, "specifications": ["bis-billing-3"] });
        let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
        assert_eq!(code, 201, "{v}");
        ids.push(v["id"].as_str().unwrap().to_string());
    }
    let status = async |env: &Env, id: &str| {
        env.get(&key, &format!("/v1/participants/{id}")).await.1["status"].as_str().unwrap().to_string()
    };
    // With the smallest pool there is.
    let mut one = (*env.st.cfg).clone();
    one.database_url = url_for("intl_turned_off").unwrap().0;
    one.cluster.db_max_connections = 1;
    let one = fiscenvo_asp::AppState::connect(one, fiscenvo_asp::config::Service::Cli).await.unwrap();
    fiscenvo_asp::cli::command(&one, "participant-verify", &ids[..1]).await.unwrap();
    let both = env.st.cfg.clone();
    let mut uae_only = (*both).clone();
    uae_only.specifications = vec![&fiscenvo_asp::spec::PINT_AE];
    env.st.cfg = std::sync::Arc::new(uae_only);
    // The registration that waits is tried again, in case the service is only on its way to the new setting.
    env.until("tried", async || {
        env.count("SELECT count(*) FROM jobs WHERE kind = 'smp_register' AND attempts > 0 AND done_at IS NULL").await
            == 1
    })
    .await;
    assert_eq!(status(&env, &ids[0]).await, "pending");
    let file = std::env::temp_dir().join(format!("asp-migration-{}", Uuid::new_v4()));
    std::fs::write(&file, "key").unwrap();
    let file_path = file.to_string_lossy().into_owned();
    for args in [vec!["participant-verify", &ids[1]], vec!["participant-migrate-in", &ids[1], &file_path]] {
        let rest: Vec<String> = args[1..].iter().map(|a| a.to_string()).collect();
        let e = fiscenvo_asp::cli::command(&env.st, args[0], &rest).await.unwrap_err();
        assert!(e.contains("PEPPOL_SPECIFICATIONS has none of the participant's: bis-billing-3"), "{args:?}: {e}");
        assert_eq!(status(&env, &ids[1]).await, "unverified");
    }
    std::fs::remove_file(&file).unwrap();
    env.st.cfg = both;
    env.until("registered", async || status(&env, &ids[0]).await == "registered").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_specification_is_no_way_around_the_uae_rules() {
    let env = need_db!(setup_with("intl_uae", international().await).await);
    let (uae, foreign) = everyone(&env).await;
    let rule = |v: &serde_json::Value| v["errors"][0]["rule"].as_str().unwrap_or_default().to_string();
    // A UAE seller, whoever submits it, and a UAE seller a foreign buyer bills itself for.
    let (code, v) = env.submit(&uae, &bis_invoice(1, SELLER, AT_BUYER), None).await;
    assert_eq!((code, rule(&v)), (422, "asp-uae-issuer".into()), "{v}");
    let self_billed = bis_invoice(2, SELLER, AT_BUYER).replace("poacc:billing", "poacc:selfbilling");
    let (code, v) = env.submit(&foreign, &self_billed, None).await;
    assert_eq!((code, rule(&v)), (422, "asp-uae-issuer".into()), "{v}");
    // The buyer issues a self-billed one: a UAE buyer of a foreign seller.
    let self_billed = bis_invoice(2, "9930:DE1", BUYER).replace("poacc:billing", "poacc:selfbilling");
    let (code, v) = env.submit(&uae, &self_billed, None).await;
    assert_eq!((code, rule(&v)), (422, "asp-uae-issuer".into()), "{v}");
    // Each participant sends in its own specifications only.
    let foreign_pint_ae = invoice(3).replace("schemeID=\"0235\">1001234567", "schemeID=\"0192\">991825827");
    assert_eq!(env.submit(&foreign, &foreign_pint_ae, None).await.0, 422);
    let (code, v) = env.submit(&uae, &bis_invoice(4, NO_SELLER, AT_BUYER), None).await;
    assert_eq!(code, 403, "another client's participant: {v}");
    sqlx::query("UPDATE participants SET specifications = '{pint-sg}' WHERE value = $1")
        .bind(NO_SELLER)
        .execute(&env.st.db)
        .await
        .unwrap();
    assert_eq!(env.submit(&foreign, &bis_invoice(5, NO_SELLER, AT_BUYER), None).await.0, 403);
    // And receives in them only: anything else was not published for it.
    let peer = peppol::testpki::self_signed_credentials("PDE000222");
    let (_, answer) = env
        .as4_send(&peer, &bis_header("9930:DE1", BUYER), &bis_invoice(6, "9930:DE1", BUYER), &new_message_id())
        .await;
    assert!(answer.contains("NOT_SERVICED"), "{answer}");
    let mut wildcard = bis_header("9930:DE1", AT_BUYER);
    wildcard.document_type.scheme = "peppol-doctype-wildcard".into();
    let (_, answer) = env.as4_send(&peer, &wildcard, &bis_invoice(6, "9930:DE1", AT_BUYER), &new_message_id()).await;
    assert!(answer.contains("NOT_SERVICED"), "{answer}");
    let to_foreign = invoice_header(SELLER, AT_BUYER, &Uuid::new_v4().to_string());
    let (_, answer) = env.as4_send(&peer, &to_foreign, &invoice_to(7, AT_BUYER), &new_message_id()).await;
    assert!(answer.contains("NOT_SERVICED"), "{answer}");
    // An inbound BIS invoice of a UAE seller is refused, and is nothing for the FTA.
    let (_, answer) =
        env.as4_send(&peer, &bis_header(SELLER, AT_BUYER), &bis_invoice(8, SELLER, AT_BUYER), &new_message_id()).await;
    assert!(answer.contains("eb:Receipt"), "{answer}");
    let (state, fta): (String, String) =
        sqlx::query_as("SELECT state, fta_state FROM documents WHERE direction = 'inbound'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert_eq!((state.as_str(), fta.as_str()), ("rejected", "not_required"));
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'report'").await, 0);
    // PINT AE itself is untouched.
    let (code, v) = env.submit(&uae, &invoice(9), None).await;
    assert_eq!((code, v["pint_version"].is_string()), (202, true), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'report'").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_official_rules_decide_or_nothing_is_stored() {
    let mut env = need_db!(setup_with("intl_validator", international().await).await);
    let (_, key) = everyone(&env).await;
    let marked =
        |n, mark: &str| bis_invoice(n, NO_SELLER, AT_BUYER).replace("<cbc:Name>i<", &format!("<cbc:Name>{mark}<"));
    for mark in ["UNNAMED", "MISNAMED", "ACCEPTED"] {
        let (code, v) = env.submit(&key, &marked(1, mark), None).await;
        assert_eq!(code, 503, "no verdict on this specification: {v}");
    }
    let peer = peppol::testpki::self_signed_credentials("PDE000222");
    let inbound = marked(1, "UNNAMED").replace("schemeID=\"0192\">991825827", "schemeID=\"9930\">DE1");
    let (code, answer) = env.as4_send(&peer, &bis_header("9930:DE1", AT_BUYER), &inbound, &new_message_id()).await;
    assert_eq!(code, 503, "the sender tries again: {answer}");
    assert_eq!(env.count("SELECT (SELECT count(*) FROM documents) + (SELECT count(*) FROM as4_received)").await, 0);
    let (code, v) = env.submit(&key, &marked(2, "REFUSE"), None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("BR-01")), "{v}");
    let (code, v) = env.submit(&key, &bis_invoice(6, "0037:01234567", AT_BUYER), None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-ibt-034")), "{v}");
    // No removed scheme (0037), and no service provider, is a buyer.
    for (n, buyer) in [(4, "0037:01234567"), (5, "0242:000001")] {
        let (code, v) = env.submit(&key, &bis_invoice(n, NO_SELLER, buyer), None).await;
        assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-ibt-049")), "{v}");
    }
    let wrong_process = marked(3, "i").replace("billing:01:1.0", "billing:02:1.0");
    let (code, v) = env.submit(&key, &wrong_process, None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-process")), "{v}");
    let (code, v) = env.pcall(&key, M::GET, "/v1/lookup?participant=9914:x&specification=pint-sg", json!({})).await;
    assert_eq!(code, 400, "{v}");
    // Without a validation service, and without the rules in this process, there is no verdict either.
    env.st.cfg = std::sync::Arc::new(fiscenvo_asp::config::Config { validator_url: None, ..(*env.st.cfg).clone() });
    let verdict = fiscenvo_asp::pipeline::validate(&env.st, &bis_invoice(7, NO_SELLER, AT_BUYER), None).await;
    assert!(verdict.unwrap_err().0.contains("are not loaded"));
}

/// An answer's `issue_date` is a date, though the official rules of XRechnung and NLCIUS take whatever the XSD does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_issue_date_is_answered_and_found_without_its_time_zone() {
    let env = need_db!(setup_with("intl_issue_date", international().await).await);
    let (_, key) = everyone(&env).await;
    let zoned = bis_invoice(1, NO_SELLER, AT_BUYER).replace("</cbc:IssueDate>", "+01:00</cbc:IssueDate>");
    let (code, v) = env.submit(&key, &zoned, None).await;
    assert_eq!((code, v["issue_date"].as_str()), (202, Some("2026-12-15")), "{v}");
    let (_, v) = env.get(&key, "/v1/documents?issued_from=2026-12-15&issued_to=2026-12-15").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1, "{v}");
    let before_christ = bis_invoice(2, NO_SELLER, AT_BUYER).replace("<cbc:IssueDate>", "<cbc:IssueDate>-");
    let (code, v) = env.submit(&key, &before_christ, None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-issue-date")), "{v}");
}

/// A sandbox account tries the other specifications as a real one would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_account_exchanges_other_specifications() {
    let env = need_db!(setup_with("intl_sandbox", international().await).await);
    let (_, pkey) = env.partner("ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Nordic (test)").await;
    env.call(&key, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
    for (value, country) in [(NO_SELLER, "NO"), (AT_BUYER, "AT")] {
        let body = json!({ "identifier": value, "name": "n", "country": country, "specifications": ["bis-billing-3"] });
        assert_eq!(env.pcall(&key, M::POST, "/v1/participants", body).await.0, 201);
    }
    let (code, v) = env.submit(&key, &bis_invoice(1, NO_SELLER, AT_BUYER), None).await;
    assert_eq!((code, v["fta_state"].as_str()), (202, Some("not_required")), "{v}");
    let confirmed = v["id"].as_str().unwrap().to_string();
    let refused = bis_invoice(5, NO_SELLER, AT_BUYER).replace("<cbc:Name>i<", "<cbc:Name>REFUSE<");
    assert_eq!(env.submit(&key, &refused, None).await.0, 422);
    let (code, v) = env.submit(&key, &bis_invoice(7, NO_SELLER, AT_BUYER).replace(">0.00<", ">0,00<"), None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-amount")), "{v}");
    let from_uae = |xml: String| xml.replace("schemeID=\"0192\">991825827", "schemeID=\"0235\">1001234567");
    for (n, xml, state) in [
        (2, bis_invoice(2, "9930:DE1", AT_BUYER), "validated"),
        // Refused by the validation, whatever it says it is, and nothing for the FTA.
        (3, from_uae(bis_invoice(3, NO_SELLER, AT_BUYER)).replace("billing:3.0", "billing:9.0"), "rejected"),
        // Self-billing of a specification we do not exchange: the buyer is still the receiver.
        (6, bis_invoice(6, "9930:DE1", AT_BUYER).replace(BIS3, "urn:peppol:pint:selfbilling-1@my-1"), "rejected"),
    ] {
        let (code, v) = simulated(&env, &key, xml).await;
        assert_eq!(
            (code, v["state"].as_str(), v["fta_state"].as_str()),
            (202, Some(state), Some("not_required")),
            "{n}: {v}"
        );
    }
    assert_eq!(
        env.count("SELECT count(*) FROM jobs WHERE kind LIKE '%mls'").await,
        3,
        "accepted ones are confirmed too"
    );
    let accepted = "SELECT id::text FROM documents WHERE direction = 'inbound' AND state = 'validated'";
    let accepted: String = sqlx::query_scalar(accepted).fetch_one(&env.st.db).await.unwrap();
    // Its grace period is over.
    sqlx::query("UPDATE jobs SET run_at = now() WHERE ref_id = $1::uuid")
        .bind(&accepted)
        .execute(&env.st.db)
        .await
        .unwrap();
    env.until("MLS AB", async || env.doc(&key, &accepted).await["events"].to_string().contains("MLS AB")).await;
    let (code, v) = simulated(&env, &key, invoice_to(4, AT_BUYER)).await;
    assert_eq!(code, 403, "{v}");
    assert!(v.to_string().contains("does not receive pint-ae"), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'report'").await, 0);
    // No webhook ever said that a report is due: three documents each way, all with their first event.
    let updates = || -> Vec<serde_json::Value> {
        let hooks = env.hooks.lock().unwrap();
        let all = hooks.iter().map(|(_, body)| serde_json::from_slice(body).unwrap());
        all.filter(|v: &serde_json::Value| v["type"] == "document.updated").collect()
    };
    let received = || updates().iter().filter(|v| v["data"]["event"] == "received").count();
    env.until("webhooks", async || received() == 6).await;
    assert!(updates().iter().all(|v| v["data"]["fta_state"] == "not_required"), "{:?}", updates());
    assert_eq!(env.doc(&key, &confirmed).await["state"], "delivered");
    // No document of these specifications has a UUID: the refusal of a number sent twice names none.
    let (code, v) = env.submit(&key, &bis_invoice(1, NO_SELLER, AT_BUYER), None).await;
    assert_eq!((code, v.to_string().contains("UUID")), (409, false), "{v}");
}

/// With MLS_TYPE=FAILURE_ONLY the simulated network answers a refused document of another specification only, both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_account_gets_refusals_only_where_the_service_asks_for_no_more() {
    let international = international().await;
    let env = setup_with("intl_failure_only", |c| {
        international(c);
        c.mls_type = "FAILURE_ONLY".into();
    });
    let env = need_db!(env.await);
    let (_, pkey) = env.partner("ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Nordic (test)").await;
    for (value, country) in [(NO_SELLER, "NO"), (AT_BUYER, "AT")] {
        let body = json!({ "identifier": value, "name": "n", "country": country, "specifications": ["bis-billing-3"] });
        assert_eq!(env.pcall(&key, M::POST, "/v1/participants", body).await.0, 201);
    }
    let open = "SELECT count(*) FROM jobs WHERE done_at IS NULL AND kind IN ('send', 'sim_mls')";
    for (n, buyer, state) in [(1, AT_BUYER, "sent"), (4, fiscenvo_asp::sandbox::RECEIVER_REJECTS, "failed")] {
        let (_, v) = env.submit(&key, &bis_invoice(n, NO_SELLER, buyer), None).await;
        env.until("answered", async || env.count(open).await == 0).await;
        let d = env.doc(&key, v["id"].as_str().unwrap()).await;
        assert_eq!((d["state"].as_str(), d.to_string().contains("MLS RE")), (Some(state), state == "failed"), "{d}");
    }
    for (n, name, state) in [(2, "i", "validated"), (3, "REFUSE", "rejected")] {
        let xml = bis_invoice(n, "9930:DE1", AT_BUYER).replace("<cbc:Name>i<", &format!("<cbc:Name>{name}<"));
        let (code, v) = simulated(&env, &key, xml).await;
        assert_eq!((code, v["state"].as_str()), (202, Some(state)), "{v}");
        assert_eq!(v["errors"].to_string().contains("BR-01"), state == "rejected", "{v}");
        let answers =
            format!("SELECT count(*) FROM jobs WHERE kind LIKE '%mls' AND ref_id = '{}'", v["id"].as_str().unwrap());
        assert_eq!(env.count(&answers).await, i64::from(state == "rejected"), "{state}");
        env.run_jobs().await;
        let d = env.doc(&key, v["id"].as_str().unwrap()).await;
        assert_eq!(d["events"].to_string().contains("MLS RE"), state == "rejected", "{d}");
    }
}

/// A service that was never one for the UAE: its specifications go both ways, and PINT AE is refused by name (its
/// rules do not run there).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_pint_ae_only_the_other_specifications_are_exchanged() {
    let international = international().await;
    let env = setup_with("intl_only", |c| {
        international(c);
        c.specifications = fiscenvo_asp::spec::parse_list(["bis-billing-3", "pint-jp"].into_iter()).unwrap();
        // The Norwegian company is with us, as the fixtures' buyer.
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        peers[NO_SELLER] = peers[BUYER].clone();
        std::fs::write(path, peers.to_string()).unwrap();
    });
    let env = need_db!(env.await);
    let key = foreigners(&env).await;
    let (code, v) = env.submit(&key, &bis_invoice(1, AT_BUYER, NO_SELLER), None).await;
    assert_eq!(
        (code, v["state"].as_str(), v["fta_state"].as_str()),
        (202, Some("validated"), Some("not_required")),
        "{v}"
    );
    let peer = peppol::testpki::self_signed_credentials("PDE000222");
    let inbound = bis_invoice(2, "9930:DE1", AT_BUYER);
    let (_, answer) = env.as4_send(&peer, &bis_header("9930:DE1", AT_BUYER), &inbound, &new_message_id()).await;
    assert!(answer.contains("eb:Receipt"), "{answer}");
    // That one, and ours once the worker has sent it.
    let received = "SELECT count(*) FROM documents WHERE direction = 'inbound' AND state = 'validated' AND fta_state = 'not_required'";
    assert_eq!(env.count(received).await, 1);
    let sent = v["id"].as_str().unwrap();
    env.until("sent", async || env.doc(&key, sent).await["state"] == "sent").await;
    assert_eq!(env.count(received).await, 2);
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind LIKE 'report%'").await, 0);
    // An identifier has no case: as sender and as receiver, one end user in the statistics.
    let user = format!("SELECT count(DISTINCT direction) FROM transmissions WHERE end_user = lower('{AT_BUYER}')");
    assert_eq!(env.count(&user).await, 2);

    let (code, v) = env.submit(&key, &invoice(1), None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-specification")), "{v}");
    assert!(v["errors"][0]["message"].as_str().unwrap().ends_with("is not of bis-billing-3, pint-jp"), "{v}");
    let japan = "/v1/lookup?participant=0188:1234567890123&specification=pint-jp&document=credit_note";
    let (code, v) = env.get(&key, japan).await;
    assert_eq!((code, v.to_string().contains("pint-jp has no such document")), (400, true), "{v}");
    // Each specification is validated by its own rules.
    sqlx::query("UPDATE participants SET specifications = '{pint-jp}' WHERE value = $1")
        .bind(AT_BUYER)
        .execute(&env.st.db)
        .await
        .unwrap();
    let japanese = bis_invoice(3, AT_BUYER, NO_SELLER)
        .replace(BIS3, "urn:peppol:pint:billing-1@jp-1")
        .replace("urn:fdc:peppol.eu:2017:poacc:billing:01:1.0", "urn:peppol:bis:billing");
    let misnamed = japanese.replace("<cbc:Name>i<", "<cbc:Name>MISNAMED<");
    assert_eq!(env.submit(&key, &misnamed, None).await.0, 503);
    let (code, v) = env.submit(&key, &japanese, None).await;
    assert_eq!((code, v["document_type"].to_string().contains("@jp-1")), (202, true), "{v}");
}

/// A document submitted before migration 0035 has no country of its sender: its participant's goes into the
/// envelope, or the UAE's (every sender was from there) once the participant is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_from_before_the_upgrade_goes_out_under_its_participants_country() {
    let env = need_db!(setup("intl_upgrade").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let country = async |n: u32, participant: &str| -> String {
        let (code, v) = env.submit(&key, &invoice(n), None).await;
        assert_eq!(code, 202, "{v}");
        sqlx::query("UPDATE documents SET sender_country = NULL").execute(&env.st.db).await.unwrap();
        let change = format!("UPDATE participants SET {participant} WHERE value = '{SELLER}'");
        sqlx::query(sqlx::AssertSqlSafe(change)).execute(&env.st.db).await.unwrap();
        // As we recorded it, and as the envelope told the buyer's access point (us too).
        let mut told = vec![];
        for way in ["tx", "rx"] {
            let rows = format!("FROM transmissions WHERE direction = '{way}' AND doctype LIKE '%Invoice-2%'");
            env.until(way, async || env.count(&format!("SELECT count(*) {rows}")).await == i64::from(n)).await;
            let last = format!("SELECT c1_country {rows} ORDER BY id DESC LIMIT 1");
            told.push(sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(last)).fetch_one(&env.st.db).await.unwrap());
        }
        assert_eq!(told[0], told[1]);
        told.remove(0)
    };
    assert_eq!(country(1, "country = 'OM'").await, "OM");
    assert_eq!(country(2, "status = 'deleted'").await, "AE");
}

/// The default service: every other specification is refused by PINT AE's rules, as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn by_default_only_pint_ae_is_exchanged() {
    let env = need_db!(setup("intl_default").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let my = invoice(1)
        .replace("pint:billing-1@ae-1", "pint:selfbilling-1@my-1")
        .replace("urn:peppol:bis:billing", "urn:peppol:bis:selfbilling");
    for xml in [bis_invoice(1, SELLER, BUYER), my] {
        let (code, v) = env.submit(&key, &xml, None).await;
        assert_eq!(code, 422, "{v}");
        assert!(v.to_string().contains("aligned-ibrp-001-ae"), "{v}");
    }
    let body = json!({ "identifier": NO_SELLER, "name": "n", "country": "NO", "specifications": ["bis-billing-3"] });
    let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
    assert_eq!(code, 400, "{v}");
    assert!(v.to_string().contains("identifier must be 0235:"), "{v}");
    // A simulated one arrives as ever, under the wildcard scheme, and is refused.
    let (_, pkey) = env.partner("ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Oasis (test)").await;
    let (code, v) = simulated(&env, &key, bis_invoice(2, NO_SELLER, SELLER)).await;
    assert_eq!((code, v["state"].as_str()), (202, Some("rejected")), "{v}");
    assert!(v["document_type"].as_str().unwrap().starts_with("peppol-doctype-wildcard::"), "{v}");
}

/// Leaving PINT AE out ends every report, resubmission and withdrawal: refused once there was a UAE participant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pint_ae_stays_on_once_there_was_a_uae_participant() {
    use fiscenvo_asp::{AppState, config::Service};
    let env = need_db!(setup_with("intl_duties", international().await).await);
    let (service, _) = url_for("intl_duties").unwrap();
    let mut cfg = (*env.st.cfg).clone();
    cfg.database_url = service;
    cfg.specifications.retain(|s| !s.is_uae());
    // A sandbox account's participant is no duty, once its simulated report is done.
    let (_, pkey) = env.partner("ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let (_, simulated) = env.submit(&key, &invoice(1), None).await;
    for kind in ["report_withdraw", "report"] {
        let change = "UPDATE jobs SET kind = $1 WHERE kind LIKE 'report%'";
        assert_eq!(sqlx::query(change).bind(kind).execute(&env.st.db).await.unwrap().rows_affected(), 1);
        assert!(AppState::connect(cfg.clone(), Service::Worker).await.is_err(), "{kind}");
    }
    sqlx::query("UPDATE jobs SET done_at = now() WHERE kind = 'report'").execute(&env.st.db).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE done_at IS NULL AND kind = 'send'").await, 1);
    // Nor are participants of other countries.
    foreigners(&env).await;
    let older = AppState::connect(cfg.clone(), Service::Worker).await.unwrap();
    sqlx::query("UPDATE jobs SET done_at = now()").execute(&env.st.db).await.unwrap();
    // Nor does the operator's retry queue a report nobody would take.
    sqlx::query("UPDATE documents SET fta_state = 'rejected', fta_mls_rejected = true")
        .execute(&env.st.db)
        .await
        .unwrap();
    let id = Uuid::parse_str(simulated["id"].as_str().unwrap()).unwrap();
    assert!(fiscenvo_asp::pipeline::retry(&older, id).await.unwrap().is_empty());
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE done_at IS NULL").await, 0);
    // PINT AE is turned on: a worker still without it leaves the reports to those that have it.
    let ((_, key), _) = env.seller_and_buyer().await;
    assert_eq!(env.submit(&key, &invoice(1), None).await.0, 202);
    let claimed = async |st| -> Vec<String> {
        fiscenvo_asp::jobs::claim(st, 9).await.unwrap().into_iter().map(|j| j.kind).collect()
    };
    for (kind, taken) in [("report_withdraw", vec!["send"]), ("report", vec![])] {
        let change = "UPDATE jobs SET kind = $1 WHERE kind LIKE 'report%' AND done_at IS NULL";
        assert_eq!(sqlx::query(change).bind(kind).execute(&env.st.db).await.unwrap().rows_affected(), 1);
        assert_eq!(claimed(&older).await, taken, "{kind}");
    }
    assert_eq!(claimed(&env.st).await, ["report"]);
    sqlx::query("UPDATE jobs SET done_at = now()").execute(&env.st.db).await.unwrap();
    for status in ["registered", "deleted", "unverified"] {
        sqlx::query("UPDATE participants SET status = $1 WHERE status <> 'sandbox'")
            .bind(status)
            .execute(&env.st.db)
            .await
            .unwrap();
        let refused = AppState::connect(cfg.clone(), Service::Worker).await.err().unwrap_or_default();
        assert!(refused.contains("keep pint-ae"), "{status}: {refused}");
    }
}

/// Who a document is between, how much it asks for and by when: in the answer to its submission, in the list, in the
/// document and in the webhook of a received one, of each specification and in both directions, and nowhere in clear.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_view_says_who_and_how_much() {
    let international = international().await;
    let env = setup_with("intl_overview", |c| {
        international(c);
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        peers[AT_BUYER] = peers[BUYER].clone();
        std::fs::write(path, peers.to_string()).unwrap();
    });
    let env = need_db!(env.await);
    let ((_, uae), (_, uae_buyer)) = env.seller_and_buyer().await;
    let foreign = foreigners(&env).await;
    for key in [&uae_buyer, &foreign] {
        let (code, v) = env.call(key, M::PUT, "/v1/webhook", Some(json!({ "url": env.hook_url }))).await;
        assert_eq!(code, 200, "{v}");
    }
    let overview = |v: &serde_json::Value| {
        json!(["seller_name", "buyer_name", "currency", "amount_due", "due_date"].map(|field| v[field].clone()))
    };
    // (A name that would fill every list, and a credit note, whose due date is with its payment.)
    let long =
        bis_invoice(1, NO_SELLER, AT_BUYER).replace(">AccountingCustomerParty<", &format!(">{}<", "É".repeat(300)));
    let mut credit: serde_json::Value = serde_json::from_str(&fixture("../json/bis-credit-note.json")).unwrap();
    (credit["seller"]["endpoint"], credit["buyer"]["endpoint"]) = (json!(NO_SELLER), json!(AT_BUYER));
    let credit = fiscenvo_asp::json_doc::prepare(credit.to_string().as_bytes(), usize::MAX).unwrap().xml;
    let falcon = json!(["Falcon Trading L.L.C", "Oasis Retail LLC", "AED", "1050.00", "2027-01-14"]);
    let cut = json!(["AccountingSupplierParty", "É".repeat(200), "EUR", "100.00", "2027-01-15"]);
    let chair = json!(["Kantoor Plus BV", "Het Anker NV", "EUR", "213.23", "2027-01-14"]);
    for (xml, from, to, expected) in
        [(invoice(1), &uae, &uae_buyer, falcon), (long, &foreign, &foreign, cut), (credit, &foreign, &foreign, chair)]
    {
        let (code, sent) = env.submit(from, &xml, None).await;
        assert_eq!((code, overview(&sent)), (202, expected.clone()), "{sent}");
        let id = sent["id"].as_str().unwrap();
        env.until("sent", async || env.doc(from, id).await["state"] == "sent").await;
        assert_eq!(overview(&env.doc(from, id).await), expected);
        for (key, direction) in [(from, "outbound"), (to, "inbound")] {
            let page = format!("/v1/documents?direction={direction}&number={}", sent["number"].as_str().unwrap());
            let (_, page) = env.get(key, &page).await;
            assert_eq!(page["items"].as_array().unwrap().len(), 1, "{page}");
            assert_eq!(overview(&page["items"][0]), expected, "{direction}");
        }
        env.until("the webhook", async || {
            env.hooks.lock().unwrap().iter().any(|(_, body)| {
                let event: serde_json::Value = serde_json::from_slice(body).unwrap();
                event["type"] == "document.received" && overview(&event["data"]) == expected
            })
        })
        .await;
    }
    let clear = "SELECT count(*) FROM documents
                  WHERE overview IS NULL OR position(convert_to('Trading', 'UTF8') IN overview) > 0";
    assert_eq!(env.count(clear).await, 0);
    // One that was refused has none, nor one stored before; and one that cannot be opened takes nothing else away.
    let none = json!([null, null, null, null, null]);
    let refused = bis_invoice(9, NO_SELLER, AT_BUYER).replace("<cbc:Name>i<", "<cbc:Name>REFUSE<");
    let (code, v) = env.submit(&foreign, &refused, None).await;
    assert_eq!((code, overview(&v)), (422, none.clone()), "{v}");
    for stored in ["NULL", "'\\x00'"] {
        let sql = format!("UPDATE documents SET overview = {stored}");
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&env.st.db).await.unwrap();
        let (code, page) = env.get(&uae, "/v1/documents").await;
        let document = &page["items"][0];
        assert_eq!((code, overview(document), &document["errors"]), (200, none.clone(), &json!([])), "{page}");
    }
}
