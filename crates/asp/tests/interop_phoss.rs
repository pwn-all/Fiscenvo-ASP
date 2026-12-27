//! Interoperability with phase4 under the Peppol AS4 profile, as phoss AP runs it, both ways: phoss AP finds us as on the
//! network (SML DNS, our signed SMP answer), and each side answers the other's document with its MLS.
//! `tests/interop/phoss-env.sh up`, then
//! `DATABASE_URL_TEST=postgres://…/asp_test_x cargo test -p fiscenvo-asp --test interop_phoss -- --ignored`.
mod common;

#[allow(dead_code)]
#[path = "common/dns.rs"]
mod dns;

use std::collections::HashMap;

use common::*;
use peppol::sbdh::Id;
use serde_json::{Value, json};

/// The SML's zone of the Peppol test network, which phoss AP asks in its test stage.
const ZONE: &str = "participant.sml.test.tech.peppol.org";
const THEIRS: &str = "0235:1007654321";
const OURS: &str = "0235:1009876543";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker, phoss AP (tests/interop/phoss-env.sh up) and DATABASE_URL_TEST"]
async fn phoss_ap_and_we_exchange_documents() {
    let path = std::env::var("INTEROP_ENV").unwrap_or_else(|_| "/tmp/fiscenvo-asp-phoss/env".into());
    let peer: HashMap<String, String> = std::fs::read_to_string(path)
        .expect("run tests/interop/phoss-env.sh up")
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let pem = |name: &str| std::fs::read_to_string(&peer[name]).unwrap();
    let url = format!("http://host.docker.internal:{}", peer["OUR_PORT"]);
    // phoss AP has no SMP; everything else is looked up.
    let theirs = json!({ "url": format!("{}/as4", peer["PHOSS_URL"]), "cert_pem": pem("PHOSS_CERT") });
    let directory = std::env::temp_dir().join(format!("asp-phoss-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&directory, json!({ THEIRS: theirs, "0242:000002": theirs }).to_string()).unwrap();
    let env = setup_with("interop_phoss", |c| {
        c.directory = fiscenvo_asp::config::Directory::Static { path: directory.to_string_lossy().into() };
        c.ap_cert_pem = pem("OUR_CERT");
        c.ap_key_pem = Some(pem("OUR_KEY"));
        c.trust_any = false;
        c.ap_trust_roots_pem = Some(pem("CA_CERT"));
        c.ap_public_url = format!("{url}/as4");
        c.smp_public_url = Some(url.clone());
        c.smp_cert_pem = Some(pem("SMP_CERT"));
        c.smp_key_pem = Some(pem("SMP_KEY"));
        c.fta_reporting = false;
        c.cluster.mls_grace = std::time::Duration::ZERO;
    })
    .await
    .expect("DATABASE_URL_TEST");
    let l = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", peer["OUR_PORT"])).await.unwrap();
    serve(l, fiscenvo_asp::ap::as4_router(env.st.clone()).merge(fiscenvo_asp::ap::smp_router(env.st.clone())));
    let zone: dns::Zone = Default::default();
    for id in [OURS, "0242:000001"] {
        let name = peppol::smp::bdxl_name(&Id::participant(id), ZONE).to_ascii_lowercase();
        zone.lock().unwrap().insert(name, url.clone());
    }
    dns::dns_at(zone, &format!("0.0.0.0:{}", peer["DNS_PORT"])).await;

    let (client, key) = env.client("Falcon Trading", ALL).await;
    env.registered(client, SELLER).await;
    env.registered(client, OURS).await;

    // We send: phoss AP verifies, decrypts and hands the document over, and we take its receipt and its MLS.
    let (code, d) = env.submit(&key, &invoice_to(1, THEIRS), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    env.until("phoss AP's MLS", async || env.doc(&key, id).await["state"] == "delivered").await;

    // phoss AP sends; it takes our receipt and our MLS.
    let h = invoice_header(SELLER, OURS, "");
    let path = [&h.sender, &h.receiver, &h.document_type, &h.process].map(peppol::smp::encode);
    let api = format!("{}/api/outbound", peer["PHOSS_URL"]);
    let call = async |req: reqwest::RequestBuilder| -> Value {
        let res = req.header("X-Token", "interop-test-token").send().await.unwrap();
        let (status, text) = (res.status(), res.text().await.unwrap());
        assert!(status.is_success(), "{status} {text}");
        serde_json::from_str(&text).unwrap()
    };
    let sent = env.http.post(format!("{api}/submit/{}/AE", path.join("/"))).header("Content-Type", "application/xml");
    let sent = call(sent.body(invoice_to(2, OURS))).await;
    assert_eq!(sent["sendingResult"], "SUCCESS", "{sent}");
    let instance = sent["sbdhInstanceIdentifier"].as_str().unwrap();
    env.until("our MLS at phoss AP", async || {
        call(env.http.get(format!("{api}/status/{instance}"))).await["mlsStatus"] == "received_ab"
    })
    .await;
    let (_, inbox) = env.get(&key, "/v1/documents?direction=inbound").await;
    assert_eq!(inbox["items"][0]["state"], "validated", "{inbox}");
}
