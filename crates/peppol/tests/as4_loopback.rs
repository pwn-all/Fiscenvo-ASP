//! AS4 between two of our own access points, and the attacks the inbound side must refuse.

use std::sync::OnceLock;

use peppol::as4::{self, EbmsError, Limits, Response, UserMessage};
use peppol::cert::{Cert, Credentials};
use peppol::mime;
use peppol::sbdh::Id;
use peppol::testpki::self_signed_credentials;

struct Aps {
    a: Credentials,
    b: Credentials,
    c: Credentials,
}

fn aps() -> &'static Aps {
    static APS: OnceLock<Aps> = OnceLock::new();
    APS.get_or_init(|| Aps {
        a: self_signed_credentials("POP000001"),
        b: self_signed_credentials("POP000002"),
        c: self_signed_credentials("POP000003"),
    })
}

fn meta() -> UserMessage {
    UserMessage {
        message_id: as4::new_id("a.test"),
        timestamp: as4::now(),
        conversation_id: "conv-1".into(),
        from_party: String::new(),
        to_party: String::new(),
        service: "urn:peppol:bis:billing".into(),
        service_type: "cenbii-procid-ubl".into(),
        action: "peppol-doctype-wildcard::urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1".into(),
        original_sender: Id::participant("0235:1000000001"),
        final_recipient: Id::participant("0235:1000000002"),
    }
}

const SBD: &[u8] =
    b"<StandardBusinessDocument xmlns=\"http://www.unece.org/cefact/namespaces/StandardBusinessDocumentHeader\"/>";

fn trust_all(_: &Cert) -> Result<(), String> {
    Ok(())
}

fn receive_at_b(ct: &str, body: &[u8]) -> Result<as4::Inbound, as4::Refusal> {
    as4::receive(ct, body, &aps().b, &trust_all, Limits::default())
}

#[test]
fn round_trip_with_receipt() {
    let aps = aps();
    let m = meta();
    let sent = as4::build_user_message(&aps.a, &aps.b.cert, &m, SBD, "a.test").unwrap();
    let inbound = receive_at_b(&sent.content_type, &sent.body).unwrap();
    assert_eq!(inbound.sbd, SBD);
    assert_eq!(inbound.meta.from_party, "POP000001");
    assert_eq!(inbound.meta.to_party, "POP000002");
    assert_eq!(inbound.meta.final_recipient, m.final_recipient);
    assert_eq!(inbound.sender_cert, aps.a.cert);
    assert_eq!(inbound.signed_references.len(), 3);

    let receipt = as4::build_receipt(&aps.b, &inbound.meta.message_id, &inbound.signed_references, "b.test");
    match as4::read_response(as4::SOAP_CT, receipt.as_bytes(), &sent, &aps.b.cert).unwrap() {
        Response::Receipt { message_id, signer, .. } => {
            assert_eq!(message_id, m.message_id);
            assert_eq!(*signer, aps.b.cert);
        }
        other => panic!("{other:?}"),
    }
    // A receipt from someone else, or for other digests, is no evidence.
    let forged = as4::build_receipt(&aps.c, &inbound.meta.message_id, &inbound.signed_references, "c.test");
    assert!(as4::read_response(as4::SOAP_CT, forged.as_bytes(), &sent, &aps.b.cert).is_err());
    let other = as4::build_user_message(&aps.a, &aps.b.cert, &meta(), SBD, "a.test").unwrap();
    assert!(as4::read_response(as4::SOAP_CT, receipt.as_bytes(), &other, &aps.b.cert).is_err());

    let err = as4::build_error(&aps.b, Some(&m.message_id), &EbmsError::not_serviced(), "b.test");
    assert_eq!(
        as4::read_response(as4::SOAP_CT, err.as_bytes(), &sent, &aps.b.cert).unwrap(),
        Response::Error { code: "EBMS:0004".into(), detail: "PEPPOL:NOT_SERVICED".into(), signed: true }
    );
}

/// Rebuilds the MIME message after editing the SOAP envelope text.
fn edit_soap(sent: &as4::Sent, f: impl Fn(String) -> String) -> (String, Vec<u8>) {
    let mut parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
    parts[0].body = f(String::from_utf8(parts[0].body.clone()).unwrap()).into_bytes();
    mime::build(&parts)
}

fn code(r: Result<as4::Inbound, as4::Refusal>) -> String {
    let e = r.expect_err("must be refused").error;
    format!("{} {}", e.code, e.detail)
}

#[test]
fn tampered_header_is_refused() {
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    let (ct, body) = edit_soap(&sent, |s| s.replace("0235:1000000002", "0235:1000000666"));
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0101"), "digest mismatch");
}

#[test]
fn signature_wrapping_is_refused() {
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    // Move the signed eb:Messaging into a new header block and put a forged one in its place.
    let (ct, body) = edit_soap(&sent, |s| {
        let start = s.find("<eb:Messaging").unwrap();
        let end = s.find("</eb:Messaging>").unwrap() + "</eb:Messaging>".len();
        let signed = &s[start..end];
        let forged = signed
            .replace("0235:1000000002", "0235:1000000666")
            .replace("wsu:Id=\"id-messaging", "wsu:Id=\"x-messaging");
        let mut out = s.clone();
        out.replace_range(start..end, &format!("<w:Wrap xmlns:w=\"urn:wrap\">{signed}</w:Wrap>{forged}"));
        out
    });
    let msg = code(receive_at_b(&ct, &body));
    assert!(msg.contains("neither the Body nor eb:Messaging") || msg.contains("more than one"), "{msg}");

    // A second element with the same id is refused outright.
    let (ct, body) = edit_soap(&sent, |s| {
        let id_at = s.find("wsu:Id=\"id-body").unwrap();
        let id_end = s[id_at + 8..].find('"').unwrap() + id_at + 8;
        let id = s[id_at + 8..id_end].to_string();
        s.replace("</S12:Header>", &format!("<x:Dup xmlns:x=\"urn:x\" Id=\"{id}\"/></S12:Header>"))
    });
    assert!(code(receive_at_b(&ct, &body)).contains("not unique"));
}

#[test]
fn downgrades_and_foreign_algorithms_are_refused() {
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    for (from, to) in [
        ("xmldsig-more#rsa-sha256", "xmldsig#rsa-sha1"),
        ("xmlenc#sha256\"/><ds:DigestValue", "xmldsig#sha1\"/><ds:DigestValue"),
        ("xmlenc11#aes128-gcm", "xmlenc#aes128-cbc"),
        ("xmlenc11#mgf1sha256", "xmlenc11#mgf1sha1"),
        ("Attachment-Content-Signature-Transform", "Attachment-Complete-Signature-Transform"),
    ] {
        let (ct, body) = edit_soap(&sent, |s| {
            assert!(s.contains(from), "{from}");
            s.replacen(from, to, 1)
        });
        let msg = code(receive_at_b(&ct, &body));
        assert!(msg.starts_with("EBMS:0103") || msg.starts_with("EBMS:0101"), "{from}: {msg}");
    }
    let (ct, body) =
        edit_soap(&sent, |s| s.replacen("?>", "?><!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>", 1));
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0009"));
}

#[test]
fn payload_attacks_are_refused() {
    let aps = aps();
    let sent = as4::build_user_message(&aps.a, &aps.b.cert, &meta(), SBD, "a.test").unwrap();
    let mut parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
    // Flip a ciphertext bit: GCM refuses it.
    let mut flipped = parts.clone();
    *flipped[1].body.last_mut().unwrap() ^= 1;
    let (ct, body) = mime::build(&flipped);
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0102"));
    // An extra, unsigned attachment.
    parts.push(mime::Part {
        content_type: "application/octet-stream".into(),
        content_id: Some("extra@x".into()),
        body: b"x".to_vec(),
    });
    let (ct, body) = mime::build(&parts);
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0103"));
    // Addressed and encrypted to another access point: refused on the To party before any decryption.
    let to_c = as4::build_user_message(&aps.a, &aps.c.cert, &meta(), SBD, "a.test").unwrap();
    assert!(code(receive_at_b(&to_c.content_type, &to_c.body)).starts_with("EBMS:0010"));
    // Addressed to us but the key is wrapped for C: one decryption error.
    let (ct, body) = edit_soap(&to_c, |s| s.replace(">POP000003<", ">POP000002<"));
    let msg = code(receive_at_b(&ct, &body));
    assert!(msg.starts_with("EBMS:0101") || msg.starts_with("EBMS:0102"), "{msg}");
    // An untrusted signer is refused before decryption.
    let r = as4::receive(
        &sent.content_type,
        &sent.body,
        &aps.b,
        &|_| Err("not a Peppol AP certificate".into()),
        Limits::default(),
    );
    assert!(code(r).starts_with("EBMS:0101"));
    // A decompression bomb.
    let bomb = vec![b' '; 4 * 1024 * 1024];
    let sent = as4::build_user_message(&aps.a, &aps.b.cert, &meta(), &bomb, "a.test").unwrap();
    let r = as4::receive(
        &sent.content_type,
        &sent.body,
        &aps.b,
        &trust_all,
        Limits { max_payload: 1024 * 1024, ..Limits::default() },
    );
    assert!(code(r).starts_with("EBMS:0303"));
}

#[test]
fn party_ids_must_match_certificates() {
    let aps = aps();
    let sent = as4::build_user_message(&aps.a, &aps.b.cert, &meta(), SBD, "a.test").unwrap();
    // Received by an AP it was not addressed to (C holds B's key? no: C cannot decrypt). Re-address To only.
    let (ct, body) = edit_soap(&sent, |s| s.replace(">POP000001<", ">POP000009<"));
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0101"));
}

#[test]
fn resource_limits_hold_before_any_cryptography() {
    // Namespace URI bombs and declaration floods are refused by the parser.
    let long = format!("<r xmlns:a=\"urn:{}\"/>", "x".repeat(peppol::xml::MAX_NS_LEN + 1));
    assert!(peppol::xml::Document::parse(&long).is_err());
    let many: String = (0..=peppol::xml::MAX_NS_DECLS).map(|i| format!("<e xmlns:p{i}=\"urn:p\"/>")).collect();
    assert!(peppol::xml::Document::parse(&format!("<r>{many}</r>")).is_err());
    // An oversized SOAP part is refused before parsing.
    let big = format!("<x>{}</x>", " ".repeat(peppol::as4::MAX_ENVELOPE + 1));
    assert!(code(receive_at_b(as4::SOAP_CT, big.as_bytes())).starts_with("EBMS:0009"));
    // A huge PrefixList is refused (it would multiply canonicalisation work).
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    let list: String = (0..40).map(|i| format!("p{i} ")).collect();
    let (ct, body) = edit_soap(&sent, |s| {
        s.replacen(
            "<ds:Transform Algorithm=\"http://www.w3.org/2001/10/xml-exc-c14n#\"/>",
            &format!("<ds:Transform Algorithm=\"http://www.w3.org/2001/10/xml-exc-c14n#\"><ec:InclusiveNamespaces xmlns:ec=\"http://www.w3.org/2001/10/xml-exc-c14n#\" PrefixList=\"{list}\"/></ds:Transform>"),
            1,
        )
    });
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0103"));
    // Foreign attributes inside a Reference are refused (receipts repeat References verbatim).
    let (ct, body) = edit_soap(&sent, |s| {
        let i = s.find("<ds:SignedInfo").unwrap();
        format!("{}{}", &s[..i], s[i..].replacen("<ds:DigestMethod ", "<ds:DigestMethod foo=\"1\" ", 1))
    });
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0103"));
}

#[test]
fn nothing_is_decrypted_before_the_signature_verifies() {
    // A stranger pastes a trusted AP's certificate with a made-up signature value and a garbage encrypted key:
    // the answer must be the authentication failure, never a decryption verdict (no RSA-OAEP oracle, and no
    // private-key work for an unauthenticated caller).
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    let (ct, body) = edit_soap(&sent, |s| {
        let swap = |s: &str, open: &str, close: &str, with: &str| {
            let i = s.find(open).unwrap() + open.len();
            let j = s[i..].find(close).unwrap() + i;
            format!("{}{with}{}", &s[..i], &s[j..])
        };
        let s = swap(&s, "<ds:SignatureValue>", "</ds:SignatureValue>", &"A".repeat(344));
        swap(&s, "<xenc:CipherValue>", "</xenc:CipherValue>", &"AQ".repeat(170))
    });
    assert!(code(receive_at_b(&ct, &body)).starts_with("EBMS:0101"));
}

#[test]
fn error_details_with_control_characters_still_make_a_valid_signal() {
    // A MIME part header like `Content-Transfer-Encoding: \x01` ends up in the error text.
    let e = EbmsError::invalid_header("unsupported transfer encoding \u{1}\u{0}\u{1b}");
    let xml = as4::build_error(&aps().b, Some("m\u{2}@x"), &e, "b.test");
    assert!(peppol::xml::Document::parse(&xml).is_ok());
}

#[test]
fn a_signed_error_about_another_message_is_not_final() {
    // A captured, genuinely signed error replayed as the answer to a different message must not fail it.
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    for ref_to in [Some("someone-else@x"), None] {
        let err = as4::build_error(&aps().b, ref_to, &EbmsError::other("refused"), "b.test");
        match as4::read_response(as4::SOAP_CT, err.as_bytes(), &sent, &aps().b.cert).unwrap() {
            Response::Error { signed, .. } => assert!(!signed, "{ref_to:?}"),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn an_unsigned_error_is_read_as_an_unsigned_error() {
    // Ours (to strangers) and other access points' unsigned refusals: code and detail are kept, never final;
    // an unsigned receipt is still no evidence.
    let sent = as4::build_user_message(&aps().a, &aps().b.cert, &meta(), SBD, "a.test").unwrap();
    let err = as4::build_unsigned_error(Some(&meta().message_id), &EbmsError::not_serviced(), "b.test");
    assert_eq!(
        as4::read_response(as4::SOAP_CT, err.as_bytes(), &sent, &aps().b.cert).unwrap(),
        Response::Error { code: "EBMS:0004".into(), detail: "PEPPOL:NOT_SERVICED".into(), signed: false }
    );
    let inbound = receive_at_b(&sent.content_type, &sent.body).unwrap();
    let receipt = as4::build_receipt(&aps().b, &inbound.meta.message_id, &inbound.signed_references, "b.test");
    let start = receipt.find("<wsse:Security").unwrap();
    let end = receipt.find("</wsse:Security>").unwrap() + "</wsse:Security>".len();
    let unsigned = format!("{}{}", &receipt[..start], &receipt[end..]);
    let e = as4::read_response(as4::SOAP_CT, unsigned.as_bytes(), &sent, &aps().b.cert).unwrap_err();
    assert!(e.contains("no wsse:Security header"), "{e}");
}

#[test]
fn envelopes_with_too_many_nodes_are_refused_while_parsing() {
    // 400 KB of empty elements is under the envelope size limit but would cost tens of megabytes as a tree.
    let many = format!(
        "<S12:Envelope xmlns:S12=\"{}\"><S12:Header>{}</S12:Header><S12:Body/></S12:Envelope>",
        as4::S12,
        "<a/>".repeat(100_000)
    );
    let msg = code(receive_at_b(as4::SOAP_CT, many.as_bytes()));
    assert!(msg.contains("too many nodes"), "{msg}");
}
