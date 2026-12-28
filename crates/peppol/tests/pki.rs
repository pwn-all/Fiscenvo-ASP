//! Chain, validity and CRL checks against a test CA hierarchy standing in for the Peppol PKI.

use peppol::cert::Cert;
use peppol::pki::{TrustStore, crl_next_update, crl_urls};
use peppol::testpki::TestCa;

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[test]
fn chains_validity_and_revocation() {
    let root = TestCa::new("Test Peppol Root CA");
    let ap_ca = root.intermediate("Test Peppol AP CA");
    let smp_ca = root.intermediate("Test Peppol SMP CA");
    let ap_store = TrustStore::from_pem(&ap_ca.pem).unwrap();

    let (good, _) = ap_ca.issue_with("PAE000001", 11, Some("http://crl.test/ap.crl"), None);
    let good = Cert::from_pem(&good).unwrap();
    assert_eq!(crl_urls(&good), vec!["http://crl.test/ap.crl".to_string()]);
    ap_store.verify(&good, now(), None).unwrap();

    // An SMP certificate is not an AP certificate, even under the same root.
    let (smp, _) = smp_ca.issue_with("PAE000002", 12, None, None);
    assert!(ap_store.verify(&Cert::from_pem(&smp).unwrap(), now(), None).is_err());
    // A self-signed look-alike is refused.
    let (fake, _) = peppol::testpki::self_signed("PAE000001");
    assert!(ap_store.verify(&Cert::from_pem(&fake).unwrap(), now(), None).is_err());
    // Expired.
    let (old, _) = ap_ca.issue_with("PAE000003", 13, None, Some((1_600_000_000, 1_700_000_000)));
    assert!(ap_store.verify(&Cert::from_pem(&old).unwrap(), now(), None).is_err());

    // Revocation: a CRL from the AP CA that lists the serial.
    let clean = ap_ca.crl(&[99]);
    assert!(crl_next_update(&clean).unwrap() > now());
    ap_store.verify(&good, now(), Some(&[clean])).unwrap();
    let revoked = ap_ca.crl(&[11]);
    let err = ap_store.verify(&good, now(), Some(&[revoked])).unwrap_err();
    assert!(matches!(err, peppol::pki::PkiError::Revoked(_)), "{err}");
    // A CRL from another CA says nothing about this certificate: unknown status is refused.
    assert!(ap_store.verify(&good, now(), Some(&[smp_ca.crl(&[])])).is_err());
}

#[test]
fn smp_metadata_round_trip_and_tampering() {
    use peppol::cert::Credentials;
    use peppol::sbdh::Id;
    use peppol::smp;
    let root = TestCa::new("Test Peppol Root CA");
    let smp_ca = root.intermediate("Test Peppol SMP CA");
    let ap_ca = root.intermediate("Test Peppol AP CA");
    let (sc, sk) = smp_ca.issue_with("PAE000009", 21, None, None);
    let smp_creds = Credentials::from_pem(&sc, &sk).unwrap();
    let (ac, _) = ap_ca.issue_with("PAE000001", 22, None, None);
    let ap_cert = Cert::from_pem(&ac).unwrap();
    let p = Id::participant("0235:1000000001");
    let reg = Id::new(
        smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1*::2.1",
    );
    let wanted = Id::new(
        smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    );
    let proc_ = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let xml = smp::signed_metadata_xml(
        &smp_creds,
        &p,
        &reg,
        std::slice::from_ref(&proc_),
        "https://ap.example/as4",
        "https://ap.example/as4",
        &ap_cert,
    );
    let smp_store = TrustStore::from_pem(&smp_ca.pem).unwrap();
    let ap_store = TrustStore::from_pem(&ap_ca.pem).unwrap();
    let trust = |c: &Cert| smp_store.verify(c, now(), None).map_err(|e| e.to_string());
    let ep = smp::read_signed_metadata(&xml, &p, &wanted, &proc_, &trust, "2026-12-16").unwrap();
    assert_eq!(ep.url, "https://ap.example/as4");
    assert_eq!(ep.cert, ap_cert);
    // Any change to the metadata breaks the digest; a signer from the wrong CA is refused.
    let tampered = xml.replace("https://ap.example/as4", "https://evil.example/as4");
    assert!(smp::read_signed_metadata(&tampered, &p, &wanted, &proc_, &trust, "2026-12-16").is_err());
    let ap_trust = |c: &Cert| ap_store.verify(c, now(), None).map_err(|e| e.to_string());
    assert!(smp::read_signed_metadata(&xml, &p, &wanted, &proc_, &ap_trust, "2026-12-16").is_err());
    let other = Id::participant("0235:1000000002");
    assert!(smp::read_signed_metadata(&xml, &other, &wanted, &proc_, &trust, "2026-12-16").is_err());
}

/// Recomputes the enveloped digest and the signature of SignedServiceMetadata after an edit.
fn resign(xml: &str, creds: &peppol::cert::Credentials) -> String {
    use peppol::{c14n, dsig, xml::Document};
    let between = |s: &str, open: &str, close: &str| {
        let i = s.find(open).unwrap() + open.len();
        s[i..i + s[i..].find(close).unwrap()].to_string()
    };
    let doc = Document::parse(xml).unwrap();
    let sig = doc.children(doc.root).nth(1).unwrap();
    let digest = dsig::sha256(c14n::canonicalize(&doc, doc.root, c14n::Mode::Inclusive, Some(sig)).as_bytes());
    let xml = xml.replace(&between(xml, "<ds:DigestValue>", "<"), &dsig::b64(&digest));
    let doc = Document::parse(&xml).unwrap();
    let parsed = dsig::parse(&doc, doc.children(doc.root).nth(1).unwrap(), dsig::Profile::Smp).unwrap();
    let value = dsig::sign(&dsig::signed_info_c14n(&doc, &parsed), &creds.key);
    xml.replace(&between(&xml, "<ds:SignatureValue>", "<"), &dsig::b64(&value))
}

#[test]
fn smp_signature_value_is_checked_before_the_document_is_digested() {
    use peppol::sbdh::Id;
    use peppol::smp;
    let creds = peppol::testpki::self_signed_credentials("SMP-1");
    let p = Id::participant("0235:1000000001");
    let d = Id::new(
        smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    );
    let proc_ = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let xml =
        smp::signed_metadata_xml(&creds, &p, &d, std::slice::from_ref(&proc_), "https://ap", "https://ap", &creds.cert);
    // Content and signature value both wrong: canonicalising the (possibly huge) document is not worth it.
    let bad = xml.replace("https://ap", "https://evil").replacen("<ds:SignatureValue>", "<ds:SignatureValue>AAAA", 1);
    let e = smp::read_signed_metadata(&bad, &p, &d, &proc_, &|_| Ok(()), "2026-12-16T10:00:00Z").unwrap_err();
    assert!(e.0.contains("signature value"), "{e}");
}

#[test]
fn smp_activation_and_expiration_are_compared_as_instants() {
    use peppol::sbdh::Id;
    use peppol::smp;
    let creds = peppol::testpki::self_signed_credentials("SMP-1");
    let p = Id::participant("0235:1000000001");
    let d = Id::new(
        smp::WILDCARD,
        "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
    );
    let proc_ = Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing");
    let xml =
        smp::signed_metadata_xml(&creds, &p, &d, std::slice::from_ref(&proc_), "https://ap", "https://ap", &creds.cert);
    let with = |dates: &str| resign(&xml.replace("<smp:Certificate>", &format!("{dates}<smp:Certificate>")), &creds);
    let read = |x: &str, now: &str| smp::read_signed_metadata(x, &p, &d, &proc_, &|_| Ok(()), now);
    let now = "2026-12-16T15:40:36.123456789Z";
    // 17:00 at +04:00 is 13:00 UTC: expired at 15:40 UTC, although the text sorts after it.
    let expired = with("<smp:ServiceExpirationDate>2026-12-16T17:00:00+04:00</smp:ServiceExpirationDate>");
    assert!(read(&expired, now).is_err());
    // 10:00 at -08:00 is 18:00 UTC: still valid.
    let valid = with("<smp:ServiceExpirationDate>2026-12-16T10:00:00-08:00</smp:ServiceExpirationDate>");
    assert!(read(&valid, now).is_ok());
    // Not yet active; and a plain date.
    let later = with("<smp:ServiceActivationDate>2026-12-16T16:00:00Z</smp:ServiceActivationDate>");
    assert!(read(&later, now).is_err());
    let dated = with(
        "<smp:ServiceActivationDate>2026-12-01</smp:ServiceActivationDate><smp:ServiceExpirationDate>2027-01-01</smp:ServiceExpirationDate>",
    );
    assert!(read(&dated, now).is_ok());
    // Garbage is not "always active".
    let junk = with("<smp:ServiceExpirationDate>soon</smp:ServiceExpirationDate>");
    assert!(read(&junk, now).is_err());
}

#[test]
fn crl_details_and_unusable_inputs() {
    let ca = TestCa::new("Test Peppol AP CA");
    let store = TrustStore::from_pem(&ca.pem).unwrap();
    assert!(!store.is_empty() && TrustStore::new(vec![]).is_empty());
    // The plain issuing helper and the issuer handle (used by callers that sign their own CRLs).
    let (plain_ee, _) = ca.issue("PAE000003", 13);
    store.verify(&Cert::from_pem(&plain_ee).unwrap(), now(), None).unwrap();
    let _ = ca.issuer();
    // No distribution point, or only non-http ones: nothing to fetch.
    let (plain, _) = ca.issue_with("PAE000004", 14, None, None);
    assert!(crl_urls(&Cert::from_pem(&plain).unwrap()).is_empty());
    let (ldap, _) = ca.issue_with("PAE000005", 15, Some("ldap://crl.test/ap"), None);
    assert!(crl_urls(&Cert::from_pem(&ldap).unwrap()).is_empty());
    let (https, _) = ca.issue_with("PAE000006", 16, Some("https://crl.test/ap.crl"), None);
    let https = Cert::from_pem(&https).unwrap();
    assert_eq!(crl_urls(&https), vec!["https://crl.test/ap.crl".to_string()]);
    // Garbage is not a CRL; an empty CRL list cannot check revocation.
    assert_eq!(crl_next_update(b"<html>"), None);
    assert!(store.verify(&https, now(), Some(&[b"junk".to_vec()])).is_err());
    assert!(store.verify(&https, now(), Some(&[])).is_err());
    // A trust store of garbage is refused when loaded.
    assert!(TrustStore::from_pem("not a pem").is_err() || TrustStore::from_pem("not a pem").unwrap().is_empty());
}
