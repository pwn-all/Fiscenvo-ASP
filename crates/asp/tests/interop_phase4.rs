//! Interoperability with phase4 under its CEF profile (the EC's eDelivery AS4 1.x), both ways.
//! `tests/interop/phase4-env.sh up`, then
//! `DATABASE_URL_TEST=postgres://…/asp_test_x cargo test -p fiscenvo-asp --test interop_phase4 -- --ignored`.
mod common;

use std::collections::HashMap;

use common::*;
use fiscenvo_asp::config::{Service, Stage};
use serde_json::json;

const OUR_PORT: u16 = 18682;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker, the phase4 peer (tests/interop/phase4-env.sh up) and DATABASE_URL_TEST"]
async fn phase4_and_we_exchange_documents() {
    let path = std::env::var("INTEROP_ENV").unwrap_or_else(|_| "/tmp/fiscenvo-asp-phase4/env".into());
    let peer: HashMap<String, String> = std::fs::read_to_string(path)
        .expect("run tests/interop/phase4-env.sh up")
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let party = "urn:oasis:names:tc:ebcore:partyid-type:unregistered";
    let entry = json!([{
        "name": "phase4",
        "url": format!("{}/as4", peer["PHASE4_URL"]),
        "cert_path": peer["PHASE4_CERT"],
        "party": { "value": "phase4", "type": party },
        "own_party": { "value": "fiscenvo", "type": party },
        "own_cert_path": peer["OUR_CERT"],
        "own_key_path": peer["OUR_KEY"],
        "agreement": { "value": "urn:as4:agreement" },
        "bare": true,
        "compress": false,
        "participants": [BUYER, SELLER],
    }]);
    let file = std::env::temp_dir().join(format!("asp-phase4-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&file, entry.to_string()).unwrap();
    let partners = fiscenvo_asp::edelivery::load(&file.to_string_lossy(), Stage::Test, Service::All).unwrap();
    let env = setup_with("interop_phase4", |cfg| cfg.edelivery = partners).await.expect("DATABASE_URL_TEST");
    let ((_, seller), (_, buyer)) = env.seller_and_buyer().await;
    let l = tokio::net::TcpListener::bind(("0.0.0.0", OUR_PORT)).await.unwrap();
    serve(l, fiscenvo_asp::ap::as4_router(env.st.clone()));

    let xml = invoice(1);
    let (code, d) = env.submit(&seller, &xml, None).await;
    assert_eq!(code, 202, "{d}");
    env.run_jobs().await;
    let errors: Vec<Option<String>> =
        sqlx::query_scalar("SELECT last_error FROM jobs").fetch_all(&env.st.db).await.unwrap();
    let doc = env.doc(&seller, d["id"].as_str().unwrap()).await;
    assert_eq!(doc["state"], "sent", "{errors:?} {doc}");
    let got = env.http.get(format!("{}/received", peer["PHASE4_URL"])).send().await.unwrap().text().await.unwrap();
    assert_eq!(got, xml);

    let h = invoice_header(SELLER, BUYER, "");
    let mut n = 1;
    for key in ["BST_DIRECT_REFERENCE", "ISSUER_SERIAL", "SKI_KEY_IDENTIFIER"] {
        for gzip in ["true", "false"] {
            n += 1;
            let query = [
                ("url", format!("http://host.docker.internal:{OUR_PORT}/edelivery/as4").as_str()),
                ("key", key),
                ("gzip", gzip),
                ("doctypeScheme", &h.document_type.scheme),
                ("doctype", &h.document_type.value),
                ("processScheme", &h.process.scheme),
                ("process", &h.process.value),
                ("sender", SELLER),
                ("receiver", BUYER),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()));
            let url = reqwest::Url::parse_with_params(&format!("{}/send", peer["PHASE4_URL"]), &query).unwrap();
            let verdict = env.http.post(url).body(invoice(n)).send().await.unwrap().text().await.unwrap();
            assert!(verdict.starts_with("SUCCESS"), "{key} gzip={gzip}: {verdict}");
        }
    }
    let (_, inbox) = env.get(&buyer, "/v1/documents?direction=inbound").await;
    let states: Vec<_> = inbox["items"].as_array().unwrap().iter().map(|d| d["state"].as_str().unwrap()).collect();
    assert_eq!(states, ["validated"; 6], "{inbox}");
}
