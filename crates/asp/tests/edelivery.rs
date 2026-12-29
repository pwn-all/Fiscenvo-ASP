//! Partners outside Peppol (`asp::edelivery`): documents both ways, that nothing of Peppol's (MLS, its reporting)
//! happens for them while the tax authority still gets its reports, and that the two AS4 paths do not mix. Against Domibus: tests/interop/domibus-env.sh.
mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::post;
use common::fault::{self, Fault, Proxy};
use common::*;
use fiscenvo_asp::config::{Service, Stage};
use fiscenvo_asp::{AppState, edelivery, jobs};
use peppol::as4::{self, Limits, Partner, Pmode, UserMessage};
use peppol::cert::Credentials;
use peppol::sbdh::{self, Id};
use peppol::testpki::self_signed;
use serde_json::{Value, json};
use uuid::Uuid;

/// The partner's access point: its key, its idea of the processing mode, and what it received.
#[derive(Clone)]
struct Blue {
    creds: Arc<Credentials>,
    pmode: Arc<Pmode>,
    got: Arc<Mutex<Vec<(UserMessage, String)>>>,
    /// While true, it refuses every message for good.
    refuses: Arc<AtomicBool>,
}

impl Blue {
    /// Blue as the mirror image of what `own_cert` (us) configured with [`entry`].
    fn new(creds: Credentials, own_cert: &str) -> Blue {
        let pmode = Pmode {
            agreement: Some(("A1".into(), "T1".into())),
            partner: Some(Partner {
                own: Id::new("urn:type", "blue"),
                party: Id::new("urn:type", "us"),
                cert: peppol::cert::Cert::from_pem(own_cert).unwrap(),
                encrypt: true,
                compress: true,
                payload_id: None,
                payload_type: None,
            }),
            ..as4::PEPPOL.clone()
        };
        Blue { creds: Arc::new(creds), pmode: Arc::new(pmode), got: Default::default(), refuses: Default::default() }
    }

    fn router(self) -> Router {
        Router::new().route("/msh", post(blue)).with_state(self)
    }

    /// A message to us: `xml` as it stands, from [`SELLER`] to `receiver`.
    fn message(&self, id: &str, receiver: &str, service: (&str, &str), action: &str, xml: &str) -> as4::Sent {
        self.message_from(SELLER, id, receiver, service, action, xml)
    }

    fn message_from(
        &self,
        sender: &str,
        id: &str,
        receiver: &str,
        service: (&str, &str),
        action: &str,
        xml: &str,
    ) -> as4::Sent {
        let meta = UserMessage {
            message_id: id.into(),
            timestamp: as4::now(),
            conversation_id: "c".into(),
            from_party: String::new(),
            to_party: String::new(),
            service: service.0.into(),
            service_type: service.1.into(),
            action: action.into(),
            original_sender: Id::new("", sender),
            final_recipient: Id::new("", receiver),
        };
        let us = &self.pmode.partner.as_ref().unwrap().cert;
        as4::build_user_message_in(&self.pmode, &self.creds, us, &meta, xml.as_bytes(), "blue.test").unwrap()
    }
}

async fn blue(State(b): State<Blue>, headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let ct = headers["content-type"].to_str().unwrap();
    let answer = match as4::receive_in(&b.pmode, ct, &body, &b.creds, &|_| Ok(()), Limits::default()) {
        Ok(i) if b.refuses.load(Ordering::Relaxed) => {
            let e = as4::EbmsError::value_inconsistent("refused");
            as4::build_error(&b.creds, Some(&i.meta.message_id), &e, "blue.test")
        }
        Ok(i) => {
            b.got.lock().unwrap().push((i.meta.clone(), String::from_utf8(i.sbd).unwrap()));
            as4::build_receipt(&b.creds, &i.meta.message_id, &i.signed_references, "blue.test")
        }
        Err(r) => as4::build_error(&b.creds, r.ref_to.as_deref(), &r.error, "blue.test"),
    };
    ([("content-type", as4::SOAP_CT)], answer)
}

/// An entry of the partner file, as docs/CONFIGURATION.md describes it. The seller sends through the partner in some tests
/// and is a client here in others.
fn entry(url: &str, cert_path: &str) -> Value {
    json!({
        "name": "blue",
        "url": url,
        "cert_path": cert_path,
        "party": { "value": "blue", "type": "urn:type" },
        "own_party": { "value": "us", "type": "urn:type" },
        "agreement": { "value": "A1", "type": "T1" },
        "participants": [BUYER, SELLER],
    })
}

struct Files(std::path::PathBuf);

impl Files {
    fn new() -> Files {
        let dir = std::env::temp_dir().join(format!("asp-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Files(dir)
    }
    fn write(&self, name: &str, content: &str) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    }
    fn load(&self, entries: &Value) -> Result<Vec<Arc<edelivery::Partner>>, String> {
        edelivery::load(&self.write("partners.json", &entries.to_string()), Stage::Test, Service::All)
    }
}

/// The usual environment with Blue as a partner that reaches [`BUYER`]; `change` edits its entry.
async fn setup_blue(schema: &str, change: impl FnOnce(&mut Value)) -> Option<(Env, Blue)> {
    let (l, url) = bind().await;
    let (cert, key) = self_signed("blue-ap");
    let files = Files::new();
    let mut e = entry(&format!("{url}/msh"), &files.write("blue.pem", &cert));
    change(&mut e);
    let partners = files.load(&json!([e])).unwrap();
    let env = setup_with(schema, |cfg| cfg.edelivery = partners).await?;
    let blue = Blue::new(Credentials::from_pem(&cert, &key).unwrap(), &env.ap_cert_pem);
    serve(l, blue.clone().router());
    Some((env, blue))
}

impl Blue {
    async fn send(&self, env: &Env, sent: &as4::Sent) -> (u16, String) {
        let url = env.as4.replace("/as4", "/edelivery/as4");
        let res = env.http.post(url).header("Content-Type", &sent.content_type).body(sent.body.clone()).send().await;
        let res = res.unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    }

    async fn receipted(&self, env: &Env, sent: &as4::Sent) {
        let (status, body) = self.send(env, sent).await;
        let us = &self.pmode.partner.as_ref().unwrap().cert;
        let read = as4::read_response(as4::SOAP_CT, body.as_bytes(), sent, us);
        assert!(status == 200 && matches!(read, Ok(as4::Response::Receipt { .. })), "{status} {body}");
    }

    async fn refused(&self, env: &Env, sent: &as4::Sent, why: &str) {
        let (status, body) = self.send(env, sent).await;
        assert!(status == 200 && body.contains(why) && body.contains("eb:Error"), "{why}: {status} {body}");
    }
}

/// What only Peppol asks for.
async fn peppol_duties(env: &Env) -> i64 {
    env.count("SELECT (SELECT count(*) FROM transmissions WHERE doctype LIKE '%::Invoice##%') + (SELECT count(*) FROM jobs WHERE kind = 'mls')
               + (SELECT count(*) FROM documents WHERE mls_required OR direction = 'outbound' AND positive_mls_expected)")
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_for_a_partners_participant_goes_there_and_to_the_tax_authority() {
    let (env, blue) = need_db!(setup_blue("edel_out", |_| ()).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&key, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    // The route was chosen with the submission: a process without the partner, or with another one of its name, does not try
    // Peppol instead. It waits, and that is no failed attempt.
    let files = Files::new();
    let mut another = entry("https://blue.example/msh", &files.write("blue.pem", &self_signed("blue-ap").0));
    another["participants"] = json!([SELLER]);
    let id = d["id"].as_str().unwrap();
    for partners in [vec![], vec![], files.load(&json!([another])).unwrap()] {
        let cfg = fiscenvo_asp::config::Config { edelivery: partners, ..(*env.st.cfg).clone() };
        jobs::run_due(&AppState::with_pool(cfg, env.st.db.clone()).unwrap()).await.unwrap();
        let waiting =
            "SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL AND attempts = 0 AND run_at > now()";
        assert_eq!((env.count(waiting).await, blue.got.lock().unwrap().len()), (1, 0));
        sqlx::query("UPDATE jobs SET run_at = now()").execute(&env.st.db).await.unwrap();
    }
    // The client hears why, once and not at every look.
    let events = env.doc(&key, id).await["events"].to_string();
    assert_eq!(events.matches("edelivery:blue is not configured for").count(), 1, "{events}");
    env.run_jobs().await;
    // The FTA gets its report all the same.
    env.until("reported", async || {
        let doc = env.doc(&key, d["id"].as_str().unwrap()).await;
        doc["state"] == "sent" && ["reported", "accepted"].contains(&doc["fta_state"].as_str().unwrap())
    })
    .await;
    {
        let got = blue.got.lock().unwrap();
        let (meta, sbd) = &got[0];
        let (h, payload) = sbdh::parse(sbd).unwrap();
        assert_eq!((h.receiver.value.as_str(), h.mls_type), (BUYER, None));
        assert!(payload.contains("INV-2026-0001"));
        assert_eq!((meta.action.clone(), meta.service.clone()), (h.document_type.uri(), h.process.value));
        assert_eq!((meta.from_party.as_str(), meta.to_party.as_str()), ("us", "blue"));
    }
    assert_eq!(peppol_duties(&env).await, 0);
    assert_eq!(
        env.count("SELECT count(*) FROM documents WHERE peer_ap = 'edelivery:blue' AND receipt IS NOT NULL").await,
        1
    );

    // Somebody else's document still goes over Peppol with everything that belongs to it.
    let (code, d) = env.submit(&key, &invoice_to(2, "0235:9900000098"), None).await;
    assert_eq!(code, 202, "{d}");
    assert_eq!(env.doc(&key, d["id"].as_str().unwrap()).await["fta_state"], "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_that_is_down_gets_each_document_once_and_the_tax_authority_does_not_wait_for_it() {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(1);
    let line = Proxy::start(vec![]).await;
    let behind_the_line = |e: &mut Value| {
        let url = e["url"].as_str().unwrap().to_string();
        line.upstreams.lock().unwrap().push(fault::addr_of(&url));
        e["url"] = json!(line.front(&url));
    };
    let (mut env, blue) = need_db!(setup_blue("edel_troubles", behind_the_line).await);
    let cfg = fiscenvo_asp::config::Config { http_timeout: LIMIT, ..(*env.st.cfg).clone() };
    env.st = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    let ((_, key), _) = env.seller_and_buyer().await;
    let mut ids = vec![];
    for (n, (what, trouble)) in fault::troubles(LIMIT).into_iter().enumerate() {
        line.set(trouble);
        let (code, d) = env.submit(&key, &invoice(n as u32 + 1), None).await;
        assert_eq!(code, 202, "{d}");
        ids.push(d["id"].as_str().unwrap().to_string());
        // More attempts than a job has, in a few seconds.
        sqlx::query("UPDATE jobs SET attempts = 0 WHERE done_at IS NULL").execute(&env.st.db).await.unwrap();
        env.until("reported", async || env.doc(&key, ids.last().unwrap()).await["fta_state"] == "accepted").await;
        env.run_jobs().await;
        for id in &ids {
            let d = env.doc(&key, id).await;
            assert_eq!(d["state"], "validated", "blue {what}: {d}");
        }
    }
    line.set(Fault::None);
    env.until("all of them sent", async || {
        env.count("SELECT count(*) FROM documents WHERE state = 'sent' AND receipt IS NOT NULL").await
            == ids.len() as i64
    })
    .await;
    // One whose receipt was lost came again as the same message, which an access point drops.
    let got = blue.got.lock().unwrap();
    let messages: std::collections::BTreeSet<_> = got.iter().map(|(m, _)| &m.message_id).collect();
    let documents: std::collections::BTreeSet<_> =
        got.iter().map(|(_, sbd)| sbdh::parse(sbd).unwrap().0.instance_id).collect();
    assert_eq!((messages.len(), documents.len()), (ids.len(), ids.len()));
    assert!(got.len() > ids.len(), "half an answer");
}

/// A partner refuses a document for good. Sent again it is another message, as on Peppol, and goes to this partner again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_that_a_partner_refused_is_sent_again_as_another_message() {
    let (env, blue) = need_db!(setup_blue("edel_again", |_| ()).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    blue.refuses.store(true, Ordering::Relaxed);
    let (code, d) = env.submit(&key, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap();
    env.until("refused, and its report taken back", async || {
        let d = env.doc(&key, id).await;
        d["state"] == "failed" && ["withdrawn", "not_required"].contains(&d["fta_state"].as_str().unwrap())
    })
    .await;
    assert_eq!(env.doc(&key, id).await["failure"]["repair"], "retry");
    blue.refuses.store(false, Ordering::Relaxed);
    let retry = format!("/v1/documents/{id}/retry");
    assert_eq!(env.call(&key, reqwest::Method::POST, &retry, None).await.0, 202);
    env.until("sent", async || env.doc(&key, id).await["state"] == "sent").await;
    let evidence = env.get(&key, &format!("/v1/documents/{id}/evidence?part=all")).await.1;
    let refused = &evidence["earlier_transmissions"][0];
    assert_eq!(refused["peer_ap"], "edelivery:blue", "{refused}");
    assert_ne!(refused["as4_message_id"], evidence["as4_message_id"]);
    let got = blue.got.lock().unwrap();
    assert_eq!((got.len(), &json!(got[0].0.message_id)), (1, &evidence["as4_message_id"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_may_want_its_own_service_and_action_and_no_sbdh() {
    let change = |e: &mut Value| {
        e["service"] = json!({ "value": "bdx:noprocess", "type": "tc1" });
        e["action"] = json!("TC1Leg1");
        e["bare"] = json!(true);
    };
    let (env, blue) = need_db!(setup_blue("edel_bare", change).await);
    let ((_, key), (_, buyer)) = env.seller_and_buyer().await;
    let xml = invoice(1);
    let (code, d) = env.submit(&key, &xml, None).await;
    assert_eq!(code, 202, "{d}");
    env.run_jobs().await;
    {
        let got = blue.got.lock().unwrap();
        let (meta, sent) = &got[0];
        assert_eq!(sent, &xml, "the document as it was submitted");
        assert_eq!((meta.service.as_str(), meta.service_type.as_str()), ("bdx:noprocess", "tc1"));
        assert_eq!((meta.action.as_str(), meta.final_recipient.value.as_str()), ("TC1Leg1", BUYER));
    }
    // The report cannot name an SBDH that nobody got.
    env.until("reported", async || env.c5.received.lock().unwrap().len() == 1).await;
    assert!(!env.c5.received.lock().unwrap()[0].contains("TransportHeaderID"));
    // And back: the header is made from the message and the document, which have to agree; ebCore's type is understood.
    let mut sent = blue.message("in-1@blue", BUYER, ("bdx:noprocess", "tc1"), "TC1Leg1", &invoice(2));
    blue.receipted(&env, &sent).await;
    sent = blue.message("in-3@blue", BUYER, ("bdx:noprocess", "tc1"), "TC1Leg1", &invoice_to(4, "0235:1009999999"));
    blue.refused(&env, &sent, "are not the endpoints in the document").await;
    let (_, list) = env.get(&buyer, "/v1/documents?direction=inbound").await;
    assert_eq!((&list["items"][0]["state"], &list["items"][0]["sender"]), (&json!("validated"), &json!(SELLER)));
    blue.refused(
        &env,
        &blue.message("in-2@blue", BUYER, ("bdx:noprocess", "tc1"), "Other", &invoice(3)),
        "Service/Action",
    )
    .await;
    assert_eq!(peppol_duties(&env).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partners_documents_are_received_once_without_mls_and_reporting() {
    let (env, blue) = need_db!(setup_blue("edel_in", |_| ()).await);
    let (_, (_, buyer)) = env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, "instance-1");
    let (service, action) = ((h.process.value.as_str(), h.process.scheme.as_str()), h.document_type.uri());
    let sbd = |h: &sbdh::Header, xml: &str| sbdh::wrap(h, xml);
    let one = invoice(1);
    let first = blue.message("m-1@blue", BUYER, service, &action, &sbd(&h, &one));
    blue.receipted(&env, &first).await;
    // The receipt was lost: the same message, and the same envelope in a new message, get another one.
    blue.receipted(&env, &first).await;
    blue.receipted(&env, &blue.message("m-2@blue", BUYER, service, &action, &sbd(&h, &one))).await;
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    // The document itself with the same Service and Action, no SBDH: another document.
    blue.receipted(&env, &blue.message("m-3@blue", BUYER, service, &action, &invoice(2))).await;
    // One that breaks the rules is stored as rejected; the partner has its receipt and hears nothing else.
    let bad = invoice(3).replace("<cbc:DocumentCurrencyCode>AED<", "<cbc:DocumentCurrencyCode>XXX<");
    blue.receipted(&env, &blue.message("m-4@blue", BUYER, service, &action, &bad)).await;
    let states =
        "SELECT count(*) FROM documents WHERE peer_ap = 'edelivery:blue' AND direction = 'inbound' AND state = ";
    assert_eq!(env.count(&format!("{states}'validated'")).await, 2);
    assert_eq!(env.count(&format!("{states}'rejected'")).await, 1);
    // The receiver's side of the FTA's reports; a refused document has one too, as over Peppol.
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'report'").await, 3);
    let (_, list) = env.get(&buyer, "/v1/documents?direction=inbound").await;
    assert_eq!(list["items"].as_array().unwrap().len(), 3, "{list}");
    // The connection test of ebMS: receipted, whatever it carries, and never a document.
    blue.receipted(&env, &blue.message("t-1@blue", "x", (as4::TEST_SERVICE, ""), as4::TEST_ACTION, "<x/>")).await;
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 3);
    assert_eq!(peppol_duties(&env).await, 0);

    for (sent, why) in [
        (blue.message("m-1@blue", BUYER, service, &action, &invoice(9)), "already used"),
        (
            blue.message("m-5@blue", "0235:1009999999", service, &action, &sbd(&h, &one)),
            "originalSender/finalRecipient",
        ),
        (blue.message("m-6@blue", BUYER, ("other", ""), &action, &invoice(1)), "Service/Action"),
        (blue.message("m-7@blue", BUYER, service, &action, "<x/>"), "neither an SBDH"),
        (
            blue.message_from("0235:1009999999", "m-10@blue", BUYER, service, &action, &{
                sbd(&invoice_header("0235:1009999999", BUYER, "instance-2"), &one)
            }),
            "not one of the participants agreed on",
        ),
        (
            blue.message("m-8@blue", "0235:1009999999", service, &action, &invoice_to(1, "0235:1009999999")),
            "is not served here",
        ),
    ] {
        blue.refused(&env, &sent, why).await;
    }
    // An MLS is Peppol's: a partner cannot change the state of a document with one.
    let (h, mls) = mls_message("000001", "instance-1", peppol::mls::Code::Rejected);
    let m = blue.message(
        "m-9@blue",
        &h.receiver.value,
        (&h.process.value, &h.process.scheme),
        &h.document_type.uri(),
        &sbd(&h, &mls),
    );
    let (_, body) = blue.send(&env, &m).await;
    assert!(body.contains("eb:Error") && !body.contains("PEPPOL:"), "{body}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE peer_ap = 'edelivery:blue'").await, 3);
    // ebCore's identifiers in the SBDH too.
    let ebcore = |id: &str| Id::new("urn:oasis:names:tc:ebcore:partyid-type:iso6523:0235", &id[5..]);
    let named =
        sbdh::Header { sender: ebcore(SELLER), receiver: ebcore(BUYER), ..invoice_header(SELLER, BUYER, "i-5") };
    blue.receipted(&env, &blue.message("m-11@blue", BUYER, service, &action, &sbd(&named, &invoice(5)))).await;
    assert_eq!(env.count(&format!("{states}'validated' AND sender = '{SELLER}'")).await, 3);
    // Another agreement than ours: its operator reads why.
    let mut other = blue.clone();
    other.pmode = Arc::new(Pmode { agreement: Some(("A2".into(), "T1".into())), ..(*blue.pmode).clone() });
    blue.refused(&env, &other.message("m-12@blue", BUYER, service, &action, &one), "AgreementRef must be A1").await;
    // The seller has left the partner: a document that is here already gets its receipt again, and no new one is taken.
    let files = Files::new();
    let der = blue.creds.cert.base64();
    let lines: Vec<&str> = der.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap()).collect();
    let pem = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"));
    let mut left = entry("https://blue.example/msh", &files.write("blue.pem", &pem));
    left["participants"] = json!([BUYER]);
    let cfg = fiscenvo_asp::config::Config { edelivery: files.load(&json!([left])).unwrap(), ..(*env.st.cfg).clone() };
    let mut st = env.st.clone();
    st.cfg = Arc::new(cfg);
    let (l, url) = bind().await;
    serve(l, fiscenvo_asp::ap::as4_router(st));
    for (sent, answer) in
        [(&first, "eb:Receipt"), (&blue.message("m-13@blue", BUYER, service, &action, &invoice(6)), "agreed on")]
    {
        let req = env.http.post(format!("{url}/edelivery/as4")).header("Content-Type", &sent.content_type);
        let body = req.body(sent.body.clone()).send().await.unwrap().text().await.unwrap();
        assert!(body.contains(answer), "{answer}: {body}");
    }
    // Nor does a later migration think that one is owed.
    migrate("edel_in", None).await;
    assert_eq!(peppol_duties(&env).await, 0);
}

/// What a partner sends uncompressed is read whole to check its signature, and takes many times its size then: not
/// before there is room for all of that, which it asks for once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partners_uncompressed_documents_are_read_in_turns() {
    let (env, mut blue) = need_db!(setup_blue("edel_turns", |_| ()).await);
    env.seller_and_buyer().await;
    let mut pmode = (*blue.pmode).clone();
    pmode.partner.as_mut().unwrap().compress = false;
    blue.pmode = Arc::new(pmode);
    let h = invoice_header(SELLER, BUYER, "instance-1");
    let service = (h.process.value.as_str(), h.process.scheme.as_str());
    let sbd = sbdh::wrap(&h, &large_invoice(1, 100 << 10));
    let sent = blue.message("m-1@blue", BUYER, service, &h.document_type.uri(), &sbd);
    // Others have most of the room: enough is left for the bytes of this one, and not for what is made of them.
    let all = env.st.unpacked.available_permits();
    let others = env.st.unpacked.acquire_many((all - 10 * sbd.len()) as u32).await.unwrap();
    let answer = blue.receipted(&env, &sent);
    tokio::pin!(answer);
    let soon = tokio::time::timeout(std::time::Duration::from_secs(3), &mut answer);
    assert!(soon.await.is_err(), "out of turn");
    drop(others);
    answer.await;
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE state = 'validated'").await, 1);
    assert_eq!(env.st.unpacked.available_permits(), all, "its turn is over");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_path_takes_its_own_messages_only() {
    let (env, blue) = need_db!(setup_blue("edel_paths", |_| ()).await);
    env.seller_and_buyer().await;
    let h = invoice_header(SELLER, BUYER, "instance-1");
    let service = (h.process.value.as_str(), h.process.scheme.as_str());
    let sent = blue.message("m-1@blue", BUYER, service, &h.document_type.uri(), &sbdh::wrap(&h, &invoice(1)));
    // PEPPOL_TRUST_ANY is on here: only the processing mode keeps the partner's message out of the Peppol path.
    let (status, body) = env.as4_post(&sent.content_type, sent.body.clone()).await;
    assert!(status == 200 && body.contains("eb:Error"), "{status} {body}");
    // A Peppol message on the partners' path; and Blue's message signed with another key.
    let stranger = Credentials::from_pem(&self_signed("blue-ap").0, &self_signed("blue-ap").1);
    assert!(stranger.is_err(), "two different keys");
    let (cert, key) = self_signed("blue-ap");
    let mallory = Blue { creds: Arc::new(Credentials::from_pem(&cert, &key).unwrap()), ..blue.clone() };
    let forged = mallory.message("m-2@blue", BUYER, service, &h.document_type.uri(), &sbdh::wrap(&h, &invoice(1)));
    // Whoever has not shown to be a partner gets one answer, and does not learn who is one.
    blue.refused(&env, &forged, "not a message of a configured partner").await;
    let meta = UserMessage {
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        message_id: "m-3@blue".into(),
        timestamp: as4::now(),
        conversation_id: "c".into(),
        from_party: String::new(),
        to_party: String::new(),
    };
    let sbd = sbdh::wrap(&h, &invoice(1));
    let peppol = as4::build_user_message(&blue.creds, &env.st.ap_cert, &meta, sbd.as_bytes(), "x").unwrap();
    blue.refused(&env, &peppol, "not a message of a configured partner").await;
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);

    // Without partners there is no such path.
    let plain = need_db!(setup("edel_none").await);
    let res = plain.http.post(plain.as4.replace("/as4", "/edelivery/as4")).body("x").send().await.unwrap();
    assert_eq!(res.status(), 404);
}

/// Without `own_cert_path` a partner knows the Peppol access point's certificate, and may do so for longer than Peppol does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partner_that_knows_our_old_certificate_still_gets_its_receipts() {
    let (mut env, blue) = need_db!(setup_blue("edel_renewal", |_| ()).await);
    env.seller_and_buyer().await;
    let (new, new_key) = self_signed("POP000001");
    let mut cfg = (*env.st.cfg).clone();
    let old = std::mem::replace(&mut cfg.ap_cert_pem, new);
    cfg.ap_second_pem = Some((old, cfg.ap_key_pem.replace(new_key).unwrap()));
    let h = invoice_header(SELLER, BUYER, "instance-1");
    let service = (h.process.value.as_str(), h.process.scheme.as_str());
    let message = |id: &str| blue.message(id, BUYER, service, &h.document_type.uri(), &sbdh::wrap(&h, &invoice(1)));
    let restart = async |cfg: &fiscenvo_asp::config::Config| {
        let st = AppState::with_pool(cfg.clone(), env.st.db.clone()).unwrap();
        let (l, url) = bind().await;
        serve(l, fiscenvo_asp::ap::as4_router(st.clone()));
        (format!("{url}/as4"), st)
    };
    let (url, st) = restart(&cfg).await;
    // One with a pair of ours for itself has nothing to do with the access point's.
    let files = Files::new();
    let mut e = entry("https://blue.example/msh", &files.write("blue.pem", &blue.creds.cert.pem().unwrap()));
    let (own, own_key) = self_signed("us");
    e["own_cert_path"] = json!(files.write("own.pem", &own));
    e["own_key_path"] = json!(files.write("own.key", &own_key));
    cfg.edelivery = files.load(&json!([e])).unwrap();
    let (separate, _) = restart(&cfg).await;

    env.as4 = url;
    blue.receipted(&env, &message("m-1@blue")).await;
    assert_eq!(st.metrics.as4_inbound_second.load(std::sync::atomic::Ordering::Relaxed), 1);
    env.as4 = separate;
    blue.refused(&env, &message("m-2@blue"), "EBMS:0102").await;
}

/// The UAE and Oman take a sale outside Peppol only as a report that names a substitute buyer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_sends_no_uae_sale_to_a_partner() {
    let files = Files::new();
    let e = entry("https://blue.example/msh", &files.write("blue.pem", &self_signed("blue-ap").0));
    let env = need_db!(
        setup_with("edel_production", |cfg| {
            cfg.edelivery = files.load(&json!([e])).unwrap();
            cfg.stage = Stage::Production;
        })
        .await
    );
    let ((_, key), _) = env.seller_and_buyer().await;
    let (code, v) = env.submit(&key, &invoice(1), None).await;
    assert!(code == 403 && v.to_string().contains("REPORT_ONLY_ENDPOINTS"), "{code} {v}");
}

/// Sandbox accounts stay in their simulated network, whoever the receiver is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sandbox_document_never_reaches_a_partner() {
    let (env, blue) = need_db!(setup_blue("edel_sandbox", |_| ()).await);
    let (_, partner) = env.partner("Integrator", false).await;
    let (_, key) = env.sandbox_client(&partner, "Try").await;
    let (code, d) = env.submit(&key, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    env.run_jobs().await;
    assert_eq!(blue.got.lock().unwrap().len(), 0);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE peer_ap LIKE 'edelivery:%'").await, 0);
}

#[test]
fn the_partner_file_is_checked_at_startup() {
    let files = Files::new();
    let (cert, key) = self_signed("blue-ap");
    let good = entry("https://blue.example/msh", &files.write("blue.pem", &cert));
    let own = (files.write("own.pem", &cert), files.write("own.key", &key));
    let set = |field: &str, v: Value| {
        let mut e = good.clone();
        e[field] = v;
        e
    };
    assert_eq!(files.load(&json!([good])).unwrap()[0].peer(), "edelivery:blue");
    assert!(files.load(&json!([])).unwrap().is_empty());
    let mut test = set("service", json!({ "value": as4::TEST_SERVICE }));
    test["action"] = json!(as4::TEST_ACTION);
    let other = |field: &str, v: Value| {
        let mut e = good.clone();
        (e["name"], e["party"]["value"], e["participants"]) = (json!("red"), json!("red"), json!([]));
        e[field] = v;
        e
    };
    let mut with_key = set("own_cert_path", json!(own.0));
    with_key["own_key_path"] = json!(own.1);
    assert_eq!(files.load(&json!([with_key, other("url", json!("https://red.example/msh"))])).unwrap().len(), 2);
    for (entries, why) in [
        (json!({}), "expected a sequence"),
        (json!([set("sing_only", json!(true))]), "unknown field"),
        (json!([set("name", json!("a b"))]), "name is 1 to 64"),
        (json!([set("url", json!("https://u:p@blue.example"))]), "without credentials"),
        (json!([set("party", json!({ "value": "" }))]), "party is empty"),
        (json!([set("agreement", json!({ "value": " A1" }))]), "agreement is empty"),
        (json!([set("cert_path", json!("/nowhere.pem"))]), "cannot read /nowhere.pem"),
        (json!([set("cert_path", json!(own.1))]), "certificate"),
        (json!([set("own_cert_path", json!(own.0))]), "go together"),
        (json!([set("payload_id", json!("cid:<message>"))]), "payload_id"),
        (json!([set("payload_type", json!("xml\r\nX: y"))]), "payload_type"),
        (json!([set("participants", json!(["blue"]))]), "not a participant identifier"),
        (json!([set("participants", json!([BUYER, BUYER]))]), "listed twice"),
        (json!([test]), "those of ebMS's test messages"),
        (json!([good, good]), "\"blue\" is listed twice"),
        (json!([good, other("party", good["party"].clone())]), "have the same party"),
        (json!([good, other("participants", json!([BUYER]))]), "is a participant of both"),
    ] {
        let e = files.load(&entries).map(|_| ()).expect_err(why);
        assert!(e.contains(why), "{e} / {why}");
    }
    let production = |e: Value| {
        let path = files.write("production.json", &json!([e]).to_string());
        edelivery::load(&path, Stage::Production, Service::All).map(|_| ())
    };
    let abroad = set("participants", json!(["9930:de123456789"]));
    assert!(production(abroad.clone()).is_ok());
    let mut plain = abroad.clone();
    plain["url"] = json!("http://blue.example/msh");
    assert!(production(plain).unwrap_err().contains("https in production"));
    for (participant, who) in [(BUYER, "FTA"), ("0248:OM1234567890", "OTA")] {
        let e = production(set("participants", json!([participant]))).unwrap_err();
        assert!(e.contains("over Peppol only") && e.contains(who), "{e}");
    }
}

#[test]
fn a_party_of_ebcore_is_a_participant() {
    let iso = "urn:oasis:names:tc:ebcore:partyid-type:iso6523:0235";
    let expected = Id::participant("0235:1007654321");
    for id in [Id::new(iso, "1007654321"), Id::new("", BUYER), Id::new("", &format!("iso6523-actorid-upis::{BUYER}"))] {
        assert_eq!(edelivery::participant(&id), expected);
    }
}
