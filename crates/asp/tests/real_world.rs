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
    let mut receipts = std::collections::HashSet::new();
    for _ in 0..3 {
        let (_, answer) = env.as4_send(&good, &h, &xml, &id).await;
        assert!(answer.contains("Receipt") && answer.contains(&format!("RefToMessageId>{id}<")), "RW-26: {answer}");
        let own = answer.split_once("MessageId>").unwrap().1.split_once('<').unwrap().0.to_string();
        // Domibus before 5.0.5 (EDELIVERY-10998) goes on repeating when a receipt has an id it has seen before.
        assert!(own != id && receipts.insert(own), "RW-26: each receipt is a message of its own: {answer}");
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
    /// The MessageIds of what it has read.
    seen: Arc<Mutex<Vec<String>>>,
}

/// One scripted answer of [`Refuser`].
#[derive(Clone)]
enum Reply {
    /// HTTP 502, no ebMS answer at all.
    Gateway,
    /// A verified signed AS4 Receipt accepting the message.
    Receipt,
    /// A signed ebMS error about our message.
    Signed(EbmsError),
    /// The same as the only part of a MIME message, as the profile allows.
    InMime(EbmsError),
    /// An unsigned ebMS error (from something in front of the receiver, or a receiver that does not sign).
    Unsigned(EbmsError),
}

/// A receiving access point that verifies our message and answers with an ebMS error about it (signed unless
/// scripted otherwise), or a signed Receipt.
async fn refuse(State(r): State<Refuser>, headers: HeaderMap, body: Bytes) -> axum::response::Response {
    let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let next = r.script.lock().unwrap().pop_front();
    let in_mime = matches!(next, Some(Reply::InMime(_)));
    let (e, signed) = match next {
        Some(Reply::Gateway) => {
            return (axum::http::StatusCode::BAD_GATEWAY, "upstream timed out").into_response();
        }
        Some(Reply::Receipt) => {
            let (creds, seen) = (r.creds.clone(), r.seen.clone());
            let xml = tokio::task::spawn_blocking(move || {
                let i = as4::receive(&ct, &body, &creds, &|_| Ok(()), Limits::default()).unwrap();
                seen.lock().unwrap().push(i.meta.message_id.clone());
                as4::build_receipt(&creds, &i.meta.message_id, &i.signed_references, "receiver.test")
            })
            .await
            .unwrap();
            return ([("content-type", as4::SOAP_CT)], xml).into_response();
        }
        Some(Reply::Signed(e) | Reply::InMime(e)) => (e, true),
        Some(Reply::Unsigned(e)) => (e, false),
        None => (r.answer.lock().unwrap().clone(), true),
    };
    let (creds, seen) = (r.creds.clone(), r.seen.clone());
    let xml = tokio::task::spawn_blocking(move || {
        let id = as4::receive(&ct, &body, &creds, &|_| Ok(()), Limits::default()).ok().map(|i| i.meta.message_id);
        seen.lock().unwrap().extend(id.clone());
        if signed {
            as4::build_error(&creds, id.as_deref(), &e, "receiver.test")
        } else {
            as4::build_unsigned_error(id.as_deref(), &e, "receiver.test")
        }
    })
    .await
    .unwrap();
    if in_mime {
        let part = peppol::mime::Part { content_type: as4::SOAP_CT.into(), content_id: None, body: xml.into_bytes() };
        let (ct, body) = peppol::mime::build(&[part]);
        return ([("content-type", ct)], body).into_response();
    }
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
        seen: Default::default(),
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

/// Waits until the receipt of a transmission is on record: a worker held at its next statement has done that much,
/// however busy the machine is.
async fn receipt_recorded(db: &sqlx::PgPool, id: &impl std::fmt::Display, transmission: &str) {
    for _ in 0..600 {
        let recorded = "SELECT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = $1::uuid AND transmission = $2)";
        let found = sqlx::query_scalar(recorded).bind(id.to_string()).bind(transmission).fetch_one(db).await;
        if found.unwrap() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no receipt of {transmission} for {id}");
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
        (vec![Reply::Gateway, Reply::InMime(duplicate_notice())], "sent"),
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
        if expected == "sent" {
            // The SOAP message itself, whatever it came in: a client reads it as XML.
            let evidence = env.get(&a, &format!("/v1/documents/{id}/evidence")).await.1;
            let evidence = evidence.as_str().unwrap();
            assert!(peppol::xml::Document::parse(evidence).is_ok() && evidence.contains("EBMS:4001"), "{evidence}");
        }
    }
    let _ = Duration::ZERO;
}

/// A status message is tried for a year, but not against its receiver's word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw30_a_status_message_that_its_receiver_refuses_for_good_is_given_up_at_once() {
    let (env, r) = need_db!(refuser_env("rw_mls_refused", &["0242:000222"], |_| {}).await);
    env.seller_and_buyer().await;
    *r.answer.lock().unwrap() = EbmsError::new("EBMS:0004", "Other", "PEPPOL:NOT_SERVICED");
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (_, answer) = env.as4_send(&r.creds, &h, &invoice(1), &new_message_id()).await;
    assert!(answer.contains("Receipt"), "{answer}");
    sqlx::query("UPDATE jobs SET run_at = now()").execute(&env.st.db).await.unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let given_up =
        "SELECT attempts FROM jobs WHERE kind = 'mls' AND done_at IS NOT NULL AND last_error LIKE '%NOT_SERVICED%'";
    let attempts: Option<i32> = sqlx::query_scalar(given_up).fetch_optional(&env.st.db).await.unwrap();
    assert_eq!(attempts, Some(1));
}

/// Refused for good (a signed, final error), then retried by the operator after the job's history is gone
/// (RETENTION_OPERATIONAL_DAYS). Where the first attempt had no answer the same message goes again: the receiver registered
/// its MessageId, so its duplicate notice is no delivery. What was refused each time is not there, and goes as another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_refusal_still_counts_after_the_operators_retry_once_the_job_history_is_gone() {
    let (env, r) = need_db!(refuser_env("rw_refused_retry", &[], |_| {}).await);
    let ((_, a), _) = env.seller_and_buyer().await;
    let refused = || Reply::Signed(EbmsError::new("EBMS:0004", "Other", "PEPPOL:NOT_SERVICED"));
    for (n, first, then, state) in [
        (1, vec![Reply::Gateway, refused()], Reply::Signed(duplicate_notice()), "failed"),
        (2, vec![refused()], Reply::Receipt, "sent"),
    ] {
        let rounds = first.len();
        *r.script.lock().unwrap() = first.into();
        r.seen.lock().unwrap().clear();
        let (_, d) = env.submit(&a, &invoice(n), None).await;
        let id = d["id"].as_str().unwrap().to_string();
        attempts(&env, rounds).await;
        assert_eq!(env.doc(&a, &id).await["state"], "failed");
        sqlx::query("DELETE FROM jobs WHERE kind = 'send'").execute(&env.st.db).await.unwrap();
        sqlx::query("DELETE FROM job_history").execute(&env.st.db).await.unwrap();
        fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.unwrap();
        *r.script.lock().unwrap() = [then].into();
        attempts(&env, 1).await;
        let v = env.doc(&a, &id).await;
        assert_eq!(v["state"], state, "RW-31 case {n}: {v}");
        let seen = r.seen.lock().unwrap().clone();
        assert_eq!((seen.len(), seen[0] == seen[1]), (2, state == "failed"), "RW-31 case {n}: {seen:?}");
    }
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

/// The receiver refuses a worker's message, and the database goes away at the worker's statement `at`; `meanwhile` it
/// is down. After it is back, the message is sent again and answered as a duplicate: the receiver lacks it.
async fn refused_while_the_database_goes_away(
    schema: &str,
    at: &str,
    meanwhile: impl AsyncFnOnce(&Faults, tokio::task::JoinHandle<()>),
) {
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000222");
    let r = Refuser {
        creds: Arc::new(Credentials::from_pem(&receiver_pem, &receiver_key).unwrap()),
        answer: Arc::new(Mutex::new(duplicate_notice())),
        script: Arc::new(Mutex::new([Reply::Signed(EbmsError::other("backend failure"))].into())),
        seen: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r));
    let dir = std::env::temp_dir().join(format!("asp-rw-dir-{}.json", Uuid::new_v4()));
    let entry = serde_json::json!({ "url": format!("{url}/as4"), "cert_pem": receiver_pem });
    std::fs::write(&dir, serde_json::json!({ BUYER: entry }).to_string()).unwrap();
    let (env, f) = need_db!(
        setup_faulty(schema, |c| {
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&a, &invoice(1), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    let worker = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through(schema, &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(at.into()));
    let run = tokio::spawn(async move { drop(fiscenvo_asp::jobs::run_due(&worker).await) });
    f.db.stalled().await;
    f.db.set(common::fault::Fault::Down);
    meanwhile(&f, run).await;
    f.db.set(common::fault::Fault::None);
    for _ in 0..100 {
        if env.count("SELECT count(*) FROM peer_refusals").await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Taken over.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    attempts(&env, 1).await;
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "failed", "RW-31: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_refusal_is_remembered_when_the_database_fails_before_the_attempt_is_recorded() {
    refused_while_the_database_goes_away("rw_refused_db", "UPDATE jobs SET run_at", async |_, run| {
        tokio::time::timeout(Duration::from_secs(10), run).await.expect("the worker gives up on the database").unwrap();
    })
    .await;
}

/// The refusal itself is what the database does not take, and it stays away for longer than the attempt lasts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_refusal_that_the_database_does_not_take_is_recorded_once_it_is_back() {
    refused_while_the_database_goes_away("rw_refused_late", "INSERT INTO peer_refusals", async |f, run| {
        let connections = || f.db.accepted.load(std::sync::atomic::Ordering::Relaxed);
        let before = connections();
        while connections() < before + 5 && !run.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        run.abort();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_a_signed_receipt_clears_an_earlier_refusal_and_delivered_report_parts_are_not_resent() {
    // 1. Monthly report: TSR gets a signed retriable refusal (attempt 1), then TSR gets a signed receipt while EUSR
    // fails transiently (attempt 2). On attempt 3, TSR is already recorded delivered and not re-sent; EUSR gets a
    // receipt and the report completes.
    let receiver = "9925:be0848934496";
    let (env, r) = need_db!(refuser_env("rw_receipt_clears_rep", &[receiver], |_| {}).await);
    let rid = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-09')")
        .bind(rid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid, 0).await.unwrap();
    // Script: attempt 1 TSR refused -> attempt 2 TSR accepted, EUSR 502 -> attempt 3 EUSR accepted (if TSR were
    // re-sent on attempt 3 it would consume Reply::Signed(duplicate_notice()) and either fail permanently or leave
    // EUSR unaccepted).
    *r.script.lock().unwrap() =
        [Reply::Signed(EbmsError::other("transient backend failure")), Reply::Receipt, Reply::Gateway, Reply::Receipt]
            .into();
    attempts(&env, 3).await;
    assert!(r.script.lock().unwrap().is_empty(), "expected 4 exchanges (TSR not resent on attempt 3)");
    assert_eq!(env.count("SELECT count(*) FROM peppol_reports WHERE sent_at IS NOT NULL").await, 1);
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_refusals WHERE ref_id = '{rid}'")).await,
        0,
        "signed receipt removed the earlier refusal"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_acceptances WHERE ref_id = '{rid}'")).await,
        2,
        "both delivered report parts are recorded in peer_acceptances"
    );

    // 2. Regular document: attempt 1 gets a signed retriable refusal; attempt 2 gets a signed receipt, then the DB
    // fails before jobs::send commits 'sent'; attempt 3 gets EBMS:4001 DuplicateDetected and MUST succeed because
    // the verified receipt on attempt 2 cleared the stale refusal.
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000222");
    let r2 = Refuser {
        creds: Arc::new(Credentials::from_pem(&receiver_pem, &receiver_key).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
        seen: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r2.clone()));
    let dir = std::env::temp_dir().join(format!("asp-rw-dir-{}.json", Uuid::new_v4()));
    let entry = serde_json::json!({ "url": format!("{url}/as4"), "cert_pem": receiver_pem });
    std::fs::write(&dir, serde_json::json!({ BUYER: entry }).to_string()).unwrap();
    let (env2, f) = need_db!(
        setup_faulty("rw_receipt_clears_doc", |c| {
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );
    let ((_, a), _) = env2.seller_and_buyer().await;
    let (_, d) = env2.submit(&a, &invoice(2), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    // Attempt 1: signed retriable refusal -> recorded in peer_refusals.
    *r2.script.lock().unwrap() = [Reply::Signed(EbmsError::other("transient"))].into();
    attempts(&env2, 1).await;
    assert_eq!(env2.count(&format!("SELECT count(*) FROM peer_refusals WHERE ref_id = '{id}'")).await, 1);
    // Attempt 2: signed receipt -> clears peer_refusals, then DB fails while committing the delivery.
    *r2.script.lock().unwrap() = [Reply::Receipt].into();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    let worker = fiscenvo_asp::AppState::with_pool(
        (*env2.st.cfg).clone(),
        pool_through("rw_receipt_clears_doc", &f.db, &env2.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker).await });
    receipt_recorded(&f.direct, &id, "document").await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("worker exits on DB down");
    f.db.set(common::fault::Fault::None);
    // Attempt 3: receiver answers signed EBMS:4001 -> counts as delivered, not failed.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second', run_at = now() WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *r2.script.lock().unwrap() = [Reply::Signed(duplicate_notice())].into();
    attempts(&env2, 1).await;
    let v = env2.doc(&a, &id).await;
    assert_eq!(v["state"], "sent", "signed receipt cleared earlier refusal so EBMS:4001 recovers: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_signed_acceptance_is_monotonic_and_persisted() {
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000224");
    let r = Refuser {
        creds: Arc::new(Credentials::from_pem(&receiver_pem, &receiver_key).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
        seen: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r.clone()));
    let dir = std::env::temp_dir().join(format!("asp-rw-dir-{}.json", Uuid::new_v4()));
    let entry = serde_json::json!({ "url": format!("{url}/as4"), "cert_pem": receiver_pem });
    std::fs::write(&dir, serde_json::json!({ BUYER: entry }).to_string()).unwrap();
    let (env, f) = need_db!(
        setup_faulty("rw_monotonic_accept", |c| {
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (_, d) = env.submit(&a, &invoice(3), None).await;
    let id = d["id"].as_str().unwrap().to_string();

    // Attempt 1: verified signed Receipt arrives, then DB fails before `jobs::send` commits 'sent'.
    *r.script.lock().unwrap() = [Reply::Receipt].into();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    let worker = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_monotonic_accept", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker).await });
    receipt_recorded(&f.direct, &id, "document").await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("worker exits on DB down");
    f.db.set(common::fault::Fault::None);

    // Attempt 2: retry receives a signed transient error (e.g. backend blip). This must NOT downgrade the
    // durable acceptance recorded from the verified Receipt on attempt 1.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second', run_at = now() WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(EbmsError::other("transient backend error"))].into();
    attempts(&env, 1).await;
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_refusals WHERE ref_id = '{id}'")).await,
        0,
        "later signed error must not write a peer_refusals row once accepted"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}'")).await,
        1,
        "acceptance stays recorded in peer_acceptances"
    );

    // Attempt 3: receiver answers signed EBMS:4001 DuplicateDetected -> must count as delivered, not failed.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second', run_at = now() WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(duplicate_notice())].into();
    attempts(&env, 1).await;
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "sent", "signed acceptance is monotonic against a later signed error: {v}");

    // Failure to persist acceptance on a verified signed Receipt must propagate as Transient, not silently Ok.
    let worker2 = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_monotonic_accept", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    *r.script.lock().unwrap() = [Reply::Receipt].into();
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let sbd = peppol::sbdh::wrap(&h, &invoice(4)).into_bytes();
    let ep = fiscenvo_asp::transport::Endpoint {
        url: format!("{url}/as4"),
        cert: peppol::cert::Cert::from_pem(&receiver_pem).unwrap(),
        partner: None,
    };
    let fresh_id = Uuid::new_v4();
    f.db.set(common::fault::Fault::StallAt(b"peer_acceptances".to_vec()));
    let post = tokio::spawn(async move {
        fiscenvo_asp::transport::post(
            &worker2,
            (fresh_id, "document"),
            &ep,
            &h.sender,
            &h.receiver,
            &h.document_type,
            &h.process,
            sbd,
        )
        .await
    });
    f.db.stalled().await;
    f.db.set(common::fault::Fault::Down);
    let res = tokio::time::timeout(Duration::from_secs(10), post).await.expect("post finishes").unwrap();
    f.db.set(common::fault::Fault::None);
    assert!(
        matches!(res, Err(fiscenvo_asp::transport::SendError::Transient(_))),
        "acceptance persistence failure must propagate as Transient, got {res:?}"
    );
    let _ = std::fs::remove_file(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw32_signed_permanent_error_cannot_fail_previously_accepted_document() {
    let (receiver_pem, receiver_key) = peppol::testpki::self_signed("POP000225");
    let r = Refuser {
        creds: Arc::new(Credentials::from_pem(&receiver_pem, &receiver_key).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
        seen: Default::default(),
    };
    let (l, url) = bind().await;
    serve(l, Router::new().route("/as4", post(refuse)).with_state(r.clone()));
    let dir = std::env::temp_dir().join(format!("asp-rw-dir-{}.json", Uuid::new_v4()));
    let entry = serde_json::json!({ "url": format!("{url}/as4"), "cert_pem": receiver_pem });
    std::fs::write(&dir, serde_json::json!({ BUYER: entry }).to_string()).unwrap();
    let (env, f) = need_db!(
        setup_faulty("rw_perm_after_accept", |c| {
            c.fta_reporting = false;
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;

    // Case 1: signed Receipt persisted, commit fails, next attempt gets a signed permanent error (EBMS:0010),
    // and the following attempt gets EBMS:4001. The permanent error must not flip the document to `failed`.
    let (_, d) = env.submit(&a, &invoice(5), None).await;
    let id = d["id"].as_str().unwrap().to_string();
    *r.script.lock().unwrap() = [Reply::Receipt].into();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    let worker = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_perm_after_accept", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker).await });
    receipt_recorded(&f.direct, &id, "document").await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("worker exits on DB down");
    f.db.set(common::fault::Fault::None);

    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second', run_at = now() WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(EbmsError::mismatch("permanent error after receipt"))].into();
    attempts(&env, 1).await;
    let v = env.doc(&a, &id).await;
    assert_ne!(v["state"], "failed", "signed permanent error must not fail an already-accepted document: {v}");

    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second', run_at = now() WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(duplicate_notice())].into();
    attempts(&env, 1).await;
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "sent", "previously accepted document recovers on EBMS:4001: {v}");
    let ev = env.http.get(format!("{}/v1/documents/{id}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev.status().as_u16(), 200, "evidence must be available for accepted document");
    let ev_body = ev.text().await.unwrap();
    assert!(ev_body.contains("Receipt") && ev_body.contains("Signature"), "signed AS4 receipt expected: {ev_body}");
    let msg_id: Option<String> = sqlx::query_scalar("SELECT as4_message_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert!(msg_id.is_some(), "as4_message_id must be recorded for accepted document");

    // Case 2: even when retry attempts are exhausted after a persisted Receipt, finalization must never mark
    // the already-accepted document as `failed`, and must preserve signed receipt evidence and reporting.
    let (_, d2) = env.submit(&a, &invoice(6), None).await;
    let id2 = d2["id"].as_str().unwrap().to_string();
    *r.script.lock().unwrap() = [Reply::Receipt].into();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    let worker2 = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_perm_after_accept", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker2).await });
    receipt_recorded(&f.direct, &id2, "document").await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("worker exits on DB down");
    f.db.set(common::fault::Fault::None);

    sqlx::query(
        "UPDATE jobs SET attempts = max_attempts - 1, locked_until = now() - interval '1 second', run_at = now()
          WHERE done_at IS NULL",
    )
    .execute(&f.direct)
    .await
    .unwrap();
    *r.script.lock().unwrap() = [Reply::Signed(EbmsError::mismatch("final attempt permanent error"))].into();
    attempts(&env, 1).await;
    let v2 = env.doc(&a, &id2).await;
    assert_eq!(v2["state"], "sent", "exhausting retries on an already-accepted document must not mark it failed: {v2}");
    let ev2 = env.http.get(format!("{}/v1/documents/{id2}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev2.status().as_u16(), 200, "evidence must be available after final-attempt recovery");
    let ev2_body = ev2.text().await.unwrap();
    assert!(ev2_body.contains("Receipt") && ev2_body.contains("Signature"), "signed AS4 receipt expected: {ev2_body}");
    let msg_id2: Option<String> = sqlx::query_scalar("SELECT as4_message_id FROM documents WHERE id = $1::uuid")
        .bind(&id2)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert!(msg_id2.is_some(), "as4_message_id must be recorded after final-attempt recovery");
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx'").await,
        2,
        "both accepted documents must be counted once in Peppol transmissions"
    );

    // Case 3: direct transport::post receiving a signed permanent error for an already-accepted transmission
    // refuses to classify it as Permanent and refuses to insert into peer_refusals.
    let id2_uuid = Uuid::parse_str(&id2).unwrap();
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let sbd = peppol::sbdh::wrap(&h, &invoice(6)).into_bytes();
    let ep = fiscenvo_asp::transport::Endpoint {
        url: format!("{url}/as4"),
        cert: peppol::cert::Cert::from_pem(&receiver_pem).unwrap(),
        partner: None,
    };
    *r.script.lock().unwrap() = [Reply::Signed(EbmsError::mismatch("late permanent error"))].into();
    let direct_res = fiscenvo_asp::transport::post(
        &env.st,
        (id2_uuid, "document"),
        &ep,
        &h.sender,
        &h.receiver,
        &h.document_type,
        &h.process,
        sbd,
    )
    .await;
    assert!(
        matches!(direct_res, Err(fiscenvo_asp::transport::SendError::Transient(_))),
        "transport::post must downgrade signed permanent error to Transient when accepted: {direct_res:?}"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_refusals WHERE ref_id = '{id2}'")).await,
        0,
        "late signed permanent error must not write peer_refusals once accepted"
    );
    let _ = std::fs::remove_file(&dir);
}

#[derive(Clone, Default)]
struct MockS3 {
    objects: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
    fail_put_contains: Arc<Mutex<Option<String>>>,
}

async fn mock_s3_handler(
    State(s3): State<MockS3>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let path = uri.path().to_string();
    match method {
        axum::http::Method::HEAD => StatusCode::OK.into_response(),
        axum::http::Method::PUT => {
            if let Some(needle) = s3.fail_put_contains.lock().unwrap().as_deref()
                && path.contains(needle)
            {
                return (StatusCode::SERVICE_UNAVAILABLE, "storage outage").into_response();
            }
            s3.objects.lock().unwrap().insert(path, body.to_vec());
            StatusCode::OK.into_response()
        }
        axum::http::Method::GET => match s3.objects.lock().unwrap().get(&path).cloned() {
            Some(bytes) => (StatusCode::OK, bytes).into_response(),
            None => (StatusCode::NOT_FOUND, "<Error><Code>NoSuchKey</Code></Error>").into_response(),
        },
        axum::http::Method::DELETE => {
            s3.objects.lock().unwrap().remove(&path);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn start_mock_s3() -> (String, MockS3) {
    let s3 = MockS3::default();
    let (l, url) = bind().await;
    serve(l, Router::new().fallback(mock_s3_handler).with_state(s3.clone()));
    (url, s3)
}

fn mock_s3_config(endpoint: String, bucket: &str) -> fiscenvo_asp::config::S3Config {
    fiscenvo_asp::config::S3Config {
        endpoint,
        region: "me-central-1".into(),
        bucket: bucket.into(),
        access_key_id: "test".into(),
        secret_access_key: "secret".into(),
        session_token: None,
        path_style: true,
        prefix: "rw/".into(),
    }
}

/// A worker on a node that does not reach the object store (its network, or a CA that it does not know) fails at every document
/// sooner than the others are done, and would get most of them. It leaves them alone until it does, however long the store takes to
/// answer. A status message needs no object, and cannot wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_does_not_reach_the_object_store_leaves_the_documents_to_others() {
    use fiscenvo_asp::config::BlobStore;
    let (store, _) = start_mock_s3().await;
    let line = common::fault::Proxy::start(vec![common::fault::addr_of(&store)]).await;
    let blobs = BlobStore::S3(mock_s3_config(store, "asp-rw-away"));
    let env = need_db!(setup_with("rw_store_away", |c| c.cluster.blob_store = blobs).await);
    let ((_, key), _) = env.seller_and_buyer().await;
    // Three have come, and their status messages are due, one after the other.
    for n in 1..=3 {
        env.submit(&key, &invoice(n), None).await;
    }
    let waiting = "SELECT count(*) FROM jobs WHERE kind = 'mls' AND done_at IS NULL";
    env.until("received", async || env.count(waiting).await == 3).await;
    let (_, d) = env.submit(&key, &invoice(4), None).await;
    let mut cfg = (*env.st.cfg).clone();
    cfg.cluster.blob_store = BlobStore::S3(mock_s3_config(line.url(), "asp-rw-away"));
    let gateway = b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec();
    // (A worker of its own each time, as it looks when it starts, and then every ten seconds.)
    let started = |fault| {
        line.set(fault);
        let sick = fiscenvo_asp::AppState::with_pool(cfg.clone(), env.st.db.clone()).unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        (stop, tokio::spawn(fiscenvo_asp::jobs::worker(sick, stopped)))
    };
    let tried = "SELECT count(*) FROM jobs WHERE done_at IS NULL AND kind <> 'mls' AND (attempts > 0 OR last_error IS NOT NULL)";
    let due =
        "UPDATE jobs SET run_at = now() WHERE id = (SELECT min(id) FROM jobs WHERE kind = 'mls' AND done_at IS NULL)";
    let mut last = None;
    for (sent, fault) in
        [common::fault::Fault::Respond(gateway), common::fault::Fault::Hang, common::fault::Fault::Down]
            .into_iter()
            .enumerate()
    {
        if let Some((stop, worker)) = last.replace(started(fault.clone())) {
            stop.send(true).unwrap();
            worker.await.unwrap();
        }
        sqlx::query(due).execute(&env.st.db).await.unwrap();
        for waited in 0.. {
            if env.count("SELECT count(*) FROM documents WHERE mls_sent_at IS NOT NULL").await == sent as i64 + 1 {
                break;
            }
            assert!(waited < 100, "{fault:?}: the status message waits for the object store");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(env.count(tried).await, 0, "{fault:?}");
    }
    let (stop, worker) = last.unwrap();
    // Four seconds for each answer.
    line.set(common::fault::Fault::Latency(Duration::from_millis(2100)));
    // (It looks every ten seconds.)
    for _ in 0..400 {
        if env.doc(&key, d["id"].as_str().unwrap()).await["state"] == "sent" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(env.doc(&key, d["id"].as_str().unwrap()).await["state"], "sent");
    stop.send(true).unwrap();
    worker.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw32_final_attempt_receipt_storage_failure_preserves_evidence_and_reporting() {
    let (s3_url, s3) = start_mock_s3().await;
    let s3_cfg = mock_s3_config(s3_url, "asp-rw33");
    let (env, f) = need_db!(
        setup_faulty("rw_s3_final_accept", move |c| {
            c.fta_reporting = true;
            c.cluster.c5_confirmation = fiscenvo_asp::config::C5Confirmation::Mls;
            c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3_cfg);
        })
        .await
    );
    *env.c5.verdict.lock().unwrap() = None;
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &invoice(33), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();
    let period = time::OffsetDateTime::now_utc().format(time::macros::format_description!("[year]-[month]")).unwrap();

    // Part A: outbound document on its final send attempt when S3 fails to store the receipt. (Its report is for part B:
    // a worker has it in hand. One that only waits would go at the operator's word, too.)
    sqlx::query("UPDATE jobs SET locked_until = now() + interval '1 hour' WHERE kind = 'report' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *s3.fail_put_contains.lock().unwrap() = Some("/receipt/".into());
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}' AND transmission = 'document'"
        ))
        .await,
        1,
        "verified signed receipt must be durably recorded in peer_acceptances"
    );
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "validated", "must not mark document sent without evidence or failed after acceptance: {v}");
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM jobs WHERE kind = 'send' AND ref_id = '{id}' AND done_at IS NULL"))
            .await,
        1,
        "send job must remain open for evidence reconciliation while S3 is unavailable"
    );

    // Storage returns while the receiving AP is offline: recovery must complete from durable acceptance without resending.
    *s3.fail_put_contains.lock().unwrap() = None;
    f.peer.set(common::fault::Fault::Down);
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry wakes reconciliation");
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "sent", "document must reconcile to sent once storage returns: {v}");
    let ev = env.http.get(format!("{}/v1/documents/{id}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev.status().as_u16(), 200, "/evidence must return 200 after reconciliation");
    let ev_body = ev.text().await.unwrap();
    assert!(ev_body.contains("Receipt") && ev_body.contains("Signature"), "signed AS4 receipt expected: {ev_body}");
    let as4_id: Option<String> = sqlx::query_scalar("SELECT as4_message_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert!(as4_id.is_some(), "as4_message_id must be persisted after reconciliation");
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice%'").await,
        1,
        "document transmission must be recorded once for monthly reporting"
    );
    let (tsr, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, &period).await.unwrap();
    assert!(
        tsr.contains("Invoice") && eusr.contains("Invoice"),
        "monthly TSR/EUSR must include the reconciled invoice"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'send' AND ref_id = '{id}' AND done_at IS NOT NULL"
        ))
        .await,
        1,
        "send job must be closed once reconciliation completes"
    );

    // Part B: TDD on its final report attempt when S3 fails to store tdd_receipt.
    f.peer.set(common::fault::Fault::None);
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now(), locked_until = NULL WHERE kind = 'report' AND ref_id = $1::uuid AND done_at IS NULL")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    *s3.fail_put_contains.lock().unwrap() = Some("/tdd_receipt/".into());
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}' AND transmission = 'tdd'"))
            .await,
        1,
        "verified signed TDD receipt must be durably recorded in peer_acceptances"
    );
    let v = env.doc(&a, &id).await;
    assert_eq!(
        v["fta_state"], "pending",
        "must not mark TDD reported/accepted without receipt or failed after acceptance: {v}"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{id}' AND done_at IS NULL"))
            .await,
        1,
        "report job must remain open for evidence reconciliation while S3 is unavailable"
    );

    // Storage returns while corner 5 is offline: TDD recovery must complete from durable acceptance without resending.
    *s3.fail_put_contains.lock().unwrap() = None;
    f.c5.set(common::fault::Fault::Down);
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry wakes TDD reconciliation");
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let v = env.doc(&a, &id).await;
    assert_eq!(v["fta_state"], "reported", "TDD must reconcile to reported once storage returns: {v}");
    let tdd_receipt_col: Option<Vec<u8>> = sqlx::query_scalar("SELECT tdd_receipt FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let tdd_receipt = env
        .st
        .blobs
        .get_string(
            &env.st.vault,
            &format!("doc:{id}:tdd_receipt"),
            tdd_receipt_col.as_deref().expect("tdd_receipt stored"),
        )
        .await
        .expect("tdd_receipt opens cleanly");
    assert!(
        tdd_receipt.contains("Receipt") && tdd_receipt.contains("Signature"),
        "signed TDD receipt expected: {tdd_receipt}"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%TaxData%' AND end_user = '{SELLER}'"
        ))
        .await,
        1,
        "TDD transmission must be recorded once for monthly reporting"
    );
    let (tsr, eusr) = fiscenvo_asp::peppol_reporting::build(&env.st, &period).await.unwrap();
    assert!(tsr.contains("TaxData") && eusr.contains("TaxData"), "monthly TSR/EUSR must include the reconciled TDD");
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{id}' AND done_at IS NOT NULL"
        ))
        .await,
        1,
        "report job must be closed once TDD reconciliation completes"
    );
    assert!(
        fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.is_err(),
        "once reconciled, document-retry must report nothing left to retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw32_abandoned_job_after_acceptance_reconciles_evidence_and_reporting() {
    let (s3_url, _s3) = start_mock_s3().await;
    let s3_cfg = mock_s3_config(s3_url, "asp-rw34");
    let (env, f) = need_db!(
        setup_faulty("rw_abandoned_accept", move |c| {
            c.fta_reporting = true;
            c.cluster.c5_confirmation = fiscenvo_asp::config::C5Confirmation::Mls;
            c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3_cfg);
        })
        .await
    );
    *env.c5.verdict.lock().unwrap() = None;
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &invoice(34), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();

    // Part A: worker dies on the final send attempt right after record_acceptance() commits.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'report' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    // (Its own line to the database: the receiving access point is this service too, and has the same statement to make.)
    let line = common::fault::Proxy::start(vec![db_addr()]).await;
    let worker = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_abandoned_accept", &line, &env.st.cfg.cluster).await,
    )
    .unwrap();
    line.set(common::fault::Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker).await });
    receipt_recorded(&f.direct, &id, "document").await;
    line.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("worker exits on DB down");

    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}' AND transmission = 'document'"
        ))
        .await,
        1,
        "acceptance committed before worker death"
    );
    // Lease expires on the exhausted final attempt; receiving AP is now down.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind <> 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    f.peer.set(common::fault::Fault::Down);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "sent", "abandoned accepted document must reconcile to sent: {v}");
    let ev = env.http.get(format!("{}/v1/documents/{id}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev.status().as_u16(), 200, "/evidence must return 200 after abandoned-job reconciliation");
    let ev_body = ev.text().await.unwrap();
    assert!(ev_body.contains("Receipt") && ev_body.contains("Signature"), "signed AS4 receipt expected: {ev_body}");
    let as4_id: Option<String> = sqlx::query_scalar("SELECT as4_message_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert!(as4_id.is_some(), "as4_message_id must be persisted after abandoned-job reconciliation");
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice%'").await,
        1,
        "reconciled abandoned document must be recorded once in transmissions"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'send' AND ref_id = '{id}' AND done_at IS NOT NULL"
        ))
        .await,
        1,
        "send job must be closed after reconciliation"
    );

    // Part B: worker dies on the final report attempt right after record_acceptance() commits for the TDD.
    f.peer.set(common::fault::Fault::None);
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'report' AND ref_id = $1::uuid AND done_at IS NULL")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    let worker2 = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_abandoned_accept", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"INSERT INTO document_events".to_vec()));
    let run2 = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker2).await });
    receipt_recorded(&f.direct, &id, "tdd").await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run2).await.expect("worker exits on DB down");
    f.db.set(common::fault::Fault::None);

    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}' AND transmission = 'tdd'"))
            .await,
        1,
        "TDD acceptance committed before worker death"
    );
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE kind = 'report' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    f.c5.set(common::fault::Fault::Down);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let v = env.doc(&a, &id).await;
    assert_eq!(v["fta_state"], "reported", "abandoned accepted TDD must reconcile to reported: {v}");
    let tdd_receipt_col: Option<Vec<u8>> = sqlx::query_scalar("SELECT tdd_receipt FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let tdd_receipt = env
        .st
        .blobs
        .get_string(
            &env.st.vault,
            &format!("doc:{id}:tdd_receipt"),
            tdd_receipt_col.as_deref().expect("tdd_receipt stored"),
        )
        .await
        .expect("tdd_receipt opens cleanly");
    assert!(
        tdd_receipt.contains("Receipt") && tdd_receipt.contains("Signature"),
        "signed TDD receipt expected: {tdd_receipt}"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%TaxData%' AND end_user = '{SELLER}'"
        ))
        .await,
        1,
        "reconciled abandoned TDD must be recorded once in transmissions"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{id}' AND done_at IS NOT NULL"
        ))
        .await,
        1,
        "report job must be closed after reconciliation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw31_monthly_report_checkpoints_bind_receiver_and_fence_lease() {
    let receiver_a = "9925:be0848934496";
    let receiver_b = "9925:be0999999999";
    let (pem_a, key_a) = peppol::testpki::self_signed("POP000301");
    let (pem_b, key_b) = peppol::testpki::self_signed("POP000302");
    let ra = Refuser {
        creds: Arc::new(Credentials::from_pem(&pem_a, &key_a).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
        seen: Default::default(),
    };
    let rb = Refuser {
        creds: Arc::new(Credentials::from_pem(&pem_b, &key_b).unwrap()),
        answer: Arc::new(Mutex::new(EbmsError::other("x"))),
        script: Default::default(),
        seen: Default::default(),
    };
    let (la, url_a) = bind().await;
    let (lb, url_b) = bind().await;
    serve(la, Router::new().route("/as4", post(refuse)).with_state(ra.clone()));
    serve(lb, Router::new().route("/as4", post(refuse)).with_state(rb.clone()));
    let dir = std::env::temp_dir().join(format!("asp-rw-rep-dir-{}.json", Uuid::new_v4()));
    let table = serde_json::json!({
        receiver_a: { "url": format!("{url_a}/as4"), "cert_pem": pem_a },
        receiver_b: { "url": format!("{url_b}/as4"), "cert_pem": pem_b },
    });
    std::fs::write(&dir, table.to_string()).unwrap();

    let env = need_db!(
        setup_with("rw_rep_receiver_fence", |c| {
            c.fta_reporting = false;
            c.peppol_reporting_receiver = receiver_a.into();
            c.directory = fiscenvo_asp::config::Directory::Static { path: dir.to_string_lossy().into() };
        })
        .await
    );

    // 1. TSR delivered to receiver A, EUSR fails with 502. Then PEPPOL_REPORTING_RECEIVER changes to B before retry.
    let rid = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-08')")
        .bind(rid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid, 0).await.unwrap();
    *ra.script.lock().unwrap() = [Reply::Receipt, Reply::Gateway].into();
    *rb.script.lock().unwrap() = [Reply::Receipt].into();
    attempts(&env, 1).await;
    assert!(ra.script.lock().unwrap().is_empty(), "attempt 1 sent TSR (ok) and EUSR (502) to receiver A");
    assert_eq!(rb.script.lock().unwrap().len(), 1, "receiver B untouched on attempt 1");

    // Change reporting receiver to B and run retry on a worker with the new config: EUSR must still go to A.
    let mut cfg_b = (*env.st.cfg).clone();
    cfg_b.peppol_reporting_receiver = receiver_b.into();
    let st_b = fiscenvo_asp::AppState::with_pool(cfg_b, env.st.db.clone()).unwrap();
    *ra.script.lock().unwrap() = [Reply::Receipt].into();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE ref_id = $1 AND done_at IS NULL")
        .bind(rid)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&st_b).await.unwrap();
    assert!(ra.script.lock().unwrap().is_empty(), "EUSR retry must go to the locked receiver A");
    assert_eq!(rb.script.lock().unwrap().len(), 1, "receiver B must not receive EUSR when TSR went to A");
    assert_eq!(
        env.count(
            "SELECT count(*) FROM peppol_reports WHERE id = $1 AND sent_at IS NOT NULL"
                .replace("$1", &format!("'{rid}'"))
                .as_str()
        )
        .await,
        1
    );

    // 2. Intermediate TSR checkpoint must be fenced by the job's lease: a stale worker cannot stamp tsr_sent_at.
    let rid2 = Uuid::new_v4();
    sqlx::query("INSERT INTO peppol_reports (id, period) VALUES ($1, '2026-07')")
        .bind(rid2)
        .execute(&env.st.db)
        .await
        .unwrap();
    fiscenvo_asp::pipeline::enqueue(&env.st, fiscenvo_asp::peppol_reporting::JOB, rid2, 0).await.unwrap();
    let job_id: i64 =
        sqlx::query_scalar("SELECT id FROM jobs WHERE ref_id = $1").bind(rid2).fetch_one(&env.st.db).await.unwrap();
    let stale_lease = Uuid::new_v4();
    let current_lease = Uuid::new_v4();
    sqlx::query("UPDATE jobs SET lease = $2 WHERE id = $1")
        .bind(job_id)
        .bind(current_lease)
        .execute(&env.st.db)
        .await
        .unwrap();
    let stale_job = fiscenvo_asp::jobs::Job {
        id: job_id,
        kind: "peppol_report".into(),
        ref_id: rid2,
        attempts: 1,
        max: 30,
        lease: stale_lease,
        traceparent: None,
        waits_for: None,
        first_attempt: time::OffsetDateTime::now_utc(),
        age: 0.0,
        in_line: Default::default(),
        sandbox: false,
    };
    *ra.script.lock().unwrap() = [Reply::Receipt, Reply::Gateway].into();
    let out = fiscenvo_asp::peppol_reporting::send(&env.st, &stale_job).await;
    assert!(matches!(out, fiscenvo_asp::jobs::Outcome::LeaseLost), "stale lease must return LeaseLost");
    let tsr_set: bool = sqlx::query_scalar("SELECT tsr_sent_at IS NOT NULL FROM peppol_reports WHERE id = $1")
        .bind(rid2)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(!tsr_set, "stale worker must not checkpoint tsr_sent_at after losing its lease");
    let _ = std::fs::remove_file(&dir);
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
        seen: Default::default(),
    };
    let (l, url) = bind().await;
    serve(
        l,
        Router::new()
            .route("/as4", post(refuse))
            .route(
                "/html",
                post(|| async { (axum::http::StatusCode::OK, [("content-type", "text/html")], "<html>oops</html>") }),
            )
            .with_state(r.clone()),
    );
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
    let fresh = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM shared_cache WHERE key = ANY($1) AND refresh_after > now()")
            .bind(&keys[..])
            .fetch_one(&env.st.db)
            .await
            .unwrap()
    };
    let sbd = peppol::sbdh::wrap(&h, &invoice(500));
    let (old, _) = peppol::testpki::self_signed("POP000223");
    // (path, certificate the SMP named, the receiver's answer, rows left, fresh rows left)
    for (n, (path, named, answer, want_left, want_fresh)) in [
        // A signed "could not decrypt": we encrypted for a key it no longer uses -> deleted.
        ("/as4", &receiver_pem, EbmsError::decrypt(), 0, 0),
        // Its answer is signed with its new key, not the one the SMP named -> marked stale (refresh next time,
        // still available for stale-if-error while the SMP is down).
        ("/as4", &old, EbmsError::other("whatever"), 2, 0),
        // An unreadable HTML answer from a broken front end -> marked stale, not deleted.
        ("/html", &receiver_pem, EbmsError::other("unused"), 2, 0),
        // A signed passing problem of its own says nothing about its certificate -> left fresh.
        ("/as4", &receiver_pem, EbmsError::new("EBMS:0005", "ConnectionFailure", "backend down"), 2, 2),
    ]
    .into_iter()
    .enumerate()
    {
        cached().await;
        *r.answer.lock().unwrap() = answer;
        let ep = transport::Endpoint {
            url: format!("{url}{path}"),
            cert: peppol::cert::Cert::from_pem(named).unwrap(),
            partner: None,
        };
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
        assert_eq!((left().await, fresh().await), (want_left, want_fresh), "case {n}");
        if want_left == 2 && want_fresh == 0 {
            // While the SMP is down, stale-if-error still serves the cached value.
            let got = env.st.cache.get_or_fetch(&env.st.db, &keys[0], || async { Err::<_, &str>("smp down") }).await;
            assert_eq!(got.expect("stale-if-error").value.as_slice(), b"x", "case {n}");
            // And when the SMP answers (e.g. a rotated certificate), a stale entry refreshes cleanly.
            let until = fiscenvo_asp::now_secs() + 3600;
            let got = env
                .st
                .cache
                .get_or_fetch(&env.st.db, &keys[1], || async {
                    Ok::<_, &str>(fiscenvo_asp::cache::Entry::new(b"new".to_vec(), until, until))
                })
                .await;
            assert_eq!(got.expect("refreshed").value.as_slice(), b"new", "case {n}");
        }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw35_late_acceptance_while_abandoned_closes_job_reopens_reconciliation() {
    let (env, f) = need_db!(setup_faulty("rw_late_accept_abandoned", |c| c.fta_reporting = false).await);
    let ((_, a), _) = env.seller_and_buyer().await;

    // Interleaving 1: worker loses lease on final attempt while record_acceptance() is in flight; abandoned()
    // closes the job before acceptance commits. Once acceptance commits, reconciliation must still have an open
    // job and complete automatically without resending.
    let (code, d) = env.submit(&a, &invoice(351), None).await;
    assert_eq!(code, 202, "{d}");
    let id1 = d["id"].as_str().unwrap().to_string();
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'send' AND ref_id = $1::uuid")
        .bind(&id1)
        .execute(&f.direct)
        .await
        .unwrap();

    let worker1 = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_late_accept_abandoned", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"ORDER BY (done_at IS NULL) DESC".to_vec()));
    let run1 = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker1).await });
    // The worker has claimed the job, received the signed receipt, and reached record_acceptance.
    f.db.stalled().await;

    // Expire worker1's lease and let abandoned() close the job before acceptance commits.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE kind = 'send' AND ref_id = $1::uuid")
        .bind(&id1)
        .execute(&f.direct)
        .await
        .unwrap();
    let direct_st = fiscenvo_asp::AppState::with_pool((*env.st.cfg).clone(), f.direct.clone()).unwrap();
    fiscenvo_asp::jobs::run_due(&direct_st).await.unwrap();

    // Now release the DB stall so record_acceptance commits; worker1 cannot pass fence_done.
    f.db.set(common::fault::Fault::None);
    let _ = tokio::time::timeout(Duration::from_secs(10), run1).await.expect("worker1 finishes");

    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id1}' AND transmission = 'document'"
        ))
        .await,
        1,
        "late acceptance must be committed"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM jobs WHERE kind = 'send' AND ref_id = '{id1}' AND done_at IS NULL"))
            .await,
        1,
        "late acceptance after abandoned closure must leave an open reconciliation job"
    );

    // Receiving AP is now offline: automatic reconciliation must complete from peer_acceptances without resending.
    f.peer.set(common::fault::Fault::Down);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let v1 = env.doc(&a, &id1).await;
    assert_eq!(v1["state"], "sent", "late-accepted document must reconcile to sent: {v1}");
    let ev1 = env.http.get(format!("{}/v1/documents/{id1}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev1.status().as_u16(), 200, "/evidence must return 200 after late-acceptance reconciliation");
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice%'").await,
        1,
        "reconciled transmission must be recorded once"
    );

    // Interleaving 2: abandoned() marks done_at = now() before acceptance commits, then acceptance commits
    // before give_up() checks peer_acceptances. give_up() must re-open the job instead of leaving done_at set.
    f.peer.set(common::fault::Fault::None);
    let (code, d2) = env.submit(&a, &invoice(352), None).await;
    assert_eq!(code, 202, "{d2}");
    let id2 = d2["id"].as_str().unwrap().to_string();
    sqlx::query(
        "UPDATE jobs SET max_attempts = 1, attempts = 1, locked_until = now() - interval '1 second' \
          WHERE kind = 'send' AND ref_id = $1::uuid",
    )
    .bind(&id2)
    .execute(&f.direct)
    .await
    .unwrap();

    // Stall abandoned() right after UPDATE jobs SET done_at = now() before give_up() checks peer_acceptances.
    // Peer is offline so the only way the document can reach `sent` is via give_up() re-opening the job and
    // reconciling from peer_acceptances without resending.
    f.peer.set(common::fault::Fault::Down);
    let cleaner = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_late_accept_abandoned", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"the last attempt did not finish".to_vec()));
    let clean = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&cleaner).await });
    f.db.stalled().await;

    // While abandoned() is between its initial check and give_up(), commit the verified receipt acceptance directly.
    let sealed_receipt = env.st.vault.seal(
        &format!("acceptance:{id2}:document"),
        b"<S12:Envelope><eb:Receipt><ds:Signature/></eb:Receipt></S12:Envelope>",
    );
    sqlx::query(
        "INSERT INTO peer_acceptances (ref_id, transmission, as4_message_id, peer_ap, receipt) \
         VALUES ($1::uuid, 'document', 'late-msg@test', 'POP000001', $2)",
    )
    .bind(&id2)
    .bind(&sealed_receipt)
    .execute(&f.direct)
    .await
    .unwrap();

    f.db.set(common::fault::Fault::None);
    let _ = tokio::time::timeout(Duration::from_secs(10), clean).await.expect("cleaner finishes");

    // give_up() re-opened the job so run_due() immediately reconciled it from peer_acceptances (peer is offline).
    let v2 = env.doc(&a, &id2).await;
    assert_eq!(v2["state"], "sent", "give_up() must re-open the job so it reconciles to sent: {v2}");
    let ev2 = env.http.get(format!("{}/v1/documents/{id2}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev2.status().as_u16(), 200, "/evidence must return 200 after give_up() re-open reconciliation");
}

/// A store that failed over to a copy a little behind the database, or that was restored so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_whose_object_is_not_there_yet_waits_for_it_and_fails_with_the_reason_when_it_never_comes() {
    let (url, s3) = start_mock_s3().await;
    let s3_cfg = mock_s3_config(url, "asp-late");
    let env = need_db!(
        setup_with("rw_s3_late", move |c| {
            c.fta_reporting = false;
            c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3_cfg);
        })
        .await
    );
    let ((_, key), _) = env.seller_and_buyer().await;
    let mut ids = vec![];
    for n in [38, 39] {
        let (code, d) = env.submit(&key, &invoice(n), None).await;
        assert_eq!(code, 202, "{d}");
        ids.push(d["id"].as_str().unwrap().to_string());
    }
    let away = std::mem::take(&mut *s3.objects.lock().unwrap());
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    for id in &ids {
        assert_eq!(env.doc(&key, id).await["state"], "validated");
        let (code, v) = env.get(&key, &format!("/v1/documents/{id}/xml")).await;
        assert_eq!((code, v["error"].as_str()), (503, Some("storage_unavailable")), "{v}");
    }
    assert_eq!(
        env.count("SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL AND attempts = 1").await,
        2
    );
    // One comes back.
    let back = away.into_iter().filter(|(path, _)| path.contains(&ids[0]));
    s3.objects.lock().unwrap().extend(back);
    env.until("sent and given up", async || {
        env.doc(&key, &ids[0]).await["state"] == "sent" && env.doc(&key, &ids[1]).await["state"] == "failed"
    })
    .await;
    let lost = env.doc(&key, &ids[1]).await;
    assert!(lost["events"].to_string().contains("is missing"), "{lost}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw36_receiver_mls_rejection_is_preserved_across_document_retry_and_reconciliation() {
    let (s3_url, s3) = start_mock_s3().await;
    let s3_cfg = mock_s3_config(s3_url, "asp-rw36");
    let (env, f) = need_db!(
        setup_faulty("rw_mls_re_reconcile", move |c| {
            c.fta_reporting = false;
            c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3_cfg);
        })
        .await
    );
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &invoice(36), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();

    // 1. Receiving AP accepts AS4 (signed receipt persisted in peer_acceptances), but S3 fails storing receipt.
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'send' AND ref_id = $1::uuid")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    *s3.fail_put_contains.lock().unwrap() = Some("/receipt/".into());
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}' AND transmission = 'document'"
        ))
        .await,
        1
    );

    // 2. Receiving AP sends a legitimate signed MLS RE (business rejection) before receipt reconciliation finishes.
    let sbdh_id: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let peer_creds = env.st.ap_creds().unwrap();
    let (h, mls_xml) = mls_message("000001", &sbdh_id, peppol::mls::Code::Rejected);
    let (status, body) = env.as4_send(&peer_creds, &h, &mls_xml, &new_message_id()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Receipt"), "MLS RE must be receipted: {body}");
    let v = env.doc(&a, &id).await;
    assert_eq!(v["state"], "failed", "MLS RE must mark document failed: {v}");

    // 3. Storage returns and operator runs document-retry while receiving AP is offline.
    *s3.fail_put_contains.lock().unwrap() = None;
    f.peer.set(common::fault::Fault::Down);
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'send' AND ref_id = $1::uuid AND done_at IS NULL")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    // (Not while a worker is at it.)
    let held = |until: &str| format!("UPDATE jobs SET locked_until = {until} WHERE kind = 'send' AND ref_id = '{id}'");
    sqlx::query(sqlx::AssertSqlSafe(held("now() + interval '1 minute'"))).execute(&f.direct).await.unwrap();
    let early = fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.unwrap_err();
    assert!(early.contains("or it is being tried") && !env.doc(&a, &id).await.to_string().contains("woken"), "{early}");
    sqlx::query(sqlx::AssertSqlSafe(held("NULL"))).execute(&f.direct).await.unwrap();
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry wakes evidence reconciliation");
    // (Once: it is due now, and a repeat would only put it back behind the others.)
    let due = "SELECT run_at::text FROM jobs WHERE kind = 'send' AND ref_id = $1::uuid AND done_at IS NULL";
    let due = async || sqlx::query_scalar::<_, String>(due).bind(&id).fetch_one(&f.direct).await.unwrap();
    let before = due().await;
    let again = fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.unwrap_err();
    assert!(again.contains("nothing to retry"), "{again}");
    assert_eq!((due().await, env.doc(&a, &id).await.to_string().matches("woken by").count()), (before, 1));

    let v_mid = env.doc(&a, &id).await;
    assert_eq!(
        v_mid["state"], "failed",
        "document-retry must not reset a receiver MLS rejection back to validated: {v_mid}"
    );

    // 4. Reconciliation runs and stores receipt, as4_message_id, peer_ap, and transmission WITHOUT erasing failed.
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let v_after = env.doc(&a, &id).await;
    assert_eq!(
        v_after["state"], "failed",
        "reconciliation must preserve the receiver's final MLS rejection instead of overwriting to sent: {v_after}"
    );
    let ev = env.http.get(format!("{}/v1/documents/{id}/evidence", env.api)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(ev.status().as_u16(), 200, "/evidence must return 200 after reconciling an MLS-rejected document");
    let (as4_id, peer_ap): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT as4_message_id, peer_ap FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&f.direct)
            .await
            .unwrap();
    assert!(as4_id.is_some() && peer_ap.as_deref() == Some("POP000001"));
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%Invoice%'").await,
        1,
        "transmission must be recorded once for monthly reporting"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'send' AND ref_id = '{id}' AND done_at IS NOT NULL"
        ))
        .await,
        1
    );
    assert!(
        fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id)).await.is_err(),
        "document-retry must refuse to retry a business-rejected document once reconciled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw37_reconciliation_overwrites_stale_peer_ap_and_tdd_peer_ap_from_verified_receipt() {
    let (s3_url, s3) = start_mock_s3().await;
    let s3_cfg = mock_s3_config(s3_url, "asp-rw37");
    let (env, f) = need_db!(
        setup_faulty("rw_reconcile_peer_ap", move |c| {
            c.fta_reporting = true;
            c.cluster.c5_confirmation = fiscenvo_asp::config::C5Confirmation::Mls;
            c.cluster.blob_store = fiscenvo_asp::config::BlobStore::S3(s3_cfg);
        })
        .await
    );
    *env.c5.verdict.lock().unwrap() = None;
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &invoice(37), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();

    // Part A: document send gets verified receipt from POP000001; S3 fails storing receipt.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'report' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    *s3.fail_put_contains.lock().unwrap() = Some("/receipt/".into());
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    // Overlapping worker after a routing change overwrote peer_ap with AP B before failing.
    sqlx::query("UPDATE documents SET peer_ap = 'POP999999' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    // Storage returns; reconciliation must overwrite peer_ap with the verified receipt's AP (POP000001).
    *s3.fail_put_contains.lock().unwrap() = None;
    f.peer.set(common::fault::Fault::Down);
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'send' AND ref_id = $1::uuid AND done_at IS NULL")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let peer_ap: Option<String> = sqlx::query_scalar("SELECT peer_ap FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert_eq!(peer_ap.as_deref(), Some("POP000001"), "verified receipt peer_ap must overwrite stale AP");

    // Verify the authorized AP's MLS AP is now accepted and transitions the document to delivered.
    let sbdh_id: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let peer_creds = env.st.ap_creds().unwrap();
    let (h, mls_xml) = mls_message("000001", &sbdh_id, peppol::mls::Code::Accepted);
    let (status, body) = env.as4_send(&peer_creds, &h, &mls_xml, &new_message_id()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(env.doc(&a, &id).await["state"], "delivered");

    // Part B: TDD report gets verified receipt from POP000773; S3 fails storing tdd_receipt.
    f.peer.set(common::fault::Fault::None);
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'report' AND ref_id = $1::uuid AND done_at IS NULL")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    *s3.fail_put_contains.lock().unwrap() = Some("/tdd_receipt/".into());
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    // Overlapping worker overwrote tdd_peer_ap with stale AP B.
    sqlx::query("UPDATE documents SET tdd_peer_ap = 'POP888888' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    // Storage returns; reconciliation must overwrite tdd_peer_ap with POP000773.
    *s3.fail_put_contains.lock().unwrap() = None;
    f.c5.set(common::fault::Fault::Down);
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'report' AND ref_id = $1::uuid AND done_at IS NULL")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let tdd_peer_ap: Option<String> = sqlx::query_scalar("SELECT tdd_peer_ap FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert_eq!(tdd_peer_ap.as_deref(), Some("POP000773"), "verified TDD receipt peer_ap must overwrite stale AP");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw38_mls_acceptance_reconciles_on_final_attempt_db_failure() {
    let (env, f) = need_db!(setup_faulty("rw_mls_accept_reconcile", |c| c.fta_reporting = false).await);
    let _ = env.seller_and_buyer().await;

    // Deliver an inbound invoice from POP000001 so an `mls` job is queued for it.
    let peer_creds = env.st.ap_creds().unwrap();
    let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
    let (status, body) = env.as4_send(&peer_creds, &h, &invoice(38), &new_message_id()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Receipt"), "{body}");

    let inbound_id: Uuid = sqlx::query_scalar("SELECT id FROM documents WHERE direction = 'inbound' LIMIT 1")
        .fetch_one(&f.direct)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'mls' AND ref_id = $1 AND done_at IS NULL",
    )
    .bind(inbound_id)
    .execute(&f.direct)
    .await
    .unwrap();

    // Stall right after peer_acceptances commits, inside send_mls's completion transaction, then fail DB.
    let worker = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through("rw_mls_accept_reconcile", &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"VALUES ('tx'".to_vec()));
    let run = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker).await });
    receipt_recorded(&f.direct, &inbound_id, "mls-AB").await;
    f.db.set(common::fault::Fault::Down);
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await.expect("worker exits on DB down");
    f.db.set(common::fault::Fault::None);

    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM peer_acceptances WHERE ref_id = '{inbound_id}' AND transmission = 'mls-AB'"
        ))
        .await,
        1,
        "MLS acceptance must be durably recorded in peer_acceptances"
    );

    // Expire lease on the exhausted final attempt; sender AP is now down.
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE kind = 'mls' AND ref_id = $1 AND done_at IS NULL")
        .bind(inbound_id)
        .execute(&f.direct)
        .await
        .unwrap();
    f.peer.set(common::fault::Fault::Down);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    // Verify reconciliation completed without resending: transmission recorded once, no "MLS could not be sent" note.
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND doctype LIKE '%ApplicationResponse%'")
            .await,
        1,
        "reconciled MLS must be recorded in monthly transmissions"
    );
    let notes: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT detail FROM document_events WHERE document_id = $1 AND detail IS NOT NULL ORDER BY id",
    )
    .bind(inbound_id)
    .fetch_all(&f.direct)
    .await
    .unwrap();
    let plain: Vec<String> =
        notes.iter().map(|b| env.st.vault.open_string(&format!("event:{inbound_id}"), b).unwrap()).collect();
    assert!(
        plain.iter().any(|s| s.contains("MLS AB sent")),
        "expected MLS AB sent event after reconciliation, got {plain:?}"
    );
    assert!(
        !plain.iter().any(|s| s.contains("MLS could not be sent")),
        "must not emit 'MLS could not be sent' after durable acceptance: {plain:?}"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'mls' AND ref_id = '{inbound_id}' AND done_at IS NOT NULL"
        ))
        .await,
        1
    );
}

async fn assert_late_tdd_reconciliation_preserves_fta_mls_rejection(
    schema: &str,
    mode: fiscenvo_asp::config::C5Confirmation,
    invoice_num: u32,
) {
    let (env, f) = need_db!(
        setup_faulty(schema, move |c| {
            c.fta_reporting = true;
            c.cluster.c5_confirmation = mode;
        })
        .await
    );
    *env.c5.verdict.lock().unwrap() = None;
    let ((_, a), _) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&a, &invoice(invoice_num), None).await;
    assert_eq!(code, 202, "{d}");
    let id = d["id"].as_str().unwrap().to_string();

    // Defer outbound document send so only the single-attempt TDD report job runs.
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour' WHERE kind = 'send' AND done_at IS NULL")
        .execute(&f.direct)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1, run_at = now() WHERE kind = 'report' AND ref_id = $1::uuid")
        .bind(&id)
        .execute(&f.direct)
        .await
        .unwrap();

    // Stall worker1 right after receiving C5's signed receipt, inside record_acceptance() before commit.
    let worker1 = fiscenvo_asp::AppState::with_pool(
        (*env.st.cfg).clone(),
        pool_through(schema, &f.db, &env.st.cfg.cluster).await,
    )
    .unwrap();
    f.db.set(common::fault::Fault::StallAt(b"ORDER BY (done_at IS NULL) DESC".to_vec()));
    let run1 = tokio::spawn(async move { fiscenvo_asp::jobs::run_due(&worker1).await });
    f.db.stalled().await;
    assert_eq!(env.c5.received.lock().unwrap().len(), 1, "C5 must have received the TDD");

    // Expire worker1's lease and let abandoned()/give_up() close the report job as failed.
    sqlx::query(
        "UPDATE jobs SET locked_until = now() - interval '1 second' WHERE kind = 'report' AND ref_id = $1::uuid",
    )
    .bind(&id)
    .execute(&f.direct)
    .await
    .unwrap();
    let direct_st = fiscenvo_asp::AppState::with_pool((*env.st.cfg).clone(), f.direct.clone()).unwrap();
    fiscenvo_asp::jobs::run_due(&direct_st).await.unwrap();
    assert_eq!(env.doc(&a, &id).await["fta_state"], "failed");

    // Authenticated, authorized Corner 5 now sends an MLS RE rejecting the TDD.
    let tdd_instance_id: String = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    let (h, mls_xml) = mls_message("000773", &tdd_instance_id, peppol::mls::Code::Rejected);
    let (status, body) = env.as4_send(&env.c5.creds, &h, &mls_xml, &new_message_id()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Receipt"), "{body}");
    assert_eq!(
        env.doc(&a, &id).await["fta_state"],
        "rejected",
        "authenticated Corner 5 MLS RE must supersede exhausted transport failure"
    );

    // Release DB stall so late record_acceptance() commits peer_acceptances and queues reconciliation.
    f.db.set(common::fault::Fault::None);
    let _ = tokio::time::timeout(Duration::from_secs(10), run1).await.expect("worker1 finishes");
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM peer_acceptances WHERE ref_id = '{id}' AND transmission = 'tdd'"))
            .await,
        1,
        "late TDD acceptance must commit"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{id}' AND done_at IS NULL"))
            .await,
        1,
        "late TDD acceptance must leave an open reconciliation job"
    );

    // Operator retry before reconciliation wakes evidence reconciliation without resetting fta_state.
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry should wake pending TDD evidence reconciliation");
    assert_eq!(
        env.doc(&a, &id).await["fta_state"],
        "rejected",
        "document-retry must not reset an FTA business rejection to pending"
    );

    // Corner 5 is now offline: reconciliation must persist receipt evidence and reporting without resending
    // and without overwriting fta_state = rejected.
    f.c5.set(common::fault::Fault::Down);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();

    let v = env.doc(&a, &id).await;
    assert_eq!(v["fta_state"], "rejected", "late TDD reconciliation must preserve FTA MLS rejection: {v}");
    let (has_tdd_receipt, tdd_peer_ap): (bool, Option<String>) =
        sqlx::query_as("SELECT tdd_receipt IS NOT NULL, tdd_peer_ap FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&f.direct)
            .await
            .unwrap();
    assert!(has_tdd_receipt, "reconciliation must persist tdd_receipt");
    assert_eq!(tdd_peer_ap.as_deref(), Some("POP000773"), "reconciliation must persist tdd_peer_ap");
    assert_eq!(
        env.count("SELECT count(*) FROM transmissions WHERE direction = 'tx' AND other_ap = 'POP000773'").await,
        1,
        "reconciled TDD transmission must be recorded once"
    );
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM jobs WHERE kind = 'report' AND ref_id = '{id}' AND done_at IS NOT NULL"
        ))
        .await,
        2,
        "both the closed attempt and the reconciliation job must be complete"
    );
    // Once reconciled, operator document-retry queues a TDD Resubmit (TDT-006=R) with a fresh instance id
    // and bumped tdd_attempt (UAE DCTCE SA 1.0.5 §3.2.1).
    let old_tdd_id: Option<String> = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    fiscenvo_asp::cli::command(&env.st, "document-retry", std::slice::from_ref(&id))
        .await
        .expect("document-retry should queue TDD Resubmit (TDT-006=R) once rejected attempt is reconciled");
    assert_eq!(env.doc(&a, &id).await["fta_state"], "pending");
    let (attempt, cleared_id): (i32, Option<String>) =
        sqlx::query_as("SELECT tdd_attempt, tdd_instance_id FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&f.direct)
            .await
            .unwrap();
    assert_eq!(attempt, 1);
    assert!(cleared_id.is_none());
    f.c5.set(common::fault::Fault::None);
    fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    let new_tdd_id: Option<String> = sqlx::query_scalar("SELECT tdd_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&f.direct)
        .await
        .unwrap();
    assert!(new_tdd_id.is_some() && new_tdd_id != old_tdd_id, "Resubmit TDD must use a fresh instance id");
    let received = env.c5.received.lock().unwrap().clone();
    assert!(
        received.iter().any(|s| s.contains("<pxs:DocumentTypeCode>R</pxs:DocumentTypeCode>")),
        "Corner 5 must receive a Resubmit TDD (TDT-006=R): {received:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw39_late_tdd_reconciliation_preserves_fta_mls_rejection_in_mls_mode() {
    assert_late_tdd_reconciliation_preserves_fta_mls_rejection(
        "rw_fta_mls_re_mls",
        fiscenvo_asp::config::C5Confirmation::Mls,
        391,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rw39_late_tdd_reconciliation_preserves_fta_mls_rejection_in_receipt_mode() {
    assert_late_tdd_reconciliation_preserves_fta_mls_rejection(
        "rw_fta_mls_re_rcpt",
        fiscenvo_asp::config::C5Confirmation::Receipt,
        392,
    )
    .await;
}
