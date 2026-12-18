//! OCSP requests and answers against a test CA standing in for the Peppol AP CA: statuses, responder
//! authorisation, signatures, freshness, nonces, and malformed input.

use der::Encode;
use peppol::cert::Cert;
use peppol::ocsp::{self, Answer, OcspError, Policy, Request, Status};
use peppol::pki::TrustStore;
use peppol::testpki::{NonceMode, OcspOptions, TestCa, TestStatus, ocsp_try_later};

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

struct Fixture {
    ca: TestCa,
    cert: Cert,
    issuer: Cert,
    req: Request,
}

fn fixture() -> Fixture {
    let ca = TestCa::new("Test Peppol AP CA");
    let (pem, _) = ca.issue_with_ocsp("PAE000001", 21, Some("http://ocsp.test/ap"), Some("http://crl.test/ap.crl"));
    let cert = Cert::from_pem(&pem).unwrap();
    let issuer = Cert::from_pem(&ca.pem).unwrap();
    let req = ocsp::request(&cert, &issuer, true).unwrap();
    Fixture { ca, cert, issuer, req }
}

impl Fixture {
    fn answer(&self, o: &OcspOptions<'_>) -> Vec<u8> {
        self.ca.ocsp_response(&self.req.der, o)
    }

    fn check(&self, der: &[u8], policy: &Policy) -> Result<Answer, OcspError> {
        ocsp::verify_response(der, &self.req, &self.cert, &self.issuer, now(), policy)
    }
}

#[test]
fn urls_issuer_and_request() {
    let f = fixture();
    assert_eq!(ocsp::ocsp_urls(&f.cert), vec!["http://ocsp.test/ap".to_string()]);
    assert_eq!(peppol::pki::crl_urls(&f.cert), vec!["http://crl.test/ap.crl".to_string()]);
    let (plain, _) = f.ca.issue("PAE000002", 22);
    assert!(ocsp::ocsp_urls(&Cert::from_pem(&plain).unwrap()).is_empty());
    // The issuer is the anchor that signed the certificate, not just one with the right name.
    let other = TestCa::new("Test Peppol AP CA");
    let store = TrustStore::from_pem(&format!("{}{}", other.pem, f.ca.pem)).unwrap();
    assert_eq!(store.issuer_of(&f.cert), Some(&f.issuer));
    assert_eq!(TrustStore::from_pem(&other.pem).unwrap().issuer_of(&f.cert), None);
    // A nonce only when asked for; 32 random bytes each time.
    assert_eq!(f.req.nonce.as_ref().map(Vec::len), Some(32));
    assert_ne!(ocsp::request(&f.cert, &f.issuer, true).unwrap().nonce, f.req.nonce);
    assert_eq!(ocsp::request(&f.cert, &f.issuer, false).unwrap().nonce, None);
}

#[test]
fn good_revoked_and_unknown() {
    let f = fixture();
    let p = Policy::default();
    let good = f.check(&f.answer(&OcspOptions::default()), &p).unwrap();
    assert_eq!(good.status, Status::Good);
    assert_eq!(good.cache_until(&p), good.next_update);
    let at = now() - 3600;
    let revoked = f.check(&f.answer(&OcspOptions { status: TestStatus::Revoked(at), ..Default::default() }), &p);
    assert_eq!(revoked.unwrap().status, Status::Revoked { at });
    let unknown = f.check(&f.answer(&OcspOptions { status: TestStatus::Unknown, ..Default::default() }), &p).unwrap();
    assert_eq!((unknown.status, unknown.cache_until(&p)), (Status::Unknown, None));
    // Without nextUpdate the responder may know more at any time: reused for minutes, not for max_age.
    let t = now() - 60;
    let open = f.check(&f.answer(&OcspOptions { this_update: t, next_update: None, ..Default::default() }), &p);
    assert_eq!(open.unwrap().cache_until(&p), Some(t + ocsp::NO_NEXT_UPDATE_SECS));
    let short = Policy { max_age_secs: 100, ..p };
    let open = f.check(&f.answer(&OcspOptions { this_update: t, next_update: None, ..Default::default() }), &short);
    assert_eq!(open.unwrap().cache_until(&short), Some(t + 100));
    let far = OcspOptions { this_update: t, next_update: Some(t + 400 * 86_400), ..Default::default() };
    assert_eq!(f.check(&f.answer(&far), &p).unwrap().cache_until(&p), Some(t + p.max_age_secs));
}

#[test]
fn only_the_issuer_or_a_responder_it_authorised_may_answer() {
    let f = fixture();
    let p = Policy::default();
    let delegated = f.ca.ocsp_responder("Test OCSP responder", true, true);
    let ok = f.check(&f.answer(&OcspOptions { signer: Some(&delegated), ..Default::default() }), &p);
    assert_eq!(ok.unwrap().status, Status::Good);
    // Its own revocation cannot be checked: the CA must say it need not be (id-pkix-ocsp-nocheck).
    let unchecked = f.ca.ocsp_responder("Test OCSP responder without nocheck", true, false);
    let r = f.check(&f.answer(&OcspOptions { signer: Some(&unchecked), ..Default::default() }), &p);
    assert!(matches!(&r, Err(OcspError::Unauthorized(m)) if m.contains("nocheck")), "{r:?}");
    // In a key rollover an unusable older certificate for the same key comes first: the next one counts.
    let rolled = f.ca.ocsp_responder_rollover("Test OCSP responder");
    let ok = f.check(&f.answer(&OcspOptions { signer: Some(&rolled), ..Default::default() }), &p);
    assert_eq!(ok.unwrap().status, Status::Good);
    // A new key under the same name, the older certificate (also authorised) first: the one whose key signed.
    let rekeyed = f.ca.ocsp_responder_rekeyed("Test OCSP responder");
    let ok = f.check(&f.answer(&OcspOptions { signer: Some(&rekeyed), by_name: true, ..Default::default() }), &p);
    assert_eq!(ok.unwrap().status, Status::Good);
    let o = OcspOptions { signer: Some(&rekeyed), by_name: true, corrupt_signature: true, ..Default::default() };
    assert_eq!(f.check(&f.answer(&o), &p), Err(OcspError::BadSignature));
    let no_eku = f.ca.ocsp_responder("Test OCSP responder without EKU", false, true);
    let r = f.check(&f.answer(&OcspOptions { signer: Some(&no_eku), ..Default::default() }), &p);
    assert!(matches!(r, Err(OcspError::Unauthorized(_))), "{r:?}");
    let stranger = TestCa::new("Another CA").ocsp_responder("Foreign responder", true, true);
    let r = f.check(&f.answer(&OcspOptions { signer: Some(&stranger), ..Default::default() }), &p);
    assert!(matches!(r, Err(OcspError::Unauthorized(_))), "{r:?}");
    // Another CA's own answer about "our" CertID: its name is not our issuer's.
    let other = TestCa::new("Test Peppol AP CA (look-alike)");
    let r = f.check(&other.ocsp_response(&f.req.der, &OcspOptions::default()), &p);
    assert!(matches!(r, Err(OcspError::Unauthorized(_))), "{r:?}");
}

#[test]
fn a_bad_signature_is_refused() {
    let f = fixture();
    let r = f.check(&f.answer(&OcspOptions { corrupt_signature: true, ..Default::default() }), &Policy::default());
    assert_eq!(r, Err(OcspError::BadSignature));
    let delegated = f.ca.ocsp_responder("Test OCSP responder", true, true);
    let o = OcspOptions { corrupt_signature: true, signer: Some(&delegated), ..Default::default() };
    assert_eq!(f.check(&f.answer(&o), &Policy::default()), Err(OcspError::BadSignature));
}

#[test]
fn stale_answers_are_refused() {
    let f = fixture();
    let p = Policy::default();
    let t = now();
    for (o, why) in [
        (OcspOptions { this_update: t - 2 * 86_400, next_update: Some(t - 86_400), ..Default::default() }, "next"),
        (OcspOptions { this_update: t + 3600, ..Default::default() }, "future"),
        (OcspOptions { this_update: t - 11 * 86_400, next_update: None, ..Default::default() }, "max age"),
        (OcspOptions { this_update: t - 11 * 86_400, next_update: Some(t + 86_400), ..Default::default() }, "age"),
        // Without nextUpdate the answer is live information: replayed an hour later, it says nothing about now.
        (OcspOptions { this_update: t - 3600, next_update: None, ..Default::default() }, "no next, an hour old"),
    ] {
        assert!(matches!(f.check(&f.answer(&o), &p), Err(OcspError::Stale(_))), "{why}");
    }
    // Within the clock skew is fine.
    let o = OcspOptions { this_update: t + 60, next_update: Some(t + 120), ..Default::default() };
    assert!(f.check(&f.answer(&o), &p).is_ok());
    let o = OcspOptions { this_update: t - 120, next_update: Some(t - 60), ..Default::default() };
    assert!(f.check(&f.answer(&o), &p).is_ok());
    let o = OcspOptions { this_update: t - ocsp::NO_NEXT_UPDATE_SECS - 60, next_update: None, ..Default::default() };
    assert!(f.check(&f.answer(&o), &p).is_ok());
    // A caller with a huge clock skew must not overflow `NO_NEXT_UPDATE_SECS + skew_secs`.
    let huge_skew = Policy { skew_secs: u64::MAX, ..Default::default() };
    let o = OcspOptions { this_update: t - 60, next_update: None, ..Default::default() };
    assert!(f.check(&f.answer(&o), &huge_skew).is_ok());
    // A nextUpdate before thisUpdate is no validity period at all.
    let o = OcspOptions { this_update: t - 60, next_update: Some(t - 120), ..Default::default() };
    assert!(matches!(f.check(&f.answer(&o), &p), Err(OcspError::Malformed(_))));
}

#[test]
fn nonces() {
    let f = fixture();
    let strict = Policy { require_nonce: true, ..Default::default() };
    let lax = Policy::default();
    assert!(f.check(&f.answer(&OcspOptions::default()), &strict).is_ok());
    let other = f.answer(&OcspOptions { nonce: NonceMode::Other, ..Default::default() });
    assert_eq!(f.check(&other, &lax), Err(OcspError::NonceMismatch));
    let omitted = f.answer(&OcspOptions { nonce: NonceMode::Omit, ..Default::default() });
    assert!(f.check(&omitted, &lax).is_ok(), "pre-signed answers carry no nonce");
    assert_eq!(f.check(&omitted, &strict), Err(OcspError::NonceMismatch));
    // A cached answer is checked again with the nonce it was fetched with.
    let cached = f.answer(&OcspOptions::default());
    let again = Request { der: Vec::new(), nonce: f.req.nonce.clone() };
    assert!(ocsp::verify_response(&cached, &again, &f.cert, &f.issuer, now(), &strict).is_ok());
    let none = Request { der: Vec::new(), nonce: None };
    assert!(ocsp::verify_response(&cached, &none, &f.cert, &f.issuer, now(), &lax).is_ok());
    assert_eq!(
        ocsp::verify_response(&cached, &none, &f.cert, &f.issuer, now(), &strict),
        Err(OcspError::NonceMismatch)
    );
}

#[test]
fn an_answer_about_another_certificate_is_not_ours() {
    let f = fixture();
    let r = f.check(&f.answer(&OcspOptions { serial: Some(99), ..Default::default() }), &Policy::default());
    assert_eq!(r, Err(OcspError::NoMatchingResponse));
}

#[test]
fn responder_refusals_and_garbage() {
    let f = fixture();
    let p = Policy::default();
    assert!(matches!(f.check(&ocsp_try_later(), &p), Err(OcspError::ResponderStatus(s)) if s.contains("TryLater")));
    let unauthorized = x509_ocsp::OcspResponse::unauthorized().to_der().unwrap();
    assert!(matches!(f.check(&unauthorized, &p), Err(OcspError::ResponderStatus(s)) if s.contains("Unauthorized")));
    for bad in [&b""[..], b"\x30\x00", b"not der at all", b"\x30\x03\x0a\x01\x00"] {
        assert!(matches!(f.check(bad, &p), Err(OcspError::Malformed(_))), "{bad:?}");
    }
    assert!(matches!(f.check(&vec![0x30; ocsp::MAX_RESPONSE + 1], &p), Err(OcspError::Malformed(_))));
    // A response type other than the basic one.
    let mut der = f.answer(&OcspOptions::default());
    let basic_oid = [0x2b, 6, 1, 5, 5, 7, 0x30, 1, 1];
    let i = der.windows(basic_oid.len()).position(|w| w == basic_oid).unwrap();
    der[i + basic_oid.len() - 1] = 2;
    assert!(matches!(f.check(&der, &p), Err(OcspError::Malformed(_))));
}

#[test]
fn mutated_answers_never_panic_and_never_pass_changed() {
    let f = fixture();
    let good = f.answer(&OcspOptions::default());
    let p = Policy::default();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..3000 {
        let mut m = good.clone();
        for _ in 0..1 + next() % 3 {
            if m.is_empty() {
                break;
            }
            let i = (next() as usize) % m.len();
            match next() % 3 {
                0 => m[i] ^= 1 << (next() % 8),
                1 => m[i] = next() as u8,
                _ => m.truncate(i),
            }
        }
        if m == good {
            continue;
        }
        // Whatever survives the checks after a change cannot have changed the signed verdict.
        if let Ok(a) = f.check(&m, &p) {
            assert_eq!(a.status, Status::Good, "a mutation changed the verdict");
        }
    }
}
