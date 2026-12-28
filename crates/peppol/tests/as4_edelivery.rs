//! The EC eDelivery AS4 1.15/1.16 common profile between two access points that configured each other, and that
//! nothing of its freedom reaches the Peppol endpoint. (Against Domibus: tests/interop/domibus-env.sh.)

use std::sync::OnceLock;

use peppol::as4::{self, Limits, PEPPOL, Partner, Pmode, Refusal, Response, Sent, UserMessage};
use peppol::cert::{Cert, Credentials};
use peppol::mime;
use peppol::sbdh::Id;
use peppol::testpki::self_signed_credentials;

const PARTY: &str = "urn:oasis:names:tc:ebcore:partyid-type:unregistered";
const DOC: &[u8] = b"<?xml version=\"1.0\"?>\n<Invoice b='2' a=\"1\" xmlns=\"urn:x\"><!-- c --></Invoice>\n";
/// What the signature covers of it when it travels uncompressed (as WSS4J has it).
const CANONICAL: &[u8] = b"<Invoice xmlns=\"urn:x\" a=\"1\" b=\"2\"></Invoice>";

struct Aps {
    a: Credentials,
    b: Credentials,
    c: Credentials,
}

fn aps() -> &'static Aps {
    static APS: OnceLock<Aps> = OnceLock::new();
    APS.get_or_init(|| Aps {
        a: self_signed_credentials("access point a"),
        b: self_signed_credentials("access point b"),
        c: self_signed_credentials("access point c"),
    })
}

/// What `own` configured about `party`.
fn pmode(own: &str, party: &str, cert: &Cert) -> Pmode {
    Pmode {
        agreement: Some(("A1".into(), "T1".into())),
        initiator_role: "urn:sender".into(),
        responder_role: "urn:receiver".into(),
        partner: Some(Partner {
            own: Id::new(PARTY, own),
            party: Id::new(PARTY, party),
            cert: cert.clone(),
            encrypt: true,
            compress: true,
            payload_id: None,
            payload_type: None,
        }),
    }
}

fn a_about_b() -> Pmode {
    pmode("ap-a", "ap-b", &aps().b.cert)
}

fn b_about_a() -> Pmode {
    pmode("ap-b", "ap-a", &aps().a.cert)
}

fn with(mut p: Pmode, change: impl Fn(&mut Pmode, &mut Partner)) -> Pmode {
    let mut partner = p.partner.take().unwrap();
    change(&mut p, &mut partner);
    p.partner = Some(partner);
    p
}

fn meta() -> UserMessage {
    UserMessage {
        message_id: as4::new_id("a.test"),
        timestamp: as4::now(),
        conversation_id: "conv-1".into(),
        from_party: String::new(),
        to_party: String::new(),
        service: "bdx:noprocess".into(),
        service_type: String::new(),
        action: "TC1Leg1".into(),
        original_sender: Id::new("", "0088:1"),
        final_recipient: Id::new("", "0088:2"),
    }
}

fn send(p: &Pmode, from: &Credentials) -> Sent {
    as4::build_user_message_in(p, from, &p.partner.as_ref().unwrap().cert, &meta(), DOC, "a.test").unwrap()
}

fn receive(p: &Pmode, sent: &Sent) -> Result<as4::Inbound, Refusal> {
    as4::receive_in(p, &sent.content_type, &sent.body, &aps().b, &|_| Ok(()), Limits::default())
}

fn soap(sent: &Sent) -> String {
    String::from_utf8(mime::parse(&sent.content_type, &sent.body, 10).unwrap().remove(0).body).unwrap()
}

/// `sent` with its SOAP envelope edited. The key references are not signed, so another form of them needs no new
/// signature.
fn edit(sent: &Sent, f: impl Fn(String) -> String) -> Sent {
    let mut parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
    parts[0].body = f(String::from_utf8(parts[0].body.clone()).unwrap()).into_bytes();
    let (content_type, body) = mime::build(&parts);
    Sent { content_type, body, ..sent.clone() }
}

#[derive(Clone, Copy, Debug)]
enum KeyRef {
    IssuerSerial,
    Ski,
}

/// The envelope with every reference to a token replaced by `form` and the tokens gone, as WSS4J writes them.
fn reference(soap: String, form: KeyRef, signer: &Cert, receiver: &Cert) -> String {
    let mut out = soap;
    for (token, cert) in [("X509-sig-", signer), ("X509-enc-", receiver)] {
        let Some(at) = out.find(&format!("<wsse:Reference URI=\"#{token}")) else { continue };
        let end = at + out[at..].find("/>").unwrap() + 2;
        let named = match form {
            KeyRef::IssuerSerial => format!(
                "<ds:X509Data><ds:X509IssuerSerial><ds:X509IssuerName>{}</ds:X509IssuerName><ds:X509SerialNumber>{}</ds:X509SerialNumber></ds:X509IssuerSerial></ds:X509Data>",
                cert.issuer(),
                cert.serial_decimal()
            ),
            KeyRef::Ski => format!(
                "<wsse:KeyIdentifier EncodingType=\"{}\" ValueType=\"{}\">{}</wsse:KeyIdentifier>",
                as4::BASE64_BINARY,
                as4::X509_SKI,
                peppol::dsig::b64(&cert.subject_key_id())
            ),
        };
        out.replace_range(at..end, &named);
    }
    while let Some(at) = out.find("<wsse:BinarySecurityToken ") {
        let close = "</wsse:BinarySecurityToken>";
        let end = at + out[at..].find(close).unwrap() + close.len();
        out.replace_range(at..end, "");
    }
    out
}

fn why(r: Result<as4::Inbound, Refusal>) -> String {
    let r = r.expect_err("must be refused");
    format!("{} {}", r.error.code, r.error.detail)
}

#[test]
fn a_document_and_its_receipt() {
    let sent = send(&a_about_b(), &aps().a);
    let xml = soap(&sent);
    for part in [
        "<eb:AgreementRef type=\"T1\">A1</eb:AgreementRef>",
        "<eb:Service>bdx:noprocess</eb:Service>",
        "<eb:Role>urn:sender</eb:Role>",
        "<eb:Property name=\"originalSender\">0088:1</eb:Property>",
    ] {
        assert!(xml.contains(part), "{part}");
    }
    assert_eq!(as4::claimed_sender(&sent.content_type, &sent.body).unwrap(), Id::new(PARTY, "ap-a"));
    let got = receive(&b_about_a(), &sent).unwrap();
    assert_eq!(got.sbd, DOC);
    assert_eq!((got.meta.from_party.as_str(), got.meta.to_party.as_str()), ("ap-a", "ap-b"));
    assert_eq!((got.meta.service_type.as_str(), &got.meta.final_recipient), ("", &Id::new("", "0088:2")));

    // The receipt may name its key in any form too, but it is still held to the partner's certificate.
    let receipt = as4::build_receipt(&aps().b, &sent.message_id, &got.signed_references, "b.test");
    let forged = as4::build_receipt(&aps().c, &sent.message_id, &got.signed_references, "b.test");
    let read = |xml: &str| as4::read_response(as4::SOAP_CT, xml.as_bytes(), &sent, &aps().b.cert);
    assert!(matches!(read(&receipt), Ok(Response::Receipt { .. })));
    for form in [KeyRef::IssuerSerial, KeyRef::Ski] {
        let named = reference(receipt.clone(), form, &aps().b.cert, &aps().a.cert);
        assert!(matches!(read(&named), Ok(Response::Receipt { .. })), "{form:?}");
        // Signed by c, claiming b's key.
        assert!(read(&reference(forged.clone(), form, &aps().b.cert, &aps().a.cert)).is_err(), "{form:?}");
        // The same answer to a Peppol message: Peppol names a key by its certificate only.
        let peppol = Sent { to_partner: false, ..sent.clone() };
        assert!(as4::read_response(as4::SOAP_CT, named.as_bytes(), &peppol, &aps().b.cert).is_err(), "{form:?}");
    }
    assert!(read(&forged).is_err());
}

#[test]
fn every_key_reference_packaging_and_agreement() {
    for (encrypt, compress) in [(true, true), (true, false), (false, true), (false, false)] {
        let packaging = |p: Pmode| {
            with(p, |_, q| {
                q.encrypt = encrypt;
                q.compress = compress;
                q.payload_id = Some("message".into());
                q.payload_type = Some("text/xml".into());
            })
        };
        let sent = send(&packaging(a_about_b()), &aps().a);
        assert_eq!(soap(&sent).contains("EncryptedKey"), encrypt);
        assert_eq!(soap(&sent).contains("CompressionType"), compress);
        assert!(soap(&sent).contains("href=\"cid:message\"") && soap(&sent).contains(">text/xml<"));
        let canonical = peppol::dsig::sha256(CANONICAL).to_vec();
        assert_eq!(sent.digests.contains(&("cid:message".into(), canonical)), !compress);
        // What the receiver would do when it sends does not matter; that it wants encryption does.
        let receiver = with(b_about_a(), |_, q| q.encrypt = encrypt);
        assert_eq!(receive(&receiver, &sent).unwrap().sbd, DOC, "{encrypt} {compress}");
        for form in [KeyRef::IssuerSerial, KeyRef::Ski] {
            let named = edit(&sent, |x| reference(x, form, &aps().a.cert, &aps().b.cert));
            assert!(!soap(&named).contains("BinarySecurityToken"));
            assert_eq!(receive(&receiver, &named).unwrap().sbd, DOC, "{form:?} {encrypt} {compress}");
            for of in [&sent, &named] {
                let to = |cert: &Cert| as4::encrypted_to(&of.content_type, &of.body, cert);
                assert_eq!((to(&aps().b.cert), to(&aps().c.cert)), (encrypt, false), "{form:?}");
            }
            // Names somebody else's key: the signer's, or the one the payload is encrypted to.
            let stranger = edit(&sent, |x| reference(x, form, &aps().c.cert, &aps().b.cert));
            assert!(why(receive(&receiver, &stranger)).contains("another certificate than the partner's"));
            if encrypt {
                let not_ours = edit(&sent, |x| reference(x, form, &aps().a.cert, &aps().c.cert));
                assert!(why(receive(&receiver, &not_ours)).starts_with("EBMS:0102"));
            }
        }
    }
    let none = |p: Pmode| with(p, |p, _| p.agreement = None);
    let sent = send(&none(a_about_b()), &aps().a);
    assert!(!soap(&sent).contains("AgreementRef"));
    assert!(receive(&none(b_about_a()), &sent).is_ok());
    assert!(receive(&b_about_a(), &sent).is_err(), "the agreed AgreementRef is missing");
    assert!(why(receive(&none(b_about_a()), &send(&a_about_b(), &aps().a))).contains("no AgreementRef was agreed on"));
}

#[test]
fn what_was_not_agreed_on_is_refused() {
    let b = b_about_a();
    let refused = |sender: Pmode, reason: &str| {
        let got = why(receive(&b, &send(&sender, &aps().a)));
        assert!(got.contains(reason), "{got} / {reason}");
    };
    refused(with(a_about_b(), |p, _| p.agreement = Some(("A2".into(), "T1".into()))), "AgreementRef must be A1");
    refused(with(a_about_b(), |p, _| p.agreement = Some(("A1".into(), "T2".into()))), "AgreementRef must be A1");
    refused(with(a_about_b(), |p, _| p.initiator_role = "urn:other".into()), "From Role must be urn:sender");
    refused(with(a_about_b(), |p, _| p.responder_role = "urn:other".into()), "To Role must be urn:receiver");
    refused(with(a_about_b(), |_, q| q.own.value = "ap-x".into()), "From/PartyId is not the partner's");
    refused(with(a_about_b(), |_, q| q.own.scheme = String::new()), "From PartyId type must be");
    refused(with(a_about_b(), |_, q| q.party.value = "ap-x".into()), "To/PartyId is not this access point");
    refused(with(a_about_b(), |_, q| q.encrypt = false), "must be encrypted");
    // The partner has signed what does not match: its operator is told, a stranger is not.
    let other = with(a_about_b(), |p, _| p.agreement = Some(("A2".into(), "T1".into())));
    assert!(receive(&b, &send(&other, &aps().a)).unwrap_err().authenticated);
    assert!(!receive(&b, &send(&other, &aps().c)).unwrap_err().authenticated);
    // Another key than the partner's, whatever the message says; and a partner whose certificate expired.
    assert!(why(receive(&b, &send(&a_about_b(), &aps().c))).contains("another certificate than the partner's"));
    let sent = send(&a_about_b(), &aps().a);
    let expired =
        as4::receive_in(&b, &sent.content_type, &sent.body, &aps().b, &|_| Err("expired".into()), Limits::default());
    assert_eq!(why(expired), "EBMS:0101 expired");
    // Not signed at all, by a sign-only partner too.
    let unsigned = edit(&sent, |x| {
        let (from, to) = (x.find("<ds:Signature ").unwrap(), x.find("</ds:Signature>").unwrap());
        format!("{}{}", &x[..from], &x[to + "</ds:Signature>".len()..])
    });
    let sign_only = with(b_about_a(), |_, q| q.encrypt = false);
    for receiver in [&b, &sign_only] {
        assert!(why(receive(receiver, &unsigned)).contains("not signed"));
    }
    // Signed only: a payload changed on the way.
    let mut changed = send(&with(a_about_b(), |_, q| (q.encrypt, q.compress) = (false, false)), &aps().a);
    let at = changed.body.windows(5).position(|w| w == b"b='2'").unwrap();
    changed.body[at + 3] = b'3';
    assert!(why(receive(&sign_only, &changed)).starts_with("EBMS:0101"));
    assert_eq!(
        as4::claimed_sender("text/plain", b"x").unwrap_err().error.code,
        "EBMS:0009",
        "not even a message: nobody to hold it to"
    );
    assert!(!as4::encrypted_to("text/plain", b"x", &aps().b.cert));
}

/// Nothing a partner may do reaches the Peppol endpoint, whoever signed it.
#[test]
fn the_peppol_endpoint_takes_none_of_it() {
    assert!(PEPPOL.partner.is_none());
    // Each single freedom on an otherwise valid Peppol message (b's CN is its Peppol party id).
    let peppol_like = |change: &dyn Fn(&mut Pmode, &mut Partner)| {
        let base = Pmode {
            partner: Some(Partner {
                own: Id::new(as4::PARTY_TYPE, "access point a"),
                party: Id::new(as4::PARTY_TYPE, "access point b"),
                cert: aps().b.cert.clone(),
                encrypt: true,
                compress: true,
                payload_id: None,
                payload_type: None,
            }),
            ..PEPPOL.clone()
        };
        send(&with(base, change), &aps().a)
    };
    let at_peppol =
        |s: &Sent| as4::receive(&s.content_type, &s.body, &aps().b, &|_| Ok(()), Limits::default()).map(|i| i.sbd);
    let valid = peppol_like(&|_, _| ());
    assert_eq!(at_peppol(&valid).unwrap(), DOC, "the base is a Peppol message");
    for (what, sent) in [
        ("not encrypted", peppol_like(&|_, q| q.encrypt = false)),
        ("another agreement", peppol_like(&|p, _| p.agreement = Some(("A1".into(), "".into())))),
        ("no agreement", peppol_like(&|p, _| p.agreement = None)),
        ("another role", peppol_like(&|p, _| p.initiator_role = "urn:sender".into())),
        ("another party type", peppol_like(&|_, q| q.own.scheme = PARTY.into())),
        ("a party id that is not the CN", peppol_like(&|_, q| q.own.value = "ap-a".into())),
        ("issuer and serial", edit(&valid, |x| reference(x, KeyRef::IssuerSerial, &aps().a.cert, &aps().b.cert))),
        ("key identifier", edit(&valid, |x| reference(x, KeyRef::Ski, &aps().a.cert, &aps().b.cert))),
        ("a partner's message", send(&a_about_b(), &aps().a)),
    ] {
        assert!(at_peppol(&sent).is_err(), "{what}");
    }
    // One reference alone is enough to be refused: the signature by its token, the encryption key by its serial.
    let mixed = edit(&valid, |x| {
        let at = x.find("<wsse:Reference URI=\"#X509-enc-").unwrap();
        let end = at + x[at..].find("/>").unwrap() + 2;
        let named = format!(
            "<ds:X509Data><ds:X509IssuerSerial><ds:X509IssuerName>x</ds:X509IssuerName><ds:X509SerialNumber>{}</ds:X509SerialNumber></ds:X509IssuerSerial></ds:X509Data>",
            aps().b.cert.serial_decimal()
        );
        format!("{}{named}{}", &x[..at], &x[end..])
    });
    assert!(at_peppol(&mixed).is_err());
}
