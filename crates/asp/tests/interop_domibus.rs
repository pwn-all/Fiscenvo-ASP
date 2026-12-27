//! Interoperability with Domibus, the European Commission's eDelivery access point (Apache CXF + WSS4J), both ways,
//! under its own sample PMode (`tests/interop/domibus-env.sh up`: we are its `domibus-red`). Then
//! `DATABASE_URL_TEST=postgres://…/asp_test_x cargo test -p fiscenvo-asp --test interop_domibus -- --ignored`.
mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::*;
use fiscenvo_asp::config::{Service, Stage};
use peppol::as4;
use serde_json::json;
use uuid::Uuid;

/// Where Domibus's PMode sends the messages for us.
const OUR_PORT: u16 = 18482;
const EB: &str = as4::EB;

/// Passes Domibus's messages on to our access point and keeps them.
#[derive(Clone)]
struct Tap {
    to: String,
    seen: Arc<Mutex<Vec<String>>>,
}

async fn tap(
    State(t): State<Tap>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, [(&'static str, String); 1], String) {
    t.seen.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
    let ct = headers["content-type"].to_str().unwrap();
    let res = reqwest::Client::new().post(&t.to).header("Content-Type", ct).body(body.clone()).send().await.unwrap();
    let (status, ct) = (res.status(), res.headers()["content-type"].to_str().unwrap().to_string());
    (status, [("content-type", ct)], res.text().await.unwrap())
}

struct Domibus {
    http: reqwest::Client,
    url: String,
}

impl Domibus {
    /// A request to its web service plugin (what a corner 1 or 4 behind it uses).
    async fn plugin(&self, header: &str, body: &str) -> String {
        let xml = format!(
            "<soap:Envelope xmlns:soap=\"{}\" xmlns:eb=\"{EB}\" xmlns:w=\"http://eu.domibus.wsplugin/\"><soap:Header>{header}</soap:Header><soap:Body>{body}</soap:Body></soap:Envelope>",
            as4::S12
        );
        let res = self.http.post(format!("{}/services/wsplugin", self.url)).header("Content-Type", as4::SOAP_CT);
        let res = res.body(xml).send().await.unwrap();
        let (status, text) = (res.status(), res.text().await.unwrap());
        assert!(status.is_success(), "{status} {text}");
        text
    }

    /// Has Domibus send `payloads` (Content-ID, document) to us; its message id.
    async fn submit(&self, service: (&str, &str), action: &str, payloads: &[(&str, &str)]) -> String {
        let party = |side: &str, id: &str, role: &str| {
            format!(
                "<eb:{side}><eb:PartyId type=\"urn:oasis:names:tc:ebcore:partyid-type:unregistered\">{id}</eb:PartyId><eb:Role>{EB}{role}</eb:Role></eb:{side}>"
            )
        };
        let kind = if service.1.is_empty() { String::new() } else { format!(" type=\"{}\"", service.1) };
        let parts: String = payloads.iter().map(|(id, _)| format!("<eb:PartInfo href=\"cid:{id}\"><eb:PartProperties><eb:Property name=\"MimeType\">text/xml</eb:Property></eb:PartProperties></eb:PartInfo>")).collect();
        let values: String = payloads
            .iter()
            .map(|(id, xml)| {
                format!(
                    "<payload payloadId=\"cid:{id}\" contentType=\"text/xml\"><value>{}</value></payload>",
                    STANDARD.encode(xml)
                )
            })
            .collect();
        let answer = self
            .plugin(
                &format!(
                    "<eb:Messaging><eb:UserMessage><eb:PartyInfo>{}{}</eb:PartyInfo><eb:CollaborationInfo><eb:AgreementRef type=\"T1\">A1</eb:AgreementRef><eb:Service{kind}>{}</eb:Service><eb:Action>{action}</eb:Action></eb:CollaborationInfo><eb:MessageProperties><eb:Property name=\"originalSender\">{SELLER}</eb:Property><eb:Property name=\"finalRecipient\">{BUYER}</eb:Property></eb:MessageProperties><eb:PayloadInfo>{parts}</eb:PayloadInfo></eb:UserMessage></eb:Messaging>",
                    party("From", "domibus-blue", "sender"),
                    party("To", "domibus-red", "receiver"),
                    service.0,
                ),
                &format!("<w:submitRequest>{values}</w:submitRequest>"),
            )
            .await;
        between(&answer, "<messageID>", "</messageID>").to_string()
    }

    /// Until Domibus says `state` about its message `id`.
    async fn until(&self, env: &Env, id: &str, state: &str) {
        env.until(&format!("{id} {state}"), async || {
            let body = format!(
                "<w:statusRequestWithAccessPointRole><messageID>{id}</messageID><accessPointRole>SENDING</accessPointRole></w:statusRequestWithAccessPointRole>"
            );
            self.plugin("", &body).await.contains(state)
        })
        .await;
    }
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> &'a str {
    let from = text.find(open).unwrap_or_else(|| panic!("{open} in {text}")) + open.len();
    &text[from..from + text[from..].find(close).unwrap()]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker, Domibus (tests/interop/domibus-env.sh up) and DATABASE_URL_TEST"]
async fn domibus_and_we_exchange_documents() {
    let path = std::env::var("INTEROP_ENV").unwrap_or_else(|_| "/tmp/fiscenvo-asp-domibus/env".into());
    let peer: HashMap<String, String> = std::fs::read_to_string(path)
        .expect("run tests/interop/domibus-env.sh up")
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let encrypted = peer["ENCRYPTION"] == "true";
    // How a key is named in what Domibus signs and encrypts: the property its administrator sets.
    let key_reference = match peer["KEY_REFERENCE"].as_str() {
        "IssuerSerial" => "<ds:X509IssuerSerial>",
        "SKIKeyIdentifier" => "#X509SubjectKeyIdentifier\"",
        "DirectReference" => "<wsse:BinarySecurityToken ",
        other => panic!("{other}"),
    };
    let domibus = Domibus { http: reqwest::Client::new(), url: peer["DOMIBUS_URL"].clone() };

    // Its sample PMode from our side.
    let party = "urn:oasis:names:tc:ebcore:partyid-type:unregistered";
    let entry = json!([{
        "name": "domibus-blue",
        "url": format!("{}/services/msh", domibus.url),
        "cert_path": peer["DOMIBUS_CERT"],
        "party": { "value": "domibus-blue", "type": party },
        "own_party": { "value": "domibus-red", "type": party },
        "own_cert_path": peer["OUR_CERT"],
        "own_key_path": peer["OUR_KEY"],
        "agreement": { "value": "A1", "type": "T1" },
        "initiator_role": format!("{EB}sender"),
        "responder_role": format!("{EB}receiver"),
        "service": { "value": "bdx:noprocess", "type": "tc1" },
        "action": "TC1Leg1",
        "sign_only": !encrypted,
        "payload_id": "message",
        "payload_type": "text/xml",
        "participants": [BUYER, SELLER],
    }]);
    let file = std::env::temp_dir().join(format!("asp-domibus-{}.json", Uuid::new_v4()));
    std::fs::write(&file, entry.to_string()).unwrap();
    let partners = fiscenvo_asp::edelivery::load(&file.to_string_lossy(), Stage::Test, Service::All).unwrap();
    let env = setup_with("interop_domibus", |cfg| cfg.edelivery = partners).await.expect("DATABASE_URL_TEST");
    let ((_, seller), (_, buyer)) = env.seller_and_buyer().await;
    let tapped = Tap { to: env.as4.replace("/as4", "/edelivery/as4"), seen: Default::default() };
    let l = tokio::net::TcpListener::bind(("0.0.0.0", OUR_PORT)).await.unwrap();
    serve(l, Router::new().route("/edelivery/as4", post(tap)).with_state(tapped.clone()));

    // We send; Domibus verifies, decrypts, hands the document to its corner 4, and we take its receipt.
    let xml = invoice(1);
    let (code, d) = env.submit(&seller, &xml, None).await;
    assert_eq!(code, 202, "{d}");
    env.run_jobs().await;
    let id = d["id"].as_str().unwrap();
    let doc = env.doc(&seller, id).await;
    let errors: Vec<Option<String>> =
        sqlx::query_scalar("SELECT last_error FROM jobs").fetch_all(&env.st.db).await.unwrap();
    assert_eq!(doc["state"], "sent", "{errors:?} {doc}");
    let (message_id,): (String,) = sqlx::query_as("SELECT as4_message_id FROM documents WHERE direction = 'outbound'")
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let pending = "<w:listPendingMessagesRequest/>";
    env.until("corner 4's queue", async || domibus.plugin("", pending).await.contains(&message_id)).await;
    let got = domibus
        .plugin(
            "",
            &format!("<w:retrieveMessageRequest><messageID>{message_id}</messageID></w:retrieveMessageRequest>"),
        )
        .await;
    let value = between(&got, "<value>", "</value>").replace(|c: char| c.is_whitespace(), "");
    let delivered = String::from_utf8(STANDARD.decode(value).unwrap()).unwrap();
    let (header, inner) = peppol::sbdh::parse(&delivered).unwrap();
    assert_eq!(header.receiver.value, BUYER);
    assert!(inner.contains(between(&xml, "<cbc:UUID>", "</cbc:UUID>")));
    let res =
        env.http.get(format!("{}/v1/documents/{id}/evidence", env.api)).bearer_auth(&seller).send().await.unwrap();
    let receipt = res.text().await.unwrap();
    assert!(receipt.contains("NonRepudiationInformation") && receipt.contains(key_reference), "{receipt}");

    // Domibus sends, the bare document and one in an SBDH; it accepts our receipts.
    let sbd = |n: u32| peppol::sbdh::wrap(&invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string()), &invoice(n));
    for payload in [invoice(2), sbd(3)] {
        let id = domibus.submit(("bdx:noprocess", "tc1"), "TC1Leg1", &[("message", &payload)]).await;
        domibus.until(&env, &id, "ACKNOWLEDGED").await;
    }
    let (_, inbox) = env.get(&buyer, "/v1/documents?direction=inbound").await;
    let states: Vec<_> = inbox["items"].as_array().unwrap().iter().map(|d| d["state"].as_str().unwrap()).collect();
    assert_eq!(states, ["validated", "validated"], "{inbox}");
    {
        let seen = tapped.seen.lock().unwrap();
        for message in seen.iter() {
            // The signature's key and the encryption's.
            assert_eq!(message.matches(key_reference).count(), 1 + usize::from(encrypted), "{message}");
            assert_eq!(message.contains("EncryptedKey"), encrypted);
        }
    }

    // Its connection test, and a second payload: refused with a reason its operator reads.
    let test = domibus.submit((as4::TEST_SERVICE, ""), as4::TEST_ACTION, &[("message", "<test/>")]).await;
    domibus.until(&env, &test, "ACKNOWLEDGED").await;
    let two = [("message", &*invoice(4)), ("annex", "<annex/>")];
    let id = domibus.submit(("bdx:noprocess", "tc1"), "TC1Leg1", &two).await;
    domibus.until(&env, &id, "WAITING_FOR_RETRY").await;
    let body = format!(
        "<w:getErrorsRequestWithAccessPointRole><messageID>{id}</messageID><accessPointRole>SENDING</accessPointRole></w:getErrorsRequestWithAccessPointRole>"
    );
    let errors = domibus.plugin("", &body).await;
    assert!(errors.contains("EBMS_0010") && errors.contains("exactly one payload"), "{errors}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 2);
    // Peppol's statistics have the reports to the tax authority and none of these documents.
    assert_eq!(env.count("SELECT count(*) FROM transmissions WHERE doctype LIKE '%::Invoice##%'").await, 0);
}
