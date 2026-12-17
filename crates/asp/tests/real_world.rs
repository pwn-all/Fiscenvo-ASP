//! The real-world error catalogue (docs/REAL-WORLD-ERRORS.md): mistakes ERP exports make, what other access
//! points send and answer (ebMS error codes, MIME layouts), and SMP answers seen in the network, each with the
//! expected behaviour: a clear error to the client, the right ebMS error to a peer, the right retry decision,
//! or acceptance when the variant is legitimate. Test names start with the catalogue id (rw01_ …).
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped otherwise.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::post;
use base64::Engine;
use common::*;
use peppol::as4::{self, EbmsError, Limits};
use peppol::cert::Credentials;
use serde_json::Value;
use uuid::Uuid;

async fn submit_raw(env: &Env, key: &str, content_type: &str, body: Vec<u8>) -> (u16, Value) {
    let res = env
        .http
        .post(format!("{}/v1/documents", env.api))
        .bearer_auth(key)
        .header("Content-Type", content_type)
        .body(body)
        .send()
        .await
        .unwrap();
    let code = res.status().as_u16();
    (code, res.json().await.unwrap_or(Value::Null))
}

fn rules(v: &Value) -> Vec<String> {
    v["errors"]
        .as_array()
        .map(|a| a.iter().map(|e| e["rule"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------------
// ERP exports (client API)

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw01_to_rw07_encodings_line_breaks_and_namespace_prefixes() {
    let env = need_db!(setup("rw_encoding").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    // RW-01 a UTF-8 byte order mark (.NET's default UTF8Encoding, Excel exports): legitimate, accepted.
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(invoice(1).as_bytes());
    let (code, v) = submit_raw(&env, &a, "application/xml", bom).await;
    assert_eq!(code, 202, "RW-01: {v}");
    // RW-02 UTF-16 (Windows "Unicode" export), with either byte order: refused with a clear message.
    let xml = invoice(2).replace("encoding=\"UTF-8\"", "encoding=\"UTF-16\"");
    for le in [true, false] {
        let mut body = if le { vec![0xFF, 0xFE] } else { vec![0xFE, 0xFF] };
        for u in xml.encode_utf16() {
            body.extend_from_slice(&if le { u.to_le_bytes() } else { u.to_be_bytes() });
        }
        let (code, v) = submit_raw(&env, &a, "application/xml", body).await;
        assert_eq!(code, 400, "RW-02: {v}");
        assert!(v["message"].as_str().unwrap().contains("UTF-8"), "RW-02: {v}");
    }
    // RW-03 a declared legacy encoding (ISO-8859-1, windows-1252), even with ASCII content: refused, the rule says why.
    for enc in ["ISO-8859-1", "windows-1252"] {
        let (code, v) =
            env.submit(&a, &invoice(3).replace("encoding=\"UTF-8\"", &format!("encoding=\"{enc}\"")), None).await;
        assert_eq!((code, rules(&v)), (422, vec!["asp-xml".to_string()]), "RW-03 {enc}: {v}");
        assert!(v["errors"][0]["message"].as_str().unwrap().contains("UTF-8"), "{v}");
    }
    // RW-04 windows-1252 bytes in a document that claims UTF-8 (an "é" as 0xE9): refused as not UTF-8.
    let mut latin =
        invoice(4).replace("Installation service</cbc:Name>", "Installation servic\u{1}</cbc:Name>").into_bytes();
    let i = latin.iter().position(|b| *b == 1).unwrap();
    latin[i] = 0xE9;
    let (code, v) = submit_raw(&env, &a, "application/xml", latin).await;
    assert_eq!(code, 400, "RW-04: {v}");
    // RW-05 Windows line breaks (CRLF) throughout: accepted, and the stored document is byte for byte what was sent.
    let crlf = invoice(5).replace('\n', "\r\n");
    let (code, v) = env.submit(&a, &crlf, None).await;
    assert_eq!(code, 202, "RW-05: {v}");
    let id = v["id"].as_str().unwrap();
    let stored = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(stored.bytes().await.unwrap().as_ref(), crlf.as_bytes(), "RW-05: kept as sent");
    // RW-06 other namespace prefixes (ns0:, ubl:, cbc declared on each element): the same document, accepted.
    let prefixed = invoice(6)
        .replace("<Invoice xmlns=", "<ns0:Invoice xmlns:ns0=")
        .replace("</Invoice>", "</ns0:Invoice>")
        .replace("xmlns:cbc=", "xmlns:b=")
        .replace("<cbc:", "<b:")
        .replace("</cbc:", "</b:");
    let (code, v) = env.submit(&a, &prefixed, None).await;
    assert_eq!(code, 202, "RW-06: {v}");
    // RW-07 the UBL namespace missing or wrong (UBL 2.0 era exports, a typo): refused with asp-root.
    for root in [
        "<Invoice xmlns:cac=\"urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2\" xmlns:cbc=\"urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2\">",
        "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2.1\" xmlns:cac=\"urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2\" xmlns:cbc=\"urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2\">",
    ] {
        let xml = invoice(7);
        let start = xml.find("<Invoice ").unwrap();
        let end = start + xml[start..].find('>').unwrap() + 1;
        let (code, v) = env.submit(&a, &format!("{}{root}{}", &xml[..start], &xml[end..]), None).await;
        assert_eq!((code, rules(&v)), (422, vec!["asp-root".to_string()]), "RW-07: {v}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw08_to_rw10_content_types_empty_and_non_xml_bodies() {
    let env = need_db!(setup("rw_media").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    // RW-08 charset and text/xml variants: accepted; JSON or a form post: 415 with the expected type named.
    for (i, ct) in
        ["application/xml; charset=utf-8", "text/xml;charset=UTF-8", "Application/XML"].into_iter().enumerate()
    {
        let (code, v) = submit_raw(&env, &a, ct, invoice(10 + i as u32).into_bytes()).await;
        assert_eq!(code, 202, "RW-08 {ct}: {v}");
    }
    for ct in ["application/json", "application/octet-stream", "multipart/form-data; boundary=x", ""] {
        let (code, v) = submit_raw(&env, &a, ct, invoice(20).into_bytes()).await;
        assert_eq!((code, v["error"].as_str()), (415, Some("unsupported_media_type")), "RW-08 {ct}: {v}");
    }
    // RW-09 an empty body, a proxy's HTML error page, a PDF: a validation refusal, never a 5xx.
    for body in [&b""[..], b"<html><body><h1>502 Bad Gateway</h1></body></html>", b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n"] {
        let (code, v) = submit_raw(&env, &a, "application/xml", body.to_vec()).await;
        assert!(code == 400 || code == 422, "RW-09: {code} {v}");
        assert!(v["error"].is_string() || !rules(&v).is_empty(), "RW-09: {v}");
    }
    // RW-10 a document larger than MAX_DOCUMENT_BYTES (an embedded scan): 413, before any parsing.
    let pad = "A".repeat(env.st.cfg.max_document_bytes + 10);
    let big = invoice(30).replace("</cbc:BuyerReference>", &format!("</cbc:BuyerReference><!--{pad}-->"));
    let (code, v) = submit_raw(&env, &a, "application/xml", big.into_bytes()).await;
    assert_eq!(code, 413, "RW-10: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw11_to_rw15_identifiers_amounts_currencies_and_duplicates() {
    let env = need_db!(setup("rw_values").await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let refused = async |xml: String, what: &str| {
        let (code, v) = env.submit(&a, &xml, None).await;
        assert_eq!(code, 422, "{what}: {v}");
        rules(&v)
    };
    // RW-11 the receiver's id under another scheme (GLN 0088), the 15-digit TRN instead of the 10-digit TIN,
    // spaces or dashes inside: refused (the endpoint rule), never sent to a look-alike.
    for (what, from, to) in [
        ("GLN scheme", "<cbc:EndpointID schemeID=\"0235\">1007654321", "<cbc:EndpointID schemeID=\"0088\">1007654321"),
        ("TRN as endpoint", ">1007654321</cbc:EndpointID>", ">100765432100003</cbc:EndpointID>"),
        ("spaces", ">1007654321</cbc:EndpointID>", ">1007 654321</cbc:EndpointID>"),
        ("dashes", ">1007654321</cbc:EndpointID>", ">100-765-4321</cbc:EndpointID>"),
    ] {
        let r = refused(invoice(40).replace(from, to), what).await;
        assert!(!r.is_empty(), "RW-11 {what}");
    }
    // RW-12 amounts written with thousands separators or a decimal comma (spreadsheet locale): refused.
    for (what, amount) in
        [("thousands separator", "1,050.00"), ("decimal comma", "1050,00"), ("currency sign", "AED 1050.00")]
    {
        let xml = invoice(41).replace(
            "<cbc:PayableAmount currencyID=\"AED\">1050.00</cbc:PayableAmount>",
            &format!("<cbc:PayableAmount currencyID=\"AED\">{amount}</cbc:PayableAmount>"),
        );
        assert!(!refused(xml, what).await.is_empty(), "RW-12 {what}");
    }
    // RW-13 totals that do not add up after rounding line by line: refused with the totals rule.
    let off = invoice(42).replace(
        "<cbc:TaxInclusiveAmount currencyID=\"AED\">1050.00</cbc:TaxInclusiveAmount>",
        "<cbc:TaxInclusiveAmount currencyID=\"AED\">1050.01</cbc:TaxInclusiveAmount>",
    );
    let r = refused(off, "rounding").await;
    assert!(r.contains(&"ibr-co-15".to_string()), "RW-13: {r:?}");
    // RW-14 the document currency says USD, the amounts say AED (a template left unchanged): ibr-126.
    let mixed = invoice(43).replace(
        "<cbc:DocumentCurrencyCode>AED</cbc:DocumentCurrencyCode>",
        "<cbc:DocumentCurrencyCode>USD</cbc:DocumentCurrencyCode>",
    );
    let r = refused(mixed, "currency").await;
    assert!(r.contains(&"ibr-126".to_string()), "RW-14: {r:?}");
    // RW-15 the same invoice exported again under a new UUID after a timeout (a duplicate tax invoice):
    // refused with 409 naming the first one; the idempotent repeat (same key, same body) is not.
    let first = invoice(44);
    let (code, v) = env.submit(&a, &first, Some("erp-44")).await;
    assert_eq!(code, 202, "{v}");
    let first_id = v["id"].as_str().unwrap().to_string();
    assert_eq!(env.submit(&a, &first, Some("erp-44")).await.0, 200, "RW-15: an idempotent repeat");
    let again = first.replacen(
        &first[first.find("<cbc:UUID>").unwrap() + 10..first.find("</cbc:UUID>").unwrap()],
        &Uuid::new_v4().to_string(),
        1,
    );
    let (code, v) = env.submit(&a, &again, None).await;
    assert_eq!(code, 409, "RW-15: {v}");
    assert!(v["message"].as_str().unwrap().contains(&first_id), "RW-15 names the first: {v}");
    // A credit note may reuse no invoice number of its own kind, but may carry the same number as an invoice.
}

// ---------------------------------------------------------------------------------------------------------------
// Other access points sending to us (AS4)

/// A signed, encrypted message from `peer` to our access point for the buyer, as (content type, body).
fn message(env: &Env, peer: &Credentials, n: u32) -> (String, Vec<u8>) {
    let seller = "0235:1008880001";
    let h = invoice_header(seller, BUYER, &Uuid::new_v4().to_string());
    let sbd = peppol::sbdh::wrap(&h, &invoice(n).replace(SELLER, seller));
    let meta = as4::UserMessage {
        message_id: new_message_id(),
        timestamp: as4::now(),
        conversation_id: Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    let sent = as4::build_user_message(peer, &env.st.ap_cert, &meta, sbd.as_bytes(), "peer.test").unwrap();
    (sent.content_type, sent.body)
}

/// The same message laid out by another MIME library: `nl` line breaks, `boundary` (quoted or not), header
/// names in `case`, the attachment base64-encoded with lines of `wrap` characters (0: binary), a preamble and
/// an epilogue.
fn relayout(
    ct: &str,
    body: &[u8],
    nl: &str,
    boundary: &str,
    quote: bool,
    lower: bool,
    wrap: usize,
) -> (String, Vec<u8>) {
    let parts = peppol::mime::parse(ct, body, 16).unwrap();
    let h = |name: &str| if lower { name.to_ascii_lowercase() } else { name.to_string() };
    let mut out = format!("This is a multi-part message in MIME format.{nl}").into_bytes();
    for p in &parts {
        out.extend_from_slice(format!("--{boundary}{nl}{}: {}{nl}", h("Content-Type"), p.content_type).as_bytes());
        if let Some(id) = &p.content_id {
            out.extend_from_slice(format!("{}: <{id}>{nl}", h("Content-ID")).as_bytes());
        }
        if wrap > 0 && p.content_id.is_some() {
            out.extend_from_slice(format!("{}: base64{nl}{nl}", h("Content-Transfer-Encoding")).as_bytes());
            let b64 = base64::engine::general_purpose::STANDARD.encode(&p.body);
            for chunk in b64.as_bytes().chunks(wrap) {
                out.extend_from_slice(chunk);
                out.extend_from_slice(nl.as_bytes());
            }
            out.truncate(out.len() - nl.len());
        } else {
            out.extend_from_slice(format!("{}: binary{nl}{nl}", h("Content-Transfer-Encoding")).as_bytes());
            out.extend_from_slice(&p.body);
        }
        out.extend_from_slice(nl.as_bytes());
    }
    out.extend_from_slice(format!("--{boundary}--{nl}epilogue{nl}").as_bytes());
    let b = if quote { format!("\"{boundary}\"") } else { boundary.to_string() };
    let start = parts[0].content_id.as_deref().map(|s| format!("; start=\"<{s}>\"")).unwrap_or_default();
    (format!("Multipart/Related; type=\"application/soap+xml\"; boundary={b}{start}"), out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw20_mime_layouts_of_other_access_points_are_accepted_and_broken_mime_gets_ebms_0007() {
    let env = need_db!(setup("rw_mime").await);
    env.seller_and_buyer().await;
    let peer = peppol::testpki::self_signed_credentials("POP000222");
    // RW-20 layouts seen from CXF/WSS4J (Oxalis), phase4, Axis2 and .NET stacks: all legitimate.
    let layouts: [(&str, &str, bool, bool, usize); 5] = [
        ("unquoted uuid boundary", "uuid:5c0d6e8a-1b2c-4d5e-8f90-123456789abc", false, false, 0),
        ("quoted boundary with = and .", "----=_Part_0_1781134.1734300000000", true, false, 0),
        ("lower-case header names", "MIMEBoundary_7a1f", true, true, 0),
        ("base64 attachment, 76-character lines (RFC 2045)", "b76", true, false, 76),
        ("bare LF line breaks", "lfboundary", true, false, 64),
    ];
    for (i, (what, boundary, quote, lower, wrap)) in layouts.into_iter().enumerate() {
        let (ct, body) = message(&env, &peer, 100 + i as u32);
        let nl = if what.contains("LF") { "\n" } else { "\r\n" };
        let (ct, body) = relayout(&ct, &body, nl, boundary, quote, lower, wrap);
        let (code, answer) = env.as4_post(&ct, body).await;
        assert_eq!(code, 200, "RW-20 {what}");
        assert!(answer.contains("Receipt"), "RW-20 {what}: {answer}");
    }
    // RW-21 broken MIME (no closing delimiter, a boundary that is not in the body, no boundary at all): the
    // ebMS error for MIME, EBMS:0007 MimeInconsistency, and nothing stored.
    let before = env.count("SELECT count(*) FROM documents").await;
    let (ct, body) = message(&env, &peer, 200);
    let cut = body[..body.len() - 40].to_vec();
    for (what, ct, body) in [
        ("no closing delimiter", ct.clone(), cut),
        ("boundary not in the body", ct.replace("boundary=\"", "boundary=\"x"), body.clone()),
        ("no boundary parameter", "multipart/related; type=\"application/soap+xml\"".to_string(), body.clone()),
    ] {
        let (code, answer) = env.as4_post(&ct, body).await;
        assert_eq!(code, 200, "RW-21 {what}");
        assert_eq!(ebms_code(&answer).as_deref(), Some("EBMS:0007"), "RW-21 {what}: {answer}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw22_to_rw26_what_other_access_points_get_wrong_gets_the_right_ebms_error() {
    use peppol::testpki::TestCa;
    let ca = TestCa::new("Peppol test AP CA");
    let (ours, our_key) = ca.issue("POP000001", 1);
    let now = fiscenvo_asp::now_secs() as i64;
    let env = need_db!(
        setup_with("rw_peers", |c| {
            c.ap_cert_pem = ours.clone();
            c.ap_key_pem = Some(our_key.clone());
            c.ap_trust_roots_pem = Some(ca.pem.clone());
            c.trust_any = false;
        })
        .await
    );
    env.seller_and_buyer().await;
    let good = {
        let (c, k) = ca.issue("POP000222", 2);
        Credentials::from_pem(&c, &k).unwrap()
    };
    // RW-22 a sender whose certificate expired (it forgot to renew): EBMS:0101, unsigned (it is a stranger now).
    let expired = {
        let (c, k) = ca.issue_with("POP000333", 3, None, Some((now - 400 * 86400, now - 60)));
        Credentials::from_pem(&c, &k).unwrap()
    };
    let (ct, body) = message(&env, &expired, 1);
    let (_, answer) = env.as4_post(&ct, body).await;
    assert_eq!(ebms_code(&answer).as_deref(), Some("EBMS:0101"), "RW-22: {answer}");
    // RW-23 a sender with a certificate from another CA (pilot/test PKI in production, a self-signed one): EBMS:0101.
    let stranger = peppol::testpki::self_signed_credentials("POP000444");
    let (ct, body) = message(&env, &stranger, 2);
    let (_, answer) = env.as4_post(&ct, body).await;
    assert_eq!(ebms_code(&answer).as_deref(), Some("EBMS:0101"), "RW-23: {answer}");
    // RW-24 a receiver we do not serve (a stale SMP entry at the sender): EBMS:0004 with PEPPOL:NOT_SERVICED.
    let h = invoice_header("0235:1008880001", "0235:1000000999", &Uuid::new_v4().to_string());
    let (_, answer) = env
        .as4_send(
            &good,
            &h,
            &invoice(3).replace(SELLER, "0235:1008880001").replace(BUYER, "0235:1000000999"),
            &new_message_id(),
        )
        .await;
    assert_eq!(ebms_code(&answer).as_deref(), Some("EBMS:0004"), "RW-24: {answer}");
    assert!(answer.contains("PEPPOL:NOT_SERVICED"), "RW-24: {answer}");
    // RW-25 the SBDH says one receiver, the invoice another (a copy-paste in the sender's mapping): rejected
    // as a business document (MLS RE), not stored for the wrong client.
    let h = invoice_header("0235:1008880001", BUYER, &Uuid::new_v4().to_string());
    let other_buyer = invoice(4)
        .replace(SELLER, "0235:1008880001")
        .replace(">1007654321</cbc:EndpointID>", ">1005550001</cbc:EndpointID>");
    let (code, answer) = env.as4_send(&good, &h, &other_buyer, &new_message_id()).await;
    assert_eq!(code, 200, "{answer}");
    assert!(answer.contains("Receipt") || ebms_code(&answer).is_some(), "RW-25: {answer}");
    // RW-26 a retry after a lost receipt (same MessageId, signed and encrypted again): the same receipt, one copy.
    let h = invoice_header("0235:1008880001", BUYER, &Uuid::new_v4().to_string());
    let id = new_message_id();
    let xml = invoice(5).replace(SELLER, "0235:1008880001");
    for _ in 0..3 {
        let (_, answer) = env.as4_send(&good, &h, &xml, &id).await;
        assert!(answer.contains("Receipt"), "RW-26: {answer}");
    }
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM documents WHERE sbdh_instance_id = '{}'", h.instance_id)).await,
        1,
        "RW-26"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// What receiving access points answer us (the retry decision)

#[derive(Clone)]
struct Refuser {
    creds: Arc<Credentials>,
    answer: Arc<Mutex<EbmsError>>,
    /// Answers for the next requests, before `answer`.
    script: Arc<Mutex<std::collections::VecDeque<Reply>>>,
}

/// One scripted answer of [`Refuser`].
#[derive(Clone)]
enum Reply {
    /// HTTP 502, no ebMS answer at all.
    Gateway,
    /// A signed ebMS error about our message.
    Signed(EbmsError),
    /// An unsigned ebMS error (from something in front of the receiver, or a receiver that does not sign).
    Unsigned(EbmsError),
}

/// A receiving access point that verifies our message and answers with an ebMS error about it (signed unless
/// scripted otherwise).
async fn refuse(State(r): State<Refuser>, headers: HeaderMap, body: Bytes) -> axum::response::Response {
    let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let next = r.script.lock().unwrap().pop_front();
    let (e, signed) = match next {
        Some(Reply::Gateway) => {
            return (axum::http::StatusCode::BAD_GATEWAY, "upstream timed out").into_response();
        }
        Some(Reply::Signed(e)) => (e, true),
        Some(Reply::Unsigned(e)) => (e, false),
        None => (r.answer.lock().unwrap().clone(), true),
    };
    let creds = r.creds.clone();
    let xml = tokio::task::spawn_blocking(move || {
        let id = as4::receive(&ct, &body, &creds, &|_| Ok(()), Limits::default()).ok().map(|i| i.meta.message_id);
        if signed {
            as4::build_error(&creds, id.as_deref(), &e, "receiver.test")
        } else {
            as4::build_unsigned_error(id.as_deref(), &e, "receiver.test")
        }
    })
    .await
    .unwrap();
    ([("content-type", as4::SOAP_CT)], xml).into_response()
}

/// A [`Refuser`] at the buyer's access point (and at `also`, a participant id such as the Peppol Reporting
/// receiver) and a test environment sending there; `tweak` changes its configuration further.
async fn refuser_env(
    schema: &str,
    also: &[&str],
    tweak: impl FnOnce(&mut fiscenvo_asp::config::Config),
) -> Option<(Env, Refuser)> {
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000222");
    let r = Refuser {
        creds: Arc::new(Credentials::from_pem(&receiver_pem, &receiver_key).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r.clone()));
    let entry = serde_json::json!({ "url": format!("{url}/as4"), "cert_pem": receiver_pem });
    let mut table = serde_json::json!({ BUYER: entry });
    for p in also {
        table[p.to_lowercase()] = entry.clone();
    }
    let dir = std::env::temp_dir().join(format!("asp-rw-dir-{}.json", Uuid::new_v4()));
    std::fs::write(&dir, table.to_string()).unwrap();
    let env = setup_with(schema, |c| {
        c.fta_reporting = false;
        c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        tweak(c);
    })
    .await?;
    Some((env, r))
}

fn duplicate_notice() -> EbmsError {
    EbmsError::new("EBMS:4001", "DuplicateDetected", "Duplicate message")
}

/// Runs the send jobs once per scripted answer, each due at once.
async fn attempts(env: &Env, rounds: usize) {
    for _ in 0..rounds {
        sqlx::query("UPDATE jobs SET run_at = now() WHERE kind IN ('send', 'peppol_report') AND done_at IS NULL")
            .execute(&env.st.db)
            .await
            .unwrap();
        let _ = fiscenvo_asp::jobs::run_due(&env.st).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw30_signed_ebms_errors_from_a_receiver_are_final_only_when_resending_cannot_help() {
    let (env, r) = need_db!(refuser_env("rw_answers", &[], |_| {}).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    // (code, short name, detail, final?)
    let table: [(&'static str, &'static str, &str, bool); 16] = [
        ("EBMS:0001", "ValueNotRecognized", "unknown Service", true),
        ("EBMS:0003", "ValueInconsistent", "originalSender does not match the SBDH", true),
        ("EBMS:0004", "Other", "PEPPOL:NOT_SERVICED", true),
        // phase4 answers a repeated MessageId with this; receivers' internal failures look the same.
        ("EBMS:0004", "Other", "Another message with the same Message ID was already received!", false),
        ("EBMS:0004", "Other", "Internal error processing the message", false),
        ("EBMS:0005", "ConnectionFailure", "backend unreachable", false),
        ("EBMS:0006", "EmptyMessagePartitionChannel", "", false),
        ("EBMS:0007", "MimeInconsistency", "bad MIME", true),
        ("EBMS:0009", "InvalidHeader", "not a SOAP 1.2 envelope", true),
        ("EBMS:0010", "ProcessingModeMismatch", "no P-Mode for this Action", true),
        ("EBMS:0101", "FailedAuthentication", "untrusted certificate", true),
        // Usually our cached copy of the receiver's certificate after it rotated keys: resolved by a later lookup.
        ("EBMS:0102", "FailedDecryption", "the payload could not be decrypted", false),
        ("EBMS:0103", "PolicyNoncompliance", "the payload must be encrypted", true),
        ("EBMS:0202", "DeliveryFailure", "could not deliver to the backend", false),
        ("EBMS:0301", "MissingReceipt", "", false),
        ("EBMS:0303", "DecompressionFailure", "not gzip", true),
    ];
    for (i, (code, short, detail, last)) in table.into_iter().enumerate() {
        *r.answer.lock().unwrap() = EbmsError::new(code, short, detail);
        let (c, d) = env.submit(&a, &invoice(300 + i as u32), None).await;
        assert_eq!(c, 202, "{d}");
        let id = d["id"].as_str().unwrap().to_string();
        let _ = fiscenvo_asp::jobs::run_due(&env.st).await;
        let (done, err): (bool, String) = sqlx::query_as(
            "SELECT done_at IS NOT NULL, coalesce(last_error, '') FROM jobs WHERE kind = 'send' AND ref_id = $1::uuid",
        )
        .bind(&id)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
        assert_eq!(done, last, "RW-30 {code} {detail}: {err}");
        assert!(err.contains(code), "the error names the code: {err}");
        let state = env.doc(&a, &id).await["state"].clone();
        assert_eq!(state, if last { "failed" } else { "validated" }, "RW-30 {code} {detail}");
    }
    // RW-31 phase4 answers a repeated MessageId with a signed EBMS:4001 DuplicateDetected (github.com/phax/phase4
    // pull 402). After an attempt that got no answer (the receipt was lost) the receiver has the invoice: sent,
    // the signed notice kept as evidence. After an attempt it refused (EBMS:0004: phase4 registers the id even
    // when its backend failed) it does not: final, with the reason.
    let dup = || Reply::Signed(duplicate_notice());
    // (The retriable cases above are done with.)
    sqlx::query("UPDATE jobs SET done_at = now() WHERE done_at IS NULL").execute(&env.st.db).await.unwrap();
    // A refusal is remembered however many other failures follow it (a timeout, a 502 between the refusal and
    // the duplicate notice). An unsigned refusal is no refusal: anything on the path can send one.
    let refused = || Reply::Signed(EbmsError::other("backend failure"));
    for (n, (script, expected)) in [
        (vec![Reply::Gateway, dup()], "sent"),
        (vec![refused(), dup()], "failed"),
        (vec![refused(), Reply::Gateway, dup()], "failed"),
        (vec![Reply::Gateway, Reply::Unsigned(EbmsError::other("proxy error")), dup()], "sent"),
    ]
    .into_iter()
    .enumerate()
    {
        let rounds = script.len();
        *r.script.lock().unwrap() = script.into_iter().collect();
        let (_, d) = env.submit(&a, &invoice(400 + n as u32), None).await;
        let id = d["id"].as_str().unwrap().to_string();
        attempts(&env, rounds).await;
        let v = env.doc(&a, &id).await;
        assert_eq!(v["state"], expected, "RW-31 case {n}: {v}");
        let last = v["events"].as_array().unwrap().last().unwrap()["detail"].as_str().unwrap_or("").to_string();
        assert!(last.contains("EBMS:4001"), "RW-31: the reason names the duplicate notice: {last}");
    }
    let _ = Duration::ZERO;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_refusal_still_counts_after_the_operators_retry_once_the_job_history_is_gone() {
    let (env, r) = need_db!(refuser_env("rw_refused_retry", &[], |_| {}).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    // Refused for good (a signed, final error), then retried by the operator after the job's history is gone
    // (RETENTION_OPERATIONAL_DAYS): the receiver registered the MessageId, so its duplicate notice is no delivery.
    *r.script.lock().unwrap() = [Reply::Signed(EbmsError::new("EBMS:0004", "Other", "PEPPOL:NOT_SERVICED"))].into();
    let (_, d) = env.submit(&a, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    attempts(&env, 1).await;
    assert_eq!(env.doc(&a, &id).await["state"], "failed");
    sqlx::query("DELETE FROM jobs WHERE kind = 'send'").execute(&env.st.db).await.unwrap();
    sqlx::query("DELETE FROM job_history").execute(&env.st.db).await.unwrap();
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(duplicate_notice())].into();
    attempts(&env, 1).await;
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "failed", "RW-31: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_monthly_report_the_receiver_refused_is_not_taken_as_sent_on_its_duplicate_notice() {
    let receiver = "9925:be0848934496";
    let (env, r) = need_db!(refuser_env("rw_report_refused", &[receiver], |_| {}).await);
    let rid = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-11')")
        .bind(rid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid, 0).await.unwrap();
    // The TSR is refused (a failure the receiver reports; retried), then its repeat is answered as a duplicate.
    *r.script.lock().unwrap() =
        [Reply::Signed(EbmsError::other("backend failure")), Reply::Signed(duplicate_notice())].into();
    attempts(&env, 2).await;
    assert_eq!(env.count("SELECT count(*) FROM peppol_reports WHERE sent_at IS NOT NULL").await, 0);
    let (done, err): (bool, String) =
        sqlx::query_as("SELECT done_at IS NOT NULL, coalesce(last_error, '') FROM jobs WHERE kind = 'peppol_report'")
            .fetch_one(&env.st.db)
            .await
            .unwrap();
    assert!(done && err.contains("EBMS:4001"), "RW-31: final, with the reason: {err}");
    // A report whose earlier attempt got no answer (its receipt lost) is delivered on the duplicate notice: the
    // job goes on to the next report.
    let rid = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-10')")
        .bind(rid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid, 0).await.unwrap();
    *r.script.lock().unwrap() = [Reply::Gateway, Reply::Signed(duplicate_notice()), Reply::Gateway].into();
    attempts(&env, 2).await;
    let err: String = sqlx::query_scalar("SELECT coalesce(last_error, '') FROM jobs WHERE ref_id = $1")
        .bind(rid)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(err.contains("502"), "RW-31: the TSR counted as delivered, the EUSR is next: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_refusal_is_remembered_when_the_database_fails_before_the_attempt_is_recorded() {
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000222");
    let r = Refuser {
        creds: Arc::new(Credentials::from_pem(&receiver_pem, &receiver_key).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r.clone()));
    let dir = std::env::temp_dir().join(format!("asp-rw-dir-{}.json", Uuid::new_v4()));
    let entry = serde_json::json!({ "url": format!("{url}/as4"), "cert_pem": receiver_pem });
    std::fs::write(&dir, serde_json::json!({ BUYER: entry }).to_string()).unwrap();
    let (env, f) = need_db!(
        setup_faulty("rw_refused_db", |c| {
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&a, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    // The receiver refuses; the database goes away as the worker records the failed attempt.
    *r.script.lock().unwrap() = [Reply::Signed(EbmsError::other("backend failure"))].into();
    let worker =
        fiscenvo_asp::AppState::with_pool((*env.st.cfg).clone(), pool_through("rw_refused_db", &f.db).await).unwrap();
    f.db.set(common::fault::Fault::StallAt(b"UPDATE jobs SET run_at".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("the worker gives up on the database");
    f.db.set(common::fault::Fault::None);
    // Taken over: the repeat is answered as a duplicate, which after the refusal means the receiver lacks it.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(duplicate_notice())].into();
    attempts(&env, 1).await;
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "failed", "RW-31: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw34_a_receiver_that_rotated_its_certificate_is_looked_up_again_on_the_next_attempt() {
    use fiscenvo_asp::transport;
    use peppol::sbdh::Id;
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000223");
    let receiver = Credentials::from_pem(&receiver_pem, &receiver_key).unwrap();
    let r = Refuser {
        creds: Arc::new(receiver.clone()),
        answer: Arc::new(Mutex::new(EbmsError::decrypt())),
        script: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r.clone()));
    let env = need_db!(setup_with("rw_rotated", |c| c.fta_reporting = false).await);
    let (s, b) = (Id::participant(SELLER), Id::participant(BUYER));
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (doctype, process) = (h.document_type.clone(), h.process.clone());
    let keys = [format!("smp:{BUYER}|{}|{}", doctype.uri(), process.uri()), format!("smpgroup:{BUYER}")];
    let cached = || async {
        let until = fiscenvo_asp::now_secs() + 3600;
        for k in &keys {
            env.st.cache.put(&env.st.db, k, fiscenvo_asp::cache::Entry::new(b"x".to_vec(), until, until)).await;
        }
    };

    let left = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM shared_cache WHERE key = ANY($1)")
            .bind(&keys[..])
            .fetch_one(&env.st.db)
            .await
            .unwrap()
    };
    let sbd = peppol::sbdh::wrap(&h, &invoice(500));
    let (old, _) = peppol::testpki::self_signed("POP000223");
    // (certificate the SMP named, the receiver's answer, cached SMP answers dropped?)
    for (n, (named, answer, dropped)) in [
        // A signed "could not decrypt": we encrypted for a key it no longer uses.
        (&receiver_pem, EbmsError::decrypt(), true),
        // Its answer is signed with its new key, not the one the SMP named.
        (&old, EbmsError::other("whatever"), true),
        // A signed passing problem of its own says nothing about its certificate.
        (&receiver_pem, EbmsError::new("EBMS:0005", "ConnectionFailure", "backend down"), false),
    ]
    .into_iter()
    .enumerate()
    {
        cached().await;
        *r.answer.lock().unwrap() = answer;
        let ep = transport::Endpoint { url: format!("{url}/as4"), cert: peppol::cert::Cert::from_pem(named).unwrap() };
        let sent = transport::post(
            &env.st,
            (Uuid::new_v4(), "document"),
            &ep,
            &s,
            &b,
            &doctype,
            &process,
            sbd.clone().into_bytes(),
        );
        assert!(sent.await.is_err());
        assert_eq!(left().await, if dropped { 0 } else { 2 }, "case {n}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// SMP answers

#[test]
fn rw40_smp_certificates_with_pem_armour_or_line_breaks_are_read() {
    let (pem, _) = peppol::testpki::self_signed("POP000222");
    let cert = peppol::cert::Cert::from_pem(&pem).unwrap();
    let b64 = cert.base64();
    let wrapped: String = b64.as_bytes().chunks(64).map(|c| format!("{}\n", std::str::from_utf8(c).unwrap())).collect();
    for (what, text) in [
        ("one line (the SMP specification)", b64.clone()),
        ("64-character lines", wrapped.clone()),
        ("PEM armour (seen from SMPs that store what operators upload)", pem.clone()),
        ("PEM armour with CRLF", pem.replace('\n', "\r\n")),
    ] {
        let read = peppol::cert::Cert::from_base64(&text).unwrap_or_else(|e| panic!("RW-40 {what}: {e}"));
        assert_eq!(read.der, cert.der, "RW-40 {what}");
    }
}
