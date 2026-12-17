//! Interoperability with Oxalis-NG (a different AS4 stack: Apache CXF + WSS4J) running in Docker.
//! Start the peer with `tests/interop/oxalis-env.sh up`, then
//! `INTEROP_ENV=/tmp/fiscenvo-asp-interop/env cargo test -p peppol --test interop_oxalis -- --ignored`.

use std::collections::HashMap;

use peppol::as4::{self, Response, UserMessage};
use peppol::cert::{Cert, Credentials};
use peppol::sbdh::{self, Header, Id};

fn env() -> HashMap<String, String> {
    let path = std::env::var("INTEROP_ENV").unwrap_or_else(|_| "/tmp/fiscenvo-asp-interop/env".into());
    std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("{path} missing: run tests/interop/oxalis-env.sh up"))
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

pub const INVOICE_DOCTYPE: &str =
    "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1";

fn sbd(instance: &str) -> String {
    let h = Header {
        sender: Id::participant("0235:1000000001"),
        receiver: Id::participant("0235:1000000002"),
        document_type: Id::new("peppol-doctype-wildcard", INVOICE_DOCTYPE),
        process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
        instance_id: instance.into(),
        standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
        type_version: "2.1".into(),
        doc_type: "Invoice".into(),
        created: "2026-12-16T10:00:00Z".into(),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: None,
    };
    sbdh::wrap(
        &h,
        "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\" xmlns:cbc=\"urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2\"><cbc:CustomizationID>urn:peppol:pint:billing-1@ae-1</cbc:CustomizationID><cbc:ID>INV-INTEROP-1</cbc:ID></Invoice>",
    )
}

#[test]
#[ignore = "needs the Oxalis-NG peer (tests/interop/oxalis-env.sh up)"]
fn we_send_to_oxalis_and_verify_its_receipt() {
    let env = env();
    let read = |k: &str| std::fs::read_to_string(&env[k]).unwrap();
    let ours = Credentials::from_pem(&read("OUR_CERT"), &read("OUR_KEY")).unwrap();
    let theirs = Cert::from_pem(&read("OXALIS_CERT")).unwrap();
    let instance = uuid::Uuid::new_v4().to_string();
    let m = UserMessage {
        message_id: as4::new_id("asp.test"),
        timestamp: as4::now(),
        conversation_id: uuid::Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: "urn:peppol:bis:billing".into(),
        service_type: "cenbii-procid-ubl".into(),
        action: format!("peppol-doctype-wildcard::{INVOICE_DOCTYPE}"),
        original_sender: Id::participant("0235:1000000001"),
        final_recipient: Id::participant("0235:1000000002"),
    };
    let sent = as4::build_user_message(&ours, &theirs, &m, sbd(&instance).as_bytes(), "asp.test").unwrap();
    let res = reqwest::blocking::Client::new()
        .post(&env["OXALIS_URL"])
        .header("Content-Type", &sent.content_type)
        .header("MIME-Version", "1.0")
        .body(sent.body.clone())
        .send()
        .unwrap();
    let status = res.status();
    let ct = res.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let body = res.bytes().unwrap();
    eprintln!("HTTP {status} {ct}\n{}", String::from_utf8_lossy(&body));
    match as4::read_response(&ct, &body, &sent, &theirs).unwrap() {
        Response::Receipt { signer, .. } => assert_eq!(*signer, theirs),
        other => panic!("expected a receipt, got {other:?}"),
    }
    // Oxalis stored the document it decrypted.
    let found = std::fs::read_dir(&env["OXALIS_INBOUND"]).unwrap().flatten().any(|d| {
        walk(&d.path()).iter().any(|f| {
            std::fs::read_to_string(f).map(|s| s.contains(&instance) && s.contains("INV-INTEROP-1")).unwrap_or(false)
        })
    });
    assert!(found, "Oxalis did not store the payload");
}

fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
    if p.is_dir() {
        std::fs::read_dir(p).unwrap().flatten().flat_map(|e| walk(&e.path())).collect()
    } else {
        vec![p.to_path_buf()]
    }
}
